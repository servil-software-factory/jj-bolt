//! Cross-boundary BLAKE3 provenance helpers for smuggling verified `git-bolt`
//! digests across web forges (GitHub/GitLab/Forgejo PRs and squash-merges),
//! RFC 5322 email patches (`git format-patch` / `git am`), digest-bound tags,
//! OCI container annotations, in-toto/SLSA `DigestSet`s, Cargo
//! `[package.metadata.bolt]`, and Python `pyproject.toml` `[tool.bolt]`.

use git_bolt::canonical::{B3Digest, ContextKeys};
use git_bolt::chain::{
    CommitClassOid, DigestCache, GitlinkOidMap, compute_commit_digest_oid, compute_tree_digest_oid, parse_commit_oid, peel_to_commit_oid,
    verify_commit_chain_oid,
};
use git_bolt::git::{GitOid, GitRepo};
use git_bolt::hex::{decode_lower_hex, to_hex};

/// Verified BLAKE3 provenance tuple for a single commit (computed fail-closed
/// through `verify_commit_chain_oid`, never relying on unverified headers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedProvenance {
    pub commit_oid: GitOid,
    pub commit_b3: B3Digest,
    pub tree_b3: B3Digest,
    pub parent_b3s: Vec<B3Digest>,
}

/// Compute and verify a commit's tree-only BLAKE3 provenance without requiring
/// parent commits to be present locally (for `--tree-only` checks over shallow
/// clones or server-side squash merges). Still fails closed on `Stale` or
/// forged `bolt-tree` headers on the commit itself.
pub fn verify_tree_provenance(repo: &mut GitRepo, rev: &str) -> Result<VerifiedProvenance, String> {
    let oid = repo.rev_parse_oid(rev)?;
    let commit_oid = peel_to_commit_oid(repo, &oid).map_err(|e| e.message)?;
    let ctx = ContextKeys::new();

    let (_, raw) = repo.read_object_oid(&commit_oid).map_err(|e| e.message)?;
    let parsed = parse_commit_oid(raw, repo.object_format).map_err(|e| e.message)?;
    let empty_gitlinks = GitlinkOidMap::new();
    let (claimed_tree, gitlinks) = match &parsed.class {
        CommitClassOid::Carrying { expected_tree, gitlinks, .. } => (Some(*expected_tree), gitlinks),
        CommitClassOid::Stale => return Err("commit carries stale BLAKE3 headers".into()),
        CommitClassOid::Plain | CommitClassOid::Unsupported => (None, &empty_gitlinks),
    };
    let mut cache = DigestCache::memory_only();
    let tree_b3 = compute_tree_digest_oid(repo, &ctx, &parsed.tree, gitlinks, &mut cache).map_err(|e| e.message)?;
    if let Some(claimed) = claimed_tree
        && claimed != tree_b3
    {
        return Err(format!("bolt-tree header mismatch: header claims {}, computed {}", to_hex(&claimed), to_hex(&tree_b3)));
    }
    Ok(VerifiedProvenance { commit_oid, commit_b3: [0u8; 32], tree_b3, parent_b3s: Vec::new() })
}

