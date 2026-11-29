//! Cross-boundary BLAKE3 provenance helpers for smuggling verified `git-bolt`
//! digests across web forges (GitHub/GitLab/Forgejo PRs and squash-merges),
//! RFC 5322 email patches (`git format-patch` / `git am`), digest-bound tags,
//! OCI container annotations, in-toto/SLSA `DigestSet`s, Cargo
//! `[package.metadata.bolt]`, and Python `pyproject.toml` `[tool.bolt]`.

use git_bolt::canonical::{B3Digest, ContextKeys};
use git_bolt::chain::{CommitClass, DigestCache, GitlinkMap, compute_commit_digest, compute_tree_digest, parse_commit, peel_to_commit, verify_commit_chain};
use git_bolt::git::{GitRepo, Oid};
use git_bolt::hex::{decode_lower_hex, to_hex};

/// Verified BLAKE3 provenance tuple for a single commit (computed fail-closed
/// through `verify_commit_chain`, never trusting unverified headers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProvenance {
    pub commit_sha1: Oid,
    pub commit_b3: B3Digest,
    pub tree_b3: B3Digest,
    pub parent_b3s: Vec<B3Digest>,
    pub carrying: bool,
}

/// Compute and verify a commit's full BLAKE3 provenance (commit, tree, and parents).
pub fn verify_provenance(repo: &mut GitRepo, rev: &str) -> Result<VerifiedProvenance, String> {
    let oid = repo.rev_parse(rev)?;
    let commit_sha1 = peel_to_commit(repo, &oid).map_err(|e| e.message)?;
    let ctx = ContextKeys::new();

    // Fail-closed verification of the commit and its entire reachable carrying chain.
    let rep = verify_commit_chain(repo, &ctx, &commit_sha1, None, true, true).map_err(|e| e.message)?;
    let commit_b3 = rep.digest.ok_or_else(|| "missing verified commit BLAKE3 digest".to_string())?;

    let (_, raw) = repo.read_object(&commit_sha1).map_err(|e| e.message)?;
    let parsed = parse_commit(raw).map_err(|e| e.message)?;
    let empty_gitlinks = GitlinkMap::new();
    let gitlinks = match &parsed.class {
        CommitClass::Carrying { gitlinks, .. } => gitlinks,
        CommitClass::Plain | CommitClass::Stale | CommitClass::Unsupported => &empty_gitlinks,
    };
    let mut cache = DigestCache::memory_only();
    let tree_b3 = compute_tree_digest(repo, &ctx, &parsed.tree, gitlinks, &mut cache).map_err(|e| e.message)?;
    let mut parent_b3s = Vec::with_capacity(parsed.parents.len());
    for p in &parsed.parents {
        let pd = compute_commit_digest(repo, &ctx, p, &mut cache).map_err(|e| e.message)?;
        parent_b3s.push(pd);
    }

    Ok(VerifiedProvenance { commit_sha1, commit_b3, tree_b3, parent_b3s, carrying: rep.tip_carries_lines })
}

/// Format an invisible Markdown HTML comment for GitHub/GitLab/Forgejo PR descriptions.
/// Survives rendered Markdown invisibly AND lets downstream verifiers check even a
/// server-side GitHub Squash & Merge commit's tree via `--tree-only`.
pub fn format_forge_comment(p: &VerifiedProvenance) -> String {
    let parents = if p.parent_b3s.is_empty() { "none".to_owned() } else { p.parent_b3s.iter().map(|d| to_hex(d)).collect::<Vec<_>>().join(",") };
    format!("<!-- bolt:v1 commit={} tree={} parents={} -->", to_hex(&p.commit_b3), to_hex(&p.tree_b3), parents)
}

/// Idempotently insert or replace the `<!-- bolt:v1 ... -->` comment in an existing
/// Markdown PR body while leaving unrelated HTML comments untouched.
/// Fails closed if the Markdown contains an unterminated HTML comment.
pub fn upsert_forge_comment(markdown: &str, p: &VerifiedProvenance) -> Result<String, String> {
    let replacement = format_forge_comment(p);
    let mut out = String::with_capacity(markdown.len() + replacement.len() + 2);
    let mut rest = markdown;
    let mut replaced_once = false;

    while let Some(start) = rest.find("<!--") {
        let after_start = &rest[start + 4..];
        let Some(end) = after_start.find("-->") else {
            return Err("unterminated HTML comment while upserting bolt:v1 metadata".into());
        };
        let inner = after_start[..end].trim();
        let is_bolt = inner.strip_prefix("bolt:v1").is_some_and(|b| b.is_empty() || b.starts_with(char::is_whitespace));
        out.push_str(&rest[..start]);
        if is_bolt {
            if !replaced_once {
                out.push_str(&replacement);
                replaced_once = true;
            }
        } else {
            out.push_str(&rest[start..start + 4 + end + 3]);
        }
        rest = &after_start[end + 3..];
    }
    out.push_str(rest);

    if !replaced_once {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&replacement);
        out.push('\n');
    }
    Ok(out)
}

