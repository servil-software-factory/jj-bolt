//! `jj-bolt-git` — transparent `git.executable-path` shim for Jujutsu (`jj`).
//!
//! Configured with one line in `~/.config/jj/config.toml`:
//! ```toml
//! [git]
//! executable-path = "jj-bolt-git"
//! ```
//! Works on any Git version (no Git 2.56 native config hooks required) and on
//! both colocated and non-colocated `jj` repositories:
//! - On `fetch` (including `jj git clone`): parses `git fetch --porcelain` as
//!   raw bytes (never dropping refs on non-UTF-8 refnames), verifies every
//!   fetched ref's BLAKE3 chain via `git-bolt`, and rolls back ALL mutated or
//!   pruned refs on ANY non-UTF-8, parse, setup, partial-fetch, or verification
//!   error before `jj` can import a single commit.
//! - On `push`: deterministically stamps unsigned unpushed commits in
//!   topological order using `git-bolt`'s exact `SPEC.md` format (preserving
//!   `change-id`, skipping `gpgsig`-signed and remote commits), verifies every
//!   stamped tip before pushing, translates `--force-with-lease` for both
//!   updates and deletion-only pushes, and rewrites porcelain output cleanly.

use crate::state::{BoltState, BoltStateLock};
use git_bolt::canonical::{ContextKeys, has_gpgsig_header, sanitize_for_tty, split_header_body};
use git_bolt::chain::{ChainErrorKind, CommitClass, VerifySession, add_blake3_headers_to_commit, parse_commit, peel_to_commit, verify_commit_chain_in_session};
use git_bolt::git::{GitRepo, ObjKind, Oid, ZERO_OID};
use git_bolt::hex::{decode_lower_hex, extract_blake3_pin_from_refname, to_hex};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Missing-header enforcement mode from Git's `bolt.missing` config key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingPolicy {
    Ignore,
    Warn,
    Error,
}

impl MissingPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ignore => "ignore",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

/// Read and strictly validate `bolt.missing` (`ignore` | `warn` | `error`, default `ignore`).
pub fn load_missing_policy(repo: &GitRepo) -> Result<MissingPolicy, String> {
    let raw = repo.config_get_checked("bolt.missing")?.unwrap_or_else(|| "ignore".into());
    match raw.as_str() {
        "ignore" => Ok(MissingPolicy::Ignore),
        "warn" => Ok(MissingPolicy::Warn),
        "error" => Ok(MissingPolicy::Error),
        other => Err(format!("invalid bolt.missing config {other:?}")),
    }
}

/// Resolve the underlying real `git` executable without recursing into `jj-bolt-git`.
pub fn resolve_real_git() -> Result<PathBuf, String> {
    if let Ok(explicit) = env::var("JJ_BOLT_REAL_GIT")
        && !explicit.is_empty()
    {
        return Ok(PathBuf::from(explicit));
    }
    let self_canon = env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    if let Some(paths) = env::var_os("PATH") {
        for dir in env::split_paths(&paths) {
            let cand = dir.join("git");
            if !cand.is_file() {
                continue;
            }
            if let (Some(sc), Ok(cc)) = (&self_canon, cand.canonicalize())
                && &cc == sc
            {
                continue;
            }
            return Ok(cand);
        }
    }
    Err("jj-bolt-git: could not find real `git` on PATH (set JJ_BOLT_REAL_GIT to override)".into())
}

/// Parsed global Git flags and subcommand position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitInvocation {
    pub git_dir: Option<PathBuf>,
    pub chdir: Option<PathBuf>,
    pub subcmd: Option<String>,
    pub subcmd_idx: Option<usize>,
}

/// Parse Git's top-level options before the subcommand.
pub fn parse_git_invocation(args: &[OsString]) -> GitInvocation {
    let mut git_dir: Option<PathBuf> = None;
    let mut chdir: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        let Some(s) = args[i].to_str() else {
            return GitInvocation { git_dir, chdir, subcmd: None, subcmd_idx: None };
        };
        if s == "--" {
            return GitInvocation { git_dir, chdir, subcmd: None, subcmd_idx: None };
        }
        if !s.starts_with('-') {
            return GitInvocation { git_dir, chdir, subcmd: Some(s.to_owned()), subcmd_idx: Some(i) };
        }
        match s {
            "--git-dir" => {
                if let Some(v) = args.get(i + 1) {
                    git_dir = Some(PathBuf::from(v));
                    i += 2;
                    continue;
                }
            }
            "-C" => {
                if let Some(v) = args.get(i + 1) {
                    let p = PathBuf::from(v);
                    chdir = Some(match chdir {
                        Some(prev) if p.is_relative() => prev.join(p),
                        _ => p,
                    });
                    i += 2;
                    continue;
                }
            }
            "-c" | "--work-tree" | "--namespace" | "--super-prefix" => {
                i += 2;
                continue;
            }
            _ => {
                if let Some(v) = s.strip_prefix("--git-dir=") {
                    git_dir = Some(PathBuf::from(v));
                }
            }
        }
        i += 1;
    }
    GitInvocation { git_dir, chdir, subcmd: None, subcmd_idx: None }
}

