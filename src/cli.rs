//! `jj-bolt` CLI commands (`enable`, `disable`, `fsck`, `check`, `id`, `coverage`, `policy`, `version`).

use crate::VERSION;
use crate::shim::load_missing_policy;
use git_bolt::canonical::{ContextKeys, sanitize_for_tty};
use git_bolt::chain::{ChainErrorKind, peel_to_commit, verify_commit_chain};
use git_bolt::git::GitRepo;
use git_bolt::hex::{decode_lower_hex, to_hex};
use git_bolt::hooks::{check_revision, fsck_repo, set_missing_policy};
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const USAGE: &str = "\
jj-bolt — transparent, zero-friction BLAKE3 integrity for Jujutsu (jj) (pre-1.0 experimental)

Commands:
  jj-bolt enable [--user | --repo]              configure jj to use jj-bolt-git (default: --user)
  jj-bolt disable [--user | --repo]             remove jj-bolt config from jj (default: --user)
  jj-bolt fsck                                  verify BLAKE3 chains across all refs in jj's Git store
  jj-bolt check [<rev>] [--expect <64-hex>] [--no-shallow]  verify a jj revset / Git rev
  jj-bolt id [<rev>]                            print verified canonical 64-hex BLAKE3 ID (default: @)
  jj-bolt coverage [--verbose]                  report ref tips carrying BLAKE3 headers
  jj-bolt policy --missing ignore|warn|error [--local | --global]  set bolt.missing policy (default: --local)
  jj-bolt version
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
        "coverage" => cmd_coverage(&args[1..]),
        "policy" => cmd_policy(&args[1..]),
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    }
}

fn parse_jj_scope(args: &[String], cmd: &str) -> Result<&'static str, String> {
    let mut scope = "--user";
    for a in args {
        match a.as_str() {
            "--user" | "--global" => scope = "--user",
            "--repo" | "--local" => scope = "--repo",
            other => return Err(format!("unknown option for {cmd}: {other} (expected --user or --repo)")),
        }
    }
    Ok(scope)
}

