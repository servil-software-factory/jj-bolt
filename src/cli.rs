//! `jj-bolt` CLI commands:
//! - Core: `enable`, `disable`, `fsck`, `check`, `id`, `log`, `coverage`, `policy`, `version`
//! - Cross-boundary smuggling: `forge-comment`, `verify-forge-comment`,
//!   `patch-headers`, `verify-patch-headers`, `tag-name`, `release-meta`.

use crate::VERSION;
use crate::boundaries::{
    check_forge_comment, check_patch_headers, format_bound_tag, format_forge_comment, format_patch_headers, format_release_meta, parse_forge_comment,
    parse_patch_headers, upsert_forge_comment, verify_provenance,
};
use crate::shim::MissingPolicy;
use crate::shim::load_missing_policy;
use git_bolt::canonical::{ContextKeys, sanitize_for_tty};
use git_bolt::chain::{ChainErrorKind, VerifySession, peel_to_commit, verify_commit_chain_in_session};
use git_bolt::git::GitRepo;
use git_bolt::hex::{agree, decode_lower_hex, extract_blake3_pin_from_refname, to_hex};
use git_bolt::hooks::{check_revision, set_missing_policy};
use std::env;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::Command;

/// Recommended 3-line `jj` `template-aliases` snippet highlighting `+blake3-`
/// pinned refs and `Bolt-*` trailers natively in `jj log`, `jjui`, and `lazyjj`.
pub const BOLT_BADGE_ALIAS: &str = r#"if(c.tags().any(|t| t.name().contains("+blake3-")) || c.bookmarks().any(|b| b.name().contains("+blake3-")) || c.remote_bookmarks().any(|b| b.name().contains("+blake3-")) || c.trailers().any(|t| t.key().starts_with("Bolt-")), label("bookmark", "[bolt] "))"#;
pub const BOLT_LOG_TEMPLATE: &str = r#"bolt_badge(self) ++ builtin_log_compact(self)"#;

const USAGE: &str = "\
jj-bolt — transparent, zero-friction BLAKE3 integrity for Jujutsu (jj) (pre-1.0 experimental)

Core commands:
  jj-bolt enable [--user | --repo] [--with-template]  configure jj to use jj-bolt-git (default: --user)
  jj-bolt disable [--user | --repo]                   remove jj-bolt config from jj (default: --user)
  jj-bolt fsck                                        verify BLAKE3 chains across all refs in jj's Git store
  jj-bolt check [<rev>] [--expect <64-hex>] [--no-shallow]  verify a jj revset / Git rev
  jj-bolt id [<rev>]                                  print verified canonical 64-hex BLAKE3 ID (default: @)
  jj-bolt log [-r <revset>]                           verify & show bolt-tree status + BLAKE3 IDs beside jj log
  jj-bolt coverage [--verbose]                        report ref tips carrying BLAKE3 headers
  jj-bolt policy --missing ignore|warn|error [--local | --global]  set bolt.missing policy (default: --local)
  jj-bolt version

Cross-boundary smuggling commands:
  jj-bolt forge-comment [<rev>] [--upsert]            print (or upsert into stdin PR body) `<!-- bolt:v1 ... -->`
  jj-bolt verify-forge-comment [<rev>] [--tree-only] [--text <md>]  verify PR comment from stdin (or --text)
  jj-bolt patch-headers [<rev>]                       print RFC 5322 `X-Bolt-*` headers for email patches
  jj-bolt verify-patch-headers [<rev>] [--tree-only]  verify RFC 5322 `X-Bolt-*` patch headers from stdin
  jj-bolt tag-name <tag> [<rev>]                      print digest-bound `<tag>+blake3-<64-hex>`
  jj-bolt release-meta [<rev>] [--format all|oci|intoto|cargo|pyproject|json]  print container/attestation/package metadata
";

