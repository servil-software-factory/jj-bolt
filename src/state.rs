//! Atomic, file-locked local persistence for `jj-bolt` inside `<git-dir>/jj-bolt-state`.
//!
//! Stores two kinds of records in plain UTF-8 lines (zero external deps):
//! - `rcommit <orig> <stamped> <remote>`: per-remote mapping from a `jj`
//!   pre-bolt commit OID to its `bolt-*`-carrying commit OID (M3: prevents one
//!   remote's stamped twin from reparenting commits pushed to another remote
//!   that already holds the plain commit). OIDs are Git's native hex width:
//!   40 hex chars for SHA-1 repositories, 64 for SHA-256 repositories.
//! - `lease <orig> <stamped> <remote> <dst_ref>`: last successfully pushed
//!   `(orig, stamped)` pair for `(remote, dst_ref)` so back-to-back
//!   `jj git push` commands translate `--force-with-lease` accurately without
//!   requiring an intermediate `jj git fetch`.

use git_bolt::git::{GitOid, ObjectFormat};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

const STATE_FILE: &str = "jj-bolt-state";
const LOCK_FILE: &str = "jj-bolt-state.lock";
static SAVE_NONCE: AtomicU64 = AtomicU64::new(0);

/// Exclusive advisory file lock over `<git-dir>/jj-bolt-state.lock` held for
/// the duration of a load → stamp → push → save cycle so concurrent pushes
/// never lose each other's lease records (L4). Released automatically on drop.
pub struct BoltStateLock {
    _file: File,
}

impl BoltStateLock {
    /// Acquire an exclusive advisory lock on `<git_dir>/jj-bolt-state.lock`.
    pub fn acquire(git_dir: &Path) -> Result<Self, String> {
        let path = git_dir.join(LOCK_FILE);
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
        file.lock().map_err(|e| format!("lock {}: {e}", path.display()))?;
        Ok(Self { _file: file })
    }
}

/// Per-repository `jj-bolt` mapping state stored inside `<git-dir>`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BoltState {
    /// `(remote, orig_oid)` -> stamped commit OID (scoped per remote; M3).
    pub commits: BTreeMap<(String, GitOid), GitOid>,
    /// `(remote, dst_ref)` -> `(orig_tip, stamped_tip)` of last successful push.
    pub leases: BTreeMap<(String, String), (GitOid, GitOid)>,
}

impl BoltState {
    /// Load state from `<git_dir>/jj-bolt-state`, returning empty state if absent.
    pub fn load(git_dir: &Path) -> Result<Self, String> {
        let path = git_dir.join(STATE_FILE);
        let raw = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        Self::parse(&raw)
    }

    /// Load state and reject records whose OID width does not match the
    /// repository's object format (stale/cross-format state fails closed).
    pub fn load_for_format(git_dir: &Path, fmt: ObjectFormat) -> Result<Self, String> {
        let st = Self::load(git_dir)?;
        let bad_commit = st.commits.iter().any(|((_, orig), stamped)| orig.format() != fmt || stamped.format() != fmt);
        let bad_lease = st.leases.values().any(|(orig, stamped)| orig.format() != fmt || stamped.format() != fmt);
        if bad_commit || bad_lease {
            return Err(format!("jj-bolt-state contains OIDs that do not match repository object format {}", fmt.as_str()));
        }
        Ok(st)
    }

