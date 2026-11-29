#!/usr/bin/env python3
"""Planted-fault negative controls for jj-bolt.

Copies the repository to a private temporary directory, plants one security
regression at a time, and requires `cargo nextest run --locked` to fail with
at least one failing test for every planted fault.
"""

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

FAULTS = [
    (
        "skip_fetch_verification",
        "src/shim.rs",
        "    for u in &updated_refs {\n        if let Err(msg) = verify_fetched_ref(&mut repo, &ctx, u, &missing_policy, &mut warnings) {",
        "    for u in &updated_refs {\n        let _ = (&mut repo, &ctx, u, &missing_policy, &mut warnings);\n        if let Err::<(), String>(msg) = Ok(()) {",
    ),
    (
        "skip_fetch_rollback",
        "src/shim.rs",
        "        rollback_fetched_refs(real_git, &repo.git_dir, &updated_refs);",
        "        let _ = (real_git, &repo.git_dir, &updated_refs);",
    ),
    (
        "skip_push_stamping",
        "src/shim.rs",
        "                    let stamped_oid = add_blake3_headers_to_commit(&mut repo, &target_oid)?;",
        "                    let stamped_oid = target_oid;",
    ),
    (
        "skip_id_verification",
        "src/cli.rs",
        "    let rep = verify_commit_chain(&mut repo, &ctx, &commit_oid, None, true, true).map_err(|e| e.message)?;\n    let dig = rep.digest.ok_or_else(|| \"missing computed tip digest\".to_string())?;",
        "    let mut cache = git_bolt::chain::DigestCache::memory_only();\n    let dig = git_bolt::chain::compute_commit_digest(&mut repo, &ctx, &commit_oid, &mut cache).map_err(|e| e.message)?;",
    ),
]


def run_control(name: str, rel_path: str, old: str, new: str) -> bool:
    with tempfile.TemporaryDirectory(prefix=f"jj-bolt-ctrl-{name}-") as tmp:
        stage = Path(tmp) / "repo"
        shutil.copytree(
            ROOT,
            stage,
            ignore=shutil.ignore_patterns(".git", "target"),
        )
        target = stage / rel_path
        src = target.read_text()
        if old not in src:
            print(f"ERROR: control {name}: pattern not found in {rel_path}", file=sys.stderr)
            return False
        target.write_text(src.replace(old, new, 1))
        env = dict(os.environ)
        env["CARGO_TARGET_DIR"] = str(ROOT / "target" / "controls")
        proc = subprocess.run(
            ["cargo", "nextest", "run", "--locked", "--no-fail-fast"],
            cwd=stage,
            env=env,
            capture_output=True,
            text=True,
        )
        if proc.returncode == 100:
            print(f"CAUGHT (as required): {name}")
            return True
        print(f"SURVIVED (BAD!): {name} exited {proc.returncode}", file=sys.stderr)
        print(proc.stderr[-800:], file=sys.stderr)
        return False


def main() -> int:
    ok = True
    for name, rel, old, new in FAULTS:
        if not run_control(name, rel, old, new):
            ok = False
    if not ok:
        return 1
    print(f"ALL {len(FAULTS)} PLANTED-FAULT CONTROLS CAUGHT.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
