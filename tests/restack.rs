//! `kitline restack` replays a range onto a new base.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

const AUTHOR_NAME: &str = "Test User";
const AUTHOR_EMAIL: &str = "test@example.invalid";
const DATE: &str = "2026-12-05T12:00:00Z";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("kitline-restack-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .env("GIT_AUTHOR_DATE", DATE)
        .env("GIT_COMMITTER_DATE", DATE)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn git(dir: &Path, args: &[&str]) -> String {
    git_out(dir, args).trim().to_string()
}

fn init_repo(scratch: &Scratch) -> PathBuf {
    let repo = scratch.repo();
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", AUTHOR_NAME]);
    git(&repo, &["config", "user.email", AUTHOR_EMAIL]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "rerere.enabled", "false"]);
    repo
}

fn commit_file(repo: &Path, scratch: &Path, rel: &str, content: &str, message: &str) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    let msg = scratch.join("commit-msg.txt");
    fs::write(&msg, message).unwrap();
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-F", msg.to_str().unwrap()]);
}

fn checkout_new(repo: &Path, branch: &str) {
    git(repo, &["checkout", "-q", "-b", branch]);
}

fn checkout(repo: &Path, branch: &str) {
    git(repo, &["checkout", "-q", branch]);
}

fn head(repo: &Path) -> String {
    git(repo, &["rev-parse", "HEAD"])
}

fn stamped(subject: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["stamp", "-m", subject])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn change_of(message: &str) -> String {
    message
        .lines()
        .find_map(|line| line.strip_prefix("Kitline-Change: "))
        .unwrap()
        .to_string()
}

fn body(repo: &Path, sha: &str) -> String {
    git_out(repo, &["log", "-1", "--format=%B", sha])
}

fn author(repo: &Path, sha: &str) -> String {
    git(repo, &["log", "-1", "--format=%an%n%ae%n%at", sha])
}

fn with_identity(cmd: &mut Command) {
    cmd.env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .env("GIT_AUTHOR_DATE", DATE)
        .env("GIT_COMMITTER_DATE", DATE);
}

fn kit(args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.args(args);
    with_identity(&mut cmd);
    cmd.output().unwrap()
}

fn restack(repo: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.arg("restack").arg("--repo").arg(repo).args(args);
    with_identity(&mut cmd);
    cmd.output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn combined(out: &Output) -> String {
    format!(
        "status {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}\n",
        out.status.code(),
        text(&out.stdout),
        text(&out.stderr)
    )
}

fn porcelain(repo: &Path) -> String {
    git_out(repo, &["status", "--porcelain=v1", "-uall"])
}

fn snapshot(repo: &Path) -> String {
    format!(
        "head {}\nsym {}\nstatus {}\nrefs {}\nfiles {}\n",
        git(repo, &["rev-parse", "HEAD"]),
        git(repo, &["symbolic-ref", "HEAD"]),
        porcelain(repo),
        git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"]),
        file_blob(repo)
    )
}

fn file_blob(repo: &Path) -> String {
    let mut files = Vec::new();
    walk(repo, repo, &mut files);
    files.sort();
    files
        .into_iter()
        .map(|(rel, bytes)| format!("{rel} {}", digest(&bytes)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn digest(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .to_string();
            out.push((rel, fs::read(&path).unwrap()));
        }
    }
}

fn assert_only_main_worktree(repo: &Path) {
    let listed = git(repo, &["worktree", "list", "--porcelain"]);
    let paths: Vec<&str> = listed
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .collect();
    assert_eq!(paths.len(), 1, "{listed}");
    let main = fs::canonicalize(repo).unwrap();
    let shown = fs::canonicalize(paths[0]).unwrap();
    assert_eq!(shown, main, "{listed}");
}

fn rows_of(stdout: &str) -> Vec<Vec<String>> {
    stdout
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with("tip "))
        .map(|line| line.split('\t').map(str::to_string).collect())
        .collect()
}

fn tip_of(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("tip ").map(str::to_string))
}

fn numbered(edit: Option<(usize, &str)>) -> String {
    let mut lines: Vec<String> = (1..=30).map(|n| format!("L{n:02}")).collect();
    if let Some((index, text)) = edit {
        lines[index] = text.to_string();
    }
    lines.push(String::new());
    lines.join("\n")
}