/// Main entry point for `jj-bolt`.
pub fn run_cli(args: &[String]) -> Result<i32, String> {
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return Ok(0);
    }
    match args[0].as_str() {
        "version" | "--version" | "-V" => {
            println!("jj-bolt {VERSION} (pre-1.0 experimental; wire-compatible with git-bolt 0.5.0)");
            Ok(0)
        }
        "enable" => cmd_enable(&args[1..]),
        "disable" => cmd_disable(&args[1..]),
        "fsck" => cmd_fsck(&args[1..]),
        "check" => cmd_check(&args[1..]),
        "id" => cmd_id(&args[1..]),
        "log" => cmd_log(&args[1..]),
        "coverage" => cmd_coverage(&args[1..]),
        "policy" => cmd_policy(&args[1..]),
        "forge-comment" => cmd_forge_comment(&args[1..]),
        "verify-forge-comment" => cmd_verify_forge_comment(&args[1..]),
        "patch-headers" => cmd_patch_headers(&args[1..]),
        "verify-patch-headers" => cmd_verify_patch_headers(&args[1..]),
        "tag-name" => cmd_tag_name(&args[1..]),
        "release-meta" => cmd_release_meta(&args[1..]),
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    }
}

fn resolve_shim_path() -> String {
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            if dir.join("jj-bolt-git").is_file() {
                return "jj-bolt-git".to_owned();
            }
        }
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("jj-bolt-git");
        if sibling.is_file() {
            return sibling.to_string_lossy().into_owned();
        }
    }
    "jj-bolt-git".to_owned()
}

/// Build a `jj` command honoring `JJ_WORKSPACE_ROOT` (exported by `jj -R <repo> bolt ...`, M9).
fn jj_command() -> Command {
    let mut cmd = Command::new("jj");
    if let Some(ws) = env::var_os("JJ_WORKSPACE_ROOT")
        && !ws.is_empty()
    {
        cmd.arg("-R").arg(ws);
    }
    cmd
}

