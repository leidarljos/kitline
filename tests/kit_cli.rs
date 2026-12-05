use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("kitline-kit-cli-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_DATE", "2026-12-05T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-12-05T12:00:00Z")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn kitline(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_make_no_deed_then_verify_and_freeze_round_trip() {
    let scratch = Scratch::new();
    let repo = scratch.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test User"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);

    fs::write(repo.join("lib.txt"), "one\n").unwrap();
    git(&repo, &["add", "lib.txt"]);
    git(&repo, &["commit", "-q", "-m", "chore: initial base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);

    let stamped = kitline(&["stamp", "-m", "feat: add second line"]);
    assert!(stamped.status.success());
    let msg_file = scratch.path().join("msg.txt");
    fs::write(&msg_file, &stamped.stdout).unwrap();

    fs::write(repo.join("lib.txt"), "one\ntwo\n").unwrap();
    git(&repo, &["add", "lib.txt"]);
    git(
        &repo,
        &["commit", "-q", "-F", msg_file.to_str().unwrap()],
    );
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    // Base-only recipient clone (simulates coordinator verifying a returned cloud kit).
    let base_only = scratch.path().join("base-only");
    git(
        scratch.path(),
        &[
            "clone",
            "-q",
            "--branch",
            "main",
            "--single-branch",
            repo.to_str().unwrap(),
            base_only.to_str().unwrap(),
        ],
    );
    git(&base_only, &["reset", "--hard", &base]);

    let kit_dir = scratch.path().join("kit");
    let made = kitline(&[
        "kit",
        "make",
        &format!("{base}..{tip}"),
        "--repo",
        repo.to_str().unwrap(),
        "--out",
        kit_dir.to_str().unwrap(),
        "--no-deed",
    ]);
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let made_out = String::from_utf8_lossy(&made.stdout);
    assert!(made_out.contains("stored no"), "{made_out}");
    for name in [
        "MSG.txt",
        "SHA256SUMS",
        "kit.bundle",
        "manifest.toml",
        "series.mbox",
    ] {
        assert!(kit_dir.join(name).is_file(), "missing {name}");
    }

    let checked = kitline(&[
        "kit",
        "verify",
        kit_dir.to_str().unwrap(),
        "--repo",
        base_only.to_str().unwrap(),
        "--no-deed",
    ]);
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert!(String::from_utf8_lossy(&checked.stdout).contains("stored no"));

    let store = scratch.path().join("deedar");
    let frozen = kitline(&[
        "kit",
        "verify",
        kit_dir.to_str().unwrap(),
        "--repo",
        base_only.to_str().unwrap(),
        "--freeze",
        "--store",
        store.to_str().unwrap(),
    ]);
    assert!(
        frozen.status.success(),
        "{}",
        String::from_utf8_lossy(&frozen.stderr)
    );
    assert!(String::from_utf8_lossy(&frozen.stdout).contains("stored yes"));

    let verified = kitline(&[
        "kit",
        "verify",
        kit_dir.to_str().unwrap(),
        "--repo",
        base_only.to_str().unwrap(),
        "--store",
        store.to_str().unwrap(),
    ]);
    assert!(
        verified.status.success(),
        "{}",
        String::from_utf8_lossy(&verified.stderr)
    );

    // Tampered kit file must fail verification.
    fs::write(kit_dir.join("MSG.txt"), "tampered\n").unwrap();
    let bad = kitline(&[
        "kit",
        "verify",
        kit_dir.to_str().unwrap(),
        "--repo",
        base_only.to_str().unwrap(),
        "--no-deed",
    ]);
    assert!(!bad.status.success());
}
