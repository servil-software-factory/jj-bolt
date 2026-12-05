# Why `jj-bolt`? A Story for Jujutsu Users on Mixed Teams

> **Read the companion story for Git users first:** [`git-bolt` README ("Maya, Sam, and Dana")](https://github.com/servil-software-factory/git-bolt/blob/main/README.md#how-it-works-on-a-real-team-maya-sam-and-dana) and [`git-bolt` DESIGN.md](https://github.com/servil-software-factory/git-bolt/blob/main/DESIGN.md).
>
> `jj-bolt` speaks `git-bolt`'s exact wire format. Every commit you push from Jujutsu (`jj`) is automatically verifiable by teammates running plain `git` + `git-bolt` — and vice versa.

---

## The quiet reality of using `jj` on a Git team

If you use Jujutsu at work, you probably know the drill: your teammates use stock `git`, your company hosts code on GitHub or GitLab, and you love `jj` specifically because **nobody else has to change a single thing** for you to use it.

You also know the quiet crypto skeleton sitting underneath every Git-backed `jj` repository: most blobs, trees, and commits on disk and on the wire are still identified by **160-bit SHA-1**, guarded only by SHA1DC (Git's collision-detection heuristic). Git's SHA-256 object format exists, but it is still a Git object ID rather than an independent BLAKE3 integrity layer, and waiting for GitHub, CI, and every teammate to survive a flag-day migration has stalled for years.

Here is how one `jj` user adopts 256-bit BLAKE3 integrity **today**, with **zero friction**, **zero Git upgrade**, and **zero disruption to Git-using colleagues** — and why that single 30-second decision ends up saving everyone's bacon down the road.

---

## Monday — Nadia installs `jj-bolt` alone, without upgrading Git

Nadia is the lone Jujutsu user on a four-person team hosted on GitHub, working alongside **Maya**, **Sam**, and **Dana** (the exact same team from [`git-bolt`'s README](https://github.com/servil-software-factory/git-bolt/blob/main/README.md#how-it-works-on-a-real-team-maya-sam-and-dana)). Everyone else uses stock `git`. Nadia's work laptop runs Ubuntu's stock Git 2.53 (or macOS's Git 2.54) — she does not even have Git 2.56 installed.

On Monday morning, she runs two commands:

```sh
cargo install --git https://github.com/servil-software-factory/jj-bolt --locked
jj-bolt enable --with-template
```

That sets `git.executable-path = "jj-bolt-git"` in `~/.config/jj/config.toml` and adds a 3-line `bolt_badge` template to her `jj log`.

Then she forgets it exists.

All morning, Nadia works the way `jj` users work — creating anonymous commits, splitting, squashing, absorbing, rebasing stacks, undoing mistakes (`jj new`, `jj squash`, `jj rebase`, `jj absorb`, `jj undo`). **`jj-bolt` adds literally 0 ms to every local operation**, because it never rewrites commits while she edits.

When Nadia finishes a 3-commit stack and runs `jj git push`:

1. `jj-bolt-git` quietly stamps her unpushed commits in topological order with `git-bolt`'s invisible `bolt-tree` and `bolt-parent` 256-bit BLAKE3 headers — preserving every `change-id`, so when she runs `jj git fetch` later, `jj` reconciles her pushed commits with **zero divergence**.
2. Because Sam likes clicking GitHub's **"Squash and merge"** button (which creates a brand-new server-side commit and strips raw Git headers), Nadia's PR push alias also tucks an invisible HTML comment into her PR description:
   ```sh
   gh pr edit --body "$(gh pr view --json body --jq .body | jj bolt forge-comment --upsert @-)"
   ```
   Rendered on GitHub, the PR description looks completely unchanged — not a single line of visual clutter.

Nobody on Nadia's team notices anything happened.

---

## Tuesday through Friday — Zero friction for her Git-using teammates

- **Tuesday:** **Sam** (plain `git`, installs nothing) pulls Nadia's branch, reviews her PR on GitHub, pushes his own plain Git commits, and clicks GitHub's green **Squash and merge** button. He sees ordinary commits, ordinary branch names, clean PR Markdown, zero warnings, and zero workflow changes.
- **Wednesday:** **Maya** (plain `git`) hears about [`git-bolt`](https://github.com/servil-software-factory/git-bolt), upgrades to Git 2.56, and runs `git bolt enable`. The very next time Maya runs `git fetch` — **without installing `jj` or even knowing Nadia uses `jj-bolt`** — `git-bolt` automatically verifies every single commit Nadia pushed since Monday!
- **Thursday:** **Dana** (plain `git`) installs `git-bolt` too. Sam still installs nothing. Life goes on smoothly: Nadia keeps pushing stacks from `jj`, Maya and Dana keep pushing from `git`, Sam keeps merging PRs on GitHub, and every carrying commit quietly locks not just its own files, but **every ancestor commit beneath it** — including Sam's plain Git commits!

---

## Months later — The Tuesday morning bombshell

Six months later, on an ordinary Tuesday morning (the exact moment described in [`git-bolt/DESIGN.md`](https://github.com/servil-software-factory/git-bolt/blob/main/DESIGN.md#why-transparent-mode-is-useful-right-away)), security researchers disclose that a sophisticated actor has been generating **SHA1DC-evading SHA-1 collisions** in the wild for months — slipping past Git's collision detector with zero alarms. Nobody knows how long the capability has existed, or which mirrors, build caches, or pull-request merges may have quietly served a colliding blob or tree.

Panic sweeps engineering Slack channels everywhere. Teams running plain Git ask the same awful question: *Could someone have slipped a colliding file or swapped tree into our repository four months ago — and how could we possibly prove they didn't?*

On Nadia's team, **her 30-second Monday setup saves both her bacon and her Git-using colleagues' bacon**:

1. **Every commit Nadia pushed — and every plain Git commit Sam wrote underneath them — is already anchored under 256-bit BLAKE3.**
   Because `bolt-parent` chains hashes recursively down the commit DAG, a carrying commit Nadia pushed on top of Sam's plain commits locked Sam's entire file tree and ancestor history into 256-bit BLAKE3 the moment Nadia pushed. Any swapped file, directory, or parent commit under a colliding SHA-1 anywhere in that history lights up immediately.
2. **Her Git-using colleagues don't have to install `jj` to verify a single byte.**
   Maya, Dana, and now Sam run plain `git bolt fsck` (and Nadia runs `jj bolt fsck`). Because `jj-bolt` and `git-bolt` share one canonical BLAKE3 specification, Maya and Sam's Git tooling verifies every commit Nadia ever pushed from Jujutsu as a native citizen.
3. **Even Sam's GitHub "Squash and merge" commits are provable.**
   GitHub stripped raw `bolt-*` headers when Sam clicked **Squash and merge**, *but* Nadia's invisible `<!-- bolt:v1 ... -->` comment survived untouched in the PR body. Running:
   ```sh
   gh pr view 142 --json body --jq .body | jj bolt verify-forge-comment main --tree-only
   ```
   proves bit-for-bit that the tree GitHub committed onto `main` matches the exact 256-bit BLAKE3 tree hash Nadia produced on her laptop months ago.
4. **Hardening forward takes one command, not a flag-day migration.**
   Now that management wants strict enforcement, nobody has to rewrite history or abandon GitHub:
   - The team flips `bolt.missing = error` so headerless fetches fail closed.
   - CI turns on [`examples/bolt-forge-verify.yml`](examples/bolt-forge-verify.yml) to enforce invisible `<!-- bolt:v1 ... -->` provenance across PRs and Squash & Merge.
   - Releases tag commits with `jj bolt tag-name v2.4.0` (`v2.4.0+blake3-<64-hex>`) and stamp containers, in-toto/SLSA attestations, Cargo `[package.metadata.bolt]`, and Python `[tool.bolt]` via `jj bolt release-meta`.
   - And because every commit already has a SHA-1-free BLAKE3 identity from day one, if the team later moves to a pure-BLAKE3 store (see [`git-bolt` DESIGN.md](https://github.com/servil-software-factory/git-bolt/blob/main/DESIGN.md#one-sha-1-free-blake3-identity-from-day-one)), those commit IDs are already waiting.

---

## Honest boundaries (what this does and doesn't protect)

We don't sell magic dust. Read these limits before relying on `jj-bolt`:

- **Pre-1.0 experimental:** `jj-bolt` (`0.1.0`) is experimental. It uses `git-bolt` 1.x's frozen `git-bolt-blake3-v1` wire format and context strings, which are stable across `git-bolt` 1.x releases; `jj-bolt` itself has not had an independent human security audit.
- **Default mode (`bolt.missing = ignore`)** catches tampering on any commit that retains `bolt-*` headers — and on any plain ancestor already locked beneath a carrying commit — while letting a malicious mirror strip headers from an unpinned branch tip until you enable `bolt.missing = error` or `+blake3-` ref pins.
- **Invisible forge comments (`<!-- bolt:v1 ... -->`)** survive GitHub Squash & Merge cleanly, *but* anyone with PR edit rights (or a compromised forge) can edit a PR body; treat them as cross-forge integrity glue, not an independent signature, unless paired with signed tags or external logs (see [BOUNDARIES.md](BOUNDARIES.md) for all four downsides and mitigations).
- **Signed commits (`gpgsig`)** are intentionally left untouched so existing GPG/SSH/X.509 signatures never break.
- **Native Git object formats:** both SHA-1 (40-hex OIDs) and SHA-256 (64-hex OIDs) repositories are supported end-to-end, including clone, fetch, push, rollback, state, `fsck`, and provenance formats. SHA-256 clones use `jj git clone --object-hash sha256`; the canonical BLAKE3 IDs stay 64-hex regardless of Git's object format.

Ready to try it in 30 seconds? Head back to [README.md](README.md) or read [BOUNDARIES.md](BOUNDARIES.md) for forge, email, container, and package-manager recipes.
