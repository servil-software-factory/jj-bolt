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
use git_bolt::canonical::{B3Digest, ContextKeys, has_gpgsig_header, sanitize_for_tty, split_header_body};
use git_bolt::chain::{
    ChainErrorKind, CommitClassOid, VerifySession, add_blake3_headers_to_commit_oid, parse_commit_oid, peel_to_commit_oid, verify_commit_chain_in_session_oid,
};
use git_bolt::git::{GitOid, GitRepo, ObjKind, ObjectFormat};
use git_bolt::hex::extract_blake3_pin_from_refname;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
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
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "ignore" => Ok(Self::Ignore),
            "warn" => Ok(Self::Warn),
            "error" => Ok(Self::Error),
            other => Err(format!("invalid bolt.missing value {other:?}; expected ignore, warn, or error")),
        }
    }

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
    MissingPolicy::parse(&raw)
}

/// Enforce `bolt.missing` for an unpinned ref whose tip carries no BLAKE3 headers.
/// Returns `Ok(Some(warning))` under `Warn`, `Ok(None)` under `Ignore`, or `Err` under `Error`.
pub(crate) fn enforce_missing_policy(policy: MissingPolicy, refname: &str) -> Result<Option<String>, String> {
    match policy {
        MissingPolicy::Ignore => Ok(None),
        MissingPolicy::Warn => Ok(Some(format!("ref {} has no BLAKE3 bolt headers", sanitize_for_tty(refname)))),
        MissingPolicy::Error => Err(format!("ref {} has no BLAKE3 bolt headers (bolt.missing=error)", sanitize_for_tty(refname))),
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
pub(crate) struct GitInvocation {
    pub git_dir: Option<PathBuf>,
    pub chdir: Option<PathBuf>,
    pub subcmd: Option<(usize, OsString)>,
}

/// Parse Git's top-level options before the subcommand.
pub(crate) fn parse_git_invocation(args: &[OsString]) -> GitInvocation {
    let mut git_dir: Option<PathBuf> = None;
    let mut chdir: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < args.len() {
        let s = args[i].as_os_str();
        if s == OsStr::new("--") {
            return GitInvocation { git_dir, chdir, subcmd: None };
        }
        if !s.as_bytes().starts_with(b"-") {
            return GitInvocation { git_dir, chdir, subcmd: Some((i, s.to_os_string())) };
        }
        if s == OsStr::new("--git-dir") {
            if let Some(v) = args.get(i + 1) {
                git_dir = Some(PathBuf::from(v));
                i += 2;
                continue;
            }
        } else if s == OsStr::new("-C") {
            if let Some(v) = args.get(i + 1) {
                let p = PathBuf::from(v);
                chdir = Some(match chdir {
                    Some(prev) if p.is_relative() => prev.join(p),
                    _ => p,
                });
                i += 2;
                continue;
            }
        } else if matches!(s.to_str(), Some("-c" | "--work-tree" | "--namespace" | "--super-prefix" | "--config-env" | "--attr-source")) {
            i += 2;
            continue;
        } else if let Some(v) = s.as_bytes().strip_prefix(b"--git-dir=") {
            git_dir = Some(PathBuf::from(OsString::from_vec(v.to_vec())));
        }
        i += 1;
    }
    GitInvocation { git_dir, chdir, subcmd: None }
}

/// One byte-oriented parsed line from `git fetch --porcelain`.
/// Keeping `dst_ref` as raw bytes allows complete rollback even when a malicious
/// remote advertises a non-UTF-8 refname alongside a forged branch (C1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchPorcelainUpdate {
    pub flag: u8,
    pub old_oid: GitOid,
    pub new_oid: GitOid,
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
pub(crate) struct FetchPorcelainParse {
    pub updates: Vec<FetchPorcelainUpdate>,
    pub first_error: Option<String>,
}

impl FetchPorcelainParse {
    /// Fail closed on any malformed line or non-UTF-8 destination refname.
    pub(crate) fn check_strict(&self) -> Result<(), String> {
        if let Some(err) = &self.first_error {
            return Err(err.clone());
        }
        for u in &self.updates {
            let _ = u.dst_ref_str()?;
        }
        Ok(())
    }
}

/// Parse one Git object ID token, accepting both SHA-1 (40 hex) and SHA-256 (64 hex) widths.
fn parse_oid_token(token: &[u8]) -> Option<GitOid> {
    let s = std::str::from_utf8(token).ok()?;
    let fmt = match token.len() {
        40 => ObjectFormat::Sha1,
        64 => ObjectFormat::Sha256,
        _ => return None,
    };
    GitOid::from_hex(s, fmt).ok()
}

fn parse_fetch_porcelain_line(line: &[u8], line_no: usize) -> Result<FetchPorcelainUpdate, String> {
    // Minimum SHA-1 line: "<flag> <40> <40> <1+>" = 85 bytes. SHA-256 lines are longer.
    if line.len() < 85 || line[1] != b' ' {
        return Err(format!("malformed fetch porcelain line {line_no}"));
    }
    let old_start = 2usize;
    let old_end =
        line[old_start..].iter().position(|&b| b == b' ').map(|p| old_start + p).ok_or_else(|| format!("malformed fetch porcelain line {line_no}"))?;
    let new_start = old_end + 1;
    let new_end =
        line[new_start..].iter().position(|&b| b == b' ').map(|p| new_start + p).ok_or_else(|| format!("malformed fetch porcelain line {line_no}"))?;
    let flag = line[0];
    let old_res = parse_oid_token(&line[old_start..old_end]);
    let new_res = parse_oid_token(&line[new_start..new_end]);
    let dst_ref = &line[new_end + 1..];
    match (old_res, new_res) {
        (Some(old_oid), Some(new_oid)) if old_oid.format() == new_oid.format() && !dst_ref.is_empty() => {
            Ok(FetchPorcelainUpdate { flag, old_oid, new_oid, dst_ref: dst_ref.to_vec() })
        }
        _ => Err(format!("malformed OIDs on fetch porcelain line {line_no}")),
    }
}

/// Parse `git fetch --porcelain` lines (`<flag> <old> <new> <refname>`) as raw
/// bytes so non-UTF-8 refnames never abort collection of mutated refs needed
/// for rollback. OID width follows the repository's object format (SHA-1 or SHA-256).
pub(crate) fn parse_fetch_porcelain_bytes(stdout: &[u8]) -> FetchPorcelainParse {
    let mut updates = Vec::new();
    let mut first_error: Option<String> = None;

    for (idx, raw_line) in stdout.split(|&b| b == b'\n').enumerate() {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        match parse_fetch_porcelain_line(line, idx + 1) {
            Ok(u) => updates.push(u),
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }

    FetchPorcelainParse { updates, first_error }
}

/// Strictly parse `git fetch --porcelain` lines, failing closed on any malformed
/// or non-UTF-8 line.
#[cfg(test)]
pub(crate) fn parse_fetch_porcelain(stdout: &[u8]) -> Result<Vec<FetchPorcelainUpdate>, String> {
    let parsed = parse_fetch_porcelain_bytes(stdout);
    parsed.check_strict()?;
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
    match &inv.subcmd {
        Some((_, s)) if s == OsStr::new("fetch") => match handle_fetch(&real_git, args, &inv) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("jj-bolt: error: {e}");
                1
            }
        },
        Some((sub_idx, s)) if s == OsStr::new("push") => match handle_push(&real_git, args, &inv, *sub_idx) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("jj-bolt: error: {e}");
                1
            }
        },
        _ => targeted_passthrough(&real_git, &inv, args),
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

fn targeted_passthrough(real_git: &Path, inv: &GitInvocation, args: &[OsString]) -> i32 {
    match git_cmd_for_inv(real_git, inv).args(args).status() {
        Ok(st) => st.code().unwrap_or(1),
        Err(e) => {
            eprintln!("jj-bolt-git: failed to run {}: {e}", real_git.display());
            1
        }
    }
}

impl GitInvocation {
    fn joined_git_dir(&self) -> Option<PathBuf> {
        let gd = self.git_dir.as_ref()?;
        Some(if gd.is_relative() {
            match &self.chdir {
                Some(c) => c.join(gd),
                None => gd.clone(),
            }
        } else {
            gd.clone()
        })
    }
}

fn resolve_target_dir(inv: &GitInvocation) -> Option<PathBuf> {
    if let Some(gd) = inv.joined_git_dir() {
        return Some(gd);
    }
    if let Some(env_gd) = env::var_os("GIT_DIR")
        && !env_gd.is_empty()
    {
        return Some(PathBuf::from(env_gd));
    }
    inv.chdir.clone()
}

/// Construct a Git subprocess with repository/object-store environment
/// overrides removed. Intended repository selection is re-added explicitly
/// by the caller (`git_cmd_for_inv`, `resolve_git_dir_abs`, rollback, etc.).
fn scrubbed_git_cmd(real_git: &Path) -> Command {
    let mut cmd = Command::new(real_git);
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_INDEX_FILE"] {
        cmd.env_remove(var);
    }
    cmd.arg("--no-replace-objects").env("GIT_NO_REPLACE_OBJECTS", "1").env("GIT_NO_LAZY_FETCH", "1");
    cmd
}