#[test]
fn three_commits_replay_onto_a_moved_trunk() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    checkout_new(&repo, "feature");
    let mut messages = Vec::new();
    for (name, body) in [("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")] {
        let message = stamped(&format!("feat: add {name}"));
        messages.push(message.clone());
        commit_file(&repo, scratch.path(), name, body, &message);
    }
    let tip = head(&repo);
    let olds = git(
        &repo,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            &format!("{base}..{tip}"),
        ],
    );
    let olds: Vec<&str> = olds.lines().collect();
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "trunk.txt",
        "trunk\n",
        "chore: move trunk\n",
    );
    let onto = head(&repo);
    fs::write(repo.join("keep.txt"), "keep\n").unwrap();
    let before = snapshot(&repo);

    let range = format!("{base}..{tip}");
    let first = restack(&repo, &[&range, "--onto", &onto]);
    assert_eq!(first.status.code(), Some(0), "{}", combined(&first));
    let second = restack(&repo, &[&range, "--onto", &onto]);
    assert_eq!(
        text(&first.stdout),
        text(&second.stdout),
        "{}",
        combined(&second)
    );
    assert_eq!(snapshot(&repo), before);
    assert_eq!(fs::read(repo.join("keep.txt")).unwrap(), b"keep\n");
    assert_only_main_worktree(&repo);

    let stdout = text(&first.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 3, "{stdout}");
    let printed = tip_of(&stdout).expect(&stdout);
    assert_eq!(printed, rows[2][2], "{stdout}");
    for (row, (old, message)) in rows.iter().zip(olds.iter().zip(&messages)) {
        assert_eq!(row.len(), 4, "{row:?}");
        assert_eq!(row[0], change_of(message));
        assert_eq!(row[1], *old);
        assert_ne!(row[2], *old);
        assert_eq!(row[3], "unchanged");
        assert_eq!(body(&repo, &row[2]), body(&repo, old));
        assert_eq!(author(&repo, &row[2]), author(&repo, old));
        assert!(body(&repo, &row[2]).contains(&format!("Kitline-Change: {}", row[0])));
    }
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{}^", rows[0][2])]),
        onto
    );
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{}^", rows[1][2])]),
        rows[0][2]
    );
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{}^", rows[2][2])]),
        rows[1][2]
    );
}

#[test]
fn unchanged_patch_and_replayed_context() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        &numbered(None),
        "chore: base\n",
    );
    let base = head(&repo);
    checkout_new(&repo, "feature");
    let add = stamped("feat: add extra");
    commit_file(&repo, scratch.path(), "extra.txt", "extra\n", &add);
    let edit = stamped("feat: edit line");
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        &numbered(Some((14, "CHANGED"))),
        &edit,
    );
    let tip = head(&repo);
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        &numbered(Some((12, "NEAR"))),
        "chore: nearby context\n",
    );
    let onto = head(&repo);

    let range = format!("{base}..{tip}");
    let out = restack(&repo, &[&range, "--onto", &onto]);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let stdout = text(&out.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 2, "{stdout}");
    assert_eq!(rows[0][0], change_of(&add));
    assert_eq!(rows[0][3], "unchanged");
    assert_eq!(rows[1][0], change_of(&edit));
    assert_eq!(rows[1][3], "replayed");
    assert_ne!(rows[1][1], rows[1][2]);
    assert_eq!(body(&repo, &rows[1][2]), body(&repo, &rows[1][1]));
    assert_eq!(author(&repo, &rows[1][2]), author(&repo, &rows[1][1]));
    assert_eq!(tip_of(&stdout).as_deref(), Some(rows[1][2].as_str()));
    assert_eq!(head(&repo), onto);
}

#[test]
fn conflict_on_the_second_commit_leaves_the_checkout() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(
        &repo,
        scratch.path(),
        "shared.txt",
        "alpha\nbeta\ngamma\n",
        "chore: base\n",
    );
    let base = head(&repo);
    checkout_new(&repo, "feature");
    let first = stamped("feat: add only");
    commit_file(&repo, scratch.path(), "only.txt", "one\n", &first);
    let second = stamped("feat: edit shared");
    commit_file(
        &repo,
        scratch.path(),
        "shared.txt",
        "alpha\nbranch\ngamma\n",
        &second,
    );
    let tip = head(&repo);
    let second_sha = head(&repo);
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "shared.txt",
        "alpha\ntrunk\ngamma\n",
        "chore: trunk edit\n",
    );
    let onto = head(&repo);
    fs::write(repo.join("keep.txt"), "keep\n").unwrap();
    let before = snapshot(&repo);

    let range = format!("{base}..{tip}");
    let out = restack(
        &repo,
        &[
            &range,
            "--onto",
            &onto,
            "--update-ref",
            "refs/heads/restacked",
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", combined(&out));
    let stdout = text(&out.stdout);
    let stderr = text(&out.stderr);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 2, "{stdout}");
    assert_eq!(rows[0][0], change_of(&first));
    assert_eq!(rows[0][3], "unchanged");
    assert_eq!(rows[1][0], change_of(&second));
    assert_eq!(rows[1][1], second_sha);
    assert_eq!(rows[1][2], "-");
    assert_eq!(rows[1][3], "conflict");
    assert!(tip_of(&stdout).is_none(), "{stdout}");
    let err_lines: Vec<&str> = stderr.lines().filter(|line| !line.is_empty()).collect();
    assert!(
        err_lines[0].contains(&format!(
            "restack: conflict in {} ({second_sha})",
            change_of(&second)
        )),
        "{stderr}"
    );
    assert!(err_lines.contains(&"shared.txt"), "{stderr}");
    assert_eq!(snapshot(&repo), before);
    assert_eq!(fs::read(repo.join("keep.txt")).unwrap(), b"keep\n");
    assert_only_main_worktree(&repo);
    assert!(git(&repo, &["for-each-ref", "refs/heads/restacked"]).is_empty());
}