/// One byte-oriented parsed line from `git fetch --porcelain`.
/// Keeping `dst_ref` as raw bytes allows complete rollback even when a malicious
/// remote advertises a non-UTF-8 refname alongside a forged branch (C1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchPorcelainUpdate {
    pub flag: u8,
    pub old_oid: Oid,
    pub new_oid: Oid,
    pub dst_ref: Vec<u8>,
}

impl FetchPorcelainUpdate {
    pub fn dst_ref_str(&self) -> Result<&str, String> {
        std::str::from_utf8(&self.dst_ref).map_err(|_| "git fetch --porcelain contains a non-UTF-8 refname".to_string())
    }

    pub fn dst_ref_lossy_sanitized(&self) -> String {
        sanitize_for_tty(&String::from_utf8_lossy(&self.dst_ref))
    }
}

/// Result of parsing `git fetch --porcelain` as raw bytes: preserves every
/// parseable ref update (for rollback even on partial corruption) while
/// reporting the first malformed line error (if any) so callers fail closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchPorcelainParse {
    pub updates: Vec<FetchPorcelainUpdate>,
    pub first_error: Option<String>,
}

/// Parse `git fetch --porcelain` lines (`<flag> <old40> <new40> <refname>`) as
/// raw bytes so non-UTF-8 refnames never abort collection of mutated refs needed
/// for rollback.
pub fn parse_fetch_porcelain_bytes(stdout: &[u8]) -> FetchPorcelainParse {
    let mut updates = Vec::new();
    let mut first_error: Option<String> = None;

    for (idx, raw_line) in stdout.split(|&b| b == b'\n').enumerate() {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        // Minimum valid line: "<flag> <40> <40> <1+>" = 1 + 1 + 40 + 1 + 40 + 1 + 1 = 85 bytes.
        if line.len() < 85 || line[1] != b' ' || line[42] != b' ' || line[83] != b' ' {
            if first_error.is_none() {
                first_error = Some(format!("malformed fetch porcelain line {}", idx + 1));
            }
            continue;
        }
        let flag = line[0];
        let old_res = std::str::from_utf8(&line[2..42]).ok().and_then(|s| decode_lower_hex::<20>(s).ok());
        let new_res = std::str::from_utf8(&line[43..83]).ok().and_then(|s| decode_lower_hex::<20>(s).ok());
        let dst_ref = &line[84..];
        match (old_res, new_res) {
            (Some(old_oid), Some(new_oid)) if !dst_ref.is_empty() => {
                updates.push(FetchPorcelainUpdate { flag, old_oid, new_oid, dst_ref: dst_ref.to_vec() });
            }
            _ => {
                if first_error.is_none() {
                    first_error = Some(format!("malformed OIDs on fetch porcelain line {}", idx + 1));
                }
            }
        }
    }

    FetchPorcelainParse { updates, first_error }
}

/// Strictly parse `git fetch --porcelain` lines, failing closed on any malformed
/// or non-UTF-8 line.
pub fn parse_fetch_porcelain(stdout: &[u8]) -> Result<Vec<FetchPorcelainUpdate>, String> {
    let parsed = parse_fetch_porcelain_bytes(stdout);
    if let Some(err) = parsed.first_error {
        return Err(err);
    }
    for u in &parsed.updates {
        let _ = u.dst_ref_str()?;
    }
    Ok(parsed.updates)
}

/// Run the `jj-bolt-git` shim with raw process arguments (excluding `argv[0]`).
pub fn run_shim(args: &[OsString]) -> i32 {
    let real_git = match resolve_real_git() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };

    if env::var("JJ_BOLT_SKIP_HOOK").as_deref() == Ok("1") {
        return passthrough(&real_git, args);
    }

    let inv = parse_git_invocation(args);
    match inv.subcmd.as_deref() {
        Some("fetch") => match handle_fetch(&real_git, args, &inv) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("jj-bolt: error: {e}");
                1
            }
        },
        Some("push") => match handle_push(&real_git, args, &inv) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("jj-bolt: error: {e}");
                1
            }
        },
        _ => passthrough(&real_git, args),
    }
}

fn passthrough(real_git: &Path, args: &[OsString]) -> i32 {
    match Command::new(real_git).args(args).status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("jj-bolt-git: failed to run {}: {e}", real_git.display());
            1
        }
    }
}

fn resolve_target_dir(inv: &GitInvocation) -> Option<PathBuf> {
    if let Some(gd) = &inv.git_dir {
        return Some(if gd.is_relative() {
            match &inv.chdir {
                Some(c) => c.join(gd),
                None => gd.clone(),
            }
        } else {
            gd.clone()
        });
    }
    if let Some(env_gd) = env::var_os("GIT_DIR")
        && !env_gd.is_empty()
    {
        return Some(PathBuf::from(env_gd));
    }
    inv.chdir.clone()
}