fn jj_cmd(args: &[&str]) -> Result<String, String> {
    let out = jj_command().args(args).output().map_err(|e| format!("failed to run jj: {e}"))?;
    if !out.status.success() {
        return Err(format!("jj {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    String::from_utf8(out.stdout).map_err(|_| "non-UTF-8 output from jj".to_string())
}

/// Read the raw TOML value of `key` ONLY in the specified scope (`--user` or `--repo`),
/// returning `None` if unset at that layer (never leaking inherited config into `--repo`).
fn jj_config_get_in_scope(scope: &str, key: &str) -> Option<String> {
    let out = jj_command().args(["config", "list", scope, key]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}

fn unquote_toml_string(raw: &str) -> String {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        inner.replace("\\\"", "\"").replace("\\\\", "\\")
    } else if let Some(inner) = s.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) {
        inner.to_owned()
    } else {
        s.to_owned()
    }
}

fn find_jj_git_root() -> Result<PathBuf, String> {
    let out = jj_command().args(["--ignore-working-copy", "git", "root"]).output();
    if let Ok(o) = out
        && o.status.success()
    {
        let s = String::from_utf8_lossy(&o.stdout).trim().to_owned();
        if !s.is_empty() {
            return Ok(PathBuf::from(s));
        }
    }
    Err("not inside a Git-backed Jujutsu repository (`jj git root` failed)".into())
}

/// Resolve a `jj` revset (snapshotting the working copy so `@` reflects edits!)
/// or fall back to a raw Git revision/refname.
fn resolve_jj_rev(rev: &str) -> Result<String, String> {
    let out = jj_command().args(["log", "-r", rev, "--no-graph", "-T", "commit_id ++ \"\\n\""]).output();
    if let Ok(o) = out
        && o.status.success()
    {
        let lines: Vec<&str> = std::str::from_utf8(&o.stdout).unwrap_or("").lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if lines.len() == 1 && lines[0].len() == 40 {
            return Ok(lines[0].to_owned());
        }
        if lines.len() > 1 {
            return Err(format!("revset {rev:?} resolved to {} commits; specify a single commit", lines.len()));
        }
    }
    Ok(rev.to_owned())
}

fn cmd_enable(args: &[String]) -> Result<i32, String> {
    let mut scope = "--user";
    let mut with_template = false;
    for a in args {
        match a.as_str() {
            "--user" | "--global" => scope = "--user",
            "--repo" | "--local" => scope = "--repo",
            "--with-template" => with_template = true,
            other => return Err(format!("unknown option for enable: {other} (expected --user, --repo, or --with-template)")),
        }
    }
    let shim = resolve_shim_path();
    let _ = jj_cmd(&["--version"])?;
    if scope == "--repo" {
        let _ = find_jj_git_root()?;
    }

    if let Some(prev_git) = jj_config_get_in_scope(scope, "git.executable-path") {
        let prev_unq = unquote_toml_string(&prev_git);
        if !prev_unq.is_empty() && prev_unq != "git" && !prev_unq.ends_with("jj-bolt-git") {
            let _ = jj_cmd(&["config", "set", scope, "jj-bolt.saved-git-path", &prev_unq]);
        }
    }
    jj_cmd(&["config", "set", scope, "git.executable-path", &shim])?;

    let existing_alias = jj_config_get_in_scope(scope, "aliases.bolt");
    let bolt_alias_val = "[\"util\", \"exec\", \"--\", \"jj-bolt\"]";
    if existing_alias.is_none() {
        jj_cmd(&["config", "set", scope, "aliases.bolt", bolt_alias_val])?;
        let _ = jj_cmd(&["config", "set", scope, "jj-bolt.managed-alias", "true"]);
    }

    if with_template {
        jj_cmd(&["config", "set", scope, "template-aliases.'bolt_badge(c)'", BOLT_BADGE_ALIAS])?;
        if jj_config_get_in_scope(scope, "templates.log").is_none() {
            jj_cmd(&["config", "set", scope, "templates.log", BOLT_LOG_TEMPLATE])?;
            let _ = jj_cmd(&["config", "set", scope, "jj-bolt.managed-log-template", "true"]);
        }
    }

    let label = if scope == "--user" { "user" } else { "repo" };
    let tmpl_note = if with_template { ", bolt_badge template installed" } else { "" };
    println!("Enabled jj-bolt ({label} jj config: git.executable-path = {shim:?}{tmpl_note}; no Git 2.56 required).");
    Ok(0)
}

fn cmd_disable(args: &[String]) -> Result<i32, String> {
    let mut scope = "--user";
    for a in args {
        match a.as_str() {
            "--user" | "--global" => scope = "--user",
            "--repo" | "--local" => scope = "--repo",
            other => return Err(format!("unknown option for disable: {other} (expected --user or --repo)")),
        }
    }
    let _ = jj_cmd(&["--version"])?;
    // L3: `disable --repo` outside a repository must fail clearly instead of reporting success.
    if scope == "--repo" {
        let _ = find_jj_git_root()?;
    }

    if let Some(saved_raw) = jj_config_get_in_scope(scope, "jj-bolt.saved-git-path") {
        let saved = unquote_toml_string(&saved_raw);
        jj_cmd(&["config", "set", scope, "git.executable-path", &saved])?;
        let _ = jj_cmd(&["config", "unset", scope, "jj-bolt.saved-git-path"]);
    } else if jj_config_get_in_scope(scope, "git.executable-path").is_some() {
        jj_cmd(&["config", "unset", scope, "git.executable-path"])?;
    }

    if jj_config_get_in_scope(scope, "jj-bolt.managed-alias").is_some() {
        let _ = jj_cmd(&["config", "unset", scope, "aliases.bolt"]);
        let _ = jj_cmd(&["config", "unset", scope, "jj-bolt.managed-alias"]);
    }
    if jj_config_get_in_scope(scope, "jj-bolt.managed-log-template").is_some() {
        let _ = jj_cmd(&["config", "unset", scope, "templates.log"]);
        let _ = jj_cmd(&["config", "unset", scope, "jj-bolt.managed-log-template"]);
    }
    if jj_config_get_in_scope(scope, "template-aliases.'bolt_badge(c)'").is_some() {
        let _ = jj_cmd(&["config", "unset", scope, "template-aliases.'bolt_badge(c)'"]);
    }

    let label = if scope == "--user" { "user" } else { "repo" };
    println!("Disabled jj-bolt ({label} jj config cleaned).");
    Ok(0)
}

/// True for local `jj` / Git operational refs (`refs/jj/keep/*`, non-bare `refs/heads/*`,
/// `refs/stash`, `refs/notes/*`) that are plain by design under `jj` and exempt from
/// `bolt.missing = error` while STILL verified fail-closed for tampering and `+blake3-` pins (M8).
fn is_local_jj_ref(is_bare: bool, refname: &str) -> bool {
    refname.starts_with("refs/jj/keep/")
        || (!is_bare && (refname == "HEAD" || refname == "refs/stash" || refname.starts_with("refs/heads/") || refname.starts_with("refs/notes/")))
}

fn cmd_fsck(args: &[String]) -> Result<i32, String> {
    if !args.is_empty() {
        return Err("usage: jj-bolt fsck".into());
    }
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let ctx = ContextKeys::new();
    let policy = load_missing_policy(&repo)?;
    let refs = repo.for_each_ref(None)?;

    let mut session = VerifySession::new(true);
    let mut checked = 0usize;
    let mut carrying_tips = 0usize;
    for (refname, oid) in &refs {
        let pin = extract_blake3_pin_from_refname(refname)?;
        let commit_oid = match peel_to_commit(&mut repo, oid) {
            Ok(c) => c,
            Err(e) if e.kind == ChainErrorKind::NotACommit => {
                if pin.is_some() {
                    return Err(format!("ref {} pins a BLAKE3 commit digest but target is not a commit", sanitize_for_tty(refname)));
                }
                continue;
            }
            Err(e) => return Err(format!("ref {}: {}", sanitize_for_tty(refname), e.message)),
        };
        let rep = verify_commit_chain_in_session(&mut repo, &ctx, &commit_oid, pin.as_ref(), false, &mut session)
            .map_err(|e| format!("ref {}: {}", sanitize_for_tty(refname), e.message))?;
        checked += 1;
        if rep.tip_carries_lines {
            carrying_tips += 1;
        } else if pin.is_none() && !is_local_jj_ref(repo.is_bare, refname) {
            match policy {
                MissingPolicy::Ignore => {}
                MissingPolicy::Warn => eprintln!("jj-bolt: warning: ref {} carries no BLAKE3 headers", sanitize_for_tty(refname)),
                MissingPolicy::Error => {
                    return Err(format!("ref {} has no BLAKE3 bolt headers (bolt.missing=error)", sanitize_for_tty(refname)));
                }
            }
        }
    }
    println!("jj-bolt fsck: {checked} ref(s) verified cleanly ({carrying_tips} carrying BLAKE3 headers).");
    Ok(0)
}

fn cmd_id(args: &[String]) -> Result<i32, String> {
    if args.len() > 1 {
        return Err("usage: jj-bolt id [<rev>]".into());
    }
    let rev = args.first().map(|s| s.as_str()).unwrap_or("@");
    let resolved = resolve_jj_rev(rev)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let p = verify_provenance(&mut repo, &resolved)?;
    println!("{}", to_hex(&p.commit_b3));
    Ok(0)
}

/// Extract an optional `+blake3-<64-hex>` pin from a `jj` bookmark/tag name
/// (stripping trailing `@<remote>` if present, M7).
fn extract_pin_from_jj_rev_arg(rev: &str) -> Result<Option<[u8; 32]>, String> {
    let candidate = rev.split_once('@').map(|(lhs, _)| lhs).unwrap_or(rev);
    extract_blake3_pin_from_refname(candidate)
}

fn cmd_check(args: &[String]) -> Result<i32, String> {
    let mut rev: Option<String> = None;
    let mut expected: Option<[u8; 32]> = None;
    let mut no_shallow = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--expect" => {
                i += 1;
                let h = args.get(i).ok_or("--expect requires 64-hex BLAKE3 digest")?;
                expected = Some(decode_lower_hex::<32>(h)?);
            }
            "--no-shallow" => no_shallow = true,
            other if other.starts_with('-') => return Err(format!("unknown option for check: {other}")),
            other => {
                if rev.is_some() {
                    return Err("usage: jj-bolt check [<rev>] [--expect <64-hex>] [--no-shallow]".into());
                }
                rev = Some(other.to_owned());
            }
        }
        i += 1;
    }
    let rev_s = rev.as_deref().unwrap_or("@");
    // M7: extract `+blake3-` pin from bookmark/tag name BEFORE revset resolution turns it into 40-hex!
    let pin_from_arg = extract_pin_from_jj_rev_arg(rev_s)?;
    let merged_expected =
        agree(pin_from_arg, expected, |a, b| format!("conflicting BLAKE3 expectations: refname pins {}, --expect requests {}", to_hex(a), to_hex(b)))?;
    let resolved = resolve_jj_rev(rev_s)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    println!("{}", check_revision(&mut repo, &resolved, merged_expected.as_ref(), no_shallow)?);
    Ok(0)
}

