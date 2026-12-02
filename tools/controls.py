#!/usr/bin/env python3
"""Planted-fault negative controls for jj-bolt.

Verifies an unmutated baseline passes `cargo nextest run --locked` first (M11),
then copies the repository to a private temporary directory, plants one security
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
        "        for u in &verify_targets {\n            verify_fetched_ref(&mut repo, &ctx, u, &missing_policy, &mut warnings, &mut session)?;\n        }",
        "        let _ = (&mut repo, &ctx, &verify_targets, &missing_policy, &mut warnings, &mut session);",
    ),
    (
        "skip_fetch_rollback",
        "src/shim.rs",
        "        if let Some(gd) = &git_dir_abs\n            && !mutated_refs.is_empty()\n        {\n            rollback_fetched_refs(real_git, gd, &mutated_refs);\n        }",
        "        let _ = (&git_dir_abs, &mutated_refs);",
    ),
    (
        "skip_push_stamping",
        "src/shim.rs",
        "                    let stamped_oid = add_blake3_headers_to_commit(&mut repo, &target_oid)?;",
        "                    let stamped_oid = target_oid;",
    ),
    (
        "skip_id_verification",
        "src/boundaries.rs",
        "    let rep = verify_commit_chain(repo, &ctx, &commit_sha1, None, true, true).map_err(|e| e.message)?;\n    let commit_b3 = rep.digest.ok_or_else(|| \"missing verified commit BLAKE3 digest\".to_string())?;",
        "    let mut c0 = DigestCache::memory_only();\n    let commit_b3 = compute_commit_digest(repo, &ctx, &commit_sha1, &mut c0).map_err(|e| e.message)?;\n    let rep = git_bolt::chain::VerifyReport { commit_oid: commit_sha1, status: git_bolt::chain::CommitmentStatus::Absent, digest: Some(commit_b3), carrying_commits: 0, plain_commits: 0, tip_carries_lines: false, shallow_boundary_hit: false, ancestry: git_bolt::chain::AncestryCoverage::CompleteToRoots, submodules: git_bolt::chain::SubmoduleCoverage::default(), unknown_companion_algorithms: Vec::new() };",
    ),
]


def check_baseline() -> bool:
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(ROOT / "target" / "controls")
    proc = subprocess.run(
        ["cargo", "nextest", "run", "--locked"],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        print(f"ERROR: unmutated baseline FAILED (exit {proc.returncode}); refusing to run negative controls!", file=sys.stderr)
        print(proc.stderr[-1200:], file=sys.stderr)
        return False
    print("BASELINE OK (unmutated suite passes).")
    return True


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
    if not check_baseline():
        return 1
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
