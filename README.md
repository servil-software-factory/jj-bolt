# jj-bolt

**Transparent, zero-friction 256-bit BLAKE3 integrity for [Jujutsu (`jj`)](https://github.com/jj-vcs/jj) — 100% wire-compatible with [`git-bolt`](https://github.com/servil-software-factory/git-bolt), with zero Git upgrade required.**

> **Status: Pre-1.0 Candidate (Path to Official).** Active [Servil Software Factory](https://github.com/servil-software-factory) pre-1.0 candidate written by AI agents under human direction, with no independent human security audit yet. Header formats follow Official `git-bolt`'s frozen `git-bolt-blake3-v1` profile (`SPEC.md`).

## Why `jj-bolt`?

> **Read the full team story in [WHY.md](WHY.md)** — how one `jj` user adopts `jj-bolt` frictionlessly today and later saves both their own bacon and their Git-using colleagues' bacon (companion to [`git-bolt`'s "Maya, Sam, and Dana" story](https://github.com/servil-software-factory/git-bolt/blob/main/README.md#how-it-works-on-a-real-team-maya-sam-and-dana) and [`git-bolt/DESIGN.md`](https://github.com/servil-software-factory/git-bolt/blob/main/DESIGN.md)).

Git-backed `jj` repositories use Git's SHA-1 (SHA1DC) or SHA-256 object IDs on disk and on the wire. `jj-bolt` weaves an independent 256-bit BLAKE3 integrity layer (`bolt-tree`, `bolt-parent`, `bolt-gitlink`) into your Git commits at `jj git push` time and verifies it automatically on `jj git fetch` and `jj git clone` — with **near-zero friction**:

- **Native SHA-1 and SHA-256 repositories:** 40-hex SHA-1 and 64-hex SHA-256 Git OIDs are handled natively, including canonical tree encoding, ref rollback, state/leases, `fsck`, `id`, `log`, and release metadata. For a SHA-256 clone, pass `jj git clone --object-hash sha256` so `jj` creates a matching repository.
- **Zero Git upgrade needed:** unlike `git-bolt` (which currently requires Git 2.56+ native `[hook]` config), `jj-bolt` plugs directly into Jujutsu's built-in `git.executable-path` setting and works out of the box on stock macOS Apple Git (2.54) and Ubuntu/Debian Git (2.53).
- **Zero editing latency & zero stale headers:** `jj new`, `jj describe`, `jj squash`, `jj rebase`, and `jj split` run completely untouched (0 ms overhead). Commits are stamped only when you push them with plain `jj git push`, preserving `jj`'s `change-id` header verbatim.
- **Zero divergence on fetch:** back-to-back `jj git push` commands translate `--force-with-lease` automatically, and on your next `jj git fetch`, `jj` smoothly evolves your local commits in place via matching `change-id` with zero divergence.
- **100% wire-compatible with `git-bolt`:** `jj-bolt` links directly to `git-bolt`'s canonicalizer and verifier (`SPEC.md`). Commits pushed from `jj-bolt` verify seamlessly under `git-bolt`, and vice versa. Teammates using plain `git` or plain `jj` see ordinary commits, ordinary bookmarks/branches, and zero warnings.
- **Works on both colocated and non-colocated `jj` repos.**

## How it works

Run once:

```sh
cargo install --git https://github.com/servil-software-factory/jj-bolt --locked
jj-bolt enable --with-template
```

`jj-bolt enable` sets two entries in your `jj` config (`~/.config/jj/config.toml`, or pass `--repo` for one repository, `--print` to emit the canonical TOML to stdout without touching any file on disk for declarative / read-only NixOS / Home Manager setups, or `--config <PATH>` to write a standalone drop-in file such as `~/.config/jj/conf.d/jj-bolt.toml`), and `--with-template` adds the `bolt_badge` log template so `+blake3-` pinned refs and `Bolt-*` trailers display a visual `[bolt]` cue in `jj log`, `jjui`, and `lazyjj` (use `jj bolt log` or `jj bolt check` for cryptographic verification):

```toml
[git]
executable-path = "jj-bolt-git"

[aliases]
bolt = ["util", "exec", "--", "jj-bolt"]

[template-aliases]
'bolt_badge(c)' = 'if(c.tags().any(|t| t.name().contains("+blake3-")) || c.bookmarks().any(|b| b.name().contains("+blake3-")) || c.remote_bookmarks().any(|b| b.name().contains("+blake3-")) || c.trailers().any(|t| t.key().starts_with("Bolt-")), label("bookmark", "[bolt] "))'

[templates]
log = 'bolt_badge(self) ++ builtin_log_compact(self)'
```

From then on, keep typing plain `jj`:

1. **`jj git clone` / `jj git fetch`:** `jj-bolt-git` runs real `git fetch --porcelain`, verifies every updated remote bookmark and tag ref's BLAKE3 chain (enforcing `bolt.missing` and any `+blake3-<64-hex>` digest-bound refnames), and **atomically rolls back all updated staging refs** if any verification fails — aborting before `jj` imports a single tampered commit or writes a single file.
2. **`jj git push`:** `jj-bolt-git` finds unpushed local commits (never touching already-published remote history or `gpgsig`-signed commits), stamps them in topological order with `bolt-tree` / `bolt-parent` / `bolt-gitlink` headers (preserving `change-id`), pushes the stamped commits, and records confirmed `(remote, ref)` leases so subsequent pushes work seamlessly even before your next `jj git fetch`.

## Everyday commands

Once enabled, you can invoke `jj-bolt` directly or via `jj bolt ...`:

```sh
jj-bolt enable [--user | --repo | --print | --config <path>] [--with-template]  # configure jj (default: --user)
jj-bolt disable [--user | --repo]                   # restore prior git.executable-path & clean managed config
jj bolt fsck                                        # verify BLAKE3 chains across all refs in jj's Git store
jj bolt log [-r <revset>]                           # verify invisible bolt-tree headers & print short BLAKE3 IDs
jj bolt id [<rev>]                                  # print verified canonical 64-hex BLAKE3 ID (default: @)
jj bolt check [<rev>] [--expect <64-hex>] [--no-shallow]
jj bolt coverage [--verbose]                        # summarize ref tips carrying BLAKE3 headers
jj bolt policy --missing ignore|warn|error [--repo | --user]  # --local/--global also accepted
jj bolt version

# Cross-boundary smuggling (see BOUNDARIES.md for full workflows & honest downsides):
jj bolt forge-comment [<rev>] [--upsert]            # invisible `<!-- bolt:v1 ... -->` Markdown comment for PRs
jj bolt verify-forge-comment [<rev>] [--tree-only] [--text <md>]  # verify PR comment (use --tree-only for Squash & Merge!)
jj bolt patch-headers [<rev>]                       # RFC 5322 `X-Bolt-*` email headers for format-patch / git am
jj bolt verify-patch-headers [<rev>] [--tree-only]  # verify `X-Bolt-*` patch headers from stdin
jj bolt tag-name <tag> [<rev>]                      # `<tag>+blake3-<64-hex>` digest-bound tag / SemVer metadata
jj bolt release-meta [<rev>] [--format all|oci|intoto|cargo|pyproject|json]  # json aliases intoto
```

See **[WHY.md](WHY.md)** for the full motivation & mixed-team story, **[BOUNDARIES.md](BOUNDARIES.md)** for `jj` TUIs (`jjui`/`lazyjj`), GitHub/GitLab Squash & Merge PRs, RFC 5322 email patches, digest-bound tags, OCI containers, in-toto/SLSA `DigestSet`s, Cargo `[package.metadata.bolt]`, and Python `[tool.bolt]`, and **[`examples/bolt-forge-verify.yml`](examples/bolt-forge-verify.yml)** for a ready-to-use GitHub Actions workflow.

## Honest limits & caveats

Read these before relying on `jj-bolt`:

- **Stamping happens on `jj git push`, not locally:** local unpushed commits in `jj` remain plain until pushed (avoiding overhead and stale headers while rewriting drafts).
- **Commit OID changes on push (and amend-before-fetch workflow note):** because `bolt-*` headers are added on push, the pushed commit gets a new Git object ID (SHA-1 or SHA-256) while keeping the same `jj` `change-id`. Your next `jj git fetch` automatically evolves your local commit(s) to the pushed Git OID with zero divergence **when you haven't rewritten the commit in between**. If you amend a pushed commit *before* running `jj git fetch`, `jj` will see both your local rewrite and the remote stamped commit as divergent copies of the same change; to avoid that, either run `jj git fetch` before amending a pushed commit or run `jj git push` again first. (Back-to-back pushes and `jj git push --deleted` before fetching work transparently via local lease translation in `<git-dir>/jj-bolt-state`.)
- **Colocated plain `git fetch`:** in a colocated repo, `jj-bolt` intercepts `jj git fetch` / `jj git push`, not direct `git fetch` / `git pull` commands. If you also run plain `git` commands in a colocated repo, enable [`git-bolt`](https://github.com/servil-software-factory/git-bolt) (`git bolt enable --local`) alongside `jj-bolt`.
- **Signed commits (`gpgsig` / `gpgsig-sha256`):** signed commits — and all of their unpushed ancestors in the same push batch — are left untouched so existing cryptographic signatures are never invalidated (if `git.sign-on-push = true` signs every commit, no `bolt-*` headers are attached).
- **Shallow clones over plain history:** if a push reaches a `.git/shallow` boundary over unstamped (pre-bolt) history, `jj-bolt` cannot compute canonical parent digests without fabricating incompatible IDs; it warns and pushes unstamped under `ignore`/`warn`, and fails closed under `bolt.missing = error`.
- **Default `bolt.missing = ignore`:** catches tampering against any commit that retains `bolt-*` headers (including historical commits anchored by later carrying commits), but an attacker controlling a mirror can strip headers from a branch tip unless you opt into `jj bolt policy --missing error` or digest-bound `+blake3-<64-hex>` ref names.
- **Native SHA-256 Git repos:** `jj-bolt-git` verifies and stamps SHA-256 repositories with 64-hex Git OIDs; the canonical BLAKE3 identity remains 64-hex BLAKE3 in both formats. `jj git clone --object-hash sha256 <remote>` is required for the initial clone because `jj` must create a matching SHA-256 object store before invoking the Git shim.
- **Environment overrides:** `JJ_BOLT_REAL_GIT` overrides which underlying `git` binary the shim invokes; `JJ_BOLT_SKIP_HOOK=1` bypasses shim verification and stamping (for emergency recovery only).
- **No independent human security audit yet** (independent whole-repo AI adversarial audit tracked in [#1](https://github.com/servil-software-factory/jj-bolt/issues/1); see [QUALITY.md](QUALITY.md) and [SECURITY.md](SECURITY.md)).

## License

Dual-/multi-licensed under your choice of [MIT](LICENSE-MIT), [Apache-2.0](LICENSE-APACHE), [TGPPL-1.0](LICENSE-TGPPL), or [BOSL-1.0](LICENSE-BOSL.txt).