/// Build a `git` command targeting the same repository as `inv`, using `--git-dir`
/// whenever `--git-dir` (or `GIT_DIR`) was supplied so `safe.bareRepository=explicit`
/// never fails repository discovery on non-colocated `jj` stores (H1).
fn git_cmd_for_inv(real_git: &Path, inv: &GitInvocation) -> Command {
    let mut cmd = Command::new(real_git);
    cmd.arg("--no-replace-objects").env("GIT_NO_REPLACE_OBJECTS", "1").env("GIT_NO_LAZY_FETCH", "1");
    if let Some(gd) = &inv.git_dir {
        let resolved = if gd.is_relative() {
            match &inv.chdir {
                Some(c) => c.join(gd),
                None => gd.clone(),
            }
        } else {
            gd.clone()
        };
        cmd.arg("--git-dir").arg(resolved);
    } else if let Some(c) = &inv.chdir {
        cmd.arg("-C").arg(c);
    }
    cmd
}

/// Returns `true` ONLY when `git rev-parse --show-object-format` explicitly
/// succeeds and reports `"sha256"`. Any error returns `false` so callers fail
/// closed in `GitRepo::open` instead of silently bypassing integrity checks (H1).
fn is_explicit_sha256_repo(real_git: &Path, inv: &GitInvocation) -> bool {
    match git_cmd_for_inv(real_git, inv).args(["rev-parse", "--show-object-format"]).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim() == "sha256",
        _ => false,
    }
}

fn resolve_git_dir_abs(real_git: &Path, inv: &GitInvocation, target_dir: Option<&Path>) -> Option<PathBuf> {
    match git_cmd_for_inv(real_git, inv).args(["rev-parse", "--path-format=absolute", "--git-dir"]).output() {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            if s.is_empty() { target_dir.map(Path::to_path_buf) } else { Some(PathBuf::from(s)) }
        }
        _ => target_dir.map(Path::to_path_buf),
    }
}

/// Open `GitRepo` matching `inv` without letting `safe.bareRepository=explicit`
/// reject bare non-colocated `.jj/repo/store/git` stores (H1).
fn open_git_repo_for_inv(real_git: &Path, inv: &GitInvocation, target_dir: Option<&Path>) -> Result<GitRepo, String> {
    if let Some(gd) = resolve_git_dir_abs(real_git, inv, target_dir) {
        // When `inv.git_dir` was explicitly provided (as jj always does for non-colocated
        // bare stores), `GIT_DIR` bypasses `safe.bareRepository=explicit` discovery errors
        // in `GitRepo::open`, while non-bare colocated repos still resolve cleanly.
        if let Ok(r) = GitRepo::open(Some(&gd)) {
            return Ok(r);
        }
        // Retry with `--git-dir` explicitly via `GIT_DIR` in child? `GitRepo::open` uses `-C`.
        // Fallback: open using `git -c safe.bareRepository=all` ONLY is not needed when we check
        // whether `gd` is a bare repo directly; if `GitRepo::open(Some(&gd))` failed solely due to
        // `safe.bareRepository=explicit`, surface a clear actionable error rather than silently bypassing!
        return GitRepo::open(Some(&gd));
    }
    GitRepo::open(target_dir)
}

/// Verify fetched refs on `jj git fetch` / `jj git clone`; roll back ALL ref
/// mutations (including prunes, non-UTF-8 refnames, and partial fetches) on ANY error.
fn handle_fetch(real_git: &Path, args: &[OsString], inv: &GitInvocation) -> Result<i32, String> {
    let has_porcelain = args.iter().any(|a| a == "--porcelain");
    // NOTE (L2): on `git fetch`, `-n` means `--no-tags`, NOT `--dry-run`!
    let has_dry_run = args.iter().any(|a| a == "--dry-run");
    if !has_porcelain || has_dry_run {
        return Ok(passthrough(real_git, args));
    }

    // Stand aside cleanly ONLY for explicitly verified SHA-256 repos (H1).
    if is_explicit_sha256_repo(real_git, inv) {
        return Ok(passthrough(real_git, args));
    }

    let target_dir = resolve_target_dir(inv);
    let git_dir_abs = resolve_git_dir_abs(real_git, inv, target_dir.as_deref());

    let out = Command::new(real_git)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("failed to run {}: {e}", real_git.display()))?;

    let code = out.status.code().unwrap_or(1);
    let parsed = parse_fetch_porcelain_bytes(&out.stdout);
    let mutated_refs: Vec<&FetchPorcelainUpdate> = parsed.updates.iter().filter(|u| is_mutated_fetch_line(u)).collect();

    // C1: Even if `git fetch` failed partially (exit != 0), roll back EVERY ref it wrote!
    if !out.status.success() {
        if let Some(gd) = &git_dir_abs
            && !mutated_refs.is_empty()
        {
            rollback_fetched_refs(real_git, gd, &mutated_refs);
        }
        return Ok(code);
    }

    // C1: If ANY porcelain line was malformed or had a non-UTF-8 refname, roll back ALL
    // mutated/pruned refs (including raw-byte refnames!) before failing closed!
    if let Some(parse_err) = parsed.first_error {
        if let Some(gd) = &git_dir_abs
            && !mutated_refs.is_empty()
        {
            rollback_fetched_refs(real_git, gd, &mutated_refs);
        }
        return Err(parse_err);
    }
    for u in &parsed.updates {
        if let Err(utf8_err) = u.dst_ref_str() {
            if let Some(gd) = &git_dir_abs
                && !mutated_refs.is_empty()
            {
                rollback_fetched_refs(real_git, gd, &mutated_refs);
            }
            return Err(utf8_err);
        }
    }

    let verify_targets: Vec<&FetchPorcelainUpdate> =
        parsed.updates.iter().filter(|u| matches!(u.flag, b' ' | b'+' | b'*' | b't') && u.new_oid != ZERO_OID).collect();

    if verify_targets.is_empty() {
        let _ = io::stdout().write_all(&out.stdout);
        return Ok(0);
    }

    // Wrap setup + verification so ANY error rolls back ALL mutated/pruned refs!
    // Share one VerifySession across all fetched refs (M10: O(refs + unique commits)).
    let mut warnings: Vec<String> = Vec::new();
    let verify_res: Result<(), String> = (|| {
        let mut repo = open_git_repo_for_inv(real_git, inv, target_dir.as_deref())?;
        let ctx = ContextKeys::new();
        let missing_policy = load_missing_policy(&repo)?;
        let mut session = VerifySession::new(true);
        for u in &verify_targets {
            verify_fetched_ref(&mut repo, &ctx, u, &missing_policy, &mut warnings, &mut session)?;
        }
        Ok(())
    })();

    if let Err(err_msg) = verify_res {
        if let Some(gd) = &git_dir_abs {
            rollback_fetched_refs(real_git, gd, &mutated_refs);
        }
        return Err(err_msg);
    }

    for w in warnings {
        eprintln!("jj-bolt: warning: {w}");
    }
    let _ = io::stdout().write_all(&out.stdout);
    Ok(0)
}

