//! `jj-bolt` — transparent, zero-friction BLAKE3 integrity for Jujutsu (`jj`),
//! 100% wire-compatible with [`git_bolt`].
//!
//! - [`state`]: atomic local persistence of pre-bolt -> stamped commit mappings
//!   and last-pushed lease translations inside `<git-dir>/jj-bolt-state`.
//! - [`shim`]: `jj-bolt-git`, the transparent `git.executable-path` shim that
//!   verifies fetched refs (with atomic rollback on mismatch) and stamps
//!   unpushed commits on `jj git push` while preserving `change-id`.
//! - [`cli`]: `jj-bolt` user CLI (`enable`, `disable`, `fsck`, `check`, `id`,
//!   `coverage`, `policy`, `version`).

pub mod cli;
pub mod shim;
pub mod state;

/// Current experimental pre-1.0 version string.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