/// Compute and verify a commit's full BLAKE3 provenance (commit, tree, and parents).
pub fn verify_provenance(repo: &mut GitRepo, rev: &str) -> Result<VerifiedProvenance, String> {
    let oid = repo.rev_parse_oid(rev)?;
    let commit_oid = peel_to_commit_oid(repo, &oid).map_err(|e| e.message)?;
    let ctx = ContextKeys::new();

    // Fail-closed verification of the commit and its entire reachable carrying chain.
    let rep = verify_commit_chain_oid(repo, &ctx, &commit_oid, None, true, true).map_err(|e| e.message)?;
    let commit_b3 = rep.digest.ok_or_else(|| "missing verified commit BLAKE3 digest".to_string())?;

    let (_, raw) = repo.read_object_oid(&commit_oid).map_err(|e| e.message)?;
    let parsed = parse_commit_oid(raw, repo.object_format).map_err(|e| e.message)?;
    let empty_gitlinks = GitlinkOidMap::new();
    let gitlinks = match &parsed.class {
        CommitClassOid::Carrying { gitlinks, .. } => gitlinks,
        CommitClassOid::Plain | CommitClassOid::Stale | CommitClassOid::Unsupported => &empty_gitlinks,
    };
    let mut cache = DigestCache::memory_only();
    let tree_b3 = compute_tree_digest_oid(repo, &ctx, &parsed.tree, gitlinks, &mut cache).map_err(|e| e.message)?;
    let mut parent_b3s = Vec::with_capacity(parsed.parents.len());
    for p in &parsed.parents {
        let pd = compute_commit_digest_oid(repo, &ctx, p, &mut cache).map_err(|e| e.message)?;
        parent_b3s.push(pd);
    }

    Ok(VerifiedProvenance { commit_oid, commit_b3, tree_b3, parent_b3s })
}

/// Format an invisible Markdown HTML comment for GitHub/GitLab/Forgejo PR descriptions.
/// Survives rendered Markdown invisibly AND lets downstream verifiers check even a
/// server-side GitHub Squash & Merge commit's tree via `--tree-only`.
pub fn format_forge_comment(p: &VerifiedProvenance) -> String {
    let parents = if p.parent_b3s.is_empty() { "none".to_owned() } else { p.parent_b3s.iter().map(|d| to_hex(d)).collect::<Vec<_>>().join(",") };
    format!("<!-- bolt:v1 commit={} tree={} parents={} -->", to_hex(&p.commit_b3), to_hex(&p.tree_b3), parents)
}

/// Scan every HTML comment in `markdown`, failing closed on any unterminated comment
/// and returning `(start, end_exclusive, bolt_body)` for each recognized `bolt:v1` comment.
fn scan_bolt_comments<'a>(markdown: &'a str, err_ctx: &str) -> Result<Vec<(usize, usize, &'a str)>, String> {
    let mut found = Vec::new();
    let mut offset = 0usize;
    while let Some(rel) = markdown[offset..].find("<!--") {
        let start = offset + rel;
        let after_start = start + 4;
        let Some(end_rel) = markdown[after_start..].find("-->") else {
            return Err(format!("unterminated HTML comment while {err_ctx}"));
        };
        let inner = markdown[after_start..after_start + end_rel].trim();
        let end = after_start + end_rel + 3;
        if let Some(body) = inner.strip_prefix("bolt:v1")
            && (body.is_empty() || body.starts_with(char::is_whitespace))
        {
            found.push((start, end, body));
        }
        offset = end;
    }
    Ok(found)
}