fn resolve_shim_path() -> String {
    // Prefer bare `"jj-bolt-git"` when it is already on PATH (portable across shells),
    // otherwise fall back to the sibling binary next to `jj-bolt`.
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

fn jj_cmd(args: &[&str]) -> Result<String, String> {
    let out = Command::new("jj").args(args).output().map_err(|e| format!("failed to run jj: {e}"))?;
    if !out.status.success() {
        return Err(format!("jj {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()));
    }
    String::from_utf8(out.stdout).map_err(|_| "non-UTF-8 output from jj".to_string())
}

fn find_jj_git_root() -> Result<PathBuf, String> {
    let out = Command::new("jj").args(["--ignore-working-copy", "git", "root"]).output();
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

fn resolve_jj_rev(rev: &str, git_dir: &Path) -> Result<String, String> {
    // Try resolving as a Jujutsu revset first (so `@`, `@-`, `main`, change IDs all work).
    let out = Command::new("jj").args(["--ignore-working-copy", "log", "-r", rev, "--no-graph", "-T", "commit_id ++ \"\\n\""]).output();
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
    // Fall back to Git revision / refname (e.g., `refs/jj/remote-bookmarks/origin/main` or `+blake3-` ref).
    let _ = git_dir;
    Ok(rev.to_owned())
}

fn cmd_enable(args: &[String]) -> Result<i32, String> {
    let scope = parse_jj_scope(args, "enable")?;
    let shim = resolve_shim_path();

    // Verify `jj` is installed and usable.
    let _ = jj_cmd(&["--version"])?;

    // Save any non-default custom `git.executable-path` so `disable` restores it.
    if let Ok(prev) = jj_cmd(&["config", "get", "git.executable-path"]) {
        let prev = prev.trim();
        if !prev.is_empty() && prev != "git" && !prev.ends_with("jj-bolt-git") {
            let _ = jj_cmd(&["config", "set", scope, "jj-bolt.saved-git-path", prev]);
        }
    }

    jj_cmd(&["config", "set", scope, "git.executable-path", &shim])?;
    jj_cmd(&["config", "set", scope, "aliases.bolt", "[\"util\", \"exec\", \"--\", \"jj-bolt\"]"])?;
    let label = if scope == "--user" { "user" } else { "repo" };
    println!("Enabled jj-bolt ({label} jj config: git.executable-path = {shim:?}, aliases.bolt installed; no Git 2.56 required).");
    Ok(0)
}

fn cmd_disable(args: &[String]) -> Result<i32, String> {
    let scope = parse_jj_scope(args, "disable")?;
    let _ = jj_cmd(&["--version"])?;

    if let Ok(saved) = jj_cmd(&["config", "get", "jj-bolt.saved-git-path"])
        && !saved.trim().is_empty()
    {
        let _ = jj_cmd(&["config", "set", scope, "git.executable-path", saved.trim()]);
        let _ = jj_cmd(&["config", "unset", scope, "jj-bolt.saved-git-path"]);
    } else {
        let _ = jj_cmd(&["config", "unset", scope, "git.executable-path"]);
    }
    let _ = jj_cmd(&["config", "unset", scope, "aliases.bolt"]);
    let label = if scope == "--user" { "user" } else { "repo" };
    println!("Disabled jj-bolt ({label} jj config cleaned).");
    Ok(0)
}

fn cmd_fsck(args: &[String]) -> Result<i32, String> {
    if !args.is_empty() {
        return Err("usage: jj-bolt fsck".into());
    }
    let git_root = find_jj_git_root()?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    println!("{}", fsck_repo(&mut repo)?);
    Ok(0)
}

fn cmd_id(args: &[String]) -> Result<i32, String> {
    if args.len() > 1 {
        return Err("usage: jj-bolt id [<rev>]".into());
    }
    let rev = args.first().map(|s| s.as_str()).unwrap_or("@");
    let git_root = find_jj_git_root()?;
    let resolved = resolve_jj_rev(rev, &git_root)?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    let oid = repo.rev_parse(&resolved)?;
    let commit_oid = peel_to_commit(&mut repo, &oid).map_err(|e| e.message)?;
    let ctx = ContextKeys::new();
    let rep = verify_commit_chain(&mut repo, &ctx, &commit_oid, None, true, true).map_err(|e| e.message)?;
    let dig = rep.digest.ok_or_else(|| "missing computed tip digest".to_string())?;
    println!("{}", to_hex(&dig));
    Ok(0)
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
    let git_root = find_jj_git_root()?;
    let rev_s = rev.as_deref().unwrap_or("@");
    let resolved = resolve_jj_rev(rev_s, &git_root)?;
    let mut repo = GitRepo::open(Some(&git_root))?;
    println!("{}", check_revision(&mut repo, &resolved, expected.as_ref(), no_shallow)?);
    Ok(0)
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
    let mut carrying = 0usize;
    let mut plain_tips = Vec::new();
    let mut total_commit_refs = 0usize;

    for (refname, oid) in refs {
        let commit_oid = match peel_to_commit(&mut repo, &oid) {
            Ok(c) => c,
            Err(e) if e.kind == ChainErrorKind::NotACommit => continue,
            Err(e) => return Err(format!("ref {}: {}", sanitize_for_tty(&refname), e.message)),
        };
        total_commit_refs += 1;
        let rep =
            verify_commit_chain(&mut repo, &ctx, &commit_oid, None, true, false).map_err(|e| format!("ref {}: {}", sanitize_for_tty(&refname), e.message))?;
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
    let mut missing: Option<String> = None;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--global" | "--user" => global = true,
            "--local" | "--repo" => global = false,
            "--missing" => {
                i += 1;
                let v = args.get(i).ok_or("--missing requires ignore|warn|error")?;
                missing = Some(v.clone());
            }
            other => return Err(format!("unknown option for policy: {other}")),
        }
        i += 1;
    }
    let pol = missing.ok_or("usage: jj-bolt policy --missing ignore|warn|error [--local | --global]")?;
    if global {
        set_missing_policy(true, &pol)?;
    } else {
        // Set `bolt.missing` directly in `jj git root` config (works for non-colocated repos too!).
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
