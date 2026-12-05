# Quality

> Status: pre-1.0 experimental, unsupported. No independent human security audit has occurred yet.

Following the [Servil Software Factory Manual](https://github.com/servil-software-factory/.github/blob/main/manual/01-philosophy.md), every protection layer below is stated beside what remains outside it.

## Dependencies and architecture

`jj-bolt` contains zero duplicated cryptographic or canonicalization logic: it links directly to crates.io [`git-bolt`](https://github.com/servil-software-factory/git-bolt) `1.2.1` (locked in `Cargo.lock`) and its `blake3-servil-core` (`=0.12.0`). It adds no other direct third-party crates (no `serde`, no regex crate, no async runtime).

- `unsafe_code = "forbid"`, `unused_must_use = "deny"`, `unreachable_patterns = "deny"`.
- `clippy::correctness = "deny"`, `clippy::suspicious = "deny"`, `clippy::cast_possible_truncation = "deny"`, `clippy::cast_sign_loss = "deny"`, `clippy::cast_possible_wrap = "deny"`.
- Atomic, file-locked local state persistence (`<git-dir>/jj-bolt-state` guarded by exclusive advisory lock `<git-dir>/jj-bolt-state.lock` + temp-file rename, with per-remote commit maps and GC-pruned entries).

## Verification layers & boundaries

| Check | What it verifies | What remains outside it |
|---|---|---|
| `cargo nextest run --locked` | Unit tests for byte-oriented porcelain parsing, per-remote state persistence (including NBSP refnames & concurrent file locking), lease translation, and cross-boundary formats; end-to-end integration tests against real `jj` (colocated & non-colocated repos, `git-bolt` interop, back-to-back stacked & merge pushes, deletion-only pushes, shallow-clone pushes over plain history, multi-remote per-remote reparenting isolation, signed-commit ancestor preservation, tampered fetch/clone & existing-ref update rollback, C1 non-UTF-8 ref rollback, H1 `safe.bareRepository=explicit` fail-closed, `bolt.missing = error` with `refs/jj/keep/*`, `+blake3-` refname pins & `--expect`, `JJ_WORKSPACE_ROOT`, real server-rejected push lease safety, cross-boundary smuggling commands, and native SHA-256 clone/fetch/push/tamper/CLI flows). | Does not test Windows, SSH/HTTPS remote auth prompts, or network filesystems that ignore POSIX advisory file locks. |
| `tools/controls.py` | Verifies an unmutated baseline passes first, then plants 8 fault controls disabling fetch verification, fetch rollback, push stamping, `id` verification, pre-push tip verification, `bolt.missing=error` enforcement, signed-ancestor freezing, and conflicting forge-comment rejection one at a time, proving `cargo nextest run --locked` catches every single fault. | Covers eight critical security invariants, not every branch. |
| `tools/counts.py` | Self-tests against 4 planted violations, then enforces zero `unsafe` blocks, zero `debug_assert!`, zero `cast_possible_truncation` allows, and zero `Drop` impls in `src/`. | Does not prevent `.unwrap()` panics on unexpected invariants. |
| `tools/smoke_user_env.py` | Runs 7 end-user CLI workflows in a clean isolated `$HOME` (enable, clone/push/fetch, coverage, tamper rollback, cross-boundary commands, native SHA-256 round-trip + tamper rejection, `policy --missing error` + `disable` cleanup). | Exercises local file remotes, not SSH/HTTPS transport auth. |
| CI (`.github/workflows/ci.yml`) | Runs `rustfmt`, `clippy --all-targets -D warnings`, `rustdoc -D warnings`, `counts.py`, `cargo nextest run --locked`, `smoke_user_env.py`, `controls.py`, hash-pinned `cargo-causal` on PRs, and standalone `cargo-deny` + `cargo-vet` dependency policy checks on `ubuntu-24.04` (`x86_64`) and `macos-15` (`arm64`) against SHA-256-verified `jj v0.47.1` and `cargo-nextest`. | Pre-1.0 experimental; uses runner-default Git versions rather than pinning specific Apple/Debian Git builds, and tests the shipped crates.io `git-bolt` dependency from `Cargo.lock` (`1.2.1`). |