/// Display `jj` commits alongside verified invisible `bolt-tree`/`bolt-parent` status and short BLAKE3 IDs.
fn cmd_log(args: &[String]) -> Result<i32, String> {
    let mut revset = "ancestors(@, 10) | bookmarks()".to_owned();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-r" | "--revisions" => {
                i += 1;
                revset = args.get(i).ok_or("-r requires a revset")?.clone();
            }
            other => return Err(format!("unknown option for log: {other} (expected -r <revset>)")),
        }
        i += 1;
    }
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let ctx = ContextKeys::new();

    let tmpl = r#"commit_id ++ "\t" ++ change_id.short(8) ++ "\t" ++ bookmarks ++ "\t" ++ description.first_line() ++ "\n""#;
    let out = jj_cmd(&["log", "-r", &revset, "--no-graph", "-T", tmpl])?;

    let mut session = VerifySession::new(true);
    let mut had_tamper = false;
    for line in out.lines() {
        let mut parts = line.splitn(4, '\t');
        let Some(cid_s) = parts.next() else {
            continue;
        };
        let chg_s = parts.next().unwrap_or("");
        let bm_s = parts.next().unwrap_or("");
        let desc_s = parts.next().unwrap_or("");
        if cid_s == "0000000000000000000000000000000000000000" {
            continue;
        }
        let Ok(oid) = decode_lower_hex::<20>(cid_s) else {
            continue;
        };
        let (badge, b3_short) = match verify_commit_chain_in_session(&mut repo, &ctx, &oid, None, true, &mut session) {
            Ok(rep) => {
                let b3 = rep.digest.map(|d| to_hex(&d)[..12].to_owned()).unwrap_or_else(|| "????????????".into());
                (if rep.tip_carries_lines { "bolt" } else { "plain" }, b3)
            }
            Err(_) => {
                had_tamper = true;
                ("FAIL", "MISMATCH    ".to_owned())
            }
        };
        let bm_part = if bm_s.is_empty() { String::new() } else { format!(" [{bm_s}]") };
        println!("[{badge:5}] {chg_s} {} b3:{b3_short}{bm_part} {}", &cid_s[..8], sanitize_for_tty(desc_s));
    }
    Ok(if had_tamper { 1 } else { 0 })
}