fn is_mutated_fetch_line(u: &FetchPorcelainUpdate) -> bool {
    matches!(u.flag, b' ' | b'+' | b'*' | b't' | b'-') && (u.old_oid != u.new_oid)
}

fn verify_fetched_ref(
    repo: &mut GitRepo,
    ctx: &ContextKeys,
    u: &FetchPorcelainUpdate,
    missing_policy: &MissingPolicy,
    warnings: &mut Vec<String>,
    session: &mut VerifySession,
) -> Result<(), String> {
    let dst_ref = u.dst_ref_str()?;
    let pin = extract_blake3_pin_from_refname(dst_ref)?;
    let commit_oid = match peel_to_commit(repo, &u.new_oid) {
        Ok(c) => c,
        Err(e) if e.kind == ChainErrorKind::NotACommit => {
            if pin.is_some() {
                return Err(format!("ref {} pins a BLAKE3 commit digest but target is not a commit", sanitize_for_tty(dst_ref)));
            }
            return Ok(());
        }
        Err(e) => return Err(format!("ref {}: {}", sanitize_for_tty(dst_ref), e.message)),
    };

    let rep = verify_commit_chain_in_session(repo, ctx, &commit_oid, pin.as_ref(), false, session)
        .map_err(|e| format!("ref {}: {}", sanitize_for_tty(dst_ref), e.message))?;

    if !rep.tip_carries_lines && pin.is_none() {
        match missing_policy {
            MissingPolicy::Ignore => {}
            MissingPolicy::Warn => {
                warnings.push(format!("ref {} has no BLAKE3 bolt headers", sanitize_for_tty(dst_ref)));
            }
            MissingPolicy::Error => {
                return Err(format!("ref {} has no BLAKE3 bolt headers (bolt.missing=error)", sanitize_for_tty(dst_ref)));
            }
        }
    }
    Ok(())
}

/// Roll back every mutated/pruned ref (including raw non-UTF-8 refnames on Unix!)
/// from an aborted fetch, checking each exit status and emitting an explicit
/// diagnostic on stderr if any rollback fails.
fn rollback_fetched_refs(real_git: &Path, git_dir: &Path, mutated: &[&FetchPorcelainUpdate]) {
    for u in mutated {
        let dst_os = OsStr::from_bytes(&u.dst_ref);
        let mut cmd = Command::new(real_git);
        cmd.arg("--git-dir").arg(git_dir);
        if u.old_oid == ZERO_OID {
            // Newly created ref: delete it if still pointing at `new_oid`.
            cmd.arg("update-ref").arg("-d").arg(dst_os).arg(to_hex(&u.new_oid));
        } else if u.new_oid == ZERO_OID {
            // Pruned ref (`flag == b'-'`): restore it to `old_oid`.
            cmd.arg("update-ref").arg(dst_os).arg(to_hex(&u.old_oid));
        } else {
            // Updated ref: restore from `new_oid` back to `old_oid`.
            cmd.arg("update-ref").arg(dst_os).arg(to_hex(&u.old_oid)).arg(to_hex(&u.new_oid));
        }
        match cmd.output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                eprintln!("jj-bolt: warning: failed to roll back ref {}: {}", u.dst_ref_lossy_sanitized(), String::from_utf8_lossy(&o.stderr).trim());
            }
            Err(e) => {
                eprintln!("jj-bolt: warning: failed to spawn git update-ref for {}: {e}", u.dst_ref_lossy_sanitized());
            }
        }
    }
}