/// Idempotently insert or replace the `<!-- bolt:v1 ... -->` comment in an existing
/// Markdown PR body while leaving unrelated HTML comments untouched.
/// Fails closed if the Markdown contains an unterminated HTML comment.
pub fn upsert_forge_comment(markdown: &str, p: &VerifiedProvenance) -> Result<String, String> {
    let comments = scan_bolt_comments(markdown, "upserting bolt:v1 metadata")?;
    let replacement = format_forge_comment(p);
    let mut out = String::with_capacity(markdown.len() + replacement.len() + 2);
    let mut cursor = 0usize;
    for (idx, &(start, end, _)) in comments.iter().enumerate() {
        out.push_str(&markdown[cursor..start]);
        if idx == 0 {
            out.push_str(&replacement);
        }
        cursor = end;
    }
    out.push_str(&markdown[cursor..]);

    if comments.is_empty() {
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

/// Parsed cross-boundary BLAKE3 provenance fields shared by Markdown `<!-- bolt:v1 ... -->`
/// comments and RFC 5322 `X-Bolt-*` email headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedProvenance {
    pub commit_b3: B3Digest,
    pub tree_b3: B3Digest,
    pub parent_b3s: Vec<B3Digest>,
}

/// Parsed fields of a `<!-- bolt:v1 ... -->` hidden PR comment.
pub type ForgeComment = ExpectedProvenance;

/// Parsed RFC 5322 `X-Bolt-*` headers from an email / `git format-patch` header block.
pub type PatchHeaders = ExpectedProvenance;

fn check_expected(
    actual: &VerifiedProvenance,
    expected: &ExpectedProvenance,
    tree_label: &str,
    commit_label: &str,
    parents_label: &str,
    tree_only: bool,
) -> Result<(), String> {
    if actual.tree_b3 != expected.tree_b3 {
        return Err(format!("{tree_label} mismatch: expected {}, got {}", to_hex(&expected.tree_b3), to_hex(&actual.tree_b3)));
    }
    if !tree_only {
        if actual.commit_b3 != expected.commit_b3 {
            return Err(format!("{commit_label} mismatch: expected {}, got {}", to_hex(&expected.commit_b3), to_hex(&actual.commit_b3)));
        }
        if actual.parent_b3s != expected.parent_b3s {
            return Err(format!("{parents_label} mismatch"));
        }
    }
    Ok(())
}

#[derive(Default)]
struct ProvenanceBuilder {
    commit_b3: Option<B3Digest>,
    tree_b3: Option<B3Digest>,
}

impl ProvenanceBuilder {
    fn set_commit(&mut self, val: B3Digest, dup_err: &str) -> Result<(), String> {
        set_once(&mut self.commit_b3, val, dup_err)
    }

    fn set_tree(&mut self, val: B3Digest, dup_err: &str) -> Result<(), String> {
        set_once(&mut self.tree_b3, val, dup_err)
    }

    fn finish(self, parent_b3s: Vec<B3Digest>, missing_commit: &str, missing_tree: &str) -> Result<ExpectedProvenance, String> {
        Ok(ExpectedProvenance { commit_b3: self.commit_b3.ok_or(missing_commit)?, tree_b3: self.tree_b3.ok_or(missing_tree)?, parent_b3s })
    }
}

/// Extract and strictly validate the `<!-- bolt:v1 ... -->` comment from Markdown text.
/// Fails closed if absent, malformed, or if multiple conflicting comments exist.
pub fn parse_forge_comment(markdown: &str) -> Result<ForgeComment, String> {
    let mut found: Option<ForgeComment> = None;
    for (_, _, body) in scan_bolt_comments(markdown, "scanning for bolt:v1 metadata")? {
        let mut builder = ProvenanceBuilder::default();
        let mut parent_b3s: Option<Vec<B3Digest>> = None;
        for tok in body.split_whitespace() {
            let (k, v) = tok.split_once('=').ok_or_else(|| format!("malformed bolt:v1 token {tok:?}"))?;
            match k {
                "commit" => builder.set_commit(decode_lower_hex::<32>(v)?, "duplicate commit= field in bolt:v1 comment")?,
                "tree" => builder.set_tree(decode_lower_hex::<32>(v)?, "duplicate tree= field in bolt:v1 comment")?,
                "parents" => {
                    let ps = if v == "none" { Vec::new() } else { v.split(',').map(decode_lower_hex::<32>).collect::<Result<Vec<_>, _>>()? };
                    set_once(&mut parent_b3s, ps, "duplicate parents= field in bolt:v1 comment")?;
                }
                other => return Err(format!("unknown bolt:v1 field {other:?}")),
            }
        }
        let parsed = builder.finish(
            parent_b3s.ok_or("missing parents= field in bolt:v1 comment")?,
            "missing commit= field in bolt:v1 comment",
            "missing tree= field in bolt:v1 comment",
        )?;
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

fn set_once<T>(slot: &mut Option<T>, val: T, dup_err: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err(dup_err.into());
    }
    *slot = Some(val);
    Ok(())
}

/// Verify a commit's provenance against a parsed `ForgeComment`.
/// When `tree_only` is true (e.g., verifying a GitHub Squash & Merge commit whose
/// commit/parents were synthesized by the forge), only `tree_b3` is required to match.
pub fn check_forge_comment(actual: &VerifiedProvenance, expected: &ForgeComment, tree_only: bool) -> Result<(), String> {
    check_expected(actual, expected, "bolt:v1 tree", "bolt:v1 commit", "bolt:v1 parent digest list", tree_only)
}

/// Append one `X-Bolt-*` header using an RFC 5322 folded continuation line for
/// the 64-hex digest, keeping every emitted physical line below 78 columns.
fn push_folded_digest_header(out: &mut String, name: &str, digest: &B3Digest) {
    out.push_str(name);
    out.push_str(": blake3\n ");
    out.push_str(&to_hex(digest));
    out.push('\n');
}

/// Format RFC 5322 email headers (`X-Bolt-*`) for `git format-patch` / mailing-list patches.
/// Silently ignored by `git am` and mailers; preserved in mailing-list archives.
pub fn format_patch_headers(p: &VerifiedProvenance) -> String {
    let mut out = String::from("X-Bolt-Version: 1\n");
    push_folded_digest_header(&mut out, "X-Bolt-Commit", &p.commit_b3);
    push_folded_digest_header(&mut out, "X-Bolt-Tree", &p.tree_b3);
    for pd in &p.parent_b3s {
        push_folded_digest_header(&mut out, "X-Bolt-Parent", pd);
    }
    out
}

fn trim_header_ws(mut s: &[u8]) -> &[u8] {
    while matches!(s.first(), Some(b' ' | b'\t')) {
        s = &s[1..];
    }
    while matches!(s.last(), Some(b' ' | b'\t')) {
        s = &s[..s.len() - 1];
    }
    s
}

/// Parse RFC 5322 `X-Bolt-*` headers strictly from the email header section,
/// stopping at the first blank line so body text cannot spoof headers.
///
/// This operates on raw bytes: the message body may be an arbitrary binary
/// patch. Header folding (a line beginning with SP or HTAB) is unfolded before
/// parsing, as required for mail transport interoperability.
pub fn parse_patch_headers_bytes(mbox: &[u8]) -> Result<PatchHeaders, String> {
    let mut version_seen = false;
    let mut builder = ProvenanceBuilder::default();
    let mut parent_b3s: Vec<B3Digest> = Vec::new();

    let mut logical_lines: Vec<Vec<u8>> = Vec::new();
    for raw_line in mbox.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            // End of RFC 5322 header section.
            break;
        }
        if matches!(line.first(), Some(b' ' | b'\t')) {
            let prev = logical_lines.last_mut().ok_or("RFC 5322 continuation line before any header")?;
            prev.push(b' ');
            prev.extend_from_slice(trim_header_ws(line));
        } else {
            logical_lines.push(line.to_vec());
        }
    }

    for line in logical_lines {
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            continue;
        };
        let name = &line[..colon];
        let is_bolt = name.len() >= b"X-Bolt-".len() && name[..b"X-Bolt-".len()].eq_ignore_ascii_case(b"X-Bolt-");
        if !is_bolt {
            continue;
        }
        let value = trim_header_ws(&line[colon + 1..]);
        let v = std::str::from_utf8(value).map_err(|_| "X-Bolt header value is not valid UTF-8")?;
        if name.eq_ignore_ascii_case(b"X-Bolt-Version") {
            if v != "1" {
                return Err(format!("unsupported X-Bolt-Version {v:?} (expected 1)"));
            }
            version_seen = true;
        } else if name.eq_ignore_ascii_case(b"X-Bolt-Commit") {
            let hex = v.strip_prefix("blake3 ").ok_or("X-Bolt-Commit must start with `blake3 `")?;
            builder.set_commit(decode_lower_hex::<32>(hex)?, "duplicate X-Bolt-Commit header")?;
        } else if name.eq_ignore_ascii_case(b"X-Bolt-Tree") {
            let hex = v.strip_prefix("blake3 ").ok_or("X-Bolt-Tree must start with `blake3 `")?;
            builder.set_tree(decode_lower_hex::<32>(hex)?, "duplicate X-Bolt-Tree header")?;
        } else if name.eq_ignore_ascii_case(b"X-Bolt-Parent") {
            let hex = v.strip_prefix("blake3 ").ok_or("X-Bolt-Parent must start with `blake3 `")?;
            parent_b3s.push(decode_lower_hex::<32>(hex)?);
        }
    }

    if !version_seen {
        return Err("missing X-Bolt-Version: 1 header".into());
    }
    builder.finish(parent_b3s, "missing X-Bolt-Commit header", "missing X-Bolt-Tree header")
}