    /// Parse plain-text state records without stripping Unicode whitespace
    /// (such as U+00A0 NBSP) from refnames (L4).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut st = Self::default();
        for (idx, line) in raw.lines().enumerate() {
            // `str::lines()` already strips `\n` and `\r\n`; strip only a lone trailing `\r`
            // so refnames ending in Unicode whitespace (e.g. U+00A0 NBSP) round-trip intact.
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let err = |msg: &str| format!("jj-bolt-state line {}: {msg}", idx + 1);
            let decode_oid = |s: &str| -> Result<GitOid, String> {
                let fmt = match s.len() {
                    40 => ObjectFormat::Sha1,
                    64 => ObjectFormat::Sha256,
                    _ => return Err(err("OID must be 40-hex (SHA-1) or 64-hex (SHA-256)")),
                };
                GitOid::from_hex(s, fmt).map_err(|e| err(&e))
            };
            let decode_pair = |a: &str, b: &str| -> Result<(GitOid, GitOid), String> {
                let a = decode_oid(a)?;
                let b = decode_oid(b)?;
                if a.format() != b.format() {
                    return Err(err("orig and stamped OIDs must use the same Git object format"));
                }
                Ok((a, b))
            };
            let (kind, rest) = line.split_once(' ').ok_or_else(|| err("unknown record kind"))?;
            match kind {
                "rcommit" => {
                    let (orig_s, after1) = rest.split_once(' ').ok_or_else(|| err("malformed rcommit"))?;
                    let (stamped_s, remote) = after1.split_once(' ').ok_or_else(|| err("malformed rcommit"))?;
                    if remote.is_empty() || remote.contains(' ') {
                        return Err(err("invalid remote name"));
                    }
                    let (orig, stamped) = decode_pair(orig_s, stamped_s)?;
                    st.commits.insert((remote.to_owned(), orig), stamped);
                }
                "commit" => {
                    // Legacy unscoped `commit <orig> <stamped>` lines from older jj-bolt versions:
                    // validate syntax, then ignore rather than applying across arbitrary remotes (M3).
                    let (orig_s, stamped_s) = rest.split_once(' ').ok_or_else(|| err("missing stamped OID"))?;
                    if stamped_s.contains(' ') {
                        return Err(err("unexpected extra field"));
                    }
                    let _ = decode_pair(orig_s, stamped_s)?;
                }
                "lease" => {
                    let (orig_s, after1) = rest.split_once(' ').ok_or_else(|| err("malformed lease"))?;
                    let (stamped_s, after2) = after1.split_once(' ').ok_or_else(|| err("malformed lease"))?;
                    let (remote, dst_ref) = after2.split_once(' ').ok_or_else(|| err("malformed lease"))?;
                    if remote.is_empty() || dst_ref.is_empty() {
                        return Err(err("empty remote or refname"));
                    }
                    let (orig, stamped) = decode_pair(orig_s, stamped_s)?;
                    st.leases.insert((remote.to_owned(), dst_ref.to_owned()), (orig, stamped));
                }
                _ => return Err(err("unknown record kind")),
            }
        }
        Ok(st)
    }

    /// Return the commit mapping table scoped to `remote`.
    pub fn commits_for_remote(&self, remote: &str) -> BTreeMap<GitOid, GitOid> {
        self.commits.iter().filter(|((r, _), _)| r == remote).map(|((_, orig), &stamped)| (*orig, stamped)).collect()
    }

    /// Serialize state deterministically.
    pub fn serialize(&self) -> String {
        let mut out = String::from("# jj-bolt local push state (safe to delete after jj git fetch)\n");
        for ((remote, orig), stamped) in &self.commits {
            if remote.contains([' ', '\n', '\r']) {
                continue;
            }
            out.push_str(&format!("rcommit {} {} {remote}\n", orig.to_hex(), stamped.to_hex()));
        }
        for ((remote, dst_ref), (orig, stamped)) in &self.leases {
            // Skip entries whose remote or refname contains line breaks or spaces that cannot round-trip cleanly.
            if remote.contains([' ', '\n', '\r']) || dst_ref.contains(['\n', '\r']) {
                continue;
            }
            out.push_str(&format!("lease {} {} {} {}\n", orig.to_hex(), stamped.to_hex(), remote, dst_ref));
        }
        out
    }

    /// Atomically write state to `<git_dir>/jj-bolt-state` via an exclusively
    /// created (`O_CREAT | O_EXCL`) temp file + rename so pre-planted symlinks
    /// can never be followed or clobbered.
    pub fn save(&self, git_dir: &Path) -> Result<(), String> {
        let dest = git_dir.join(STATE_FILE);
        let payload = self.serialize();
        let pid = process::id();
        for _ in 0..64 {
            let seq = SAVE_NONCE.fetch_add(1, Ordering::Relaxed);
            let tmp = git_dir.join(format!("{STATE_FILE}.tmp.{pid}.{seq}"));
            match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(payload.as_bytes()).and_then(|()| f.flush()) {
                        drop(f);
                        let _ = fs::remove_file(&tmp);
                        return Err(format!("write {}: {e}", tmp.display()));
                    }
                    drop(f);
                    return fs::rename(&tmp, &dest).map_err(|e| {
                        let _ = fs::remove_file(&tmp);
                        format!("rename {} -> {}: {e}", tmp.display(), dest.display())
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("create {}: {e}", tmp.display())),
            }
        }
        Err(format!("failed to create exclusive temp file for {}", dest.display()))
    }

    /// Translate a `--force-with-lease=<dst_ref>:<orig>` value if our last
    /// confirmed push for `(remote, dst_ref)` sent `stamped` for `orig`.
    pub fn translate_lease(&self, remote: &str, dst_ref: &str, lease_oid: &GitOid) -> Option<GitOid> {
        let (orig, stamped) = self.leases.get(&(remote.to_owned(), dst_ref.to_owned()))?;
        if orig == lease_oid { Some(*stamped) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(byte: u8) -> GitOid {
        GitOid::Sha1([byte; 20])
    }

    #[test]
    fn round_trip_per_remote_and_nbsp_refname() {
        let mut st = BoltState::default();
        let a = oid(0x11);
        let b = oid(0x22);
        let c = oid(0x33);
        st.commits.insert(("origin".to_owned(), a), b);
        st.commits.insert(("other".to_owned(), a), c);
        // L4: refname ending in U+00A0 NBSP must survive serialize -> parse intact!
        let nbsp_ref = "refs/heads/wip\u{00a0}".to_owned();
        st.leases.insert(("origin".to_owned(), nbsp_ref.clone()), (a, b));
        let text = st.serialize();
        let parsed = BoltState::parse(&text).unwrap();
        assert_eq!(parsed, st);
        assert_eq!(parsed.translate_lease("origin", &nbsp_ref, &a), Some(b));
        assert_eq!(parsed.translate_lease("origin", "refs/heads/wip", &a), None);
        assert_eq!(parsed.commits_for_remote("origin").get(&a), Some(&b));
        assert_eq!(parsed.commits_for_remote("other").get(&a), Some(&c));
        assert_eq!(parsed.commits_for_remote("third").get(&a), None);
    }

    #[test]
    fn concurrent_state_locks_serialize_writers() {
        let dir = std::env::temp_dir().join(format!("jj-bolt-lock-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut handles = Vec::new();
        for i in 0u8..8 {
            let d = dir.clone();
            handles.push(std::thread::spawn(move || {
                let _guard = BoltStateLock::acquire(&d).unwrap();
                let mut st = BoltState::load(&d).unwrap();
                let orig = oid(i + 1);
                let stamped = oid(i + 101);
                st.leases.insert(("origin".to_owned(), format!("refs/heads/b{i}")), (orig, stamped));
                st.save(&d).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let final_st = BoltState::load(&dir).unwrap();
        assert_eq!(final_st.leases.len(), 8, "all 8 concurrent writers must survive under BoltStateLock");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_state_round_trip() {
        let mut st = BoltState::default();
        let a = GitOid::Sha256([0x41; 32]);
        let b = GitOid::Sha256([0x42; 32]);
        st.commits.insert(("origin".to_owned(), a), b);
        st.leases.insert(("origin".to_owned(), "refs/heads/main".to_owned()), (a, b));
        let text = st.serialize();
        assert!(text.contains(&a.to_hex()));
        assert!(text.contains(&b.to_hex()));
        assert_eq!(BoltState::parse(&text).unwrap(), st);
    }

    #[test]
    fn cross_format_state_is_rejected_for_repo() {
        let dir = std::env::temp_dir().join(format!("jj-bolt-format-state-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = GitOid::Sha256([0x41; 32]);
        let b = GitOid::Sha256([0x42; 32]);
        let mut st = BoltState::default();
        st.leases.insert(("origin".to_owned(), "refs/heads/main".to_owned()), (a, b));
        st.save(&dir).unwrap();
        assert!(BoltState::load_for_format(&dir, ObjectFormat::Sha256).is_ok());
        assert!(BoltState::load_for_format(&dir, ObjectFormat::Sha1).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_does_not_clobber_preplanted_tmp_symlink() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("jj-bolt-symlink-save-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        // Pre-plant both the old predictable `<pid>` temp name and slot 0 so
        // BASE fails semantically (clobbers `victim`) while HEAD skips both.
        symlink(&victim, dir.join(format!("{STATE_FILE}.tmp.{}", process::id()))).unwrap();
        symlink(&victim, dir.join(format!("{STATE_FILE}.tmp.{}.0", process::id()))).unwrap();

        let mut st = BoltState::default();
        st.leases.insert(("origin".to_owned(), "refs/heads/main".to_owned()), (oid(0x11), oid(0x22)));
        st.save(&dir).unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched", "save must never follow pre-planted symlinks");
        assert_eq!(BoltState::load(&dir).unwrap(), st);
        let _ = fs::remove_dir_all(&dir);
    }
}