/// Build a `git` command targeting the same repository as `inv`, using `--git-dir`
/// whenever `--git-dir` (or `GIT_DIR`) was supplied so `safe.bareRepository=explicit`
/// never fails repository discovery on non-colocated `jj` stores (H1).
fn git_cmd_for_inv(real_git: &Path, inv: &GitInvocation) -> Command {
    let mut cmd = scrubbed_git_cmd(real_git);
    if let Some(resolved) = inv.joined_git_dir() {
        cmd.arg("--git-dir").arg(resolved);
    } else {
        if let Some(c) = &inv.chdir {
            cmd.arg("-C").arg(c);
        }
        if let Some(env_gd) = env::var_os("GIT_DIR")
            && !env_gd.is_empty()
        {
            cmd.arg("--git-dir").arg(env_gd);
        }
    }
    cmd
}

fn resolve_git_dir_abs(real_git: &Path, inv: &GitInvocation) -> Option<PathBuf> {
    let target_dir = resolve_target_dir(inv);
    match git_cmd_for_inv(real_git, inv).args(["rev-parse", "--path-format=absolute", "--git-dir"]).output() {
        Ok(o) if o.status.success() => {
            let mut s = o.stdout.as_slice();
            while matches!(s.last(), Some(b'\n' | b'\r')) {
                s = &s[..s.len() - 1];
            }
            if s.is_empty() { target_dir } else { Some(PathBuf::from(OsStr::from_bytes(s))) }
        }
        _ => target_dir,
    }
}