/// Parsed fields of a `<!-- bolt:v1 ... -->` hidden PR comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeComment {
    pub commit_b3: B3Digest,
    pub tree_b3: B3Digest,
    pub parent_b3s: Vec<B3Digest>,
}

/// Extract and strictly validate the `<!-- bolt:v1 ... -->` comment from Markdown text.
/// Fails closed if absent, malformed, or if multiple conflicting comments exist.
pub fn parse_forge_comment(markdown: &str) -> Result<ForgeComment, String> {
    let mut found: Option<ForgeComment> = None;
    let mut rest = markdown;
    while let Some(start) = rest.find("<!--") {
        let after_start = &rest[start + 4..];
        let Some(end) = after_start.find("-->") else {
            return Err("unterminated HTML comment while scanning for bolt:v1 metadata".into());
        };
        let inner = after_start[..end].trim();
        rest = &after_start[end + 3..];
        let Some(body) = inner.strip_prefix("bolt:v1") else {
            continue;
        };
        if !body.is_empty() && !body.starts_with(char::is_whitespace) {
            continue;
        }
        let mut commit_b3: Option<B3Digest> = None;
        let mut tree_b3: Option<B3Digest> = None;
        let mut parent_b3s: Option<Vec<B3Digest>> = None;
        for tok in body.split_whitespace() {
            let Some((k, v)) = tok.split_once('=') else {
                return Err(format!("malformed bolt:v1 token {tok:?}"));
            };
            match k {
                "commit" => {
                    if commit_b3.is_some() {
                        return Err("duplicate commit= field in bolt:v1 comment".into());
                    }
                    commit_b3 = Some(decode_lower_hex::<32>(v)?);
                }
                "tree" => {
                    if tree_b3.is_some() {
                        return Err("duplicate tree= field in bolt:v1 comment".into());
                    }
                    tree_b3 = Some(decode_lower_hex::<32>(v)?);
                }
                "parents" => {
                    if parent_b3s.is_some() {
                        return Err("duplicate parents= field in bolt:v1 comment".into());
                    }
                    if v == "none" {
                        parent_b3s = Some(Vec::new());
                    } else {
                        let mut ps = Vec::new();
                        for part in v.split(',') {
                            ps.push(decode_lower_hex::<32>(part)?);
                        }
                        parent_b3s = Some(ps);
                    }
                }
                other => return Err(format!("unknown bolt:v1 field {other:?}")),
            }
        }
        let parsed = ForgeComment {
            commit_b3: commit_b3.ok_or("missing commit= field in bolt:v1 comment")?,
            tree_b3: tree_b3.ok_or("missing tree= field in bolt:v1 comment")?,
            parent_b3s: parent_b3s.ok_or("missing parents= field in bolt:v1 comment")?,
        };
        if let Some(prev) = &found {
            if prev != &parsed {
                return Err("conflicting bolt:v1 comments found in document".into());
            }
        } else {
            found = Some(parsed);
        }
    }
    found.ok_or_else(|| "no `<!-- bolt:v1 ... -->` comment found".into())
}

/// Verify a commit's provenance against a parsed `ForgeComment`.
/// When `tree_only` is true (e.g., verifying a GitHub Squash & Merge commit whose
/// commit/parents were synthesized by the forge), only `tree_b3` is required to match.
pub fn check_forge_comment(actual: &VerifiedProvenance, expected: &ForgeComment, tree_only: bool) -> Result<(), String> {
    if actual.tree_b3 != expected.tree_b3 {
        return Err(format!("bolt:v1 tree mismatch: expected {}, got {}", to_hex(&expected.tree_b3), to_hex(&actual.tree_b3)));
    }
    if !tree_only {
        if actual.commit_b3 != expected.commit_b3 {
            return Err(format!("bolt:v1 commit mismatch: expected {}, got {}", to_hex(&expected.commit_b3), to_hex(&actual.commit_b3)));
        }
        if actual.parent_b3s != expected.parent_b3s {
            return Err("bolt:v1 parent digest list mismatch".into());
        }
    }
    Ok(())
}

/// Format RFC 5322 email headers (`X-Bolt-*`) for `git format-patch` / mailing-list patches.
/// Silently ignored by `git am` and mailers; preserved in mailing-list archives.
pub fn format_patch_headers(p: &VerifiedProvenance) -> String {
    let mut out = format!("X-Bolt-Version: 1\nX-Bolt-Commit: blake3 {}\nX-Bolt-Tree: blake3 {}\n", to_hex(&p.commit_b3), to_hex(&p.tree_b3));
    for pd in &p.parent_b3s {
        out.push_str(&format!("X-Bolt-Parent: blake3 {}\n", to_hex(pd)));
    }
    out
}