/// Parse RFC 5322 `X-Bolt-*` headers from a UTF-8 message.
pub fn parse_patch_headers(mbox: &str) -> Result<PatchHeaders, String> {
    parse_patch_headers_bytes(mbox.as_bytes())
}

/// Verify a commit's provenance against parsed `X-Bolt-*` email headers.
pub fn check_patch_headers(actual: &VerifiedProvenance, expected: &PatchHeaders, tree_only: bool) -> Result<(), String> {
    check_expected(actual, expected, "X-Bolt-Tree", "X-Bolt-Commit", "X-Bolt-Parent list", tree_only)
}

fn is_valid_git_tag_refname(tag: &str) -> bool {
    if tag.is_empty() || tag == "@" || tag.contains("..") || tag.contains("@{") || tag.contains('\\') {
        return false;
    }
    if tag.starts_with('/') || tag.ends_with('/') || tag.contains("//") || tag.ends_with('.') {
        return false;
    }
    if tag.bytes().any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[')) {
        return false;
    }
    tag.split('/').all(|component| !component.starts_with('.') && !component.ends_with(".lock"))
}

/// Build a digest-bound tag name `<tag>+blake3-<64-hex>` that is a valid Git
/// tag refname. If `tag` is a SemVer version/pre-release without build
/// metadata, the result is also valid SemVer build metadata.
pub fn format_bound_tag(tag: &str, p: &VerifiedProvenance) -> Result<String, String> {
    if !is_valid_git_tag_refname(tag) {
        return Err(format!("invalid Git tag prefix {tag:?}"));
    }
    if tag.contains('+') {
        return Err(format!("tag prefix {tag:?} already contains '+' build metadata"));
    }
    Ok(format!("{tag}+blake3-{}", to_hex(&p.commit_b3)))
}