/// Verify fetched refs on `jj git fetch` / `jj git clone`; roll back ALL ref
/// mutations (including prunes, non-UTF-8 refnames, and partial fetches) on ANY error.
fn handle_fetch(real_git: &Path, args: &[OsString], inv: &GitInvocation) -> Result<i32, String> {
    let has_porcelain = args.iter().any(|a| a == "--porcelain");
    // NOTE (L2): on `git fetch`, `-n` means `--no-tags`, NOT `--dry-run`!
    let has_dry_run = args.iter().any(|a| a == "--dry-run");
    if !has_porcelain || has_dry_run {
        return Ok(targeted_passthrough(real_git, inv, args));
    }

    let git_dir_abs = resolve_git_dir_abs(real_git, inv).ok_or_else(|| "could not resolve target Git directory for fetch rollback".to_string())?;

    let out = git_cmd_for_inv(real_git, inv)
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("failed to run {}: {e}", real_git.display()))?;

    let code = out.status.code().unwrap_or(1);
    let parsed = parse_fetch_porcelain_bytes(&out.stdout);
    let mutated_refs: Vec<&FetchPorcelainUpdate> = parsed.updates.iter().filter(|u| is_mutated_fetch_line(u)).collect();
    let rollback = || {
        if !mutated_refs.is_empty() {
            rollback_fetched_refs(real_git, &git_dir_abs, &mutated_refs);
        }
    };

    // C1: Even if `git fetch` failed partially (exit != 0), roll back EVERY ref it wrote!
    if !out.status.success() {
        rollback();
        return Ok(code);
    }

    // Single fail-closed validation/verification block: ANY parse, UTF-8, setup, or BLAKE3
    // error triggers `rollback()` so no early exit can ever leave unverified refs behind.
    let mut warnings: Vec<String> = Vec::new();
    let check_res: Result<(), String> = (|| {
        parsed.check_strict()?;
        let verify_targets: Vec<&FetchPorcelainUpdate> =
            parsed.updates.iter().filter(|u| matches!(u.flag, b' ' | b'+' | b'*' | b't') && !u.new_oid.is_zero()).collect();
        if verify_targets.is_empty() {
            return Ok(());
        }
        let mut repo = GitRepo::open(Some(&git_dir_abs))?;
        if let Some(bad) = parsed.updates.iter().find(|u| u.old_oid.format() != repo.object_format || u.new_oid.format() != repo.object_format) {
            return Err(format!(
                "git fetch --porcelain OID format for {} does not match repository object format {}",
                bad.dst_ref_lossy_sanitized(),
                repo.object_format.as_str()
            ));
        }
        let ctx = ContextKeys::new();
        let missing_policy = load_missing_policy(&repo)?;
        let mut session = VerifySession::new(true);
        for u in &verify_targets {
            verify_fetched_ref(&mut repo, &ctx, u, &missing_policy, &mut warnings, &mut session)?;
        }
        Ok(())
    })();

    if let Err(err_msg) = check_res {
        rollback();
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

/// Peel `oid` to a commit and verify its BLAKE3 chain against `pin` in `session`.
/// Returns `Ok(None)` for an unpinned non-commit target, or `Ok(Some(tip_carries_lines))`.
pub(crate) fn verify_ref_tip(
    repo: &mut GitRepo,
    ctx: &ContextKeys,
    session: &mut VerifySession,
    refname: &str,
    oid: &GitOid,
    pin: Option<&B3Digest>,
) -> Result<Option<bool>, String> {
    let commit_oid = match peel_to_commit_oid(repo, oid) {
        Ok(c) => c,
        Err(e) if e.kind == ChainErrorKind::NotACommit => {
            if pin.is_some() {
                return Err(format!("ref {} pins a BLAKE3 commit digest but target is not a commit", sanitize_for_tty(refname)));
            }
            return Ok(None);
        }
        Err(e) => return Err(format!("ref {}: {}", sanitize_for_tty(refname), e.message)),
    };
    let rep = verify_commit_chain_in_session_oid(repo, ctx, &commit_oid, pin, false, session)
        .map_err(|e| format!("ref {}: {}", sanitize_for_tty(refname), e.message))?;
    Ok(Some(rep.tip_carries_lines))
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
    let Some(carries) = verify_ref_tip(repo, ctx, session, dst_ref, &u.new_oid, pin.as_ref())? else {
        return Ok(());
    };
    if !carries
        && pin.is_none()
        && let Some(warning) = enforce_missing_policy(*missing_policy, dst_ref)?
    {
        warnings.push(warning);
    }
    Ok(())
}

/// Roll back every mutated/pruned ref (including raw non-UTF-8 refnames on Unix!)
/// from an aborted fetch, checking each exit status and emitting an explicit
/// diagnostic on stderr if any rollback fails.
fn rollback_fetched_refs(real_git: &Path, git_dir: &Path, mutated: &[&FetchPorcelainUpdate]) {
    for u in mutated {
        let dst_os = OsStr::from_bytes(&u.dst_ref);
        let mut cmd = scrubbed_git_cmd(real_git);
        cmd.arg("--git-dir").arg(git_dir);
        if u.old_oid.is_zero() {
            // Newly created ref: delete it if still pointing at `new_oid`.
            cmd.arg("update-ref").arg("-d").arg(dst_os).arg(u.new_oid.to_hex());
        } else if u.new_oid.is_zero() {
            // Pruned ref (`flag == b'-'`): restore it to `old_oid`.
            cmd.arg("update-ref").arg(dst_os).arg(u.old_oid.to_hex());
        } else {
            // Updated ref: restore from `new_oid` back to `old_oid`.
            cmd.arg("update-ref").arg(dst_os).arg(u.old_oid.to_hex()).arg(u.new_oid.to_hex());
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
fn reparent_raw_commit(raw: &[u8], commits_map: &BTreeMap<GitOid, GitOid>, fmt: ObjectFormat) -> Option<Vec<u8>> {
    let (header_bytes, body_opt) = split_header_body(raw);
    let mut changed = false;
    let mut out = Vec::with_capacity(raw.len());
    for (idx, line) in header_bytes.split(|&b| b == b'\n').enumerate() {
        if idx > 0 {
            out.push(b'\n');
        }
        if let Some(hex_bytes) = line.strip_prefix(b"parent ")
            && let Ok(hex_str) = std::str::from_utf8(hex_bytes)
            && let Ok(p_oid) = GitOid::from_hex(hex_str, fmt)
            && let Some(mapped) = commits_map.get(&p_oid)
        {
            out.extend_from_slice(b"parent ");
            out.extend_from_slice(mapped.to_hex().as_bytes());
            changed = true;
        } else {
            out.extend_from_slice(line);
        }
    }
    if !changed {
        return None;
    }
    if let Some(body) = body_opt {
        out.extend_from_slice(b"\n\n");
        out.extend_from_slice(body);
    }
    Some(out)
}

/// Parse `[+]<git-oid>:<refs/...>` refspec token using the repository's object
/// format, preserving Git's optional force-update `+` prefix.
fn parse_oid_refspec(s: &str, fmt: ObjectFormat) -> Option<(bool, GitOid, &str)> {
    let (force, refspec) = match s.strip_prefix('+') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let (lhs, rhs) = refspec.split_once(':')?;
    if !rhs.starts_with("refs/") {
        return None;
    }
    let oid = GitOid::from_hex(lhs, fmt).ok()?;
    if oid.is_zero() {
        return None;
    }
    Some((force, oid, rhs))
}

/// Parse `--force-with-lease=<dst_ref>:<git-oid>` token using the repository's object format.
fn parse_lease_arg(s: &str, fmt: ObjectFormat) -> Option<(&str, GitOid)> {
    let rest = s.strip_prefix("--force-with-lease=")?;
    let (dst_ref, hex_oid) = rest.split_once(':')?;
    let oid = GitOid::from_hex(hex_oid, fmt).ok()?;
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
fn list_unpushed_commits(real_git: &Path, git_dir: &Path, remote: &str, tip: &GitOid, extra_excludes: &[GitOid]) -> Result<Vec<GitOid>, String> {
    let mut cmd = scrubbed_git_cmd(real_git);
    cmd.arg("--git-dir").arg(git_dir).args([
        "rev-list",
        "--reverse",
        "--topo-order",
        &tip.to_hex(),
        "--not",
        &format!("--glob=refs/remotes/{remote}/*"),
        &format!("--glob=refs/jj/remote-bookmarks/{remote}/*"),
        &format!("--glob=refs/jj/remote-tags/{remote}/*"),
    ]);
    for ex in extra_excludes {
        if !ex.is_zero() {
            cmd.arg(ex.to_hex());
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
        commits.push(GitOid::from_hex(s, tip.format())?);
    }
    Ok(commits)
}

/// Load `.git/shallow` graft OIDs using `repo.object_format` (both SHA-1 and SHA-256).
fn load_shallow_oids(repo: &GitRepo) -> Result<HashSet<GitOid>, String> {
    let path = repo.common_dir.join("shallow");
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let mut out = HashSet::new();
    for line in raw.lines() {
        let s = line.trim();
        if !s.is_empty() {
            out.insert(GitOid::from_hex(s, repo.object_format).map_err(|e| format!("malformed entry in {}: {e}", path.display()))?);
        }
    }
    Ok(out)
}

/// Return `true` iff `start_oid` or any reachable plain (non-bolt-carrying)
/// ancestor sits at a `.git/shallow` boundary whose parent object is missing
/// from this shallow clone (M2). Canonical BLAKE3 commit digests cannot be
/// computed past a truncated plain ancestor without fabricating incompatible
/// digests.
fn has_plain_shallow_boundary(repo: &mut GitRepo, shallow: &HashSet<GitOid>, start_oid: &GitOid) -> Result<bool, String> {
    if shallow.is_empty() {
        return Ok(false);
    }
    let mut stack = vec![*start_oid];
    let mut seen = HashSet::new();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let (kind, raw) = repo.read_object_oid(&oid).map_err(|e| e.message)?;
        if kind != ObjKind::Commit {
            continue;
        }
        let parsed = parse_commit_oid(raw, repo.object_format).map_err(|e| e.message)?;
        // Carrying commits already embed their canonical `bolt-tree` + `bolt-parent`
        // digests, so `compute_commit_digest_oid` stops here without reading parents.
        if matches!(parsed.class, CommitClassOid::Carrying { .. }) {
            continue;
        }
        if shallow.contains(&oid) {
            for p in &parsed.parents {
                if repo.object_info_oid(p).is_err() {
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

/// Final pre-publish check for a pushed tip. Already-carrying commits that did
/// not need rewriting must still be verified: their headers may be forged or
/// stale even though they are syntactically parseable. Plain and unsupported
/// (non-BLAKE3 companion algorithm) commits remain governed by `bolt.missing`.
fn verify_final_tip_before_push(repo: &mut GitRepo, ctx: &ContextKeys, session: &mut VerifySession, tip: &GitOid, dst_ref: &str) -> Result<(), String> {
    let (kind, raw) = repo.read_object_oid(tip).map_err(|e| e.message)?;
    if kind != ObjKind::Commit {
        return Ok(());
    }
    let parsed =
        parse_commit_oid(raw, repo.object_format).map_err(|e| format!("ref {} failed pre-push BLAKE3 self-check: {}", sanitize_for_tty(dst_ref), e.message))?;
    match parsed.class {
        CommitClassOid::Carrying { .. } => {
            verify_commit_chain_in_session_oid(repo, ctx, tip, None, false, session)
                .map_err(|e| format!("ref {} failed pre-push BLAKE3 self-check: {}", sanitize_for_tty(dst_ref), e.message))?;
        }
        CommitClassOid::Stale => {
            return Err(format!("ref {} still has stale BLAKE3 headers after stamping", sanitize_for_tty(dst_ref)));
        }
        CommitClassOid::Plain | CommitClassOid::Unsupported => {}
    }
    Ok(())
}

struct PushRefspec {
    arg_idx: usize,
    force: bool,
    tip_oid: GitOid,
    dst_ref: String,
    chain: Vec<GitOid>,
}

/// Stamp unsigned unpushed commits on `jj git push`, verify every stamped or
/// already-carrying tip before uploading, and translate `--force-with-lease`
/// (including deletions).
fn handle_push(real_git: &Path, args: &[OsString], inv: &GitInvocation, sub_idx: usize) -> Result<i32, String> {
    let push_args = &args[sub_idx + 1..];
    if push_args.iter().any(|a| a == "--dry-run" || a == "-n") {
        return Ok(targeted_passthrough(real_git, inv, args));
    }
    if push_args.iter().any(|a| a.to_str().is_none()) {
        return Err("non-UTF-8 push arguments are not supported; refusing to bypass BLAKE3 protection".into());
    }

    let git_dir_abs = resolve_git_dir_abs(real_git, inv);
    let mut repo = GitRepo::open(git_dir_abs.as_deref())?;
    let ctx = ContextKeys::new();
    let missing_policy = load_missing_policy(&repo)?;
    let remote = extract_push_remote(push_args).unwrap_or_else(|| "origin".to_owned());

    let mut leases_by_ref: HashMap<String, GitOid> = HashMap::new();
    let mut lease_args: Vec<(usize, String, GitOid)> = Vec::new();
    let mut refspecs: Vec<PushRefspec> = Vec::new();
    for (idx, a) in push_args.iter().enumerate() {
        if let Some(s) = a.to_str() {
            if let Some((dst_ref, oid)) = parse_lease_arg(s, repo.object_format) {
                leases_by_ref.insert(dst_ref.to_owned(), oid);
                lease_args.push((idx, dst_ref.to_owned(), oid));
            } else if let Some((force, tip_oid, dst_ref)) = parse_oid_refspec(s, repo.object_format) {
                refspecs.push(PushRefspec { arg_idx: idx, force, tip_oid, dst_ref: dst_ref.to_owned(), chain: Vec::new() });
            }
        }
    }
    if refspecs.is_empty() && leases_by_ref.is_empty() {
        return Ok(targeted_passthrough(real_git, inv, args));
    }

    // L4: Serialize load -> stamp -> push -> save across concurrent pushes.
    let _state_lock = BoltStateLock::acquire(&repo.git_dir)?;
    let mut state = BoltState::load_for_format(&repo.git_dir, repo.object_format)?;

    // Prune any cached stamped objects that were garbage-collected (L4).
    let stale_keys: Vec<(String, GitOid)> =
        state.commits.iter().filter(|&(_, stamped)| repo.object_info_oid(stamped).is_err()).map(|(k, _)| k.clone()).collect();
    let mut state_changed = !stale_keys.is_empty();
    for k in stale_keys {
        state.commits.remove(&k);
    }

    // Pre-scan every refspec's unpushed chain for this remote so we can:
    // 1. Freeze signed commits AND all of their unpushed ancestors (M4), preventing
    //    duplicate publication or signature invalidation across multi-bookmark pushes.
    // 2. Scope reparenting strictly to commits unpushed to `remote` or previously
    //    stamped for `remote` (M3), never replacing plain history already on `remote`.
    let mut unpushed_union: HashSet<GitOid> = HashSet::new();
    for spec in &mut refspecs {
        let mut excludes = Vec::new();
        if let Some(l_oid) = leases_by_ref.get(&spec.dst_ref) {
            if repo.object_info_oid(l_oid).is_ok() {
                excludes.push(*l_oid);
            }
            if let Some(mapped) = state.translate_lease(&remote, &spec.dst_ref, l_oid)
                && repo.object_info_oid(&mapped).is_ok()
            {
                excludes.push(mapped);
            }
        }
        let chain = list_unpushed_commits(real_git, &repo.git_dir, &remote, &spec.tip_oid, &excludes)?;
        unpushed_union.extend(chain.iter().copied());
        spec.chain = chain;
    }

    // M4: Build parent links within `unpushed_union` and freeze every signed commit
    // plus all of its unpushed ancestors.
    let mut unpushed_parents: HashMap<GitOid, Vec<GitOid>> = HashMap::new();
    let mut frozen_by_signature: HashSet<GitOid> = HashSet::new();
    let mut sig_stack: Vec<GitOid> = Vec::new();
    for &oid in &unpushed_union {
        let (kind, raw) = repo.read_object_oid(&oid).map_err(|e| e.message)?;
        if kind != ObjKind::Commit {
            continue;
        }
        let is_signed = has_gpgsig_header(&raw);
        let parsed = parse_commit_oid(raw, repo.object_format).map_err(|e| e.message)?;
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
    let mut remote_commits: BTreeMap<GitOid, GitOid> =
        state.commits_for_remote(&remote).into_iter().filter(|(orig, _)| !frozen_by_signature.contains(orig)).collect();

    let shallow_oids = load_shallow_oids(&repo)?;
    let mut push_verify_session = VerifySession::new(true);
    let mut pushed_refs: HashMap<String, (GitOid, GitOid)> = HashMap::new();
    let mut warned_shallow = false;
    let mut new_args: Vec<OsString> = args.to_vec();

    for (arg_idx, dst_ref, lease_oid) in lease_args {
        if let Some(mapped_lease) = state.translate_lease(&remote, &dst_ref, &lease_oid) {
            new_args[sub_idx + 1 + arg_idx] = OsString::from(format!("--force-with-lease={dst_ref}:{}", mapped_lease.to_hex()));
        }
    }

    for spec in refspecs {
        for orig_oid in spec.chain {
            if frozen_by_signature.contains(&orig_oid) {
                continue;
            }
            if let Some(&cached) = remote_commits.get(&orig_oid)
                && repo.object_info_oid(&cached).is_ok()
            {
                continue;
            }
            let (kind, raw) = repo.read_object_oid(&orig_oid).map_err(|e| e.message)?;
            if kind != ObjKind::Commit {
                continue;
            }
            let parsed = parse_commit_oid(raw.clone(), repo.object_format).map_err(|e| e.message)?;
            let reparented = reparent_raw_commit(&raw, &remote_commits, repo.object_format);
            // If already carrying and no parent changed, leave as-is (verified below).
            // If reparented, canonical b3_commit strips bolt-* headers so bolt-parent digests stay valid.
            if matches!(parsed.class, CommitClassOid::Carrying { .. }) && reparented.is_none() {
                continue;
            }
            let target_oid = if let Some(rep_bytes) = reparented { repo.hash_object_write_oid(ObjKind::Commit, &rep_bytes)? } else { orig_oid };
            // M2: Check for a `.git/shallow` truncation over plain (pre-bolt) history
            // before calling `add_blake3_headers_to_commit_oid`.
            if has_plain_shallow_boundary(&mut repo, &shallow_oids, &target_oid)? {
                let msg = format!(
                    "cannot compute canonical BLAKE3 parent commitment for ref {} past .git/shallow boundary on plain (pre-bolt) history (run `git fetch --unshallow` or wait until upstream carries bolt-* headers)",
                    sanitize_for_tty(&spec.dst_ref)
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
            let stamped_oid = add_blake3_headers_to_commit_oid(&mut repo, &target_oid)?;
            if stamped_oid != orig_oid {
                remote_commits.insert(orig_oid, stamped_oid);
                state.commits.insert((remote.clone(), orig_oid), stamped_oid);
            }
        }
        // Frozen commits were filtered out of `remote_commits` above and skipped in the stamping loop.
        let final_tip = remote_commits.get(&spec.tip_oid).copied().unwrap_or(spec.tip_oid);
        // M5: verify every stamped or already-carrying tip before pushing so
        // jj-bolt can NEVER publish an invalid chain (including signed commits
        // and already-carrying commits that need no rewrite).
        verify_final_tip_before_push(&mut repo, &ctx, &mut push_verify_session, &final_tip, &spec.dst_ref)?;
        let force_prefix = if spec.force { "+" } else { "" };
        new_args[sub_idx + 1 + spec.arg_idx] = OsString::from(format!("{force_prefix}{}:{}", final_tip.to_hex(), spec.dst_ref));
        pushed_refs.insert(spec.dst_ref, (spec.tip_oid, final_tip));
    }

    let out = git_cmd_for_inv(real_git, inv)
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
pub(crate) fn process_push_porcelain(stdout: &[u8], pushed_refs: &HashMap<String, (GitOid, GitOid)>) -> (Vec<u8>, HashSet<String>, HashSet<String>) {
    let Ok(text) = std::str::from_utf8(stdout) else {
        return (stdout.to_vec(), HashSet::new(), HashSet::new());
    };
    let mut succeeded = HashSet::new();
    let mut deleted = HashSet::new();
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if let Some((flag_s, rest)) = line.split_once('\t')
            && flag_s.len() == 1
            && let Some((refspec, tail)) = rest.split_once('\t')
            && let Some((src, dst)) = refspec.split_once(':')
        {
            match flag_s.as_bytes()[0] {
                b' ' | b'+' | b'*' | b'=' => {
                    succeeded.insert(dst.to_owned());
                }
                b'-' => {
                    deleted.insert(dst.to_owned());
                }
                _ => {}
            }
            if let Some((orig, stamped)) = pushed_refs.get(dst)
                && src == stamped.to_hex()
            {
                out.push_str(&format!("{flag_s}\t{}:{dst}\t{tail}", orig.to_hex()));
                continue;
            }
        }
        out.push_str(line);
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
        assert_eq!(inv.subcmd, Some((4, OsString::from("fetch"))));

        // Non-UTF-8 Unix paths before the subcommand must not disable fetch/push interception.
        let non_utf8 = OsString::from_vec(b"/tmp/repo-\xff/.git".to_vec());
        let args2 = vec![OsString::from("--git-dir"), non_utf8.clone(), OsString::from("push"), OsString::from("origin")];
        let inv2 = parse_git_invocation(&args2);
        assert_eq!(inv2.git_dir, Some(PathBuf::from(&non_utf8)));
        assert_eq!(inv2.subcmd, Some((2, OsString::from("push"))));
    }

    #[test]
    fn parse_oid_refspec_preserves_force_prefix() {
        let hex = "aa".repeat(20);
        let forced = format!("+{hex}:refs/heads/main");
        let (force, oid, dst) = parse_oid_refspec(&forced, ObjectFormat::Sha1).unwrap();
        assert!(force);
        assert_eq!(oid, GitOid::Sha1([0xaa; 20]));
        assert_eq!(dst, "refs/heads/main");
        let plain = format!("{hex}:refs/heads/main");
        let (force2, oid2, dst2) = parse_oid_refspec(&plain, ObjectFormat::Sha1).unwrap();
        assert!(!force2);
        assert_eq!(oid2, oid);
        assert_eq!(dst2, "refs/heads/main");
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
    fn parse_fetch_porcelain_handles_sha256_oids() {
        let a = "11".repeat(32);
        let b = "22".repeat(32);
        let z = "00".repeat(32);
        let sample = format!("+ {z} {a} refs/jj/remote-bookmarks/origin/main\n  {a} {b} refs/jj/remote-bookmarks/origin/dev\n");
        let parsed = parse_fetch_porcelain(sample.as_bytes()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].flag, b'+');
        assert_eq!(parsed[0].dst_ref, b"refs/jj/remote-bookmarks/origin/main");
        assert_eq!(parsed[1].flag, b' ');
        assert!(parsed[0].old_oid.is_zero());
        assert_eq!(parsed[1].old_oid, parsed[0].new_oid);
    }

    #[test]
    fn process_push_porcelain_rewrites_and_tracks_deleted_and_uptodate() {
        let orig = GitOid::Sha1([0xaa; 20]);
        let stamped = GitOid::Sha1([0xbb; 20]);
        let mut map = HashMap::new();
        map.insert("refs/heads/main".to_owned(), (orig, stamped));
        map.insert("refs/heads/rej".to_owned(), (orig, stamped));
        map.insert("refs/heads/same".to_owned(), (orig, stamped));
        let input = format!(
            "To /tmp/up.git\n \t{}:refs/heads/main\t1111111..2222222\n=\t{}:refs/heads/same\t[up to date]\n!\t{}:refs/heads/rej\t[rejected] (stale info)\n-\t:refs/heads/gone\t[deleted]\nDone\n",
            stamped.to_hex(),
            stamped.to_hex(),
            stamped.to_hex()
        );
        let (out, ok, del) = process_push_porcelain(input.as_bytes(), &map);
        let out_s = String::from_utf8(out).unwrap();
        assert!(ok.contains("refs/heads/main"));
        assert!(ok.contains("refs/heads/same"));
        assert!(!ok.contains("refs/heads/rej"));
        assert!(del.contains("refs/heads/gone"));
        assert!(out_s.contains(&format!(" \t{}:refs/heads/main\t", orig.to_hex())));
        assert!(out_s.contains(&format!("!\t{}:refs/heads/rej\t", orig.to_hex())));
    }
}
