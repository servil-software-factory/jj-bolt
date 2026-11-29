//! Atomic, file-locked local persistence for `jj-bolt` inside `<git-dir>/jj-bolt-state`.
//!
//! Stores two kinds of records in plain UTF-8 lines (zero external deps):
//! - `rcommit <orig_40hex> <stamped_40hex> <remote>`: per-remote mapping from
//!   a `jj` pre-bolt commit OID to its `bolt-*`-carrying commit OID (M3:
//!   prevents one remote's stamped twin from reparenting commits pushed to
//!   another remote that already holds the plain commit).
//! - `lease <orig_40hex> <stamped_40hex> <remote> <dst_ref>`: last successfully
//!   pushed `(orig, stamped)` pair for `(remote, dst_ref)` so back-to-back
//!   `jj git push` commands translate `--force-with-lease` accurately without
//!   requiring an intermediate `jj git fetch`.

use git_bolt::git::Oid;
use git_bolt::hex::{decode_lower_hex, to_hex};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::process;

const STATE_FILE: &str = "jj-bolt-state";
const LOCK_FILE: &str = "jj-bolt-state.lock";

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
    pub commits: BTreeMap<(String, Oid), Oid>,
    /// `(remote, dst_ref)` -> `(orig_tip, stamped_tip)` of last successful push.
    pub leases: BTreeMap<(String, String), (Oid, Oid)>,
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
            if let Some(rest) = line.strip_prefix("rcommit ") {
                let (orig_s, after1) = rest.split_once(' ').ok_or_else(|| format!("jj-bolt-state line {}: malformed rcommit", idx + 1))?;
                let (stamped_s, remote) = after1.split_once(' ').ok_or_else(|| format!("jj-bolt-state line {}: malformed rcommit", idx + 1))?;
                if remote.is_empty() || remote.contains(' ') {
                    return Err(format!("jj-bolt-state line {}: invalid remote name", idx + 1));
                }
                let orig = decode_lower_hex::<20>(orig_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
                let stamped = decode_lower_hex::<20>(stamped_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
                st.commits.insert((remote.to_owned(), orig), stamped);
            } else if let Some(rest) = line.strip_prefix("commit ") {
                // Legacy unscoped `commit <orig> <stamped>` lines from older jj-bolt versions:
                // validate syntax, then ignore rather than applying across arbitrary remotes (M3).
                let mut parts = rest.split(' ');
                let orig_s = parts.next().ok_or_else(|| format!("jj-bolt-state line {}: missing orig OID", idx + 1))?;
                let stamped_s = parts.next().ok_or_else(|| format!("jj-bolt-state line {}: missing stamped OID", idx + 1))?;
                if parts.next().is_some() {
                    return Err(format!("jj-bolt-state line {}: unexpected extra field", idx + 1));
                }
                let _ = decode_lower_hex::<20>(orig_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
                let _ = decode_lower_hex::<20>(stamped_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
            } else if let Some(rest) = line.strip_prefix("lease ") {
                let (orig_s, after1) = rest.split_once(' ').ok_or_else(|| format!("jj-bolt-state line {}: malformed lease", idx + 1))?;
                let (stamped_s, after2) = after1.split_once(' ').ok_or_else(|| format!("jj-bolt-state line {}: malformed lease", idx + 1))?;
                let (remote, dst_ref) = after2.split_once(' ').ok_or_else(|| format!("jj-bolt-state line {}: malformed lease", idx + 1))?;
                if remote.is_empty() || dst_ref.is_empty() {
                    return Err(format!("jj-bolt-state line {}: empty remote or refname", idx + 1));
                }
                let orig = decode_lower_hex::<20>(orig_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
                let stamped = decode_lower_hex::<20>(stamped_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
                st.leases.insert((remote.to_owned(), dst_ref.to_owned()), (orig, stamped));
            } else {
                return Err(format!("jj-bolt-state line {}: unknown record kind", idx + 1));
            }
        }
        Ok(st)
    }

    /// Return the commit mapping table scoped to `remote`.
    pub fn commits_for_remote(&self, remote: &str) -> BTreeMap<Oid, Oid> {
        self.commits.iter().filter(|((r, _), _)| r == remote).map(|((_, orig), &stamped)| (*orig, stamped)).collect()
    }

    /// Serialize state deterministically.
    pub fn serialize(&self) -> String {
        let mut out = String::from("# jj-bolt local push state (safe to delete after jj git fetch)\n");
        for ((remote, orig), stamped) in &self.commits {
            if remote.contains([' ', '\n', '\r']) {
                continue;
            }
            out.push_str(&format!("rcommit {} {} {remote}\n", to_hex(orig), to_hex(stamped)));
        }
        for ((remote, dst_ref), (orig, stamped)) in &self.leases {
            // Skip entries whose remote or refname contains line breaks or spaces that cannot round-trip cleanly.
            if remote.contains([' ', '\n', '\r']) || dst_ref.contains(['\n', '\r']) {
                continue;
            }
            out.push_str(&format!("lease {} {} {} {}\n", to_hex(orig), to_hex(stamped), remote, dst_ref));
        }
        out
    }

    /// Atomically write state to `<git_dir>/jj-bolt-state` via temp file + rename.
    pub fn save(&self, git_dir: &Path) -> Result<(), String> {
        let dest = git_dir.join(STATE_FILE);
        let tmp = git_dir.join(format!("{STATE_FILE}.tmp.{}", process::id()));
        fs::write(&tmp, self.serialize()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
        fs::rename(&tmp, &dest).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("rename {} -> {}: {e}", tmp.display(), dest.display())
        })
    }

    /// Translate a `--force-with-lease=<dst_ref>:<orig>` value if our last
    /// confirmed push for `(remote, dst_ref)` sent `stamped` for `orig`.
    pub fn translate_lease(&self, remote: &str, dst_ref: &str, lease_oid: &Oid) -> Option<Oid> {
        let (orig, stamped) = self.leases.get(&(remote.to_owned(), dst_ref.to_owned()))?;
        if orig == lease_oid { Some(*stamped) } else { None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_per_remote_and_nbsp_refname() {
        let mut st = BoltState::default();
        let a = [0x11u8; 20];
        let b = [0x22u8; 20];
        let c = [0x33u8; 20];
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
                let orig = [i + 1; 20];
                let stamped = [i + 101; 20];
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
}