#[test]
fn update_ref_moves_to_the_tip() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    checkout_new(&repo, "feature");
    let message = stamped("feat: add widget");
    commit_file(&repo, scratch.path(), "widget.txt", "widget\n", &message);
    let tip = head(&repo);
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "trunk.txt",
        "trunk\n",
        "chore: move trunk\n",
    );
    let onto = head(&repo);
    git(&repo, &["update-ref", "refs/heads/restacked", &base]);
    let main_before = head(&repo);

    let range = format!("{base}..{tip}");
    let out = restack(
        &repo,
        &[
            &range,
            "--onto",
            &onto,
            "--update-ref",
            "refs/heads/restacked",
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let printed = tip_of(&text(&out.stdout)).unwrap();
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/restacked"]), printed);
    assert_eq!(head(&repo), main_before);
    assert_eq!(git(&repo, &["symbolic-ref", "HEAD"]), "refs/heads/main");
}

#[test]
fn update_ref_refuses_when_the_ref_moved() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    checkout_new(&repo, "feature");
    let message = stamped("feat: add widget");
    commit_file(&repo, scratch.path(), "widget.txt", "widget\n", &message);
    let tip = head(&repo);
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "trunk.txt",
        "trunk\n",
        "chore: move trunk\n",
    );
    let onto = head(&repo);
    git(&repo, &["update-ref", "refs/heads/restacked", &base]);
    let hooks = repo.join(".git").join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-commit");
    fs::write(
        &hook,
        format!("#!/bin/sh\ngit update-ref refs/heads/restacked {onto}\n"),
    )
    .unwrap();
    let mut mode = fs::metadata(&hook).unwrap().permissions();
    mode.set_mode(0o755);
    fs::set_permissions(&hook, mode).unwrap();

    let range = format!("{base}..{tip}");
    let out = restack(
        &repo,
        &[
            &range,
            "--onto",
            &onto,
            "--update-ref",
            "refs/heads/restacked",
        ],
    );
    assert_eq!(out.status.code(), Some(2), "{}", combined(&out));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("refs/heads/restacked moved"), "{stderr}");
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/restacked"]), onto);
    let printed = tip_of(&text(&out.stdout)).unwrap();
    assert_ne!(git(&repo, &["rev-parse", "refs/heads/restacked"]), printed);
    assert_eq!(head(&repo), onto);
}

#[test]
fn unstamped_commit_is_refused() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    commit_file(
        &repo,
        scratch.path(),
        "plain.txt",
        "plain\n",
        "feat: plain\n",
    );
    let tip = head(&repo);
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack(&repo, &[&range, "--onto", &base]);
    assert_eq!(out.status.code(), Some(2), "{}", combined(&out));
    let stderr = text(&out.stderr);
    let lines: Vec<&str> = stderr.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 1, "{}", combined(&out));
    assert!(lines[0].starts_with("restack:"), "{}", combined(&out));
    assert!(lines[0].contains(&tip), "{}", combined(&out));
    assert!(lines[0].contains("no Kitline-Change"), "{}", combined(&out));
    assert!(text(&out.stdout).is_empty(), "{}", combined(&out));
    assert_eq!(snapshot(&repo), before);
    assert_only_main_worktree(&repo);
}