fn cmd_coverage(args: &[String]) -> Result<i32, String> {
    let mut verbose = false;
    for a in args {
        match a.as_str() {
            "-v" | "--verbose" => verbose = true,
            other => return Err(format!("unknown option for coverage: {other}")),
        }
    }
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let ctx = ContextKeys::new();
    let policy = load_missing_policy(&repo)?;
    let refs = repo.for_each_ref(None)?;
    let mut session = VerifySession::new(true);
    let mut carrying = 0usize;
    let mut plain_tips = Vec::new();
    let mut total_commit_refs = 0usize;

    for (refname, oid) in refs {
        // L7: exclude internal jj GC-keep pins from ref-tip coverage ratios.
        if refname.starts_with("refs/jj/keep/") {
            continue;
        }
        let commit_oid = match peel_to_commit(&mut repo, &oid) {
            Ok(c) => c,
            Err(e) if e.kind == ChainErrorKind::NotACommit => continue,
            Err(e) => return Err(format!("ref {}: {}", sanitize_for_tty(&refname), e.message)),
        };
        total_commit_refs += 1;
        let rep = verify_commit_chain_in_session(&mut repo, &ctx, &commit_oid, None, false, &mut session)
            .map_err(|e| format!("ref {}: {}", sanitize_for_tty(&refname), e.message))?;
        if rep.tip_carries_lines {
            carrying += 1;
        } else {
            plain_tips.push(sanitize_for_tty(&refname));
        }
    }

    println!("jj-bolt coverage (policy: bolt.missing={}): {carrying}/{total_commit_refs} ref tips carry BLAKE3 headers.", policy.as_str());
    let limit = if verbose { plain_tips.len() } else { plain_tips.len().min(10) };
    for r in &plain_tips[..limit] {
        println!("  plain tip: {r}");
    }
    if plain_tips.len() > limit {
        println!("  ... and {} more (pass --verbose to list all)", plain_tips.len() - limit);
    }
    Ok(0)
}

