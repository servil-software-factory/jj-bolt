# Security Policy

> **Pre-1.0 experimental, unsupported.** Do not rely on `jj-bolt` to protect high-stakes assets before `1.0`. No independent human security audit has occurred yet.

## Reporting a Vulnerability

Please report suspected security defects privately via [GitHub Security Advisories](https://github.com/servil-software-factory/jj-bolt/security/advisories/new) rather than opening a public issue.

## Scope

In scope (for both native Git SHA-1 and SHA-256 repositories):
- Tampered `bolt-tree` / `bolt-parent` / `bolt-gitlink` commits slipping past `jj git fetch`, `jj git clone`, `jj git push`, `jj bolt check`, `jj bolt id`, or `jj bolt fsck`.
- False acceptance of tampered or conflicting cross-boundary provenance in `verify-forge-comment` or `verify-patch-headers`.
- Failed verification failing to roll back staging refs before `jj` imports them.
- Accidental modification of `gpgsig`-signed commits (or their unpushed ancestors) or already-published remote commits on `jj git push`.
- Malformed porcelain/state inputs or poisoned Git environment variables causing silent bypass or command injection.

Out of scope:
- Compromised local `git` or `jj` binaries on `PATH`, malicious local `.git/config` hooks, or callers explicitly setting `JJ_BOLT_SKIP_HOOK=1` (emergency bypass) / `JJ_BOLT_REAL_GIT`.
- Direct plain `git fetch` / `git pull` commands run outside `jj` in a colocated repo (install `git-bolt` alongside `jj-bolt` to guard plain `git`).
- Stripped headers on branch tips under default `bolt.missing = ignore` without `+blake3-` pins, or unstamped shallow pushes over plain history under `ignore`/`warn` (documented in `README.md`).
- Forge PR body editability by users with PR edit rights or a compromised forge (documented in `BOUNDARIES.md`).
- Commitment scope and reliance boundaries are inherited from [`git-bolt` `SPEC.md §5`](https://github.com/servil-software-factory/git-bolt/blob/main/SPEC.md#5-what-a-git-bolt-commitment-binds-and-reliance-boundaries).