#[test]
fn allow_unstamped_lists_a_dash() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    checkout_new(&repo, "feature");
    commit_file(
        &repo,
        scratch.path(),
        "plain.txt",
        "plain\n",
        "feat: plain\n",
    );
    let tip = head(&repo);
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "trunk.txt",
        "trunk\n",
        "chore: move trunk\n",
    );
    let onto = head(&repo);
    let range = format!("{base}..{tip}");
    let out = restack(&repo, &[&range, "--onto", &onto, "--allow-unstamped"]);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let rows = rows_of(&text(&out.stdout));
    assert_eq!(rows.len(), 1, "{}", text(&out.stdout));
    assert_eq!(rows[0][0], "-");
    assert_eq!(rows[0][1], tip);
    assert_ne!(rows[0][2], "-");
    assert_eq!(body(&repo, &rows[0][2]), body(&repo, &tip));
    assert!(tip_of(&text(&out.stdout)).is_some());
    assert_only_main_worktree(&repo);
}

#[test]
fn disagreeing_change_ids_surface_as_an_error() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    let squashed = concat!(
        "feat: squashed\n\nFirst subject\n\n",
        "Kitline-Change: ykswormtvypoqoyosvlunzpszwlotzso\n\n",
        "Second subject\n\n",
        "Kitline-Change: qvmuzrkqtytsmtqoyszwrysxqmvywtqn\n"
    );
    commit_file(&repo, scratch.path(), "sq.txt", "sq\n", squashed);
    let tip = head(&repo);
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let variants: [&[&str]; 2] = [&[], &["--allow-unstamped"]];
    for extra in variants {
        let mut args = vec![range.as_str(), "--onto", base.as_str()];
        args.extend_from_slice(extra);
        let out = restack(&repo, &args);
        assert_one(&out, "disagree");
        let stderr = text(&out.stderr);
        assert!(stderr.contains(&tip), "{}", combined(&out));
        assert!(!stderr.contains("no Kitline-Change"), "{}", combined(&out));
    }
    assert_eq!(snapshot(&repo), before);
    assert_only_main_worktree(&repo);
}

#[test]
fn merge_empty_bad_onto_and_bad_range_exit_2() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    checkout_new(&repo, "side");
    commit_file(&repo, scratch.path(), "side.txt", "side\n", "feat: side\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "main.txt", "main\n", "feat: main\n");
    git(&repo, &["merge", "--no-ff", "-m", "merge side", "side"]);
    let merge = head(&repo);
    let feature = git(&repo, &["rev-parse", "side"]);

    let merge_range = format!("{base}..{merge}");
    let merged = restack(&repo, &[&merge_range, "--onto", &base]);
    assert_one(&merged, &merge);

    let empty = restack(&repo, &[&format!("{base}..{base}"), "--onto", &base]);
    assert_one(&empty, "empty range");

    let bad_onto = restack(
        &repo,
        &[&format!("{base}..{feature}"), "--onto", "missing-tip"],
    );
    assert_one(&bad_onto, "onto does not resolve");

    let bad_range = restack(&repo, &["not-a-range", "--onto", &base]);
    assert_one(&bad_range, "bad range");

    let three_dot = restack(&repo, &[&format!("{base}...{feature}"), "--onto", &base]);
    assert_one(&three_dot, "not an ancestry range");

    checkout_new(&repo, "other");
    commit_file(
        &repo,
        scratch.path(),
        "other.txt",
        "other\n",
        "feat: other\n",
    );
    let other = head(&repo);
    let diverged = restack(&repo, &[&format!("{other}..{merge}"), "--onto", &base]);
    assert_one(&diverged, "not an ancestry range");
}

fn assert_one(out: &Output, needle: &str) {
    assert_eq!(out.status.code(), Some(2), "{}", combined(out));
    let stderr = text(&out.stderr);
    let lines: Vec<&str> = stderr.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 1, "{}", combined(out));
    assert!(lines[0].starts_with("restack:"), "{}", combined(out));
    assert!(lines[0].contains(needle), "{}", combined(out));
    assert!(text(&out.stdout).trim().is_empty(), "{}", combined(out));
}

#[test]
fn help_names_restack_and_each_flag() {
    let top = kit(&["--help"]);
    assert_eq!(top.status.code(), Some(0), "{}", combined(&top));
    let top_text = text(&top.stdout);
    let usage = concat!(
        "kitline restack BASE..TIP --onto NEW ",
        "[--repo DIR] [--update-ref REF] [--allow-unstamped]"
    );
    assert!(top_text.contains(usage), "{top_text}");
    let verb = kit(&["restack", "--help"]);
    assert_eq!(verb.status.code(), Some(0), "{}", combined(&verb));
    let help = text(&verb.stdout);
    for needle in [
        "--onto",
        "--repo",
        "--update-ref",
        "--allow-unstamped",
        "ancestor",
        "new tip",
        "Kitline-Change",
    ] {
        assert!(help.contains(needle), "missing {needle}\n{help}");
    }
}