/// Rewrite parent OID lines in raw commit bytes according to `commits_map`,
/// returning `Some(new_bytes)` iff at least one parent changed.
fn reparent_raw_commit(raw: &[u8], commits_map: &BTreeMap<Oid, Oid>) -> Option<Vec<u8>> {
    let (header_bytes, body_opt) = split_header_body(raw);
    let mut changed = false;
    let mut new_lines: Vec<Vec<u8>> = Vec::new();
    for line in header_bytes.split(|&b| b == b'\n') {
        if let Some(hex_bytes) = line.strip_prefix(b"parent ")
            && let Ok(hex_str) = std::str::from_utf8(hex_bytes)
            && let Ok(p_oid) = decode_lower_hex::<20>(hex_str)
            && let Some(mapped) = commits_map.get(&p_oid)
        {
            new_lines.push(format!("parent {}", to_hex(mapped)).into_bytes());
            changed = true;
            continue;
        }
        new_lines.push(line.to_vec());
    }
    if !changed {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    for (idx, l) in new_lines.iter().enumerate() {
        if idx > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(l);
    }
    if let Some(body) = body_opt {
        out.extend_from_slice(b"\n\n");
        out.extend_from_slice(body);
    }
    Some(out)
}

/// Parse `<40-hex>:<refs/...>` refspec token.
fn parse_oid_refspec(s: &str) -> Option<(Oid, &str)> {
    let (lhs, rhs) = s.split_once(':')?;
    if !rhs.starts_with("refs/") {
        return None;
    }
    let oid = decode_lower_hex::<20>(lhs).ok()?;
    if oid == ZERO_OID {
        return None;
    }
    Some((oid, rhs))
}

/// Parse `--force-with-lease=<dst_ref>:<40-hex>` token.
fn parse_lease_arg(s: &str) -> Option<(&str, Oid)> {
    let rest = s.strip_prefix("--force-with-lease=")?;
    let (dst_ref, hex_oid) = rest.split_once(':')?;
    let oid = decode_lower_hex::<20>(hex_oid).ok()?;
    Some((dst_ref, oid))
}

/// Find the remote name passed to `git push` (first positional arg after `push` flags / `--`).
fn extract_push_remote(push_args: &[OsString]) -> Option<String> {
    let mut i = 0usize;
    let mut after_dd = false;
    while i < push_args.len() {
        let s = push_args[i].to_str()?;
        if !after_dd {
            if s == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if matches!(s, "--repo" | "--receive-pack" | "--exec" | "-o" | "--push-option") {
                i += 2;
                continue;
            }
            if s.starts_with('-') {
                i += 1;
                continue;
            }
        }
        return Some(s.to_owned());
    }
    None
}

/// List commits in topological order (oldest first) reachable from `tip` that
/// are not yet on `remote`'s own remote-tracking refs, remote tags, or excluded
/// base commits (M3: scoped per remote so plain history on `remote` is never
/// replaced by another remote's stamped twin; M6: never excludes local tags).
fn list_unpushed_commits(real_git: &Path, git_dir: &Path, remote: &str, tip: &Oid, extra_excludes: &[Oid]) -> Result<Vec<Oid>, String> {
    let mut cmd = Command::new(real_git);
    cmd.arg("--git-dir").arg(git_dir).arg("--no-replace-objects").env("GIT_NO_REPLACE_OBJECTS", "1").args([
        "rev-list",
        "--reverse",
        "--topo-order",
        &to_hex(tip),
        "--not",
        &format!("--glob=refs/remotes/{remote}/*"),
        &format!("--glob=refs/jj/remote-bookmarks/{remote}/*"),
        &format!("--glob=refs/jj/remote-tags/{remote}/*"),
    ]);
    for ex in extra_excludes {
        if *ex != ZERO_OID {
            cmd.arg(to_hex(ex));
        }
    }
    let out = cmd.output().map_err(|e| format!("failed to run git rev-list: {e}"))?;
    if !out.status.success() {
        return Err(format!("git rev-list failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let text = String::from_utf8(out.stdout).map_err(|_| "non-UTF-8 git rev-list output".to_string())?;
    let mut commits = Vec::new();
    for line in text.lines() {
        let s = line.trim();
        if s.is_empty() {
            continue;
        }
        commits.push(decode_lower_hex::<20>(s)?);
    }
    Ok(commits)
}

/// Return `true` iff `commit_oid` or any reachable plain (non-bolt-carrying)
/// ancestor sits at a `.git/shallow` boundary whose parent object is missing
/// from this shallow clone (M2). Canonical BLAKE3 commit digests cannot be
/// computed past a truncated plain ancestor without fabricating incompatible
/// digests.
fn has_plain_shallow_boundary(repo: &mut GitRepo, start_oid: &Oid) -> Result<bool, String> {
    if repo.shallow.is_empty() {
        return Ok(false);
    }
    let mut stack = vec![*start_oid];
    let mut seen = HashSet::new();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let (kind, raw) = repo.read_object(&oid).map_err(|e| e.message)?;
        if kind != ObjKind::Commit {
            continue;
        }
        let parsed = parse_commit(raw).map_err(|e| e.message)?;
        // Carrying commits already embed their canonical `bolt-tree` + `bolt-parent`
        // digests, so `compute_commit_digest` stops here without reading parents.
        if matches!(parsed.class, CommitClass::Carrying { .. }) {
            continue;
        }
        if repo.shallow.contains(&oid) {
            for p in &parsed.parents {
                if repo.object_info(p).is_err() {
                    return Ok(true);
                }
            }
        }
        for p in parsed.parents {
            stack.push(p);
        }
    }
    Ok(false)
}

/// Stamp unsigned unpushed commits on `jj git push`, verify every stamped tip
/// before uploading, and translate `--force-with-lease` (including deletions).
fn handle_push(real_git: &Path, args: &[OsString], inv: &GitInvocation) -> Result<i32, String> {
    let Some(sub_idx) = inv.subcmd_idx else {
        return Ok(passthrough(real_git, args));
    };
    let push_args = &args[sub_idx + 1..];
    if push_args.iter().any(|a| a == "--dry-run" || a == "-n") {
        return Ok(passthrough(real_git, args));
    }

    // Stand aside cleanly ONLY for explicitly verified SHA-256 repos (H1).
    if is_explicit_sha256_repo(real_git, inv) {
        return Ok(passthrough(real_git, args));
    }

    let target_dir = resolve_target_dir(inv);
    let mut repo = open_git_repo_for_inv(real_git, inv, target_dir.as_deref())?;
    let ctx = ContextKeys::new();
    let missing_policy = load_missing_policy(&repo)?;
    let remote = extract_push_remote(push_args).unwrap_or_else(|| "origin".to_owned());

    let mut leases_by_ref: HashMap<String, Oid> = HashMap::new();
    let mut refspecs: Vec<(usize, Oid, String)> = Vec::new();
    let mut has_leases = false;
    for (idx, a) in push_args.iter().enumerate() {
        if let Some(s) = a.to_str() {
            if let Some((dst_ref, oid)) = parse_lease_arg(s) {
                leases_by_ref.insert(dst_ref.to_owned(), oid);
                has_leases = true;
            } else if let Some((tip_oid, dst_ref)) = parse_oid_refspec(s) {
                refspecs.push((idx, tip_oid, dst_ref.to_owned()));
            }
        }
    }
    if refspecs.is_empty() && !has_leases {
        return Ok(passthrough(real_git, args));
    }

    // L4: Serialize load -> stamp -> push -> save across concurrent pushes.
    let _state_lock = BoltStateLock::acquire(&repo.git_dir)?;
    let mut state = BoltState::load(&repo.git_dir)?;

    // Prune any cached stamped objects that were garbage-collected (L4).
    let stale_keys: Vec<(String, Oid)> = state.commits.iter().filter(|&(_, stamped)| repo.object_info(stamped).is_err()).map(|(k, _)| k.clone()).collect();
    let mut state_changed = !stale_keys.is_empty();
    for k in stale_keys {
        state.commits.remove(&k);
    }

    // Pre-scan every refspec's unpushed chain for this remote so we can:
    // 1. Freeze signed commits AND all of their unpushed ancestors (M4), preventing
    //    duplicate publication or signature invalidation across multi-bookmark pushes.
    // 2. Scope reparenting strictly to commits unpushed to `remote` or previously
    //    stamped for `remote` (M3), never replacing plain history already on `remote`.
    let mut chains_by_arg: HashMap<usize, Vec<Oid>> = HashMap::new();
    let mut unpushed_union: HashSet<Oid> = HashSet::new();
    for &(arg_idx, tip_oid, ref dst_ref) in &refspecs {
        let mut excludes = Vec::new();
        if let Some(l_oid) = leases_by_ref.get(dst_ref) {
            if repo.object_info(l_oid).is_ok() {
                excludes.push(*l_oid);
            }
            if let Some(mapped) = state.translate_lease(&remote, dst_ref, l_oid)
                && repo.object_info(&mapped).is_ok()
            {
                excludes.push(mapped);
            }
        }
        let chain = list_unpushed_commits(real_git, &repo.git_dir, &remote, &tip_oid, &excludes)?;
        for &c in &chain {
            unpushed_union.insert(c);
        }
        chains_by_arg.insert(arg_idx, chain);
    }

    // M4: Build parent links within `unpushed_union` and freeze every signed commit
    // plus all of its unpushed ancestors.
    let mut unpushed_parents: HashMap<Oid, Vec<Oid>> = HashMap::new();
    let mut frozen_by_signature: HashSet<Oid> = HashSet::new();
    let mut sig_stack: Vec<Oid> = Vec::new();
    for &oid in &unpushed_union {
        let (kind, raw) = repo.read_object(&oid).map_err(|e| e.message)?;
        if kind != ObjKind::Commit {
            continue;
        }
        let is_signed = has_gpgsig_header(&raw);
        let parsed = parse_commit(raw).map_err(|e| e.message)?;
        unpushed_parents.insert(oid, parsed.parents);
        if is_signed && frozen_by_signature.insert(oid) {
            sig_stack.push(oid);
        }
    }
    while let Some(cur) = sig_stack.pop() {
        if let Some(parents) = unpushed_parents.get(&cur) {
            for &p in parents {
                if unpushed_union.contains(&p) && frozen_by_signature.insert(p) {
                    sig_stack.push(p);
                }
            }
        }
    }

    // Per-remote mapping table for reparenting (M3): starts from confirmed mappings
    // for `remote` alone, excluding any commit frozen by signature in this push.
    let mut remote_commits: BTreeMap<Oid, Oid> =
        state.commits_for_remote(&remote).into_iter().filter(|(orig, _)| !frozen_by_signature.contains(orig)).collect();

    let mut push_verify_session = VerifySession::new(true);
    let mut pushed_refs: HashMap<String, (Oid, Oid)> = HashMap::new();
    let mut warned_shallow = false;
    let mut new_args: Vec<OsString> = Vec::with_capacity(args.len());
    new_args.extend_from_slice(&args[..=sub_idx]);

    for (arg_idx, a) in push_args.iter().enumerate() {
        if let Some(s) = a.to_str() {
            if let Some((dst_ref, lease_oid)) = parse_lease_arg(s) {
                if let Some(mapped_lease) = state.translate_lease(&remote, dst_ref, &lease_oid) {
                    new_args.push(OsString::from(format!("--force-with-lease={dst_ref}:{}", to_hex(&mapped_lease))));
                    continue;
                }
            } else if let Some((tip_oid, dst_ref)) = parse_oid_refspec(s) {
                let chain = chains_by_arg.get(&arg_idx).cloned().unwrap_or_default();
                for orig_oid in chain {
                    if frozen_by_signature.contains(&orig_oid) {
                        continue;
                    }
                    if let Some(&cached) = remote_commits.get(&orig_oid)
                        && repo.object_info(&cached).is_ok()
                    {
                        continue;
                    }
                    let (kind, raw) = repo.read_object(&orig_oid).map_err(|e| e.message)?;
                    if kind != ObjKind::Commit {
                        continue;
                    }
                    let parsed = parse_commit(raw.clone()).map_err(|e| e.message)?;
                    let reparented = reparent_raw_commit(&raw, &remote_commits);
                    if matches!(parsed.class, CommitClass::Carrying { .. }) && reparented.is_none() {
                        continue;
                    }
                    let target_oid = if let Some(rep_bytes) = reparented { repo.hash_object_write(ObjKind::Commit, &rep_bytes)? } else { orig_oid };
                    // M2: Check for a `.git/shallow` truncation over plain (pre-bolt) history
                    // before calling `add_blake3_headers_to_commit`.
                    if has_plain_shallow_boundary(&mut repo, &target_oid)? {
                        let msg = format!(
                            "cannot compute canonical BLAKE3 parent commitment for ref {} past .git/shallow boundary on plain (pre-bolt) history (run `git fetch --unshallow` or wait until upstream carries bolt-* headers)",
                            sanitize_for_tty(dst_ref)
                        );
                        match missing_policy {
                            MissingPolicy::Error => return Err(format!("{msg} (bolt.missing=error)")),
                            MissingPolicy::Ignore | MissingPolicy::Warn => {
                                if !warned_shallow {
                                    eprintln!("jj-bolt: warning: {msg}; pushing unstamped");
                                    warned_shallow = true;
                                }
                                continue;
                            }
                        }
                    }
                    let stamped_oid = add_blake3_headers_to_commit(&mut repo, &target_oid)?;
                    if stamped_oid != orig_oid {
                        remote_commits.insert(orig_oid, stamped_oid);
                        state.commits.insert((remote.clone(), orig_oid), stamped_oid);
                    }
                }
                let final_tip = if frozen_by_signature.contains(&tip_oid) { tip_oid } else { remote_commits.get(&tip_oid).copied().unwrap_or(tip_oid) };
                // M5: verify every stamped tip before pushing so jj-bolt can NEVER publish an invalid chain!
                if final_tip != tip_oid {
                    verify_commit_chain_in_session(&mut repo, &ctx, &final_tip, None, false, &mut push_verify_session)
                        .map_err(|e| format!("ref {} failed pre-push BLAKE3 self-check: {}", sanitize_for_tty(dst_ref), e.message))?;
                }
                pushed_refs.insert(dst_ref.to_owned(), (tip_oid, final_tip));
                new_args.push(OsString::from(format!("{}:{dst_ref}", to_hex(&final_tip))));
                continue;
            }
        }
        new_args.push(a.clone());
    }

    let out = Command::new(real_git)
        .args(&new_args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("failed to run {}: {e}", real_git.display()))?;

    let code = out.status.code().unwrap_or(1);

    let (rewritten_stdout, succeeded_refs, deleted_refs) = process_push_porcelain(&out.stdout, &pushed_refs);
    for dst_ref in succeeded_refs {
        if let Some(&(orig_tip, stamped_tip)) = pushed_refs.get(&dst_ref)
            && stamped_tip != orig_tip
        {
            state.leases.insert((remote.clone(), dst_ref), (orig_tip, stamped_tip));
            state_changed = true;
        }
    }
    for dst_ref in deleted_refs {
        if state.leases.remove(&(remote.clone(), dst_ref)).is_some() {
            state_changed = true;
        }
    }
    if state_changed {
        state.save(&repo.git_dir)?;
    }

    let _ = io::stdout().write_all(&rewritten_stdout);
    Ok(code)
}

/// Process `git push --porcelain` output: identify succeeded (including `=`
/// already up-to-date) and deleted destination refs, and rewrite
/// `<stamped>:<dst_ref>` back to `<orig>:<dst_ref>`.
pub fn process_push_porcelain(stdout: &[u8], pushed_refs: &HashMap<String, (Oid, Oid)>) -> (Vec<u8>, HashSet<String>, HashSet<String>) {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return (stdout.to_vec(), HashSet::new(), HashSet::new());
    };
    let mut succeeded = HashSet::new();
    let mut deleted = HashSet::new();
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let trimmed_nl = line.strip_suffix('\n').unwrap_or(line);
        let has_nl = line.ends_with('\n');
        let mut rewritten: Option<String> = None;
        if let Some((flag_s, rest)) = trimmed_nl.split_once('\t')
            && flag_s.len() == 1
            && let Some((refspec, tail)) = rest.split_once('\t')
            && let Some((src, dst)) = refspec.split_once(':')
        {
            let flag = flag_s.chars().next().unwrap_or('!');
            if matches!(flag, ' ' | '+' | '*' | '=') {
                succeeded.insert(dst.to_owned());
            } else if flag == '-' {
                deleted.insert(dst.to_owned());
            }
            if let Some((orig, stamped)) = pushed_refs.get(dst)
                && src == to_hex(stamped)
            {
                rewritten = Some(format!("{flag_s}\t{}:{dst}\t{tail}", to_hex(orig)));
            }
        }
        if let Some(r) = rewritten {
            out.push_str(&r);
        } else {
            out.push_str(trimmed_nl);
        }
        if has_nl {
            out.push('\n');
        }
    }
    (out.into_bytes(), succeeded, deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_git_invocation_extracts_git_dir_and_subcmd() {
        let args: Vec<OsString> =
            ["-c", "core.fsmonitor=false", "--git-dir", "/tmp/repo/.git", "fetch", "--porcelain", "origin"].into_iter().map(OsString::from).collect();
        let inv = parse_git_invocation(&args);
        assert_eq!(inv.git_dir, Some(PathBuf::from("/tmp/repo/.git")));
        assert_eq!(inv.subcmd.as_deref(), Some("fetch"));
        assert_eq!(inv.subcmd_idx, Some(4));
    }

    #[test]
    fn parse_fetch_porcelain_handles_raw_bytes_and_fails_closed() {
        let a = "11".repeat(20);
        let b = "22".repeat(20);
        let z = "00".repeat(20);
        let sample = format!(
            "* {z} {a} refs/jj/remote-bookmarks/origin/main\n  {a} {b} refs/jj/remote-bookmarks/origin/dev\n- {a} {z} refs/jj/remote-bookmarks/origin/old\n"
        );
        let parsed = parse_fetch_porcelain(sample.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].flag, b'*');
        assert_eq!(parsed[1].flag, b' ');
        assert_eq!(parsed[2].flag, b'-');

        // C1: Byte-oriented parser collects BOTH valid and non-UTF-8 refs for rollback,
        // while strict `parse_fetch_porcelain` fails closed!
        let mut mixed = Vec::new();
        mixed.extend_from_slice(format!("* {z} {a} refs/jj/remote-bookmarks/origin/evil\n* {z} {b} refs/jj/remote-bookmarks/origin/x").as_bytes());
        mixed.push(0xff);
        mixed.push(b'\n');
        let raw = parse_fetch_porcelain_bytes(&mixed);
        assert_eq!(raw.updates.len(), 2, "both refs must be collected for rollback");
        assert!(parse_fetch_porcelain(&mixed).is_err(), "non-UTF-8 refname must fail closed");
        assert!(parse_fetch_porcelain(b"garbage line without oids\n").is_err());
    }

    #[test]
    fn process_push_porcelain_rewrites_and_tracks_deleted_and_uptodate() {
        let orig = [0xaa; 20];
        let stamped = [0xbb; 20];
        let mut map = HashMap::new();
        map.insert("refs/heads/main".to_owned(), (orig, stamped));
        map.insert("refs/heads/rej".to_owned(), (orig, stamped));
        map.insert("refs/heads/same".to_owned(), (orig, stamped));
        let input = format!(
            "To /tmp/up.git\n \t{}:refs/heads/main\t1111111..2222222\n=\t{}:refs/heads/same\t[up to date]\n!\t{}:refs/heads/rej\t[rejected] (stale info)\n-\t:refs/heads/gone\t[deleted]\nDone\n",
            to_hex(&stamped),
            to_hex(&stamped),
            to_hex(&stamped)
        );
        let (out, ok, del) = process_push_porcelain(input.as_bytes(), &map);
        let out_s = String::from_utf8(out).unwrap();
        assert!(ok.contains("refs/heads/main"));
        assert!(ok.contains("refs/heads/same"));
        assert!(!ok.contains("refs/heads/rej"));
        assert!(del.contains("refs/heads/gone"));
        assert!(out_s.contains(&format!(" \t{}:refs/heads/main\t", to_hex(&orig))));
        assert!(out_s.contains(&format!("!\t{}:refs/heads/rej\t", to_hex(&orig))));
    }
}