/// Parsed RFC 5322 `X-Bolt-*` headers from an email / `git format-patch` header block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchHeaders {
    pub commit_b3: B3Digest,
    pub tree_b3: B3Digest,
    pub parent_b3s: Vec<B3Digest>,
}

/// Parse RFC 5322 `X-Bolt-*` headers strictly from the email header section
/// (stopping at the first blank line so body text cannot spoof headers).
pub fn parse_patch_headers(mbox: &str) -> Result<PatchHeaders, String> {
    let mut version_seen = false;
    let mut commit_b3: Option<B3Digest> = None;
    let mut tree_b3: Option<B3Digest> = None;
    let mut parent_b3s: Vec<B3Digest> = Vec::new();

    for raw_line in mbox.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            // End of RFC 5322 header section.
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let v = val.trim();
        if name.eq_ignore_ascii_case("X-Bolt-Version") {
            if v != "1" {
                return Err(format!("unsupported X-Bolt-Version {v:?} (expected 1)"));
            }
            version_seen = true;
        } else if name.eq_ignore_ascii_case("X-Bolt-Commit") {
            if commit_b3.is_some() {
                return Err("duplicate X-Bolt-Commit header".into());
            }
            let hex = v.strip_prefix("blake3 ").ok_or("X-Bolt-Commit must start with `blake3 `")?;
            commit_b3 = Some(decode_lower_hex::<32>(hex)?);
        } else if name.eq_ignore_ascii_case("X-Bolt-Tree") {
            if tree_b3.is_some() {
                return Err("duplicate X-Bolt-Tree header".into());
            }
            let hex = v.strip_prefix("blake3 ").ok_or("X-Bolt-Tree must start with `blake3 `")?;
            tree_b3 = Some(decode_lower_hex::<32>(hex)?);
        } else if name.eq_ignore_ascii_case("X-Bolt-Parent") {
            let hex = v.strip_prefix("blake3 ").ok_or("X-Bolt-Parent must start with `blake3 `")?;
            parent_b3s.push(decode_lower_hex::<32>(hex)?);
        }
    }

    if !version_seen {
        return Err("missing X-Bolt-Version: 1 header".into());
    }
    Ok(PatchHeaders { commit_b3: commit_b3.ok_or("missing X-Bolt-Commit header")?, tree_b3: tree_b3.ok_or("missing X-Bolt-Tree header")?, parent_b3s })
}

/// Verify a commit's provenance against parsed `X-Bolt-*` email headers.
pub fn check_patch_headers(actual: &VerifiedProvenance, expected: &PatchHeaders, tree_only: bool) -> Result<(), String> {
    if actual.tree_b3 != expected.tree_b3 {
        return Err(format!("X-Bolt-Tree mismatch: expected {}, got {}", to_hex(&expected.tree_b3), to_hex(&actual.tree_b3)));
    }
    if !tree_only {
        if actual.commit_b3 != expected.commit_b3 {
            return Err(format!("X-Bolt-Commit mismatch: expected {}, got {}", to_hex(&expected.commit_b3), to_hex(&actual.commit_b3)));
        }
        if actual.parent_b3s != expected.parent_b3s {
            return Err("X-Bolt-Parent list mismatch".into());
        }
    }
    Ok(())
}

/// Build a digest-bound tag name `<tag>+blake3-<64-hex>` (valid Git tag & SemVer build metadata).
pub fn format_bound_tag(tag: &str, p: &VerifiedProvenance) -> Result<String, String> {
    if tag.is_empty() || tag.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("invalid tag prefix {tag:?}"));
    }
    if tag.contains("+blake3-") {
        return Err(format!("tag prefix {tag:?} already contains a +blake3- pin"));
    }
    Ok(format!("{tag}+blake3-{}", to_hex(&p.commit_b3)))
}

