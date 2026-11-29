//! Atomic local persistence for `jj-bolt` inside `<git-dir>/jj-bolt-state`.
//!
//! Stores two kinds of records in plain UTF-8 lines (zero external deps):
//! - `commit <orig_40hex> <stamped_40hex>`: deterministic mapping from a `jj`
//!   pre-bolt commit OID to its `bolt-*`-carrying commit OID.
//! - `lease <orig_40hex> <stamped_40hex> <remote> <dst_ref>`: last successfully
//!   pushed `(orig, stamped)` pair for `(remote, dst_ref)` so back-to-back
//!   `jj git push` commands translate `--force-with-lease` accurately without
//!   requiring an intermediate `jj git fetch`.

use git_bolt::git::Oid;
use git_bolt::hex::{decode_lower_hex, to_hex};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process;

const STATE_FILE: &str = "jj-bolt-state";

/// Per-repository `jj-bolt` mapping state stored inside `<git-dir>`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BoltState {
    /// Pre-bolt commit OID -> stamped commit OID.
    pub commits: BTreeMap<Oid, Oid>,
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

    /// Parse plain-text state records.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut st = Self::default();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("commit ") {
                let mut parts = rest.split(' ');
                let orig_s = parts.next().ok_or_else(|| format!("jj-bolt-state line {}: missing orig OID", idx + 1))?;
                let stamped_s = parts.next().ok_or_else(|| format!("jj-bolt-state line {}: missing stamped OID", idx + 1))?;
                if parts.next().is_some() {
                    return Err(format!("jj-bolt-state line {}: unexpected extra field", idx + 1));
                }
                let orig = decode_lower_hex::<20>(orig_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
                let stamped = decode_lower_hex::<20>(stamped_s).map_err(|e| format!("jj-bolt-state line {}: {e}", idx + 1))?;
                st.commits.insert(orig, stamped);
            } else if let Some(rest) = trimmed.strip_prefix("lease ") {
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

    /// Serialize state deterministically.
    pub fn serialize(&self) -> String {
        let mut out = String::from("# jj-bolt local push state (safe to delete after jj git fetch)\n");
        for (orig, stamped) in &self.commits {
            out.push_str(&format!("commit {} {}\n", to_hex(orig), to_hex(stamped)));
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
    fn round_trip_and_lease_translation() {
        let mut st = BoltState::default();
        let a = [0x11u8; 20];
        let b = [0x22u8; 20];
        st.commits.insert(a, b);
        st.leases.insert(("origin".into(), "refs/heads/main".into()), (a, b));

        let text = st.serialize();
        let parsed = BoltState::parse(&text).unwrap();
        assert_eq!(parsed, st);
        assert_eq!(parsed.translate_lease("origin", "refs/heads/main", &a), Some(b));
        assert_eq!(parsed.translate_lease("origin", "refs/heads/main", &b), None);
        assert_eq!(parsed.translate_lease("upstream", "refs/heads/main", &a), None);
    }
}