/// Format cross-boundary release provenance snippets for OCI containers, in-toto/SLSA,
/// Cargo `[package.metadata.bolt]`, and Python `pyproject.toml` `[tool.bolt]`.
pub fn format_release_meta(p: &VerifiedProvenance, format: &str) -> Result<String, String> {
    let algo = p.commit_oid.format().as_str();
    let git_oid = p.commit_oid.to_hex();
    let c_b3 = to_hex(&p.commit_b3);
    let t_b3 = to_hex(&p.tree_b3);

    let oci = format!(
        "# OCI / Docker / Podman image annotations (preserved by Docker Hub, GHCR, ECR, K8s)\n\
         --annotation dev.servil.blake3.git-commit={c_b3}\n\
         --annotation dev.servil.blake3.git-tree={t_b3}\n\
         --annotation org.opencontainers.image.revision={git_oid}\n"
    );
    let intoto = format!("{{\n  \"digest\": {{\n    \"{algo}\": \"{git_oid}\",\n    \"blake3\": \"{c_b3}\"\n  }},\n  \"bolt_tree_blake3\": \"{t_b3}\"\n}}\n");
    let cargo = format!(
        "# Cargo.toml (preserved verbatim inside published .crate tarballs; zero Cargo warnings)\n\
         [package.metadata.bolt]\n\
         git-commit-blake3 = \"{c_b3}\"\n\
         git-tree-blake3 = \"{t_b3}\"\n\
         git-commit-{algo} = \"{git_oid}\"\n"
    );
    let pyproject = format!(
        "# pyproject.toml (PEP 518 reserved [tool.*] table; zero pip/uv warnings)\n\
         [tool.bolt]\n\
         git-commit-blake3 = \"{c_b3}\"\n\
         git-tree-blake3 = \"{t_b3}\"\n\
         git-commit-{algo} = \"{git_oid}\"\n"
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
        VerifiedProvenance { commit_oid: GitOid::Sha1([0x11; 20]), commit_b3: [0x22; 32], tree_b3: [0x33; 32], parent_b3s: vec![[0x44; 32], [0x55; 32]] }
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
        assert!(hdrs.lines().all(|l| l.len() <= 78), "emitted RFC 5322 headers should stay within 78 columns:\n{hdrs}");
        let mut mbox =
            format!("From: Alice <a@e>\nSubject: [PATCH] fix\n{hdrs}\nBody text below blank line:\nX-Bolt-Tree: blake3 {}\n", "ff".repeat(32)).into_bytes();
        // Raw non-UTF-8 patch payload after the blank separator must not break header verification.
        mbox.extend_from_slice(&[0xff, 0xfe, 0x00, b'\n']);
        let parsed = parse_patch_headers_bytes(&mbox).unwrap();
        check_patch_headers(&p, &parsed, false).unwrap();

        // Single-line (unfolded) headers from older emitters remain accepted too.
        let flat = format!(
            "X-Bolt-Version: 1\nX-Bolt-Commit: blake3 {}\nX-Bolt-Tree: blake3 {}\nX-Bolt-Parent: blake3 {}\nX-Bolt-Parent: blake3 {}\n\n",
            to_hex(&p.commit_b3),
            to_hex(&p.tree_b3),
            to_hex(&p.parent_b3s[0]),
            to_hex(&p.parent_b3s[1]),
        );
        check_patch_headers(&p, &parse_patch_headers(&flat).unwrap(), false).unwrap();
    }

    #[test]
    fn bound_tag_and_release_meta_formats() {
        let p = sample_prov();
        let tag = format_bound_tag("v1.2.3", &p).unwrap();
        assert_eq!(tag, format!("v1.2.3+blake3-{}", "22".repeat(32)));
        assert!(format_bound_tag("v1+blake3-aa", &p).is_err());
        assert!(format_bound_tag("v1.0.0+meta", &p).is_err());
        assert!(format_bound_tag("bad..name", &p).is_err());
        assert!(format_bound_tag("bad~1", &p).is_err());
        assert!(format_bound_tag("dir/.hidden", &p).is_err());
        assert!(format_bound_tag("foo.lock", &p).is_err());
        for fmt in ["all", "oci", "intoto", "cargo", "pyproject", "json"] {
            let s = format_release_meta(&p, fmt).unwrap();
            assert!(s.contains(&"22".repeat(32)));
            assert!(s.contains(&"33".repeat(32)));
        }
        assert!(format_release_meta(&p, "cargo").unwrap().contains("git-commit-sha1"));

        let mut p256 = p.clone();
        p256.commit_oid = GitOid::Sha256([0x66; 32]);
        let cargo256 = format_release_meta(&p256, "cargo").unwrap();
        assert!(cargo256.contains("git-commit-sha256"));
        assert!(cargo256.contains(&"66".repeat(32)));
        let intoto256 = format_release_meta(&p256, "intoto").unwrap();
        assert!(intoto256.contains("\"sha256\": \""));
    }
}
