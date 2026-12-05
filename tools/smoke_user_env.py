#!/usr/bin/env python3
"""Clean-$HOME real-user CLI smoke test for jj-bolt (SSF QA Upgrade #3).

Installs the built `jj-bolt` and `jj-bolt-git` binaries into an isolated
temporary `$HOME` and allowlisted environment (zero pre-existing config,
zero host Git/Jujutsu/EMAIL/loader environment leakage) and exercises real
end-user workflows:
  1. `jj-bolt enable --user --with-template` (verifies git.executable-path,
     aliases.bolt, bolt_badge template alias, templates.log, and `jj bolt version`)
  2. Bare Git remote + `jj git clone` + commit + `jj git push` carrying
     `bolt-tree blake3` headers (verified on bare remote + `check`/`id`/`fsck`/`log`)
  3. Second clean clone + `coverage --verbose` (exact N/N carrying, N >= 1) +
     incremental commit/push + `jj git fetch` verification
  4. Fail-closed tamper rejection on `jj git fetch` (corrupted `bolt-tree`
     header rejected with explicit `bolt-tree` mismatch diagnostic, Git
     tracking ref AND Jujutsu `main@origin` bookmark both rolled back)
  5. Cross-boundary provenance: `forge-comment` + `verify-forge-comment`
     (pass & tamper rejection), `tag-name`, `patch-headers` + `verify-patch-headers`
  6. Native SHA-256 clone/fetch/push/verify, tamper rejection, and `git-commit-sha256`
     release metadata, using real 64-hex Git OIDs throughout
  7. `jj-bolt policy --missing error` and `jj-bolt disable --user` (verifies
     all installed user config keys are cleanly removed)
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HEX64_RE = re.compile(r"^[0-9a-f]{64}$")
COVERAGE_RE = re.compile(r"(\d+)/(\d+)\s+ref tips carry BLAKE3 headers", re.IGNORECASE)
SAFE_ENV_KEYS = ("LANG", "LC_ALL", "TZ", "TERM", "USER", "LOGNAME")


def _check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


def _minimal_path(bin_dir: Path) -> str:
    for tool in ("jj", "git"):
        resolved = shutil.which(tool)
        _check(resolved is not None, f"required tool {tool!r} not found on PATH")
        link = bin_dir / tool
        if not link.exists():
            os.symlink(Path(resolved).resolve(), link)
    dirs = [str(bin_dir)]
    for sys_dir in ("/usr/bin", "/bin"):
        if Path(sys_dir).is_dir() and sys_dir not in dirs:
            dirs.append(sys_dir)
    return os.pathsep.join(dirs)


def _clean_env(home: Path, bin_dir: Path, tmp_dir: Path) -> dict[str, str]:
    env = {k: os.environ[k] for k in SAFE_ENV_KEYS if k in os.environ}
    env["HOME"] = str(home)
    env["XDG_CONFIG_HOME"] = str(home / ".config")
    env["TMPDIR"] = str(tmp_dir)
    env["GIT_CONFIG_NOSYSTEM"] = "1"
    env["GIT_CONFIG_GLOBAL"] = str(home / ".gitconfig")
    env["PATH"] = _minimal_path(bin_dir)
    return env


def _run(
    argv: list[str],
    *,
    cwd: Path,
    env: dict[str, str],
    stdin_bytes: bytes | None = None,
    expect_rc: int | None = 0,
    expect_nonzero: bool = False,
) -> subprocess.CompletedProcess[bytes]:
    proc = subprocess.run(
        argv,
        cwd=cwd,
        env=env,
        input=stdin_bytes,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=60,
    )
    if expect_nonzero:
        _check(
            proc.returncode > 0,
            f"expected positive nonzero exit from {argv!r}, got {proc.returncode}\n"
            f"stdout={proc.stdout.decode('utf-8', 'replace')}\n"
            f"stderr={proc.stderr.decode('utf-8', 'replace')}",
        )
    elif expect_rc is not None:
        _check(
            proc.returncode == expect_rc,
            f"expected exit {expect_rc} from {argv!r}, got {proc.returncode}\n"
            f"stdout={proc.stdout.decode('utf-8', 'replace')}\n"
            f"stderr={proc.stderr.decode('utf-8', 'replace')}",
        )
    return proc


def _resolve_bin_dir(explicit: str | None) -> Path:
    if explicit:
        d = Path(explicit)
        if not (d / "jj-bolt").is_file() or not (d / "jj-bolt-git").is_file():
            raise SystemExit(f"missing jj-bolt / jj-bolt-git in {d}")
        return d
    for rel in ("target/release", "target/debug"):
        d = ROOT / rel
        if (d / "jj-bolt").is_file() and (d / "jj-bolt-git").is_file():
            return d
    raise SystemExit("could not locate jj-bolt and jj-bolt-git (pass --bin-dir or run cargo build --bins)")


def _user_config_text(work: Path, env: dict[str, str]) -> str:
    return _run(["jj", "config", "list", "--user"], cwd=work, env=env).stdout.decode("utf-8", "replace")


def run_smoke(bin_src_dir: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="jj-bolt-smoke-") as tmp_s:
        tmp = Path(tmp_s)
        home = tmp / "home"
        bin_dir = tmp / "bin"
        work = tmp / "work"
        sub_tmp = tmp / "tmp"
        for d in (home, bin_dir, work, sub_tmp):
            d.mkdir()

        for name in ("jj-bolt", "jj-bolt-git"):
            dst = bin_dir / name
            shutil.copy2(bin_src_dir / name, dst)
            dst.chmod(0o755)

        env = _clean_env(home, bin_dir, sub_tmp)

        # Configure minimal user identity inside isolated $HOME only.
        _run(["git", "config", "--global", "user.name", "Smoke User"], cwd=work, env=env)
        _run(["git", "config", "--global", "user.email", "smoke@example.invalid"], cwd=work, env=env)
        _run(["jj", "config", "set", "--user", "user.name", "Smoke User"], cwd=work, env=env)
        _run(["jj", "config", "set", "--user", "user.email", "smoke@example.invalid"], cwd=work, env=env)
        cfg_before = _user_config_text(work, env)

        # 1. Enable jj-bolt globally with template in clean $HOME and verify config + `jj bolt version`.
        _run(["jj-bolt", "enable", "--user", "--with-template"], cwd=work, env=env)
        cfg_enabled = _user_config_text(work, env)
        for expected_key in ("git.executable-path", "jj-bolt-git", "aliases.bolt", "bolt_badge", "templates.log"):
            _check(expected_key in cfg_enabled, f"enable --with-template missing {expected_key!r} in:\n{cfg_enabled}")
        ver = _run(["jj", "bolt", "version"], cwd=work, env=env).stdout.decode()
        _check("jj-bolt" in ver, f"unexpected jj bolt version output: {ver!r}")
        print("[ok] 1. enable --user --with-template & jj bolt version")

        # 2. Bare remote + clone + commit + push carries bolt-tree headers.
        remote = work / "remote.git"
        _run(["git", "init", "--bare", "--initial-branch=main", str(remote)], cwd=work, env=env)

        seed = work / "seed"
        _run(["git", "clone", str(remote), str(seed)], cwd=work, env=env)
        (seed / "hello.txt").write_text("seed\n")
        _run(["git", "add", "hello.txt"], cwd=seed, env=env)
        _run(["git", "commit", "-m", "seed commit"], cwd=seed, env=env)
        _run(["git", "push", "origin", "main"], cwd=seed, env=env)

        ws1 = work / "ws1"
        _run(["jj", "git", "clone", str(remote), str(ws1)], cwd=work, env=env)
        (ws1 / "hello.txt").write_text("hello from jj-bolt\n")
        _run(["jj", "commit", "-m", "first jj-bolt commit"], cwd=ws1, env=env)
        _run(["jj", "bookmark", "set", "main", "-r", "@-"], cwd=ws1, env=env)
        _run(["jj", "git", "push", "--bookmark", "main"], cwd=ws1, env=env)

        raw_commit = _run(["git", "--git-dir", str(remote), "cat-file", "-p", "refs/heads/main"], cwd=work, env=env).stdout.decode()
        _check("bolt-tree blake3 " in raw_commit, f"pushed commit missing bolt-tree header:\n{raw_commit}")

        b3_id = _run(["jj-bolt", "id", "main"], cwd=ws1, env=env).stdout.decode().strip()
        _check(HEX64_RE.match(b3_id) is not None, f"invalid BLAKE3 id: {b3_id!r}")
        _run(["jj-bolt", "check", "main", "--expect", b3_id], cwd=ws1, env=env)
        _run(["jj-bolt", "fsck"], cwd=ws1, env=env)
        _run(["jj-bolt", "log", "-r", "main"], cwd=ws1, env=env)
        print("[ok] 2. clone/commit/push carries bolt-tree + id/check/fsck/log")

        # 3. Second clean workspace fetches carrying chain cleanly with 100% ref coverage.
        ws2 = work / "ws2"
        _run(["jj", "git", "clone", str(remote), str(ws2)], cwd=work, env=env)
        cov = _run(["jj-bolt", "coverage", "--verbose"], cwd=ws2, env=env).stdout.decode()
        m = COVERAGE_RE.search(cov)
        _check(m is not None, f"unexpected coverage output:\n{cov}")
        carrying_n, total_n = int(m.group(1)), int(m.group(2))
        _check(total_n >= 1 and carrying_n == total_n, f"expected full carrying coverage ({carrying_n}/{total_n}):\n{cov}")
        _check("plain tip:" not in cov.lower(), f"unexpected plain tip in ws2 coverage:\n{cov}")

        (ws1 / "hello.txt").write_text("second jj-bolt commit\n")
        _run(["jj", "commit", "-m", "second jj-bolt commit"], cwd=ws1, env=env)
        _run(["jj", "bookmark", "set", "main", "-r", "@-"], cwd=ws1, env=env)
        _run(["jj", "git", "push", "--bookmark", "main"], cwd=ws1, env=env)
        b3_id2 = _run(["jj-bolt", "id", "main"], cwd=ws1, env=env).stdout.decode().strip()
        _check(HEX64_RE.match(b3_id2) is not None and b3_id2 != b3_id, f"unexpected second BLAKE3 id: {b3_id2!r}")

        _run(["jj", "git", "fetch"], cwd=ws2, env=env)
        _run(["jj-bolt", "check", "main@origin", "--expect", b3_id2], cwd=ws2, env=env)
        _run(["jj-bolt", "fsck"], cwd=ws2, env=env)
        print("[ok] 3. second workspace jj git fetch verifies carrying chain & coverage")

        # 4. Tamper test: corrupt bolt-tree digest on remote -> jj git fetch fails closed
        #    with a bolt-tree mismatch diagnostic and rolls back both Git and Jujutsu state.
        before_tip = _run(["git", "--git-dir", str(remote), "rev-parse", "refs/heads/main"], cwd=work, env=env).stdout.decode().strip()
        raw_tip = _run(["git", "--git-dir", str(remote), "cat-file", "-p", before_tip], cwd=work, env=env).stdout.decode()
        corrupted = re.sub(
            r"(bolt-tree blake3 [0-9a-f]+ )[0-9a-f]{64}",
            lambda match: match.group(1) + ("0" * 64 if not match.group(0).endswith("0" * 64) else "f" * 64),
            raw_tip,
            count=1,
        )
        _check(corrupted != raw_tip, "failed to mutate bolt-tree line")
        bad_oid = _run(
            ["git", "--git-dir", str(remote), "hash-object", "-t", "commit", "-w", "--stdin"],
            cwd=work,
            env=env,
            stdin_bytes=corrupted.encode("utf-8"),
        ).stdout.decode().strip()
        _run(["git", "--git-dir", str(remote), "update-ref", "refs/heads/main", bad_oid], cwd=work, env=env)

        tamper_proc = _run(["jj", "git", "fetch"], cwd=ws2, env=env, expect_nonzero=True)
        err_text = (tamper_proc.stdout + tamper_proc.stderr).decode("utf-8", "replace")
        err_lower = err_text.lower()
        _check(
            "bolt-tree" in err_lower and "mismatch" in err_lower,
            f"tamper fetch did not report bolt-tree mismatch diagnostic:\n{err_text}",
        )
        ws2_git = Path(_run(["jj", "git", "root"], cwd=ws2, env=env).stdout.decode().strip())
        fetched_ref = _run(["git", "--git-dir", str(ws2_git), "rev-parse", "refs/remotes/origin/main"], cwd=work, env=env).stdout.decode().strip()
        _check(fetched_ref == before_tip, f"tampered Git tracking ref was not rolled back: got {fetched_ref}, want {before_tip}")
        jj_origin_tip = _run(
            ["jj", "log", "-r", "main@origin", "--no-graph", "-T", 'commit_id ++ "\\n"'],
            cwd=ws2,
            env=env,
        ).stdout.decode().strip()
        _check(jj_origin_tip == before_tip, f"tampered jj main@origin bookmark advanced: got {jj_origin_tip}, want {before_tip}")
        print("[ok] 4. tampered remote bolt-tree rejected fail-closed with Git & jj rollback")

        # 5. Cross-boundary smuggling commands (pass + tamper fail).
        comment = _run(["jj-bolt", "forge-comment", "main"], cwd=ws1, env=env).stdout
        _run(["jj-bolt", "verify-forge-comment", "main"], cwd=ws1, env=env, stdin_bytes=comment)
        bad_comment = comment.replace(b3_id2.encode(), b"0" * 64 if b3_id2 != "0" * 64 else b"f" * 64)
        _run(["jj-bolt", "verify-forge-comment", "main"], cwd=ws1, env=env, stdin_bytes=bad_comment, expect_rc=1)

        tag_out = _run(["jj-bolt", "tag-name", "v1.0.0", "main"], cwd=ws1, env=env).stdout.decode().strip()
        _check(tag_out == f"v1.0.0+blake3-{b3_id2}", f"unexpected tag-name: {tag_out!r}")

        # Verify `--with-template` actually renders `[bolt]` via the default `jj log` template.
        _run(["jj", "bookmark", "create", tag_out, "-r", "main"], cwd=ws1, env=env)
        default_log = _run(["jj", "log", "-r", "main"], cwd=ws1, env=env).stdout.decode("utf-8", "replace")
        _check("[bolt]" in default_log, f"default jj log template did not render [bolt] badge:\n{default_log}")

        patch_hdrs = _run(["jj-bolt", "patch-headers", "main"], cwd=ws1, env=env).stdout
        _run(["jj-bolt", "verify-patch-headers", "main"], cwd=ws1, env=env, stdin_bytes=patch_hdrs)
        bad_hdrs = patch_hdrs.replace(b3_id2.encode(), b"0" * 64 if b3_id2 != "0" * 64 else b"f" * 64)
        _run(["jj-bolt", "verify-patch-headers", "main"], cwd=ws1, env=env, stdin_bytes=bad_hdrs, expect_rc=1)
        print("[ok] 5. forge-comment, tag-name, [bolt] template badge, and patch-headers")

        # 6. Native Git SHA-256 repository: clone, fetch, push, verify, tamper rejection,
        #    and format-aware release metadata with real 64-hex OIDs throughout.
        remote256 = work / "remote256.git"
        seed256 = work / "seed256"
        ws256 = work / "ws256"
        _run(["git", "init", "--bare", "--object-format=sha256", "--initial-branch=main", str(remote256)], cwd=work, env=env)
        _run(["git", "init", "--object-format=sha256", "--initial-branch=main", str(seed256)], cwd=work, env=env)
        _run(["git", "config", "user.name", "Smoke User"], cwd=seed256, env=env)
        _run(["git", "config", "user.email", "smoke@example.invalid"], cwd=seed256, env=env)
        (seed256 / "seed.txt").write_text("native sha256 seed\n")
        _run(["git", "add", "seed.txt"], cwd=seed256, env=env)
        _run(["git", "commit", "-m", "sha256 seed commit"], cwd=seed256, env=env)
        _run(["git", "remote", "add", "origin", str(remote256)], cwd=seed256, env=env)
        _run(["git", "push", "origin", "main"], cwd=seed256, env=env)

        _run(["jj", "git", "clone", "--object-hash", "sha256", str(remote256), str(ws256)], cwd=work, env=env)
        (ws256 / "bob.txt").write_text("native sha256 jj commit\n")
        _run(["jj", "commit", "-m", "sha256 jj commit"], cwd=ws256, env=env)
        _run(["jj", "bookmark", "set", "main", "-r", "@-"], cwd=ws256, env=env)
        _run(["jj", "git", "push", "--bookmark", "main"], cwd=ws256, env=env)
        _run(["jj", "git", "fetch"], cwd=ws256, env=env)

        raw256 = _run(["git", "--git-dir", str(remote256), "cat-file", "-p", "refs/heads/main"], cwd=work, env=env).stdout.decode()
        tree256 = raw256.split("\n", 1)[0].removeprefix("tree ")
        _check(len(tree256) == 64, f"expected a 64-hex SHA-256 tree OID, got {tree256!r}")
        _check(f"bolt-tree blake3 {tree256} " in raw256, f"missing native SHA-256 bolt-tree header:\n{raw256}")
        _check("bolt-parent blake3 " in raw256, f"missing SHA-256 bolt-parent header:\n{raw256}")
        _check("change-id " in raw256, f"jj change-id was not preserved in SHA-256 commit:\n{raw256}")
        b3_256 = _run(["jj-bolt", "id", "main"], cwd=ws256, env=env).stdout.decode().strip()
        _check(HEX64_RE.match(b3_256) is not None, f"invalid SHA-256-repo BLAKE3 id: {b3_256!r}")
        _run(["jj-bolt", "check", "main", "--expect", b3_256, "--no-shallow"], cwd=ws256, env=env)
        _run(["jj-bolt", "fsck"], cwd=ws256, env=env)
        meta256 = _run(["jj-bolt", "release-meta", "main", "--format", "cargo"], cwd=ws256, env=env).stdout.decode()
        _check("git-commit-sha256" in meta256, f"missing SHA-256 release metadata:\n{meta256}")

        corrupted256 = re.sub(
            r"(bolt-tree blake3 [0-9a-f]+ )[0-9a-f]{64}",
            lambda match: match.group(1) + ("0" * 64 if not match.group(0).endswith("0" * 64) else "f" * 64),
            raw256,
            count=1,
        )
        _check(corrupted256 != raw256, "failed to mutate SHA-256 bolt-tree line")
        bad256 = _run(
            ["git", "--git-dir", str(remote256), "hash-object", "-t", "commit", "-w", "--stdin"],
            cwd=work,
            env=env,
            stdin_bytes=corrupted256.encode("utf-8"),
        ).stdout.decode().strip()
        _check(len(bad256) == 64, f"expected 64-hex tampered object id, got {bad256!r}")
        _run(["git", "--git-dir", str(remote256), "update-ref", "refs/heads/main", bad256], cwd=work, env=env)
        bad_clone = _run(
            ["jj", "git", "clone", "--object-hash", "sha256", str(remote256), str(work / "ws256-tampered")],
            cwd=work,
            env=env,
            expect_nonzero=True,
        )
        err256 = (bad_clone.stdout + bad_clone.stderr).decode("utf-8", "replace").lower()
        _check("mismatch" in err256, f"tampered SHA-256 clone did not fail closed:\n{err256}")
        print("[ok] 6. native SHA-256 clone/fetch/push/verify/tamper/metadata (64-hex OIDs)")

        # 7. Policy (`--missing error` enforced on plain fetch) + clean disable restores pre-enable user config.
        _run(["jj-bolt", "policy", "--missing", "error"], cwd=ws2, env=env)
        pol_val = _run(
            ["git", "--git-dir", str(ws2_git), "config", "--local", "--get", "bolt.missing"],
            cwd=work,
            env=env,
        ).stdout.decode().strip()
        _check(pol_val == "error", f"expected bolt.missing=error in ws2 git config, got {pol_val!r}")
        # Create a plain (headerless) branch on remote and verify ws2 rejects it under bolt.missing=error.
        _run(["git", "checkout", "-b", "unmarked-tip"], cwd=seed, env=env)
        (seed / "plain.txt").write_text("plain commit\n")
        _run(["git", "add", "plain.txt"], cwd=seed, env=env)
        _run(["git", "commit", "-m", "headerless commit"], cwd=seed, env=env)
        _run(["git", "push", "origin", "unmarked-tip"], cwd=seed, env=env)
        _run(["git", "--git-dir", str(remote), "update-ref", "refs/heads/main", before_tip], cwd=work, env=env)
        plain_proc = _run(["jj", "git", "fetch", "--branch", "unmarked-tip"], cwd=ws2, env=env, expect_nonzero=True)
        plain_err = (plain_proc.stdout + plain_proc.stderr).decode("utf-8", "replace").lower()
        _check(
            "has no blake3 bolt headers" in plain_err and "bolt.missing=error" in plain_err,
            f"bolt.missing=error did not report missing-header rejection:\n{plain_err}",
        )
        ref_proc = _run(
            ["git", "--git-dir", str(ws2_git), "for-each-ref", "--format=%(refname)"],
            cwd=work,
            env=env,
        )
        _check(
            ref_proc.stderr == b"",
            f"unexpected stderr enumerating ws2 refs after rejection: {ref_proc.stderr.decode('utf-8', 'replace')}",
        )
        all_refs = ref_proc.stdout.decode("utf-8", "replace").splitlines()
        _check(
            "refs/remotes/origin/unmarked-tip" not in all_refs,
            f"unmarked-tip Git tracking ref leaked after rejection: {all_refs}",
        )
        _check(
            not os.path.lexists(ws2_git / "refs/remotes/origin/unmarked-tip"),
            "loose refs/remotes/origin/unmarked-tip path remained after rejection",
        )
        bms = _run(["jj", "bookmark", "list", "--all-remotes"], cwd=ws2, env=env).stdout.decode("utf-8", "replace")
        _check("unmarked-tip" not in bms, f"unmarked-tip bookmark leaked into jj after rejection:\n{bms}")

        _run(["jj-bolt", "disable", "--user"], cwd=work, env=env)
        cfg_after = _user_config_text(work, env)
        for removed_key in ("jj-bolt-git", "aliases.bolt", "bolt_badge", "templates.log"):
            _check(removed_key not in cfg_after, f"disable --user left {removed_key!r} behind in:\n{cfg_after}")
        _check(cfg_after == cfg_before, f"disable --user did not restore pre-enable config:\nbefore:\n{cfg_before}\nafter:\n{cfg_after}")
        print("[ok] 7. policy --missing error enforced & disable --user full config cleanup")

    print("JJ_BOLT_SMOKE_USER_ENV: ALL 7 WORKFLOWS PASS")


def main() -> int:
    ap = argparse.ArgumentParser(description="Clean-$HOME real-user CLI smoke test for jj-bolt")
    ap.add_argument("--bin-dir", help="directory containing built jj-bolt and jj-bolt-git binaries")
    args = ap.parse_args()
    run_smoke(_resolve_bin_dir(args.bin_dir))
    return 0


if __name__ == "__main__":
    sys.exit(main())
