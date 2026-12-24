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
fn help_lists_the_read_only_check_and_the_expected_range() {
    let output = kitline(&["--help"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("kitline kit preflight BASE..TIP"), "{text}");
    assert!(
        text.lines().any(|line| {
            line.contains("kitline kit verify") && line.contains("--expect BASE..TIP")
        }),
        "{text}"
    );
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
    git(&repo, &["commit", "-q", "-F", msg_file.to_str().unwrap()]);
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

    let pinned = format!("{base}..{tip}");
    let pin_check = |range: &str, flags: &[&str]| {
        let mut args = vec![
            "kit",
            "verify",
            kit_dir.to_str().unwrap(),
            "--repo",
            base_only.to_str().unwrap(),
            "--expect",
            range,
        ];
        args.extend_from_slice(flags);
        kitline(&args)
    };
    let pinned_check = pin_check(&pinned, &["--no-deed"]);
    assert!(
        pinned_check.status.success(),
        "{}",
        String::from_utf8_lossy(&pinned_check.stderr)
    );
    let rejected_store = scratch.path().join("rejected");
    for range in [
        format!("{tip}..{tip}"),
        format!("{base}..{base}"),
        format!("{}..{tip}", &base[..12]),
        format!("{base}..HEAD"),
        format!("{base}...{tip}"),
    ] {
        for flags in [
            &["--no-deed"][..],
            &["--freeze", "--store", rejected_store.to_str().unwrap()],
        ] {
            let rejected = pin_check(&range, flags);
            assert!(!rejected.status.success(), "accepted {range}");
            assert!(!rejected_store.exists(), "opened a store for {range}");
        }
    }
    let pinned_store = scratch.path().join("pinned");
    let path = pinned_store.to_str().unwrap();
    let freeze = pin_check(&pinned, &["--freeze", "--store", path]);
    assert!(
        freeze.status.success(),
        "{}",
        String::from_utf8_lossy(&freeze.stderr)
    );
    assert!(pin_check(&pinned, &["--store", path]).status.success());
    let mismatch = pin_check(&format!("{tip}..{base}"), &["--store", path]);
    assert!(!mismatch.status.success());
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("expected "));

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

#[test]
fn cli_default_store_uses_xdg_deedar_store_and_emits_capnp() {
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
    git(&repo, &["commit", "-q", "-F", msg_file.to_str().unwrap()]);
    let tip = git(&repo, &["rev-parse", "HEAD"]);

    let xdg = scratch.path().join("xdg");
    let kit_dir = scratch.path().join("kit-xdg");
    let made = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "kit",
            "make",
            &format!("{base}..{tip}"),
            "--repo",
            repo.to_str().unwrap(),
            "--out",
            kit_dir.to_str().unwrap(),
            "--capnp",
        ])
        .env_remove("DEEDAR_URL")
        .env_remove("DEEDAR_STORE")
        .env("XDG_DATA_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let summary = kitline_core::wire::decode_kit_summary(&made.stdout).unwrap();
    assert!(summary.stored);
    assert_eq!(summary.base, base);
    assert_eq!(summary.tip, tip);
    // Default store must land under $XDG_DATA_HOME/deedar/store (matching deedar::default_store).
    assert!(xdg.join("deedar/store/deeds").is_dir());

    // DEEDAR_URL=file://... takes precedence over XDG_DATA_HOME.
    let url_store = scratch.path().join("url-store");
    let kit_dir_url = scratch.path().join("kit-url");
    let made_url = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "kit",
            "make",
            &format!("{base}..{tip}"),
            "--repo",
            repo.to_str().unwrap(),
            "--out",
            kit_dir_url.to_str().unwrap(),
        ])
        .env("DEEDAR_URL", format!("file://{}", url_store.display()))
        .env("XDG_DATA_HOME", &xdg)
        .output()
        .unwrap();
    assert!(
        made_url.status.success(),
        "{}",
        String::from_utf8_lossy(&made_url.stderr)
    );
    assert!(url_store.join("deeds").is_dir());
}

#[test]
fn preflight_reports_every_missing_identity_and_pins_valid_endpoints() {
    let scratch = Scratch::new();
    let repo = scratch.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.name", "Test User"]);
    git(repo, &["config", "user.email", "test@example.invalid"]);
    let commit = |msg: &str| {
        fs::write(repo.join("item"), msg).unwrap();
        git(repo, &["add", "item"]);
        git(repo, &["commit", "-q", "-m", msg]);
        git(repo, &["rev-parse", "HEAD"])
    };
    let base = commit("initial");
    let one = commit("first");
    let two = commit("second");
    let run = |range: &str| kitline(&["kit", "preflight", range, "--repo", repo.to_str().unwrap()]);
    let failed = run(&format!("{base}..{two}"));
    assert!(!failed.status.success());
    let err = String::from_utf8_lossy(&failed.stderr);
    for expected in [&one[..], &two, "kitline stamp", "kitline track --strict"] {
        assert!(err.contains(expected), "{err}");
    }
    let stamp = kitline(&["stamp", "-m", "third"]);
    assert!(stamp.status.success());
    let tip = commit(std::str::from_utf8(&stamp.stdout).unwrap());
    let result = run(&format!("{two}..{tip}"));
    assert!(result.status.success(), "{result:?}");
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(output.contains(&format!("base {two}")));
    assert!(output.contains(&format!("tip  {tip}")));
    assert!(output.contains("rev  "));
    assert!(!run(&format!("{tip}..{tip}")).status.success());
    assert!(git(repo, &["status", "--porcelain"]).is_empty());
}
