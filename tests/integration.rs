//! End-to-end integration tests for `jj-bolt` against real `jj` and `git`.

#[path = "../tools/require_nextest.rs"]
mod require_nextest;

use git_bolt::chain::add_blake3_headers_to_commit;
use git_bolt::git::{GitRepo, ObjKind, Oid};
use git_bolt::hex::to_hex;
use git_bolt::hooks::fsck_repo;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("jj-bolt-test-{}-{}-{n}", std::process::id(), label));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn jj_bolt_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_jj-bolt"))
}

fn jj_bolt_git_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_jj-bolt-git"))
}

fn path_with_bins() -> std::ffi::OsString {
    let bin_dir = jj_bolt_bin().parent().unwrap().to_path_buf();
    let mut paths = vec![bin_dir];
    if let Some(cur) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&cur));
    }
    std::env::join_paths(paths).expect("join PATH")
}

fn run_git(dir: &Path, home: &Path, args: &[&str]) -> Output {
    let out =
        Command::new("git").args(args).current_dir(dir).env("HOME", home).env("USERPROFILE", home).env("GIT_CONFIG_NOSYSTEM", "1").output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn run_jj_raw(dir: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new("jj")
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("APPDATA", home.join(".config"))
        .env("JJ_CONFIG", home.join(".config/jj/config.toml"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", path_with_bins())
        .output()
        .expect("spawn jj")
}

fn run_jj(dir: &Path, home: &Path, args: &[&str]) -> Output {
    let out = run_jj_raw(dir, home, args);
    assert!(
        out.status.success(),
        "jj {:?} failed in {}:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn run_jj_bolt_raw(dir: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(jj_bolt_bin())
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("APPDATA", home.join(".config"))
        .env("JJ_CONFIG", home.join(".config/jj/config.toml"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", path_with_bins())
        .output()
        .expect("spawn jj-bolt")
}

fn setup_jj_user(home: &Path) {
    fs::create_dir_all(home.join(".config/jj")).unwrap();
    let shim_escaped = jj_bolt_git_bin().display().to_string().replace('\\', "\\\\");
    let cfg = format!("[user]\nname = \"Bob\"\nemail = \"bob@example.com\"\n[git]\nexecutable-path = \"{shim_escaped}\"\n");
    fs::write(home.join(".config/jj/config.toml"), cfg).unwrap();
}

fn create_upstream_with_carrying_commit(root: &Path) -> (PathBuf, Oid) {
    let home = root.join("alice-home");
    let up = root.join("upstream.git");
    let alice = root.join("alice");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&up).unwrap();
    fs::create_dir_all(&alice).unwrap();

    run_git(&up, &home, &["init", "-q", "--bare"]);
    run_git(&alice, &home, &["init", "-q", "-b", "main"]);
    run_git(&alice, &home, &["config", "user.name", "Alice"]);
    run_git(&alice, &home, &["config", "user.email", "alice@example.com"]);
    fs::write(alice.join("hello.txt"), "hello from alice\n").unwrap();
    run_git(&alice, &home, &["add", "."]);
    run_git(&alice, &home, &["commit", "-q", "-m", "c1 from git-bolt"]);

    let mut repo = GitRepo::open(Some(&alice)).unwrap();
    let orig = repo.rev_parse("HEAD").unwrap();
    let stamped = add_blake3_headers_to_commit(&mut repo, &orig).unwrap();
    run_git(&alice, &home, &["update-ref", "refs/heads/main", &to_hex(&stamped), &to_hex(&orig)]);
    run_git(&alice, &home, &["remote", "add", "origin", up.to_str().unwrap()]);
    run_git(&alice, &home, &["push", "-q", "-u", "origin", "main"]);
    (up, stamped)
}

#[test]
fn team_interop_stack_back_to_back_push_and_zero_divergence_fetch() {
    let root = temp_dir("interop");
    let (up, c1_oid) = create_upstream_with_carrying_commit(&root);

    let bob_home = root.join("bob-home");
    fs::create_dir_all(&bob_home).unwrap();
    // Enable via real `jj-bolt enable --user` CLI!
    run_jj(&root, &bob_home, &["config", "set", "--user", "user.name", "Bob"]);
    run_jj(&root, &bob_home, &["config", "set", "--user", "user.email", "bob@example.com"]);
    let en = run_jj_bolt_raw(&root, &bob_home, &["enable", "--user"]);
    assert!(en.status.success(), "enable failed: {}", String::from_utf8_lossy(&en.stderr));

    // Bob clones with plain `jj git clone`.
    let bob = root.join("bob");
    run_jj(&root, &bob_home, &["git", "clone", up.to_str().unwrap(), bob.to_str().unwrap()]);
    run_jj(&bob, &bob_home, &["bookmark", "track", "main", "--remote", "origin"]);

    // Push 1: single commit c2 from jj.
    run_jj(&bob, &bob_home, &["new", "main"]);
    fs::write(bob.join("bob1.txt"), "from jj push 1\n").unwrap();
    run_jj(&bob, &bob_home, &["describe", "-m", "c2 from jj"]);
    run_jj(&bob, &bob_home, &["bookmark", "set", "main", "-r", "@"]);
    run_jj(&bob, &bob_home, &["git", "push", "--bookmark", "main"]);

    // Push 2 (WITHOUT fetching first!): 2-commit stack c3 -> c4!
    fs::write(bob.join("bob2.txt"), "from jj push 2a\n").unwrap();
    run_jj(&bob, &bob_home, &["describe", "-m", "c3 from jj"]);
    run_jj(&bob, &bob_home, &["new"]);
    fs::write(bob.join("bob3.txt"), "from jj push 2b\n").unwrap();
    run_jj(&bob, &bob_home, &["describe", "-m", "c4 from jj"]);
    run_jj(&bob, &bob_home, &["bookmark", "set", "main", "-r", "@"]);
    run_jj(&bob, &bob_home, &["git", "push", "--bookmark", "main"]);

    // Verify upstream has 4 commits, ALL 4 carrying valid BLAKE3 headers & passing `git-bolt fsck`!
    let mut up_repo = GitRepo::open(Some(&up)).unwrap();
    let fsck_msg = fsck_repo(&mut up_repo).expect("upstream git-bolt fsck must pass cleanly");
    assert!(fsck_msg.contains("1 carrying tip(s); 4 carrying commit(s) verified"), "unexpected fsck: {fsck_msg}");

    let rev_out = run_git(&up, &bob_home, &["rev-list", "--reverse", "refs/heads/main"]);
    let revs: Vec<String> = String::from_utf8_lossy(&rev_out.stdout).lines().map(str::to_owned).collect();
    assert_eq!(revs.len(), 4, "expected 4 commits on upstream main, got {revs:?}");
    assert_eq!(revs[0], to_hex(&c1_oid), "existing remote commit c1 must NEVER be rewritten");
    for (i, r) in revs.iter().enumerate() {
        let cat = run_git(&up, &bob_home, &["cat-file", "-p", r]);
        let txt = String::from_utf8_lossy(&cat.stdout);
        assert!(txt.contains("bolt-links blake3-v3 sha1 t="), "commit {i} ({r}) missing bolt-links:\n{txt}");
        if i > 0 {
            assert!(txt.contains(" p="), "commit {i} ({r}) missing parent claim in bolt-links:\n{txt}");
            assert!(txt.contains("change-id "), "jj commit {i} ({r}) must preserve change-id:\n{txt}");
        }
    }

    // Bob runs `jj git fetch`: jj smoothly evolves c2/c3/c4 with ZERO divergence!
    run_jj(&bob, &bob_home, &["git", "fetch"]);
    let log_out = run_jj(&bob, &bob_home, &["log", "-r", "main", "--no-graph", "-T", "commit_id ++ \" \" ++ divergent ++ \"\\n\""]);
    let log_s = String::from_utf8_lossy(&log_out.stdout);
    let log_lines: Vec<&str> = log_s.lines().collect();
    assert_eq!(log_lines.len(), 1, "expected 1 main commit after fetch (zero divergence), got: {log_s}");
    assert_eq!(log_lines[0], format!("{} false", revs[3]), "main must point at stamped c4 without divergence");

    // Verify `jj bolt` alias (`jj bolt fsck`, `jj bolt id main`, `jj bolt check main --expect <id>`, `jj bolt coverage`)!
    let fsck_jj = run_jj(&bob, &bob_home, &["bolt", "fsck"]);
    assert!(String::from_utf8_lossy(&fsck_jj.stdout).contains("verified cleanly"));
    let id_out = run_jj(&bob, &bob_home, &["bolt", "id", "main"]);
    let b3_id = String::from_utf8_lossy(&id_out.stdout).trim().to_owned();
    assert_eq!(b3_id.len(), 64);
    let chk_out = run_jj(&bob, &bob_home, &["bolt", "check", "main", "--expect", &b3_id, "--no-shallow"]);
    assert!(String::from_utf8_lossy(&chk_out.stdout).contains("OK "));
    let cov_out = run_jj(&bob, &bob_home, &["bolt", "coverage"]);
    assert!(String::from_utf8_lossy(&cov_out.stdout).contains("ref tips carry BLAKE3 headers"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn native_sha256_round_trip_push_fetch_and_cli() {
    let root = temp_dir("native-sha256");
    let up = root.join("upstream.git");
    let seed = root.join("seed");
    let home = root.join("bob-home");
    fs::create_dir_all(&up).unwrap();
    fs::create_dir_all(&seed).unwrap();
    fs::create_dir_all(&home).unwrap();

    // Native SHA-256 bare remote + a plain seed commit (40-hex SHA-1 assumptions
    // must not be needed anywhere in clone/fetch/push).
    run_git(&up, &home, &["init", "-q", "--bare", "--object-format=sha256"]);
    run_git(&seed, &home, &["init", "-q", "-b", "main", "--object-format=sha256"]);
    run_git(&seed, &home, &["config", "user.name", "Alice"]);
    run_git(&seed, &home, &["config", "user.email", "alice@example.com"]);
    fs::write(seed.join("seed.txt"), "sha256 seed\n").unwrap();
    run_git(&seed, &home, &["add", "."]);
    run_git(&seed, &home, &["commit", "-q", "-m", "seed"]);
    run_git(&seed, &home, &["remote", "add", "origin", up.to_str().unwrap()]);
    run_git(&seed, &home, &["push", "-q", "-u", "origin", "main"]);

    setup_jj_user(&home);
    let bob = root.join("bob");
    run_jj(&root, &home, &["git", "clone", "--object-hash", "sha256", up.to_str().unwrap(), bob.to_str().unwrap()]);
    run_jj(&bob, &home, &["bookmark", "track", "main", "--remote", "origin"]);

    // Push through jj-bolt-git: the remote must receive a real SHA-256 commit
    // carrying native `bolt-tree`/`bolt-parent` headers (not a SHA-1 fallback).
    run_jj(&bob, &home, &["new", "main", "-m", "bob sha256 commit"]);
    fs::write(bob.join("bob.txt"), "from native sha256 jj\n").unwrap();
    run_jj(&bob, &home, &["bookmark", "set", "main", "-r", "@"]);
    run_jj(&bob, &home, &["git", "push", "--bookmark", "main"]);

    // Back-to-back push without fetching: state must translate the 64-hex lease
    // and reparent the new child onto the first push's stamped SHA-256 twin.
    fs::write(bob.join("bob2.txt"), "second native sha256 jj commit\n").unwrap();
    run_jj(&bob, &home, &["describe", "-m", "second sha256 commit"]);
    run_jj(&bob, &home, &["bookmark", "set", "main", "-r", "@"]);
    run_jj(&bob, &home, &["git", "push", "--bookmark", "main"]);

    let up_tip = String::from_utf8(run_git(&up, &home, &["rev-parse", "refs/heads/main"]).stdout).unwrap().trim().to_owned();
    assert_eq!(up_tip.len(), 64, "upstream must use native SHA-256 OIDs");
    let up_raw = String::from_utf8(run_git(&up, &home, &["cat-file", "-p", "refs/heads/main"]).stdout).unwrap();
    let tree_oid = up_raw.strip_prefix("tree ").and_then(|s| s.lines().next()).unwrap();
    assert_eq!(tree_oid.len(), 64, "commit tree header must use a 64-hex SHA-256 OID:\n{up_raw}");
    assert!(up_raw.contains(&format!("bolt-links blake3-v3 sha256 t={tree_oid}:")), "missing SHA-256 bolt-links header:\n{up_raw}");
    assert!(up_raw.contains(" p="), "missing parent claim in SHA-256 bolt-links header:\n{up_raw}");
    assert!(up_raw.contains("change-id "), "jj change-id must be preserved:\n{up_raw}");

    // git-bolt's format-aware fsck must accept the resulting native SHA-256 chain.
    let mut up_repo = GitRepo::open(Some(&up)).unwrap();
    let fsck_msg = fsck_repo(&mut up_repo).expect("upstream git-bolt fsck must pass on SHA-256");
    assert!(fsck_msg.contains("1 carrying tip(s)"), "unexpected SHA-256 fsck: {fsck_msg}");
    assert!(fsck_msg.contains("2 carrying commit(s) verified"), "unexpected SHA-256 fsck: {fsck_msg}");

    // Bob fetches back the stamped twin and all CLI surfaces use the SHA-256 OID.
    run_jj(&bob, &home, &["git", "fetch"]);
    let bob_tip = String::from_utf8(run_jj(&bob, &home, &["log", "-r", "main", "--no-graph", "-T", "commit_id"]).stdout).unwrap().trim().to_owned();
    assert_eq!(bob_tip, up_tip, "fetch must adopt the stamped SHA-256 commit without divergence");

    let chk = run_jj_bolt_raw(&bob, &home, &["check", "main", "--no-shallow"]);
    assert!(chk.status.success(), "jj-bolt check failed: {}", String::from_utf8_lossy(&chk.stderr));
    let chk_s = String::from_utf8_lossy(&chk.stdout);
    assert!(chk_s.contains("OK "), "unexpected check output: {chk_s}");
    assert!(chk_s.contains("status:  verified"), "unexpected check output: {chk_s}");

    let id = run_jj_bolt_raw(&bob, &home, &["id", "main"]);
    assert!(id.status.success(), "jj-bolt id failed: {}", String::from_utf8_lossy(&id.stderr));
    assert_eq!(String::from_utf8_lossy(&id.stdout).trim().len(), 64);

    let fsck = run_jj_bolt_raw(&bob, &home, &["fsck"]);
    assert!(fsck.status.success(), "jj-bolt fsck failed: {}", String::from_utf8_lossy(&fsck.stderr));
    let fsck_s = String::from_utf8_lossy(&fsck.stdout);
    assert!(fsck_s.contains("verified cleanly"), "unexpected fsck output: {fsck_s}");
    assert!(!fsck_s.contains("(0 carrying BLAKE3 headers)"), "expected stamped refs: {fsck_s}");

    let log = run_jj_bolt_raw(&bob, &home, &["log", "-r", "main"]);
    assert!(log.status.success(), "jj-bolt log failed: {}", String::from_utf8_lossy(&log.stderr));
    assert!(String::from_utf8_lossy(&log.stdout).contains("[bolt ]"), "expected bolt badge in jj-bolt log");

    let meta = run_jj_bolt_raw(&bob, &home, &["release-meta", "main", "--format", "cargo"]);
    assert!(meta.status.success(), "release-meta failed: {}", String::from_utf8_lossy(&meta.stderr));
    let meta_s = String::from_utf8_lossy(&meta.stdout);
    assert!(meta_s.contains("git-commit-sha256"), "SHA-256 release metadata must name its object format: {meta_s}");
    assert!(meta_s.contains(&up_tip), "release-meta must embed the native SHA-256 OID: {meta_s}");

    // Fresh colocated and non-colocated clones must verify the carrying SHA-256 fetch.
    let bob2 = root.join("bob2");
    run_jj(&root, &home, &["git", "clone", "--object-hash", "sha256", up.to_str().unwrap(), bob2.to_str().unwrap()]);
    let bob_nc = root.join("bob-noncolocated");
    run_jj(&root, &home, &["git", "clone", "--object-hash", "sha256", "--no-colocate", up.to_str().unwrap(), bob_nc.to_str().unwrap()]);
    assert!(!bob_nc.join(".git").exists(), "SHA-256 clone must remain non-colocated");
    let nc_id = run_jj_bolt_raw(&bob_nc, &home, &["id", "main@origin"]);
    assert!(nc_id.status.success(), "non-colocated SHA-256 jj-bolt id failed: {}", String::from_utf8_lossy(&nc_id.stderr));
    assert_eq!(String::from_utf8_lossy(&nc_id.stdout).trim(), String::from_utf8_lossy(&id.stdout).trim());

    // Tamper with the carrying header on the SHA-256 remote: a fresh clone must
    // fail closed, proving the SHA-256 fetch path really verifies (not stand-aside).
    let mut up_repo = GitRepo::open(Some(&up)).unwrap();
    let tip_oid = up_repo.rev_parse_oid("refs/heads/main").unwrap();
    let (_, raw) = up_repo.read_object_oid(&tip_oid).unwrap();
    let raw_s = String::from_utf8(raw).unwrap();
    let mut lines = raw_s.lines();
    let mut forged = String::new();
    let mut replaced = false;
    for line in lines.by_ref() {
        if line.starts_with("bolt-links blake3-v3 ") {
            let mut chars: Vec<char> = line.chars().collect();
            let last = chars.len() - 1;
            chars[last] = if chars[last] == '0' { '1' } else { '0' };
            forged.extend(chars);
            forged.push('\n');
            replaced = true;
        } else {
            forged.push_str(line);
            forged.push('\n');
        }
    }
    assert!(replaced, "could not find bolt-links header to tamper with");
    let forged_oid = up_repo.hash_object_write_oid(ObjKind::Commit, forged.as_bytes()).unwrap();
    run_git(&up, &home, &["update-ref", "refs/heads/main", &forged_oid.to_hex()]);

    // Existing SHA-256 clones must roll the mutated staging ref back on failed fetch.
    let bad_fetch = run_jj_raw(&bob2, &home, &["git", "fetch"]);
    assert!(!bad_fetch.status.success(), "tampered SHA-256 fetch must fail closed");
    let fetch_err = String::from_utf8_lossy(&bad_fetch.stderr);
    assert!(fetch_err.contains("mismatch"), "expected fetch verification failure, got:\n{fetch_err}");
    let after_rollback = String::from_utf8(run_git(&bob2, &home, &["rev-parse", "refs/remotes/origin/main"]).stdout).unwrap().trim().to_owned();
    assert_eq!(after_rollback, up_tip, "SHA-256 fetch must roll back to the last verified OID");

    let bob3 = root.join("bob3");
    let bad_clone = run_jj_raw(&root, &home, &["git", "clone", "--object-hash", "sha256", up.to_str().unwrap(), bob3.to_str().unwrap()]);
    assert!(!bad_clone.status.success(), "tampered SHA-256 clone must fail closed");
    let bad_err = String::from_utf8_lossy(&bad_clone.stderr);
    assert!(bad_err.contains("mismatch") || bad_err.contains("UNVERIFIED"), "expected verification failure, got:\n{bad_err}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn native_sha256_shallow_plain_boundary_warns_without_fabricating_chain() {
    let root = temp_dir("native-sha256-shallow");
    let up = root.join("upstream.git");
    let seed = root.join("seed");
    let home = root.join("home");
    fs::create_dir_all(&up).unwrap();
    fs::create_dir_all(&seed).unwrap();
    fs::create_dir_all(&home).unwrap();

    run_git(&up, &home, &["init", "-q", "--bare", "--object-format=sha256"]);
    run_git(&seed, &home, &["init", "-q", "-b", "main", "--object-format=sha256"]);
    run_git(&seed, &home, &["config", "user.name", "Alice"]);
    run_git(&seed, &home, &["config", "user.email", "alice@example.com"]);
    for i in 1..=3 {
        fs::write(seed.join("history.txt"), format!("commit {i}\n")).unwrap();
        run_git(&seed, &home, &["add", "."]);
        run_git(&seed, &home, &["commit", "-q", "-m", &format!("c{i}")]);
    }
    run_git(&seed, &home, &["remote", "add", "origin", up.to_str().unwrap()]);
    run_git(&seed, &home, &["push", "-q", "-u", "origin", "main"]);

    setup_jj_user(&home);
    let bob = root.join("bob");
    run_jj(&root, &home, &["git", "clone", "--object-hash", "sha256", "--depth", "1", up.to_str().unwrap(), bob.to_str().unwrap()]);
    run_jj(&bob, &home, &["bookmark", "track", "main", "--remote", "origin"]);
    run_jj(&bob, &home, &["new", "main", "-m", "shallow child"]);
    fs::write(bob.join("child.txt"), "child\n").unwrap();
    run_jj(&bob, &home, &["bookmark", "set", "main", "-r", "@"]);
    let push = run_jj_raw(&bob, &home, &["git", "push", "--bookmark", "main"]);
    assert!(push.status.success(), "shallow SHA-256 push should fall back to plain under bolt.missing=ignore: {}", String::from_utf8_lossy(&push.stderr));
    assert!(
        String::from_utf8_lossy(&push.stderr).contains(".git/shallow"),
        "expected explicit shallow-boundary warning: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    let raw = String::from_utf8(run_git(&up, &home, &["cat-file", "-p", "refs/heads/main"]).stdout).unwrap();
    assert!(
        !raw.contains("bolt-links blake3-v3 ") && !raw.contains("bolt-tree blake3 "),
        "must not fabricate a canonical chain past a shallow plain boundary:\n{raw}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn push_rejects_local_forged_carrying_commit_and_stamps_force_refspecs() {
    let root = temp_dir("push-forged-and-force");
    let (up, c1_oid) = create_upstream_with_carrying_commit(&root);
    let home = root.join("bob-home");
    setup_jj_user(&home);

    let bob = root.join("bob");
    run_jj(&root, &home, &["git", "clone", up.to_str().unwrap(), bob.to_str().unwrap()]);

    // 1. Seed a locally present syntactically carrying commit whose bolt-tree digest is forged.
    // Even though it already carries headers (so stamping does not rewrite it), pushing it
    // through jj-bolt-git MUST fail closed and never publish the invalid chain to upstream.
    let mut bob_repo = GitRepo::open(Some(&bob)).unwrap();
    let (_, raw_c1) = bob_repo.read_object(&c1_oid).unwrap();
    let raw_s = String::from_utf8(raw_c1).unwrap();
    let mut forged = String::new();
    let mut replaced = false;
    for line in raw_s.lines() {
        if line.starts_with("bolt-links blake3-v3 ") {
            let mut chars: Vec<char> = line.chars().collect();
            let last = chars.len() - 1;
            chars[last] = if chars[last] == '0' { '1' } else { '0' };
            forged.extend(chars);
            forged.push('\n');
            replaced = true;
        } else {
            forged.push_str(line);
            forged.push('\n');
        }
    }
    assert!(replaced, "expected bolt-links line on carrying commit");
    let forged_oid = bob_repo.hash_object_write(ObjKind::Commit, forged.as_bytes()).unwrap();

    let forged_push = Command::new(jj_bolt_git_bin())
        .args([
            "--git-dir",
            bob.join(".git").to_str().unwrap(),
            "push",
            "--porcelain",
            "--no-verify",
            "--",
            "origin",
            &format!("{}:refs/heads/forged", to_hex(&forged_oid)),
        ])
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(!forged_push.status.success(), "pushing a locally forged carrying commit must fail closed");
    let forged_err = String::from_utf8_lossy(&forged_push.stderr);
    assert!(forged_err.contains("mismatch"), "expected mismatch diagnostic, got:\n{forged_err}");
    let up_forged = Command::new("git").args(["--git-dir", up.to_str().unwrap(), "show-ref", "--verify", "refs/heads/forged"]).output().unwrap();
    assert!(!up_forged.status.success(), "forged carrying commit must never reach upstream");

    // 2. Force-push refspec (`+<oid>:refs/heads/...`) must be stamped rather than silently bypassed.
    let c1_tree = bob_repo.rev_parse(&format!("{}^{{tree}}", to_hex(&c1_oid))).unwrap();
    let plain_child = format!(
        "tree {}\nparent {}\nauthor Bob <bob@example.com> 300 +0000\ncommitter Bob <bob@example.com> 300 +0000\n\nforce child\n",
        to_hex(&c1_tree),
        to_hex(&c1_oid)
    );
    let plain_oid = bob_repo.hash_object_write(ObjKind::Commit, plain_child.as_bytes()).unwrap();
    let force_push = Command::new(jj_bolt_git_bin())
        .args([
            "--git-dir",
            bob.join(".git").to_str().unwrap(),
            "push",
            "--porcelain",
            "--no-verify",
            "--",
            "origin",
            &format!("+{}:refs/heads/forced", to_hex(&plain_oid)),
        ])
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(force_push.status.success(), "force push failed: {}", String::from_utf8_lossy(&force_push.stderr));
    let up_forced = String::from_utf8(run_git(&up, &home, &["cat-file", "-p", "refs/heads/forced"]).stdout).unwrap();
    assert!(up_forced.contains("bolt-links blake3-v3 sha1 t="), "force-pushed commit must carry bolt-links:\n{up_forced}");
    assert!(up_forced.contains(" p="), "force-pushed commit must carry parent claim in bolt-links:\n{up_forced}");

    // 3. Exported GIT_OBJECT_DIRECTORY pointing elsewhere must be scrubbed by the shim on fetch.
    let decoy = root.join("decoy-objects");
    fs::create_dir_all(&decoy).unwrap();
    let fetch_with_env = Command::new(jj_bolt_git_bin())
        .args(["--git-dir", bob.join(".git").to_str().unwrap(), "fetch", "--porcelain", "origin"])
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OBJECT_DIRECTORY", &decoy)
        .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &decoy)
        .output()
        .unwrap();
    assert!(fetch_with_env.status.success(), "shim fetch must scrub poisoned GIT_OBJECT_DIRECTORY: {}", String::from_utf8_lossy(&fetch_with_env.stderr));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tampered_fetch_and_clone_fail_closed_and_roll_back_atomically() {
    let root = temp_dir("tamper");
    let (up, c1_oid) = create_upstream_with_carrying_commit(&root);
    let home = root.join("bob-home");
    setup_jj_user(&home);

    // Clone honest upstream first.
    let bob = root.join("bob");
    run_jj(&root, &home, &["git", "clone", up.to_str().unwrap(), bob.to_str().unwrap()]);

    // Poison upstream: create branch `evil` whose commit keeps c1's bolt-tree header but swaps the tree!
    let mut up_repo = GitRepo::open(Some(&up)).unwrap();
    let evil_blob = up_repo.hash_object_write(ObjKind::Blob, b"EVIL PAYLOAD\n").unwrap();
    let mut evil_tree_raw = b"100644 hello.txt\0".to_vec();
    evil_tree_raw.extend_from_slice(&evil_blob);
    let evil_tree = up_repo.hash_object_write(ObjKind::Tree, &evil_tree_raw).unwrap();
    let c1_tree = up_repo.rev_parse(&format!("{}^{{tree}}", to_hex(&c1_oid))).unwrap();
    let raw_c1 = String::from_utf8(up_repo.read_object(&c1_oid).unwrap().1).unwrap();
    let forged_raw = raw_c1.replace(&to_hex(&c1_tree), &to_hex(&evil_tree));
    let forged_oid = up_repo.hash_object_write(ObjKind::Commit, forged_raw.as_bytes()).unwrap();
    run_git(&up, &home, &["update-ref", "refs/heads/evil", &to_hex(&forged_oid)]);

    // 1. Existing `jj` repo runs `jj git fetch` -> MUST fail closed AND roll back `evil` staging ref!
    let fetch_out = run_jj_raw(&bob, &home, &["git", "fetch"]);
    assert!(!fetch_out.status.success(), "jj git fetch must abort on tampered carrying commit!");
    let stderr = String::from_utf8_lossy(&fetch_out.stderr);
    assert!(stderr.contains("bolt-links t mismatch") || stderr.contains("bolt-tree mismatch"), "expected bolt-links/bolt-tree mismatch, got:\n{stderr}");

    // Verify atomic rollback: `refs/jj/remote-bookmarks/origin/evil` MUST NOT exist!
    let check_ref = Command::new("git")
        .args(["--git-dir", bob.join(".git").to_str().unwrap(), "show-ref", "--verify", "refs/jj/remote-bookmarks/origin/evil"])
        .output()
        .unwrap();
    assert!(!check_ref.status.success(), "tampered staging ref must be rolled back on fetch failure");

    // 2. Fresh `jj git clone` from poisoned upstream -> MUST abort before writing working copy!
    let fresh = root.join("fresh-clone");
    let clone_out = run_jj_raw(&root, &home, &["git", "clone", up.to_str().unwrap(), fresh.to_str().unwrap()]);
    assert!(!clone_out.status.success(), "jj git clone must abort on tampered carrying commit!");
    assert!(!fresh.join("hello.txt").exists(), "working copy must not be populated on aborted clone");

    // 3. `jj-bolt id` on a tampered carrying commit directly inside a repo MUST fail closed (H1)!
    run_git(&bob, &home, &["fetch", "-q", up.to_str().unwrap(), &format!("{}:refs/heads/forged-local", to_hex(&forged_oid))]);
    let bad_id = run_jj_bolt_raw(&bob, &home, &["id", &to_hex(&forged_oid)]);
    assert!(!bad_id.status.success(), "jj-bolt id must fail closed on forged carrying commit");
    let bad_id_err = String::from_utf8_lossy(&bad_id.stderr);
    assert!(bad_id_err.contains("bolt-links t mismatch") || bad_id_err.contains("bolt-tree mismatch"), "unexpected stderr:\n{bad_id_err}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn non_colocated_jj_repo_and_strict_policy_and_disable() {
    let root = temp_dir("noncoloc");
    let (up, _c1) = create_upstream_with_carrying_commit(&root);
    let home = root.join("bob-home");
    setup_jj_user(&home);

    // Non-colocated clone (`.jj/repo/store/git` instead of `.git`)!
    let bob = root.join("bob-noncoloc");
    run_jj(&root, &home, &["git", "clone", "--no-colocate", up.to_str().unwrap(), bob.to_str().unwrap()]);
    assert!(!bob.join(".git").exists(), "should be non-colocated");
    run_jj(&bob, &home, &["bookmark", "track", "main", "--remote", "origin"]);

    // Commit & push from non-colocated jj repo!
    run_jj(&bob, &home, &["new", "main"]);
    fs::write(bob.join("nc.txt"), "non-colocated\n").unwrap();
    run_jj(&bob, &home, &["describe", "-m", "non-colocated commit"]);
    run_jj(&bob, &home, &["bookmark", "set", "main", "-r", "@"]);
    run_jj(&bob, &home, &["git", "push", "--bookmark", "main"]);

    let mut up_repo = GitRepo::open(Some(&up)).unwrap();
    let fsck_msg = fsck_repo(&mut up_repo).unwrap();
    assert!(fsck_msg.contains("1 carrying tip(s); 2 carrying commit(s) verified"), "unexpected fsck: {fsck_msg}");

    // Enable `bolt.missing = error` via `jj-bolt policy` in non-colocated repo!
    let pol = run_jj_bolt_raw(&bob, &home, &["policy", "--missing", "error", "--local"]);
    assert!(pol.status.success(), "policy failed: {}", String::from_utf8_lossy(&pol.stderr));

    // Add a headerless commit to upstream on branch `plain-only`; fetch MUST fail closed & roll back!
    let up_repo2 = GitRepo::open(Some(&up)).unwrap();
    let tip = up_repo2.rev_parse("refs/heads/main").unwrap();
    let tree = up_repo2.rev_parse("refs/heads/main^{tree}").unwrap();
    let plain_raw = format!("tree {}\nparent {}\nauthor S <s@e> 100 +0000\ncommitter S <s@e> 100 +0000\n\nplain headerless\n", to_hex(&tree), to_hex(&tip));
    let plain_oid = up_repo2.hash_object_write(ObjKind::Commit, plain_raw.as_bytes()).unwrap();
    run_git(&up, &home, &["update-ref", "refs/heads/plain-only", &to_hex(&plain_oid)]);

    let fetch_err = run_jj_raw(&bob, &home, &["git", "fetch"]);
    assert!(!fetch_err.status.success(), "bolt.missing=error must reject headerless remote branch");
    assert!(String::from_utf8_lossy(&fetch_err.stderr).contains("no BLAKE3 bolt headers"));

    // Test `+blake3-<wrong>` refname pin rejection under default `ignore` policy!
    let pol_ig = run_jj_bolt_raw(&bob, &home, &["policy", "--missing", "ignore", "--local"]);
    assert!(pol_ig.status.success());
    let wrong_pin = format!("refs/heads/pinned+blake3-{}", "00".repeat(32));
    run_git(&up, &home, &["update-ref", &wrong_pin, &to_hex(&tip)]);
    let fetch_pin = run_jj_raw(&bob, &home, &["git", "fetch"]);
    assert!(!fetch_pin.status.success(), "wrong +blake3- refname pin must abort fetch even under ignore policy");
    assert!(String::from_utf8_lossy(&fetch_pin.stderr).contains("BLAKE3 digest mismatch"));

    // Test `jj-bolt enable` preserves & `disable` restores a custom pre-existing `git.executable-path`!
    let home2 = root.join("restore-home");
    fs::create_dir_all(&home2).unwrap();
    run_jj(&root, &home2, &["config", "set", "--user", "git.executable-path", "/custom/bin/my-git"]);
    assert!(run_jj_bolt_raw(&root, &home2, &["enable", "--user"]).status.success());
    assert!(run_jj_bolt_raw(&root, &home2, &["disable", "--user"]).status.success());
    let restored = run_jj(&root, &home2, &["config", "get", "git.executable-path"]);
    assert_eq!(String::from_utf8_lossy(&restored.stdout).trim(), "/custom/bin/my-git");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn signed_commits_and_remote_plain_history_untouched_on_push() {
    let root = temp_dir("signed-and-remote");
    let home = root.join("home");
    let up = root.join("up.git");
    let seed = root.join("seed");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&up).unwrap();
    fs::create_dir_all(&seed).unwrap();

    // Seed upstream with an UNSTAMPED (plain) commit c0!
    run_git(&up, &home, &["init", "-q", "--bare"]);
    run_git(&seed, &home, &["init", "-q", "-b", "main"]);
    run_git(&seed, &home, &["config", "user.name", "Sam"]);
    run_git(&seed, &home, &["config", "user.email", "sam@example.com"]);
    fs::write(seed.join("old.txt"), "legacy plain commit\n").unwrap();
    run_git(&seed, &home, &["add", "."]);
    run_git(&seed, &home, &["commit", "-q", "-m", "plain c0"]);
    let c0_hex = String::from_utf8_lossy(&run_git(&seed, &home, &["rev-parse", "HEAD"]).stdout).trim().to_owned();
    run_git(&seed, &home, &["remote", "add", "origin", up.to_str().unwrap()]);
    run_git(&seed, &home, &["push", "-q", "-u", "origin", "main"]);

    // Bob clones with jj-bolt, creates a new branch `feat` off plain c0, and pushes!
    setup_jj_user(&home);
    let bob = root.join("bob");
    run_jj(&root, &home, &["git", "clone", up.to_str().unwrap(), bob.to_str().unwrap()]);
    run_jj(&bob, &home, &["new", "main@origin"]);
    fs::write(bob.join("feat.txt"), "new feature\n").unwrap();
    run_jj(&bob, &home, &["describe", "-m", "feat c1"]);
    run_jj(&bob, &home, &["bookmark", "create", "feat", "-r", "@"]);
    run_jj(&bob, &home, &["git", "push", "--bookmark", "feat"]);

    // Verify c0 was NOT rewritten, and feat's c1 carries bolt-tree + bolt-parent anchoring c0!
    let revs: Vec<String> =
        String::from_utf8_lossy(&run_git(&up, &home, &["rev-list", "--reverse", "refs/heads/feat"]).stdout).lines().map(str::to_owned).collect();
    assert_eq!(revs.len(), 2);
    assert_eq!(revs[0], c0_hex, "already-remote plain commit c0 must NEVER be rewritten");
    let cat_c1 = String::from_utf8_lossy(&run_git(&up, &home, &["cat-file", "-p", &revs[1]]).stdout).into_owned();
    assert!(cat_c1.contains("bolt-links blake3-v3 sha1 t="), "expected v3 bolt-links header:\n{cat_c1}");
    assert!(cat_c1.contains(" p="), "expected parent claim in bolt-links:\n{cat_c1}");

    // Verify a commit carrying `gpgsig` is left completely untouched on push!
    let up_repo = GitRepo::open(Some(&up)).unwrap();
    let tree = up_repo.rev_parse("refs/heads/main^{tree}").unwrap();
    let signed_raw = format!(
        "tree {}\nparent {}\nauthor S <s@e> 200 +0000\ncommitter S <s@e> 200 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n fake\n -----END PGP SIGNATURE-----\n\nsigned commit\n",
        to_hex(&tree),
        c0_hex
    );
    let bob_repo = GitRepo::open(Some(&bob)).unwrap();
    let signed_oid = bob_repo.hash_object_write(ObjKind::Commit, signed_raw.as_bytes()).unwrap();
    // Push signed_oid directly via `jj-bolt-git` shim (simulating `jj git push` of a signed commit)!
    let push_signed = Command::new(jj_bolt_git_bin())
        .args([
            "--git-dir",
            bob.join(".git").to_str().unwrap(),
            "push",
            "--porcelain",
            "--no-verify",
            "--",
            "origin",
            &format!("{}:refs/heads/signed-branch", to_hex(&signed_oid)),
        ])
        .output()
        .unwrap();
    assert!(push_signed.status.success(), "signed push failed: {}", String::from_utf8_lossy(&push_signed.stderr));
    let up_signed = String::from_utf8_lossy(&run_git(&up, &home, &["rev-parse", "refs/heads/signed-branch"]).stdout).trim().to_owned();
    assert_eq!(up_signed, to_hex(&signed_oid), "gpgsig-signed commit must NOT be modified");

    // Verify a REAL server-rejected push (stale --force-with-lease using an existing commit OID
    // `signed_oid` which differs from remote main's `c0_hex` so `git push` actually runs and gets rejected!)
    // does NOT record a lease (F3)!
    let stale_push = Command::new(jj_bolt_git_bin())
        .args([
            "--git-dir",
            bob.join(".git").to_str().unwrap(),
            "push",
            "--porcelain",
            "--no-verify",
            &format!("--force-with-lease=refs/heads/main:{}", to_hex(&signed_oid)),
            "--",
            "origin",
            &format!("{}:refs/heads/main", revs[1]),
        ])
        .output()
        .unwrap();
    assert!(!stale_push.status.success(), "stale lease push must fail at server");
    let stale_stdout = String::from_utf8_lossy(&stale_push.stdout);
    assert!(
        stale_stdout.contains("[rejected]") || String::from_utf8_lossy(&stale_push.stderr).contains("rejected"),
        "expected actual server rejection:\nstdout={stale_stdout}\nstderr={}",
        String::from_utf8_lossy(&stale_push.stderr)
    );
    let st = jj_bolt::state::BoltState::load(&bob.join(".git")).unwrap();
    assert!(!st.leases.contains_key(&("origin".to_owned(), "refs/heads/main".to_owned())), "rejected push must NOT record a lease for refs/heads/main");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn deletion_push_scope_config_working_copy_id_and_cross_boundary_commands() {
    use std::process::Stdio;

    let root = temp_dir("boundaries-and-audit");
    let (up, _c1) = create_upstream_with_carrying_commit(&root);
    let home = root.join("bob-home");
    fs::create_dir_all(&home).unwrap();
    run_jj(&root, &home, &["config", "set", "--user", "user.name", "Bob"]);
    run_jj(&root, &home, &["config", "set", "--user", "user.email", "bob@example.com"]);
    let real_git = jj_bolt::shim::resolve_real_git().unwrap();
    run_jj(&root, &home, &["config", "set", "--user", "git.executable-path", real_git.to_str().unwrap()]);
    run_jj(&root, &home, &["config", "set", "--user", "aliases.bolt", "[\"status\"]"]);

    let bob = root.join("bob");
    run_jj(&root, &home, &["git", "clone", up.to_str().unwrap(), bob.to_str().unwrap()]);

    // 1. Repo-scoped `enable --repo --with-template` then `disable --repo` must NOT clobber user config!
    let en_repo = run_jj_bolt_raw(&bob, &home, &["enable", "--repo", "--with-template"]);
    assert!(en_repo.status.success(), "enable --repo failed: {}", String::from_utf8_lossy(&en_repo.stderr));
    let dis_repo = run_jj_bolt_raw(&bob, &home, &["disable", "--repo"]);
    assert!(dis_repo.status.success(), "disable --repo failed: {}", String::from_utf8_lossy(&dis_repo.stderr));
    let repo_cfg = run_jj(&bob, &home, &["config", "list", "--repo"]);
    let repo_cfg_s = String::from_utf8_lossy(&repo_cfg.stdout);
    assert!(!repo_cfg_s.contains("git.executable-path"), "disable --repo must not materialize inherited git.executable-path: {repo_cfg_s}");
    let user_alias = run_jj(&bob, &home, &["config", "get", "aliases.bolt"]);
    assert!(String::from_utf8_lossy(&user_alias.stdout).contains("status"), "preexisting user aliases.bolt must remain intact");

    // Re-enable at repo level with template for the live workflow tests!
    assert!(run_jj_bolt_raw(&bob, &home, &["enable", "--repo", "--with-template"]).status.success());

    // 2. Working-copy snapshotting: editing a file immediately changes `jj-bolt id @`!
    run_jj(&bob, &home, &["new", "main@origin"]);
    fs::write(bob.join("live.txt"), "v1\n").unwrap();
    let id1 = String::from_utf8_lossy(&run_jj_bolt_raw(&bob, &home, &["id", "@"]).stdout).trim().to_owned();
    assert_eq!(id1.len(), 64);
    fs::write(bob.join("live.txt"), "v2-modified\n").unwrap();
    let id2 = String::from_utf8_lossy(&run_jj_bolt_raw(&bob, &home, &["id", "@"]).stdout).trim().to_owned();
    assert_eq!(id2.len(), 64);
    assert_ne!(id1, id2, "jj-bolt id @ must snapshot working copy so edits change ID immediately");

    // 3. Push topic bookmark, then DELETE it with `jj git push --deleted` BEFORE fetching (lease translation on delete)!
    run_jj(&bob, &home, &["describe", "-m", "topic to delete"]);
    run_jj(&bob, &home, &["bookmark", "create", "topic", "-r", "@"]);
    run_jj(&bob, &home, &["git", "push", "--bookmark", "topic"]);
    run_jj(&bob, &home, &["bookmark", "delete", "topic"]);
    run_jj(&bob, &home, &["git", "push", "--deleted"]);
    let topic_ref = Command::new("git").args(["--git-dir", up.to_str().unwrap(), "show-ref", "--verify", "refs/heads/topic"]).output().unwrap();
    assert!(!topic_ref.status.success(), "deletion push must delete remote topic branch cleanly");

    // 4. Cross-boundary commands: forge-comment (+ squash --tree-only), patch-headers, tag-name, release-meta, log, and [bolt] template!
    let fc_out = run_jj_bolt_raw(&bob, &home, &["forge-comment", "@"]);
    assert!(fc_out.status.success(), "forge-comment failed: {}", String::from_utf8_lossy(&fc_out.stderr));
    let fc = String::from_utf8_lossy(&fc_out.stdout).trim().to_owned();
    assert!(fc.starts_with("<!-- bolt:v1 commit="));
    let vfc_ok = run_jj_bolt_raw(&bob, &home, &["verify-forge-comment", "@", "--text", &format!("PR body\n\n{fc}\n")]);
    assert!(vfc_ok.status.success(), "verify-forge-comment failed: {}", String::from_utf8_lossy(&vfc_ok.stderr));

    // Upsert into existing PR body via stdin (preserves unrelated comments and refreshes in place!)
    let mut up_cmd = Command::new(jj_bolt_bin())
        .args(["forge-comment", "@", "--upsert"])
        .current_dir(&bob)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", path_with_bins())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    up_cmd.stdin.as_mut().unwrap().write_all(b"PR summary\n<!-- keep me -->\n<!-- bolt:v1 commit=old -->\n").unwrap();
    let up_out = up_cmd.wait_with_output().unwrap();
    assert!(up_out.status.success(), "forge-comment --upsert failed: {}", String::from_utf8_lossy(&up_out.stderr));
    let up_body = String::from_utf8_lossy(&up_out.stdout).into_owned();
    assert!(up_body.contains("<!-- keep me -->") && up_body.contains(&fc) && !up_body.contains("commit=old"));
    assert!(run_jj_bolt_raw(&bob, &home, &["verify-forge-comment", "@", "--text", &up_body]).status.success());

    // Simulate a squash commit with identical tree but different message/commit ID -> fails full, passes --tree-only!
    run_jj(&bob, &home, &["new", "main@origin"]);
    fs::write(bob.join("live.txt"), "v2-modified\n").unwrap();
    run_jj(&bob, &home, &["describe", "-m", "squashed PR (#99)"]);
    let vfc_full_fail = run_jj_bolt_raw(&bob, &home, &["verify-forge-comment", "@", "--text", &fc]);
    assert!(!vfc_full_fail.status.success(), "different commit must fail full verify-forge-comment");
    let vfc_tree_ok = run_jj_bolt_raw(&bob, &home, &["verify-forge-comment", "@", "--tree-only", "--text", &fc]);
    assert!(vfc_tree_ok.status.success(), "squash commit with same tree must pass --tree-only: {}", String::from_utf8_lossy(&vfc_tree_ok.stderr));

    // RFC 5322 patch-headers + verify-patch-headers via stdin
    let ph_out = run_jj_bolt_raw(&bob, &home, &["patch-headers", "@"]);
    assert!(ph_out.status.success());
    let ph = String::from_utf8_lossy(&ph_out.stdout).into_owned();
    assert!(ph.contains("X-Bolt-Version: 1\n"));
    let mbox = format!("From: Bob <bob@example.com>\nSubject: [PATCH] squash\n{ph}\nBody line\n");
    let mut vph = Command::new(jj_bolt_bin())
        .args(["verify-patch-headers", "@"])
        .current_dir(&bob)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", path_with_bins())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    vph.stdin.as_mut().unwrap().write_all(mbox.as_bytes()).unwrap();
    let vph_out = vph.wait_with_output().unwrap();
    assert!(vph_out.status.success(), "verify-patch-headers failed: {}", String::from_utf8_lossy(&vph_out.stderr));

    // tag-name + release-meta + [bolt] log template badge + jj-bolt log
    let tag_out = run_jj_bolt_raw(&bob, &home, &["tag-name", "v1.0.0", "@"]);
    assert!(tag_out.status.success());
    let tag_name = String::from_utf8_lossy(&tag_out.stdout).trim().to_owned();
    assert!(tag_name.starts_with("v1.0.0+blake3-"));
    run_jj(&bob, &home, &["bookmark", "create", &tag_name, "-r", "@"]);
    let jj_log_badge = run_jj(&bob, &home, &["log", "--color=never", "-r", "@"]);
    assert!(
        String::from_utf8_lossy(&jj_log_badge.stdout).contains("[bolt] "),
        "3-line template-alias must render [bolt] badge on +blake3- bookmark: {}",
        String::from_utf8_lossy(&jj_log_badge.stdout)
    );
    let rm_out = run_jj_bolt_raw(&bob, &home, &["release-meta", "@", "--format", "all"]);
    assert!(rm_out.status.success());
    let rm_s = String::from_utf8_lossy(&rm_out.stdout);
    assert!(rm_s.contains("dev.servil.blake3.git-commit="));
    assert!(rm_s.contains("[package.metadata.bolt]"));
    assert!(rm_s.contains("[tool.bolt]"));

    let bolt_log = run_jj_bolt_raw(&bob, &home, &["log", "-r", "main@origin | @"]);
    assert!(bolt_log.status.success(), "jj-bolt log failed: {}", String::from_utf8_lossy(&bolt_log.stderr));
    let bl_s = String::from_utf8_lossy(&bolt_log.stdout);
    assert!(bl_s.contains("[bolt ]"), "expected [bolt ] badge for main@origin in jj-bolt log:\n{bl_s}");
    assert!(bl_s.contains("[plain]"), "expected [plain] badge for unpushed @ in jj-bolt log:\n{bl_s}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn audit_hardening_c1_h1_m6_m7_m8_m9_and_fault_coverage() {
    let root = temp_dir("audit-hardening");
    let (up, c1_oid) = create_upstream_with_carrying_commit(&root);
    let c1_hex = to_hex(&c1_oid);
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    run_jj(&root, &home, &["config", "set", "--user", "user.name", "Alice"]);
    run_jj(&root, &home, &["config", "set", "--user", "user.email", "alice@example.com"]);
    assert!(run_jj_bolt_raw(&root, &home, &["enable", "--user"]).status.success());

    // Build a forged carrying commit on upstream (swapped tree, stale/mismatched bolt-tree).
    let mut up_repo = GitRepo::open(Some(&up)).unwrap();
    let (_, c1_raw) = up_repo.read_object(&c1_oid).unwrap();
    let c1_parsed = git_bolt::chain::parse_commit(c1_raw.clone()).unwrap();
    let evil_blob = up_repo.hash_object_write(ObjKind::Blob, b"EVIL PAYLOAD\n").unwrap();
    let evil_tree_entry = format!("100644 blob {}\thello.txt\n", to_hex(&evil_blob));
    let mut mktree = Command::new("git")
        .args(["--git-dir", up.to_str().unwrap(), "mktree"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    mktree.stdin.as_mut().unwrap().write_all(evil_tree_entry.as_bytes()).unwrap();
    let evil_tree_hex = String::from_utf8_lossy(&mktree.wait_with_output().unwrap().stdout).trim().to_owned();
    let old_tree_hex = to_hex(&c1_parsed.tree);
    let forged_str = String::from_utf8(c1_raw).unwrap().replace(&old_tree_hex, &evil_tree_hex);
    let forged_oid = up_repo.hash_object_write(ObjKind::Commit, forged_str.as_bytes()).unwrap();
    let forged_hex = to_hex(&forged_oid);

    // Clone clean non-colocated repo for C1 & H1 checks.
    let nc = root.join("nc");
    run_jj(&root, &home, &["git", "clone", "--no-colocate", up.to_str().unwrap(), nc.to_str().unwrap()]);
    let nc_gd = nc.join(".jj/repo/store/git");

    // 1. C1(b): Malicious remote advertises forged `evil` + D/F-colliding `zz` & `zz/b` so `git fetch`
    // exits non-zero AFTER writing `refs/jj/remote-bookmarks/origin/evil`.
    // Rollback MUST delete `evil` immediately so a follow-up quiet fetch NEVER imports it!
    run_git(&up, &home, &["update-ref", "refs/heads/evil", &forged_hex]);
    run_git(&up, &home, &["pack-refs", "--all"]);
    let packed_path = up.join("packed-refs");
    let orig_packed = fs::read_to_string(&packed_path).unwrap();
    fs::write(&packed_path, format!("{orig_packed}{c1_hex} refs/heads/zz\n{c1_hex} refs/heads/zz/b\n")).unwrap();
    let df_fetch = run_jj_raw(&nc, &home, &["git", "fetch"]);
    assert!(!df_fetch.status.success(), "D/F partial fetch must fail");
    let evil_ref =
        Command::new("git").args(["--git-dir", nc_gd.to_str().unwrap(), "show-ref", "--verify", "refs/jj/remote-bookmarks/origin/evil"]).output().unwrap();
    assert!(!evil_ref.status.success(), "C1: partial fetch MUST roll back forged refs/jj/remote-bookmarks/origin/evil");
    // Remove the D/F collision; next fetch must STILL reject `evil`!
    fs::write(&packed_path, &orig_packed).unwrap();
    let second_fetch = run_jj_raw(&nc, &home, &["git", "fetch"]);
    assert!(!second_fetch.status.success(), "forged evil branch must still be rejected");
    run_git(&up, &home, &["update-ref", "-d", "refs/heads/evil"]);

    // 2. F1 & F2: Forged force-update of an ALREADY-EXISTING remote ref (`main`) must fail
    // AND roll `refs/jj/remote-bookmarks/origin/main` back to `c1_hex`!
    run_git(&up, &home, &["update-ref", "refs/heads/main", &forged_hex]);
    let upd_fetch = run_jj_raw(&nc, &home, &["git", "fetch"]);
    assert!(!upd_fetch.status.success(), "F1: forged update of existing main must fail");
    let main_after = String::from_utf8_lossy(&run_git(&nc_gd, &home, &["rev-parse", "refs/jj/remote-bookmarks/origin/main"]).stdout).trim().to_owned();
    assert_eq!(main_after, c1_hex, "F2: rollback must restore existing main ref to exact old OID");
    run_git(&up, &home, &["update-ref", "refs/heads/main", &c1_hex]);

    // 3. H1: `safe.bareRepository = explicit` on non-colocated repo must NEVER silently bypass
    // verification and import a forged branch!
    run_git(&up, &home, &["update-ref", "refs/heads/evil2", &forged_hex]);
    run_git(&root, &home, &["config", "--global", "safe.bareRepository", "explicit"]);
    let h1_fetch = run_jj_raw(&nc, &home, &["git", "fetch"]);
    assert!(!h1_fetch.status.success(), "H1: safe.bareRepository=explicit must fail closed, never silently import forged branch");
    let evil2_ref =
        Command::new("git").args(["--git-dir", nc_gd.to_str().unwrap(), "show-ref", "--verify", "refs/jj/remote-bookmarks/origin/evil2"]).output().unwrap();
    assert!(!evil2_ref.status.success(), "H1: evil2 staging ref must be rolled back");
    run_git(&root, &home, &["config", "--global", "--unset-all", "safe.bareRepository"]);
    run_git(&up, &home, &["update-ref", "-d", "refs/heads/evil2"]);

    // 4. Colocated repo: test F4 (2-parent merge with 2 unpushed parents), M6 (local tag + bookmark),
    // F7 & M7 (`--expect` + bookmark `+blake3-` pin), M8 (`policy --missing error` + `fsck`), M9 (`JJ_WORKSPACE_ROOT`).
    let col = root.join("col");
    run_jj(&root, &home, &["git", "clone", "--colocate", up.to_str().unwrap(), col.to_str().unwrap()]);

    // F4: Two-parent merge with BOTH parents unpushed must stamp & reparent BOTH parents cleanly!
    run_jj(&col, &home, &["new", "main@origin", "-m", "left parent"]);
    fs::write(col.join("left.txt"), "L\n").unwrap();
    run_jj(&col, &home, &["bookmark", "create", "left", "-r", "@"]);
    run_jj(&col, &home, &["new", "main@origin", "-m", "right parent"]);
    fs::write(col.join("right.txt"), "R\n").unwrap();
    run_jj(&col, &home, &["bookmark", "create", "right", "-r", "@"]);
    run_jj(&col, &home, &["new", "left", "right", "-m", "two-parent merge"]);
    run_jj(&col, &home, &["bookmark", "create", "merged", "-r", "@"]);
    // M6: Create a local tag on `merged` before pushing — must STILL stamp in colocated repo!
    run_jj(&col, &home, &["tag", "set", "v-local", "-r", "merged"]);
    run_jj(&col, &home, &["git", "push", "--bookmark", "merged"]);
    let up_merged_cat = String::from_utf8_lossy(&run_git(&up, &home, &["cat-file", "-p", "refs/heads/merged"]).stdout).into_owned();
    assert!(up_merged_cat.contains("bolt-links blake3-v3 sha1 t="), "M6: colocated locally-tagged commit must be stamped:\n{up_merged_cat}");
    assert_eq!(up_merged_cat.matches(" p=").count(), 2, "F4: two-parent merge must have 2 p= claims:\n{up_merged_cat}");
    let up_p2_cat = String::from_utf8_lossy(&run_git(&up, &home, &["cat-file", "-p", "refs/heads/merged^2"]).stdout).into_owned();
    assert!(up_p2_cat.contains("bolt-links blake3-v3 sha1 t="), "F4: second unpushed merge parent must be reparented to stamped commit:\n{up_p2_cat}");
    let mut up_verify_repo = GitRepo::open(Some(&up)).unwrap();
    git_bolt::hooks::fsck_repo(&mut up_verify_repo).expect("upstream bare repo must pass git-bolt fsck after merge push");

    // F7 & M7: `--expect <zeros>` and `rel+blake3-<zeros>` bookmark name must BOTH fail closed!
    let zeros = "0".repeat(64);
    let bad_expect = run_jj_bolt_raw(&col, &home, &["check", "main@origin", "--expect", &zeros]);
    assert!(!bad_expect.status.success(), "F7: wrong --expect digest must fail closed");
    let bad_pin_bm = format!("rel+blake3-{zeros}");
    run_jj(&col, &home, &["bookmark", "create", &bad_pin_bm, "-r", "main@origin"]);
    let bad_pin_chk = run_jj_bolt_raw(&col, &home, &["check", &bad_pin_bm]);
    assert!(!bad_pin_chk.status.success(), "M7: wrong +blake3- pin in bookmark name must fail closed");
    run_jj(&col, &home, &["bookmark", "delete", &bad_pin_bm]);

    // M8: After fetching the stamped remote refs back, `policy --missing error` + `jj-bolt fsck`
    // must pass even though local `refs/jj/keep/*` refs point at plain local commits!
    run_jj(&col, &home, &["tag", "delete", "v-local"]);
    run_jj(&col, &home, &["git", "fetch"]);
    assert!(run_jj_bolt_raw(&col, &home, &["policy", "--missing", "error"]).status.success());
    let fsck_strict = run_jj_bolt_raw(&col, &home, &["fsck"]);
    assert!(
        fsck_strict.status.success(),
        "M8: fsck under bolt.missing=error must allow local refs/jj/keep/*: {}",
        String::from_utf8_lossy(&fsck_strict.stderr)
    );

    // M9: `JJ_WORKSPACE_ROOT` invoked from an unrelated directory must target `col`, not CWD!
    let elsewhere = root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let expected_id = String::from_utf8_lossy(&run_jj_bolt_raw(&col, &home, &["id", "main@origin"]).stdout).trim().to_owned();
    let ws_id_out = Command::new(jj_bolt_bin())
        .args(["id", "main@origin"])
        .current_dir(&elsewhere)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("JJ_WORKSPACE_ROOT", &col)
        .env("PATH", path_with_bins())
        .output()
        .unwrap();
    assert!(ws_id_out.status.success(), "M9: JJ_WORKSPACE_ROOT lookup failed: {}", String::from_utf8_lossy(&ws_id_out.stderr));
    assert_eq!(String::from_utf8_lossy(&ws_id_out.stdout).trim(), expected_id);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn audit_m2_m3_m4_shallow_multiremote_and_signed_parent() {
    let root = temp_dir("jj-bolt-m234");
    let home = root.join("home");
    let up = root.join("up.git");
    let other = root.join("other.git");
    let seed = root.join("seed");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&up).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&seed).unwrap();

    // Seed upstream with 2 plain commits so a `--depth 1` shallow clone hits a real
    // truncated plain ancestor (M2).
    run_git(&up, &home, &["init", "--bare", "-b", "main"]);
    run_git(&other, &home, &["init", "--bare", "-b", "main"]);
    run_git(&seed, &home, &["init", "-b", "main"]);
    run_git(&seed, &home, &["config", "user.name", "Test"]);
    run_git(&seed, &home, &["config", "user.email", "test@example.com"]);
    fs::write(seed.join("a.txt"), "root\n").unwrap();
    run_git(&seed, &home, &["add", "a.txt"]);
    run_git(&seed, &home, &["commit", "-m", "plain root"]);
    fs::write(seed.join("b.txt"), "second\n").unwrap();
    run_git(&seed, &home, &["add", "b.txt"]);
    run_git(&seed, &home, &["commit", "-m", "plain tip"]);
    run_git(&seed, &home, &["remote", "add", "origin", up.to_str().unwrap()]);
    run_git(&seed, &home, &["push", "origin", "main"]);

    // Enable jj-bolt globally for `home` and set jj user identity.
    run_jj(&root, &home, &["config", "set", "--user", "user.name", "Test"]);
    run_jj(&root, &home, &["config", "set", "--user", "user.email", "test@example.com"]);
    let en = run_jj_bolt_raw(&root, &home, &["enable"]);
    assert!(en.status.success(), "enable failed: {}", String::from_utf8_lossy(&en.stderr));

    // --- M2: Shallow clone over plain history ---
    // Default policy warns & pushes unstamped instead of failing with `missing git object`.
    let sh = root.join("shallow");
    let file_up = format!("file://{}", up.display());
    run_jj(&root, &home, &["git", "clone", "--colocate", "--depth", "1", &file_up, sh.to_str().unwrap()]);
    run_jj(&sh, &home, &["new", "main@origin", "-m", "shallow work"]);
    fs::write(sh.join("w.txt"), "w\n").unwrap();
    run_jj(&sh, &home, &["bookmark", "create", "w", "-r", "@"]);
    let sh_push = run_jj_raw(&sh, &home, &["git", "push", "-b", "w"]);
    assert!(sh_push.status.success(), "M2: shallow clone push under default policy must succeed: {}", String::from_utf8_lossy(&sh_push.stderr));
    let sh_stderr = String::from_utf8_lossy(&sh_push.stderr);
    assert!(sh_stderr.contains(".git/shallow"), "M2: shallow clone push must warn about .git/shallow: {sh_stderr}");

    // Under `bolt.missing=error`, shallow clone push over plain history must fail closed with clear message!
    assert!(run_jj_bolt_raw(&sh, &home, &["policy", "--missing", "error"]).status.success());
    run_jj(&sh, &home, &["new", "w", "-m", "shallow strict"]);
    fs::write(sh.join("w2.txt"), "w2\n").unwrap();
    run_jj(&sh, &home, &["bookmark", "create", "w2", "-r", "@"]);
    let sh_strict = run_jj_raw(&sh, &home, &["git", "push", "-b", "w2"]);
    assert!(!sh_strict.status.success(), "M2: shallow clone push under bolt.missing=error must fail closed");
    let sh_strict_err = String::from_utf8_lossy(&sh_strict.stderr);
    assert!(sh_strict_err.contains(".git/shallow"), "M2: strict failure must explain .git/shallow: {sh_strict_err}");

    // --- M3: Per-remote reparenting scope (never replace plain history on second remote) ---
    let ws = root.join("ws");
    run_jj(&root, &home, &["git", "clone", "--colocate", up.to_str().unwrap(), ws.to_str().unwrap()]);
    run_jj(&ws, &home, &["new", "main@origin", "-m", "shared parent P"]);
    fs::write(ws.join("p.txt"), "P\n").unwrap();
    run_jj(&ws, &home, &["bookmark", "create", "topic", "-r", "@"]);
    let plain_p = String::from_utf8_lossy(&run_jj(&ws, &home, &["log", "-r", "topic", "-T", "commit_id", "--no-graph"]).stdout).trim().to_owned();
    // Push topic to `origin` (stamps P -> P' on origin).
    run_jj(&ws, &home, &["git", "push", "--remote", "origin", "-b", "topic"]);
    // Push PLAIN P out-of-band to `other`.
    run_git(&ws, &home, &["push", "-q", other.to_str().unwrap(), &format!("{plain_p}:refs/heads/topic")]);
    run_jj(&ws, &home, &["git", "remote", "add", "other", other.to_str().unwrap()]);
    run_jj(&ws, &home, &["git", "fetch", "--remote", "other"]);
    run_jj(&ws, &home, &["bookmark", "track", "topic", "--remote", "other"]);
    // Add child on top of P and push to `other`: must preserve plain P as ancestor on `other`!
    run_jj(&ws, &home, &["new", "topic", "-m", "child on plain P"]);
    fs::write(ws.join("c.txt"), "C\n").unwrap();
    run_jj(&ws, &home, &["bookmark", "set", "topic", "-r", "@"]);
    run_jj(&ws, &home, &["git", "push", "--remote", "other", "-b", "topic"]);
    let anc = Command::new("git")
        .args(["--git-dir", other.to_str().unwrap(), "merge-base", "--is-ancestor", &plain_p, "refs/heads/topic"])
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(anc.success(), "M3: pushing child to `other` must keep already-published plain P as ancestor on `other`");
    let other_child_cat = String::from_utf8_lossy(&run_git(&other, &home, &["cat-file", "-p", "refs/heads/topic"]).stdout).into_owned();
    assert!(other_child_cat.contains("bolt-links blake3-v3 sha1 t="), "M3: child commit pushed to `other` must still carry BLAKE3 headers:\n{other_child_cat}");

    // --- M4: Signed commit on unsigned unpushed parent freezes parent (no duplicate publication) ---
    let ws4 = root.join("ws4");
    run_jj(&root, &home, &["git", "clone", "--colocate", up.to_str().unwrap(), ws4.to_str().unwrap()]);
    run_jj(&ws4, &home, &["new", "main@origin", "-m", "unsigned parent"]);
    fs::write(ws4.join("up.txt"), "up\n").unwrap();
    run_jj(&ws4, &home, &["bookmark", "create", "parent", "-r", "@"]);
    let parent_oid = String::from_utf8_lossy(&run_jj(&ws4, &home, &["log", "-r", "parent", "-T", "commit_id", "--no-graph"]).stdout).trim().to_owned();
    let tree_oid = String::from_utf8_lossy(&run_git(&ws4, &home, &["rev-parse", &format!("{parent_oid}^{{tree}}")]).stdout).trim().to_owned();
    let signed_raw = format!(
        "tree {tree_oid}\nparent {parent_oid}\nauthor Test <test@example.com> 1700000000 +0000\ncommitter Test <test@example.com> 1700000000 +0000\ngpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgAAAAAAAAAAAAAAAAAAAAAAAAAA\n -----END SSH SIGNATURE-----\n\nsigned child\n"
    );
    let mut ho = Command::new("git")
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .current_dir(&ws4)
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    ho.stdin.as_mut().unwrap().write_all(signed_raw.as_bytes()).unwrap();
    let ho_out = ho.wait_with_output().unwrap();
    assert!(ho_out.status.success());
    let signed_oid = String::from_utf8_lossy(&ho_out.stdout).trim().to_owned();
    run_git(&ws4, &home, &["update-ref", "refs/heads/signed", &signed_oid]);
    run_jj(&ws4, &home, &["git", "import"]);
    run_jj(&ws4, &home, &["git", "push", "-b", "signed", "-b", "parent"]);
    let up_signed = String::from_utf8_lossy(&run_git(&up, &home, &["rev-parse", "refs/heads/signed"]).stdout).trim().to_owned();
    let up_signed_parent = String::from_utf8_lossy(&run_git(&up, &home, &["rev-parse", "refs/heads/signed^"]).stdout).trim().to_owned();
    let up_parent = String::from_utf8_lossy(&run_git(&up, &home, &["rev-parse", "refs/heads/parent"]).stdout).trim().to_owned();
    assert_eq!(up_signed, signed_oid, "M4: signed commit must not be rewritten");
    assert_eq!(up_signed_parent, parent_oid, "M4: signed commit's parent must remain intact");
    assert_eq!(up_parent, parent_oid, "M4: unsigned ancestor of signed commit must not be stamped into a duplicate commit");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn audit_pin_enforcement_on_cli_and_push_and_shallow_tree_only() {
    let root = temp_dir("jj-bolt-audit-pins");
    let home = root.join("home");
    let up = root.join("up.git");
    let seed = root.join("seed");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&up).unwrap();
    fs::create_dir_all(&seed).unwrap();

    run_git(&up, &home, &["init", "--bare", "-b", "main"]);
    run_git(&seed, &home, &["init", "-b", "main"]);
    run_git(&seed, &home, &["config", "user.name", "Test"]);
    run_git(&seed, &home, &["config", "user.email", "test@example.com"]);
    fs::write(seed.join("a.txt"), "root\n").unwrap();
    run_git(&seed, &home, &["add", "a.txt"]);
    run_git(&seed, &home, &["commit", "-m", "root"]);
    fs::write(seed.join("b.txt"), "tip\n").unwrap();
    run_git(&seed, &home, &["add", "b.txt"]);
    run_git(&seed, &home, &["commit", "-m", "tip"]);
    run_git(&seed, &home, &["remote", "add", "origin", up.to_str().unwrap()]);
    run_git(&seed, &home, &["push", "origin", "main"]);

    run_jj(&root, &home, &["config", "set", "--user", "user.name", "Test"]);
    run_jj(&root, &home, &["config", "set", "--user", "user.email", "test@example.com"]);
    assert!(run_jj_bolt_raw(&root, &home, &["enable"]).status.success());

    let ws = root.join("ws");
    run_jj(&root, &home, &["git", "clone", "--colocate", up.to_str().unwrap(), ws.to_str().unwrap()]);
    let fc_out = run_jj_bolt_raw(&ws, &home, &["forge-comment", "main@origin"]);
    assert!(fc_out.status.success(), "forge-comment failed: {}", String::from_utf8_lossy(&fc_out.stderr));
    let good_fc = String::from_utf8_lossy(&fc_out.stdout).trim().to_owned();

    // 1. Mismatched `+blake3-...` bookmark pin must fail closed on `id`, `release-meta`, and `git push`.
    let bad_pin_name = format!("rel+blake3-{}", "0".repeat(64));
    run_jj(&ws, &home, &["bookmark", "create", &bad_pin_name, "-r", "main@origin"]);

    let id_bad = run_jj_bolt_raw(&ws, &home, &["id", &bad_pin_name]);
    assert!(!id_bad.status.success(), "id must reject mismatched +blake3- pin");
    assert!(String::from_utf8_lossy(&id_bad.stderr).contains("pin mismatch"), "stderr={}", String::from_utf8_lossy(&id_bad.stderr));

    let rm_bad = run_jj_bolt_raw(&ws, &home, &["release-meta", &bad_pin_name]);
    assert!(!rm_bad.status.success(), "release-meta must reject mismatched +blake3- pin");

    let push_bad = run_jj_raw(&ws, &home, &["git", "push", "-b", &bad_pin_name]);
    assert!(!push_bad.status.success(), "push must reject mismatched +blake3- destination ref pin");
    let up_refs = String::from_utf8_lossy(&run_git(&up, &home, &["for-each-ref"]).stdout).into_owned();
    assert!(!up_refs.contains(&bad_pin_name), "mismatched pinned ref must not be published: {up_refs}");

    // 2. `--tree-only` forge-comment verification must succeed on a `--depth 1` shallow clone
    //    whose plain parent commit is absent locally.
    let sh = root.join("shallow");
    let file_up = format!("file://{}", up.display());
    run_jj(&root, &home, &["git", "clone", "--colocate", "--depth", "1", &file_up, sh.to_str().unwrap()]);
    let v_tree = run_jj_bolt_raw(&sh, &home, &["verify-forge-comment", "main@origin", "--tree-only", "--text", &good_fc]);
    assert!(v_tree.status.success(), "--tree-only must verify tree digest on shallow clone: stderr={}", String::from_utf8_lossy(&v_tree.stderr));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn enable_print_and_config_dropin_work_without_mutating_user_config() {
    let root = temp_dir("enable-print-config");
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();

    // 1. `--print --with-template` prints canonical TOML without creating ~/.config/jj.
    let printed = run_jj_bolt_raw(&root, &home, &["enable", "--print", "--with-template"]);
    assert!(printed.status.success(), "enable --print failed: {}", String::from_utf8_lossy(&printed.stderr));
    let stdout = String::from_utf8_lossy(&printed.stdout);
    assert!(stdout.contains("[git]\nexecutable-path = "), "stdout={stdout}");
    assert!(stdout.contains("[template-aliases]"), "stdout={stdout}");
    assert!(!home.join(".config/jj/config.toml").exists(), "--print must not touch ~/.config/jj/config.toml");

    // 2. `--config <PATH>` writes a standalone drop-in TOML file and rejects symlink targets.
    let dropin = home.join(".config/jj/conf.d/jj-bolt.toml");
    let written = run_jj_bolt_raw(&root, &home, &["enable", "--config", dropin.to_str().unwrap(), "--with-template"]);
    assert!(written.status.success(), "enable --config failed: {}", String::from_utf8_lossy(&written.stderr));
    let content = fs::read_to_string(&dropin).unwrap();
    assert_eq!(content, stdout.as_ref(), "--config output must match --print byte-for-byte");

    // 3. Conflicting target flags fail closed.
    let conflict = run_jj_bolt_raw(&root, &home, &["enable", "--print", "--repo"]);
    assert!(!conflict.status.success(), "conflicting --print --repo must fail");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn counts_ratchet_is_retired_in_favor_of_forbid_lints() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("tools/counts.py").exists(), "Goodhart-prone tools/counts.py must stay retired");
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(manifest.contains("unsafe_code = \"forbid\""));
    assert!(manifest.contains("correctness = \"deny\""));
}