/// Format cross-boundary release provenance snippets for OCI containers, in-toto/SLSA,
/// Cargo `[package.metadata.bolt]`, and Python `pyproject.toml` `[tool.bolt]`.
pub fn format_release_meta(p: &VerifiedProvenance, format: &str) -> Result<String, String> {
    let sha1 = to_hex(&p.commit_sha1);
    let c_b3 = to_hex(&p.commit_b3);
    let t_b3 = to_hex(&p.tree_b3);

    let oci = format!(
        "# OCI / Docker / Podman image annotations (preserved by Docker Hub, GHCR, ECR, K8s)\n\
         --annotation dev.servil.blake3.git-commit={c_b3}\n\
         --annotation dev.servil.blake3.git-tree={t_b3}\n\
         --annotation org.opencontainers.image.revision={sha1}\n"
    );
    let intoto = format!("{{\n  \"digest\": {{\n    \"sha1\": \"{sha1}\",\n    \"blake3\": \"{c_b3}\"\n  }},\n  \"bolt_tree_blake3\": \"{t_b3}\"\n}}\n");
    let cargo = format!(
        "# Cargo.toml (preserved verbatim inside published .crate tarballs; zero Cargo warnings)\n\
         [package.metadata.bolt]\n\
         git-commit-blake3 = \"{c_b3}\"\n\
         git-tree-blake3 = \"{t_b3}\"\n\
         git-commit-sha1 = \"{sha1}\"\n"
    );
    let pyproject = format!(
        "# pyproject.toml (PEP 518 reserved [tool.*] table; zero pip/uv warnings)\n\
         [tool.bolt]\n\
         git-commit-blake3 = \"{c_b3}\"\n\
         git-tree-blake3 = \"{t_b3}\"\n\
         git-commit-sha1 = \"{sha1}\"\n"
    );

    match format {
        "oci" => Ok(oci),
        "intoto" | "json" => Ok(intoto),
        "cargo" => Ok(cargo),
        "pyproject" => Ok(pyproject),
        "all" => Ok(format!("{oci}\n# in-toto / SLSA DigestSet\n{intoto}\n{cargo}\n{pyproject}")),
        other => Err(format!("unknown --format {other:?} (expected all, oci, intoto, cargo, pyproject, or json)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_prov() -> VerifiedProvenance {
        VerifiedProvenance { commit_sha1: [0x11; 20], commit_b3: [0x22; 32], tree_b3: [0x33; 32], parent_b3s: vec![[0x44; 32], [0x55; 32]], carrying: true }
    }

    #[test]
    fn forge_comment_round_trip_and_squash_tree_only() {
        let p = sample_prov();
        let comment = format_forge_comment(&p);
        let md = format!("## Summary\nFixes bug.\n\n{comment}\n");
        let parsed = parse_forge_comment(&md).unwrap();
        check_forge_comment(&p, &parsed, false).unwrap();

        // Simulated GitHub Squash & Merge: different commit_b3/parents, identical tree_b3!
        let mut squashed = p.clone();
        squashed.commit_b3 = [0x99; 32];
        squashed.parent_b3s = vec![[0x88; 32]];
        assert!(check_forge_comment(&squashed, &parsed, false).is_err());
        check_forge_comment(&squashed, &parsed, true).unwrap();

        // Conflicting duplicate comments must fail closed.
        let dup = format!("{comment}\n{}", format_forge_comment(&squashed));
        assert!(parse_forge_comment(&dup).is_err());

        // Idempotent upsert: preserves unrelated comments, refreshes on force-push!
        let initial = "## PR\n<!-- human note -->\nBody.\n";
        let stamped1 = upsert_forge_comment(initial, &p).unwrap();
        assert!(stamped1.contains("<!-- human note -->"));
        assert_eq!(parse_forge_comment(&stamped1).unwrap().commit_b3, p.commit_b3);
        let stamped2 = upsert_forge_comment(&stamped1, &squashed).unwrap();
        assert!(stamped2.contains("<!-- human note -->"));
        assert_eq!(parse_forge_comment(&stamped2).unwrap().commit_b3, squashed.commit_b3);
        assert_eq!(stamped2.matches("<!-- bolt:v1").count(), 1);
    }

    #[test]
    fn patch_headers_round_trip_and_body_spoof_ignored() {
        let p = sample_prov();
        let hdrs = format_patch_headers(&p);
        let mbox = format!("From: Alice <a@e>\nSubject: [PATCH] fix\n{hdrs}\nBody text below blank line:\nX-Bolt-Tree: blake3 {}\n", "ff".repeat(32));
        let parsed = parse_patch_headers(&mbox).unwrap();
        check_patch_headers(&p, &parsed, false).unwrap();
    }

    #[test]
    fn bound_tag_and_release_meta_formats() {
        let p = sample_prov();
        let tag = format_bound_tag("v1.2.3", &p).unwrap();
        assert_eq!(tag, format!("v1.2.3+blake3-{}", "22".repeat(32)));
        assert!(format_bound_tag("v1+blake3-aa", &p).is_err());
        for fmt in ["all", "oci", "intoto", "cargo", "pyproject", "json"] {
            let s = format_release_meta(&p, fmt).unwrap();
            assert!(s.contains(&"22".repeat(32)));
            assert!(s.contains(&"33".repeat(32)));
        }
    }
}