fn cmd_policy(args: &[String]) -> Result<i32, String> {
    let mut global = false;
    let mut local = false;
    let mut missing: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--global" | "--user" => global = true,
            "--local" | "--repo" => local = true,
            "--missing" => {
                i += 1;
                let v = args.get(i).ok_or("--missing requires ignore|warn|error")?;
                missing = Some(v.clone());
            }
            other => return Err(format!("unknown option for policy: {other}")),
        }
        i += 1;
    }
    if global && local {
        return Err("cannot pass both --global and --local".into());
    }
    let pol = missing.ok_or("usage: jj-bolt policy --missing ignore|warn|error [--local | --global]")?;
    if global {
        set_missing_policy(true, &pol)?;
    } else {
        let git_root = find_jj_git_root()?;
        if !matches!(pol.as_str(), "ignore" | "warn" | "error") {
            return Err(format!("invalid bolt.missing value {pol:?}; expected ignore, warn, or error"));
        }
        let real_git = crate::shim::resolve_real_git()?;
        let out = Command::new(&real_git)
            .arg("--git-dir")
            .arg(&git_root)
            .args(["config", "--local", "bolt.missing", &pol])
            .output()
            .map_err(|e| format!("git config failed: {e}"))?;
        if !out.status.success() {
            return Err(format!("git config failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    println!("Set bolt.missing = {pol} ({}).", if global { "global" } else { "repo" });
    Ok(0)
}

fn read_stdin_bounded(max_bytes: usize) -> Result<String, String> {
    let mut buf = Vec::new();
    io::stdin().take((max_bytes as u64).saturating_add(1)).read_to_end(&mut buf).map_err(|e| format!("read stdin: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("stdin exceeds {max_bytes} byte limit"));
    }
    String::from_utf8(buf).map_err(|_| "stdin is not valid UTF-8".to_string())
}

fn cmd_forge_comment(args: &[String]) -> Result<i32, String> {
    let mut rev: Option<String> = None;
    let mut upsert = false;
    for a in args {
        match a.as_str() {
            "--upsert" => upsert = true,
            other if other.starts_with('-') => return Err(format!("unknown option for forge-comment: {other}")),
            other => {
                if rev.is_some() {
                    return Err("usage: jj-bolt forge-comment [<rev>] [--upsert]".into());
                }
                rev = Some(other.to_owned());
            }
        }
    }
    let rev_s = rev.as_deref().unwrap_or("@");
    let resolved = resolve_jj_rev(rev_s)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let prov = verify_provenance(&mut repo, &resolved)?;
    if upsert {
        let body = read_stdin_bounded(4 * 1024 * 1024)?;
        print!("{}", upsert_forge_comment(&body, &prov)?);
    } else {
        println!("{}", format_forge_comment(&prov));
    }
    Ok(0)
}

fn cmd_verify_forge_comment(args: &[String]) -> Result<i32, String> {
    let mut rev: Option<String> = None;
    let mut tree_only = false;
    let mut text: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--tree-only" => tree_only = true,
            "--text" => {
                i += 1;
                text = Some(args.get(i).ok_or("--text requires Markdown text")?.clone());
            }
            other if other.starts_with('-') => return Err(format!("unknown option for verify-forge-comment: {other}")),
            other => {
                if rev.is_some() {
                    return Err("usage: jj-bolt verify-forge-comment [<rev>] [--tree-only] [--text <md>]".into());
                }
                rev = Some(other.to_owned());
            }
        }
        i += 1;
    }
    let md = match text {
        Some(t) => t,
        None => read_stdin_bounded(4 * 1024 * 1024)?,
    };
    let expected = parse_forge_comment(&md)?;
    let rev_s = rev.as_deref().unwrap_or("@");
    let resolved = resolve_jj_rev(rev_s)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let actual = verify_provenance(&mut repo, &resolved)?;
    check_forge_comment(&actual, &expected, tree_only)?;
    println!(
        "OK {} (bolt:v1 {} verified: tree={})",
        sanitize_for_tty(rev_s),
        if tree_only { "tree-only" } else { "commit+tree+parents" },
        to_hex(&actual.tree_b3)
    );
    Ok(0)
}

fn cmd_patch_headers(args: &[String]) -> Result<i32, String> {
    if args.len() > 1 {
        return Err("usage: jj-bolt patch-headers [<rev>]".into());
    }
    let rev = args.first().map(|s| s.as_str()).unwrap_or("@");
    let resolved = resolve_jj_rev(rev)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let prov = verify_provenance(&mut repo, &resolved)?;
    print!("{}", format_patch_headers(&prov));
    Ok(0)
}

fn cmd_verify_patch_headers(args: &[String]) -> Result<i32, String> {
    let mut rev: Option<String> = None;
    let mut tree_only = false;
    for a in args {
        match a.as_str() {
            "--tree-only" => tree_only = true,
            other if other.starts_with('-') => return Err(format!("unknown option for verify-patch-headers: {other}")),
            other => {
                if rev.is_some() {
                    return Err("usage: jj-bolt verify-patch-headers [<rev>] [--tree-only]".into());
                }
                rev = Some(other.to_owned());
            }
        }
    }
    let mbox = read_stdin_bounded(4 * 1024 * 1024)?;
    let expected = parse_patch_headers(&mbox)?;
    let rev_s = rev.as_deref().unwrap_or("@");
    let resolved = resolve_jj_rev(rev_s)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let actual = verify_provenance(&mut repo, &resolved)?;
    check_patch_headers(&actual, &expected, tree_only)?;
    println!(
        "OK {} (X-Bolt-* {} verified: tree={})",
        sanitize_for_tty(rev_s),
        if tree_only { "tree-only" } else { "commit+tree+parents" },
        to_hex(&actual.tree_b3)
    );
    Ok(0)
}

fn cmd_tag_name(args: &[String]) -> Result<i32, String> {
    if args.is_empty() || args.len() > 2 {
        return Err("usage: jj-bolt tag-name <tag> [<rev>]".into());
    }
    let tag = &args[0];
    let rev = args.get(1).map(|s| s.as_str()).unwrap_or("@");
    let resolved = resolve_jj_rev(rev)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let prov = verify_provenance(&mut repo, &resolved)?;
    println!("{}", format_bound_tag(tag, &prov)?);
    Ok(0)
}

fn cmd_release_meta(args: &[String]) -> Result<i32, String> {
    let mut rev: Option<String> = None;
    let mut fmt = "all".to_owned();
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--format" => {
                i += 1;
                fmt = args.get(i).ok_or("--format requires all|oci|intoto|cargo|pyproject|json")?.clone();
            }
            other if other.starts_with('-') => return Err(format!("unknown option for release-meta: {other}")),
            other => {
                if rev.is_some() {
                    return Err("usage: jj-bolt release-meta [<rev>] [--format all|oci|intoto|cargo|pyproject|json]".into());
                }
                rev = Some(other.to_owned());
            }
        }
        i += 1;
    }
    let rev_s = rev.as_deref().unwrap_or("@");
    let resolved = resolve_jj_rev(rev_s)?;
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let prov = verify_provenance(&mut repo, &resolved)?;
    print!("{}", format_release_meta(&prov, &fmt)?);
    Ok(0)
}
