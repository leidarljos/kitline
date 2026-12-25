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
    // Repository hooks do not run during the replay, so a side git moves the ref.
    let mover = scratch.path().join("git-mover");
    write_exec(&mover, &mover_script(&git_bin(), &repo, &onto));

    let range = format!("{base}..{tip}");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.arg("restack")
        .arg("--repo")
        .arg(&repo)
        .arg(&range)
        .arg("--onto")
        .arg(&onto)
        .arg("--update-ref")
        .arg("refs/heads/restacked");
    with_identity(&mut cmd);
    cmd.env("KITLINE_GIT", &mover);
    let out = cmd.output().unwrap();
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
fn trailer_above_signed_off_is_kept_and_distinct_ids_are_refused() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    let kept = stamped("feat: buried");
    let id = change_of(&kept);
    let buried = format!("{kept}Signed-off-by: Alice <alice@example.invalid>\n\nnotes after\n");
    commit_file(&repo, scratch.path(), "buried.txt", "buried\n", &buried);
    let tip = head(&repo);
    let out = restack(&repo, &[&format!("{base}..{tip}"), "--onto", &base]);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let rows = rows_of(&text(&out.stdout));
    assert_eq!(rows.len(), 1, "{}", text(&out.stdout));
    assert_eq!(rows[0][0], id);
    assert_eq!(rows[0][3], "unchanged");

    let other = stamped("feat: other");
    let id2 = change_of(&other);
    let squashed = format!(
        "feat: squashed\n\n* first\n\nKitline-Change: {id}\nSigned-off-by: Alice <alice@example.invalid>\n\n* second\n\nKitline-Change: {id2}\n"
    );
    commit_file(&repo, scratch.path(), "sq.txt", "sq\n", &squashed);
    let squashed_tip = head(&repo);
    let refused = restack(&repo, &[&format!("{tip}..{squashed_tip}"), "--onto", &base]);
    assert_one(&refused, "disagree");
    assert!(
        text(&refused.stderr).contains(&squashed_tip),
        "{}",
        combined(&refused)
    );
    assert_only_main_worktree(&repo);
}

#[test]
fn empty_commit_is_unchanged_and_a_redundant_patch_is_empty() {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "f.txt", "v1\n", "chore: base\n");
    let base = head(&repo);
    checkout_new(&repo, "feature");
    let empty_msg = stamped("feat: empty");
    let msg = scratch.path().join("empty-msg.txt");
    fs::write(&msg, &empty_msg).unwrap();
    git(
        &repo,
        &["commit", "-q", "--allow-empty", "-F", msg.to_str().unwrap()],
    );
    let empty_tip = head(&repo);
    let edit = stamped("feat: edit");
    commit_file(&repo, scratch.path(), "f.txt", "v2\n", &edit);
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
    let before = snapshot(&repo);

    let out = restack(&repo, &[&format!("{base}..{tip}"), "--onto", &onto]);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let rows = rows_of(&text(&out.stdout));
    assert_eq!(rows.len(), 2, "{}", text(&out.stdout));
    assert_eq!(rows[0][0], change_of(&empty_msg));
    assert_eq!(rows[0][1], empty_tip);
    assert_eq!(rows[0][3], "unchanged");
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{}^{{tree}}", rows[0][2])]),
        git(&repo, &["rev-parse", &format!("{}^^{{tree}}", rows[0][2])])
    );
    assert_eq!(rows[1][0], change_of(&edit));
    assert_eq!(rows[1][3], "unchanged");
    assert_eq!(snapshot(&repo), before);

    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "v2\n", "chore: already\n");
    let already = head(&repo);
    let redundant = restack(&repo, &[&format!("{base}..{tip}"), "--onto", &already]);
    assert_eq!(redundant.status.code(), Some(0), "{}", combined(&redundant));
    let again = rows_of(&text(&redundant.stdout));
    assert_eq!(again[1][3], "empty", "{}", text(&redundant.stdout));
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{}^{{tree}}", again[1][2])]),
        git(&repo, &["rev-parse", &format!("{}^^{{tree}}", again[1][2])])
    );
    assert_eq!(body(&repo, &again[1][2]), body(&repo, &tip));
    assert_only_main_worktree(&repo);
}

#[test]
fn nearby_context_stays_replayed_when_diff_context_is_zero() {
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
    git(&repo, &["config", "diff.context", "0"]);
    git(&repo, &["config", "diff.algorithm", "histogram"]);
    git(&repo, &["config", "diff.renames", "true"]);
    let out = restack(&repo, &[&format!("{base}..{tip}"), "--onto", &onto]);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let rows = rows_of(&text(&out.stdout));
    assert_eq!(rows.len(), 1, "{}", text(&out.stdout));
    assert_eq!(rows[0][0], change_of(&edit));
    assert_eq!(rows[0][3], "replayed");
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
        "KITLINE_GIT_CONFIG=operator",
    ] {
        assert!(help.contains(needle), "missing {needle}\n{help}");
    }
}

fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    let mut mode = fs::metadata(path).unwrap().permissions();
    mode.set_mode(0o755);
    fs::set_permissions(path, mode).unwrap();
}

fn git_bin() -> PathBuf {
    let out = Command::new("sh")
        .arg("-c")
        .arg("command -v git")
        .output()
        .unwrap();
    assert!(out.status.success(), "git is missing");
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
}

fn mover_script(git_bin: &Path, repo: &Path, onto: &str) -> String {
    format!(
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n\
         \tif [ \"$arg\" = cherry-pick ]; then\n\
         \t\t'{git}' -C '{repo}' update-ref refs/heads/restacked '{onto}'\n\
         \t\tbreak\n\
         \tfi\n\
         done\n\
         exec '{git}' \"$@\"\n",
        git = git_bin.display(),
        repo = repo.display(),
        onto = onto,
    )
}

fn init_repo_no_identity(scratch: &Scratch) -> PathBuf {
    let repo = scratch.repo();
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "rerere.enabled", "false"]);
    repo
}

fn assert_no_local_identity(repo: &Path) {
    for key in ["user.name", "user.email"] {
        let out = Command::new("git")
            .args(["config", "--local", "--get", key])
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{key} is set in the repository");
    }
}

struct HomeDirs {
    home: PathBuf,
    xdg: PathBuf,
}

fn home_dirs(scratch: &Scratch) -> (PathBuf, PathBuf) {
    let home = scratch.path().join("home");
    let xdg = scratch.path().join("xdg");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    (home, xdg)
}

fn operator_home(scratch: &Scratch, name: &str, email: &str) -> HomeDirs {
    let (home, xdg) = home_dirs(scratch);
    let config =
        format!("[user]\n\tname = {name}\n\temail = {email}\n[commit]\n\tgpgsign = false\n");
    fs::write(home.join(".gitconfig"), config).unwrap();
    HomeDirs { home, xdg }
}

fn empty_home(scratch: &Scratch) -> HomeDirs {
    let (home, xdg) = home_dirs(scratch);
    HomeDirs { home, xdg }
}

fn restack_as(
    repo: &Path,
    dirs: &HomeDirs,
    args: &[&str],
    committer: Option<(&str, &str)>,
) -> Output {
    match committer {
        Some((name, email)) => restack_env(
            repo,
            dirs,
            args,
            &[("GIT_COMMITTER_NAME", name), ("GIT_COMMITTER_EMAIL", email)],
        ),
        None => restack_env(repo, dirs, args, &[]),
    }
}

fn restack_env(repo: &Path, dirs: &HomeDirs, args: &[&str], vars: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.arg("restack").arg("--repo").arg(repo).args(args);
    cmd.env("HOME", &dirs.home);
    cmd.env("XDG_CONFIG_HOME", &dirs.xdg);
    cmd.env_remove("KITLINE_GIT_CONFIG");
    for key in [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    ] {
        cmd.env_remove(key);
    }
    for (key, value) in vars {
        cmd.env(key, value);
    }
    cmd.output().unwrap()
}

fn one_moved_commit(scratch: &Scratch, repo: &Path) -> (String, String, String, String) {
    commit_file(repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(repo);
    checkout_new(repo, "feature");
    let message = stamped("feat: add widget");
    commit_file(repo, scratch.path(), "widget.txt", "widget\n", &message);
    let tip = head(repo);
    checkout(repo, "main");
    commit_file(
        repo,
        scratch.path(),
        "trunk.txt",
        "trunk\n",
        "chore: move trunk\n",
    );
    let onto = head(repo);
    (base, tip, onto, message)
}

fn commit_message(repo: &Path, sha: &str) -> Vec<u8> {
    let out = Command::new("git")
        .args(["cat-file", "commit", sha])
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bytes = &out.stdout;
    let split = bytes
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .expect("commit header");
    bytes[split + 2..].to_vec()
}

fn committer_of(repo: &Path, sha: &str) -> String {
    git(repo, &["log", "-1", "--format=%cn%n%ce", sha])
}

fn log_format_bytes(repo: &Path, sha: &str, spec: &str) -> Vec<u8> {
    let flag = format!("--format={spec}");
    let out = Command::new("git")
        .args(["log", "-1", &flag, "--end-of-options", sha])
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut bytes = out.stdout;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    bytes
}

fn author_header(repo: &Path, sha: &str) -> Vec<u8> {
    let out = Command::new("git")
        .args(["cat-file", "commit", sha])
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
        .split(|&byte| byte == b'\n')
        .find(|line| line.starts_with(b"author "))
        .expect("author")
        .to_vec()
}

fn assert_clean_replay(
    repo: &Path,
    out: &Output,
    tip: &str,
    message: &str,
    before: &str,
    want_name: &str,
    want_email: &str,
) {
    assert_eq!(out.status.code(), Some(0), "{}", combined(out));
    let stdout = text(&out.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 1, "{stdout}");
    assert_eq!(rows[0][0], change_of(message));
    assert_eq!(rows[0][1], tip);
    assert_eq!(rows[0][3], "unchanged");
    assert_eq!(commit_message(repo, &rows[0][2]), commit_message(repo, tip));
    assert_eq!(author(repo, &rows[0][2]), author(repo, tip));
    assert_eq!(
        committer_of(repo, &rows[0][2]),
        format!("{want_name}\n{want_email}")
    );
    let old_when = git(repo, &["log", "-1", "--format=%ct", tip]);
    let new_when = git(repo, &["log", "-1", "--format=%ct", &rows[0][2]]);
    assert_ne!(old_when, new_when);
    assert_eq!(snapshot(repo), before);
    assert_only_main_worktree(repo);
}

#[test]
fn global_identity_only_replays() {
    let scratch = Scratch::new();
    let repo = init_repo_no_identity(&scratch);
    assert_no_local_identity(&repo);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    let dirs = operator_home(&scratch, "Global Operator", "operator@example.invalid");
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack_as(&repo, &dirs, &[&range, "--onto", &onto], None);
    assert_clean_replay(
        &repo,
        &out,
        &tip,
        &message,
        &before,
        "Global Operator",
        "operator@example.invalid",
    );
}

#[test]
fn caller_committer_wins_over_config() {
    let scratch = Scratch::new();
    let repo = init_repo_no_identity(&scratch);
    assert_no_local_identity(&repo);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    let dirs = operator_home(&scratch, "Global Operator", "operator@example.invalid");
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack_as(
        &repo,
        &dirs,
        &[&range, "--onto", &onto],
        Some(("Casey Caller", "casey@example.invalid")),
    );
    assert_clean_replay(
        &repo,
        &out,
        &tip,
        &message,
        &before,
        "Casey Caller",
        "casey@example.invalid",
    );
}

fn replay_with_one_caller_field(key: &str, value: &str, want_name: &str, want_email: &str) {
    let scratch = Scratch::new();
    let repo = init_repo_no_identity(&scratch);
    assert_no_local_identity(&repo);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    let dirs = operator_home(&scratch, "Global Operator", "operator@example.invalid");
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack_env(&repo, &dirs, &[&range, "--onto", &onto], &[(key, value)]);
    assert_clean_replay(&repo, &out, &tip, &message, &before, want_name, want_email);
}

#[test]
fn caller_name_alone_keeps_the_operator_email() {
    replay_with_one_caller_field(
        "GIT_COMMITTER_NAME",
        "Casey Caller",
        "Casey Caller",
        "operator@example.invalid",
    );
}

#[test]
fn caller_email_alone_keeps_the_operator_name() {
    replay_with_one_caller_field(
        "GIT_COMMITTER_EMAIL",
        "casey@example.invalid",
        "Global Operator",
        "casey@example.invalid",
    );
}

#[test]
fn missing_identity_stops_with_git_message() {
    let scratch = Scratch::new();
    let repo = init_repo_no_identity(&scratch);
    let (base, tip, onto, _) = one_moved_commit(&scratch, &repo);
    let dirs = empty_home(&scratch);
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack_as(&repo, &dirs, &[&range, "--onto", &onto], None);
    assert_eq!(out.status.code(), Some(1), "{}", combined(&out));
    assert!(text(&out.stdout).trim().is_empty(), "{}", combined(&out));
    let stderr = text(&out.stderr);
    let lines: Vec<&str> = stderr.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(lines.len(), 1, "{}", combined(&out));
    assert!(
        lines[0].starts_with("restack: replay "),
        "{}",
        combined(&out)
    );
    assert!(lines[0].contains(&tip), "{}", combined(&out));
    assert!(
        lines[0].contains("Committer identity unknown"),
        "{}",
        combined(&out)
    );
    assert_eq!(snapshot(&repo), before);
    assert_only_main_worktree(&repo);
}

fn log_append(log: &Path, token: &str) -> String {
    format!(
        "printf '%s\\n' '{token}' >> '{path}'\n",
        path = log.display()
    )
}

fn prepare_rewrite_hook(log: &Path) -> String {
    format!(
        "#!/bin/sh\n{}printf '%s\\n' 'REWRITTEN BY HOOK' > \"$1\"\n",
        log_append(log, "prepare")
    )
}

fn post_commit_hook(log: &Path) -> String {
    format!(
        "#!/bin/sh\n{}git update-ref refs/restack-hook HEAD\n",
        log_append(log, "post")
    )
}

fn post_checkout_hook(log: &Path) -> String {
    format!(
        "#!/bin/sh\n{}if [ -f base.txt ]; then printf '%s\\n' hook-line >> base.txt; fi\n",
        log_append(log, "checkout")
    )
}

fn reference_hook(log: &Path) -> String {
    format!(
        "#!/bin/sh\n{}if [ \"$1\" = prepared ]; then exit 1; fi\n",
        log_append(log, "reference")
    )
}

fn alt_prepare_hook(log: &Path) -> String {
    format!(
        "#!/bin/sh\n{}printf '%s\\n' ALT-LINE >> \"$1\"\n",
        log_append(log, "alt")
    )
}

fn install_repo_hooks(repo: &Path, log: &Path) {
    let hooks = repo.join(".git").join("hooks");
    write_exec(
        &hooks.join("prepare-commit-msg"),
        &prepare_rewrite_hook(log),
    );
    write_exec(&hooks.join("post-commit"), &post_commit_hook(log));
    write_exec(&hooks.join("post-checkout"), &post_checkout_hook(log));
    write_exec(&hooks.join("reference-transaction"), &reference_hook(log));
}

fn assert_log_quiet(log: &Path) {
    match fs::read(log) {
        Ok(bytes) => assert!(
            bytes.is_empty(),
            "hook log: {}",
            String::from_utf8_lossy(&bytes)
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!("hook log: {err}"),
    }
}

fn assert_hooks_stay_quiet(alt_path: bool) {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    let log = scratch.path().join("hook.log");
    if alt_path {
        let alt = scratch.path().join("alt-hooks");
        fs::create_dir_all(&alt).unwrap();
        write_exec(&alt.join("prepare-commit-msg"), &alt_prepare_hook(&log));
        git(&repo, &["config", "core.hooksPath", alt.to_str().unwrap()]);
    } else {
        install_repo_hooks(&repo, &log);
    }
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack(&repo, &[&range, "--onto", &onto]);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let stdout = text(&out.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 1, "{stdout}");
    assert_eq!(rows[0][0], change_of(&message));
    assert_eq!(rows[0][1], tip);
    assert_eq!(rows[0][3], "unchanged");
    assert_eq!(
        commit_message(&repo, &rows[0][2]),
        commit_message(&repo, &tip)
    );
    assert!(
        git(&repo, &["for-each-ref", "refs/restack-hook"]).is_empty(),
        "{}",
        combined(&out)
    );
    assert_log_quiet(&log);
    assert_eq!(snapshot(&repo), before);
    assert_only_main_worktree(&repo);
}

#[test]
fn hooks_cannot_change_the_replay() {
    assert_hooks_stay_quiet(false);
    assert_hooks_stay_quiet(true);
}

fn replay_configured_email(name: &str, email: &str, email_line: &str) {
    let scratch = Scratch::new();
    let repo = init_repo_no_identity(&scratch);
    assert_no_local_identity(&repo);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    let dirs = operator_home(&scratch, name, email_line);
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack_as(&repo, &dirs, &[&range, "--onto", &onto], None);
    assert_clean_replay(&repo, &out, &tip, &message, &before, name, email);
}

#[test]
fn spaced_email_replays() {
    replay_configured_email("Op", "a b@example.invalid", "a b@example.invalid");
}

#[test]
fn tabbed_email_replays() {
    // Quoted `\t` is the form git reads as a tab in `user.email`.
    replay_configured_email("Op", "a\tb@example.invalid", "\"a\\tb@example.invalid\"");
}

#[test]
fn carriage_return_email_replays() {
    // A raw `\r` inside quotes is what git 2.43 stores for `user.email`.
    // The two-character `\r` escape is a bad config line.
    let scratch = Scratch::new();
    let repo = init_repo_no_identity(&scratch);
    assert_no_local_identity(&repo);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    git(&repo, &["update-ref", "refs/heads/restacked", &base]);
    let dirs = operator_home(&scratch, "Op", "\"a\rb@example.invalid\"");
    let before = snapshot_without_restacked(&repo);
    let range = format!("{base}..{tip}");
    let out = restack_as(
        &repo,
        &dirs,
        &[
            &range,
            "--onto",
            &onto,
            "--update-ref",
            "refs/heads/restacked",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    assert!(out.stderr.is_empty(), "{}", combined(&out));
    let stdout = text(&out.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 1, "{stdout}");
    assert_eq!(rows[0][0], change_of(&message));
    assert_eq!(rows[0][1], tip);
    assert_eq!(rows[0][3], "unchanged");
    let replayed = &rows[0][2];
    assert_eq!(commit_message(&repo, replayed), commit_message(&repo, &tip));
    assert_eq!(author_header(&repo, replayed), author_header(&repo, &tip));
    assert_eq!(log_format_bytes(&repo, replayed, "%cn"), b"Op");
    assert_eq!(
        log_format_bytes(&repo, replayed, "%ce"),
        b"a\rb@example.invalid"
    );
    let printed = tip_of(&stdout).expect("tip");
    assert_eq!(replayed, &printed);
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/restacked"]), printed);
    assert_eq!(snapshot_without_restacked(&repo), before);
    assert_only_main_worktree(&repo);
}

fn replay_configured_name(name_line: &str, name_bytes: &[u8]) {
    // `user.name` is raw UTF-8 inside quotes so a no-break space reaches git.
    let scratch = Scratch::new();
    let repo = init_repo_no_identity(&scratch);
    assert_no_local_identity(&repo);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    let dirs = operator_home(&scratch, name_line, "ops@example.invalid");
    let before = snapshot(&repo);
    let range = format!("{base}..{tip}");
    let out = restack_as(&repo, &dirs, &[&range, "--onto", &onto], None);
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let stdout = text(&out.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 1, "{stdout}");
    assert_eq!(rows[0][0], change_of(&message));
    assert_eq!(rows[0][1], tip);
    assert_eq!(rows[0][3], "unchanged");
    let replayed = &rows[0][2];
    assert_eq!(commit_message(&repo, replayed), commit_message(&repo, &tip));
    assert_eq!(author_header(&repo, replayed), author_header(&repo, &tip));
    assert_eq!(log_format_bytes(&repo, replayed, "%cn"), name_bytes);
    assert_eq!(
        log_format_bytes(&repo, replayed, "%ce"),
        b"ops@example.invalid"
    );
    assert_eq!(snapshot(&repo), before);
    assert_only_main_worktree(&repo);
}

#[test]
fn no_break_space_name_replays() {
    replay_configured_name("\"\u{a0}Op\"", "\u{a0}Op".as_bytes());
}

#[test]
fn trailing_no_break_space_name_replays() {
    replay_configured_name("\"Op\u{a0}\"", "Op\u{a0}".as_bytes());
}

fn snapshot_without_restacked(repo: &Path) -> String {
    snapshot(repo)
        .lines()
        .filter(|line| !line.starts_with("refs/heads/restacked "))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_update_ref_skips_reference_hook(alt_path: bool) {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    let (base, tip, onto, message) = one_moved_commit(&scratch, &repo);
    git(&repo, &["update-ref", "refs/heads/restacked", &base]);
    let log = scratch.path().join("hook.log");
    if alt_path {
        let alt = scratch.path().join("alt-hooks");
        fs::create_dir_all(&alt).unwrap();
        write_exec(&alt.join("reference-transaction"), &reference_hook(&log));
        git(&repo, &["config", "core.hooksPath", alt.to_str().unwrap()]);
    } else {
        write_exec(
            &repo
                .join(".git")
                .join("hooks")
                .join("reference-transaction"),
            &reference_hook(&log),
        );
    }
    let before = snapshot_without_restacked(&repo);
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
    assert!(out.stderr.is_empty(), "{}", combined(&out));
    let stdout = text(&out.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 1, "{stdout}");
    assert_eq!(rows[0][0], change_of(&message));
    assert_eq!(rows[0][1], tip);
    assert_eq!(rows[0][3], "unchanged");
    let printed = tip_of(&stdout).expect("tip");
    assert_eq!(rows[0][2], printed);
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/restacked"]), printed);
    assert_log_quiet(&log);
    assert_eq!(snapshot_without_restacked(&repo), before);
    assert_only_main_worktree(&repo);
}

#[test]
fn update_ref_runs_no_repository_hook() {
    assert_update_ref_skips_reference_hook(false);
}

#[test]
fn update_ref_runs_no_configured_hooks_path() {
    assert_update_ref_skips_reference_hook(true);
}

/// Refuses another hooks path the way a shared git guard does.
fn hooks_path_guard(scratch: &Scratch) -> PathBuf {
    let path = scratch.path().join("git-guard");
    let script = format!(
        "#!/bin/sh\n\
         for arg in \"$@\"; do\n\
         \tcase \"$arg\" in\n\
         \tcore.hooksPath=* | -ccore.hooksPath=*)\n\
         \t\techo 'guard: another hooks path is refused' >&2\n\
         \t\texit 1\n\
         \t\t;;\n\
         \tesac\n\
         done\n\
         exec '{}' \"$@\"\n",
        git_bin().display()
    );
    write_exec(&path, &script);
    path
}

struct Guarded {
    scratch: Scratch,
    repo: PathBuf,
    base: String,
    onto: String,
    old: Vec<String>,
    changes: Vec<String>,
}

const GUARDED_AUTHORS: [&str; 2] = ["Ada <ada@example.invalid>", "Ben <ben@example.invalid>"];

fn guarded_series() -> Guarded {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    let base = head(&repo);
    checkout_new(&repo, "feature");
    let mut old = Vec::new();
    let mut changes = Vec::new();
    for (n, who) in GUARDED_AUTHORS.iter().enumerate() {
        let message = stamped(&format!("feat: part {n}"));
        fs::write(repo.join(format!("part{n}.txt")), "part\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", &message, "--author", who]);
        old.push(head(&repo));
        changes.push(change_of(&message));
    }
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "trunk.txt",
        "trunk\n",
        "chore: move trunk\n",
    );
    let onto = head(&repo);
    Guarded {
        scratch,
        repo,
        base,
        onto,
        old,
        changes,
    }
}

impl Guarded {
    fn hook(&self, name: &str, body: &str) {
        write_exec(&self.repo.join(".git").join("hooks").join(name), body);
    }

    fn restack(&self, mode: Option<&str>) -> Output {
        let dirs = operator_home(&self.scratch, AUTHOR_NAME, AUTHOR_EMAIL);
        let guard = hooks_path_guard(&self.scratch);
        let range = format!("{}..feature", self.base);
        let mut vars = vec![("KITLINE_GIT", guard.to_str().unwrap())];
        vars.extend(mode.map(|mode| ("KITLINE_GIT_CONFIG", mode)));
        restack_env(
            &self.repo,
            &dirs,
            &[
                &range,
                "--onto",
                &self.onto,
                "--update-ref",
                "refs/heads/feature",
            ],
            &vars,
        )
    }

    fn feature(&self) -> String {
        git(&self.repo, &["rev-parse", "refs/heads/feature"])
    }

    fn assert_stopped(&self, out: &Output, code: i32, needle: &str) {
        assert_eq!(out.status.code(), Some(code), "{}", combined(out));
        assert!(text(&out.stderr).contains(needle), "{}", combined(out));
        assert_eq!(self.feature(), self.old[1], "{}", combined(out));
        assert_only_main_worktree(&self.repo);
    }
}

#[test]
fn operator_mode_replays_behind_a_hooks_path_guard() {
    let series = guarded_series();
    let log = series.scratch.path().join("hook.log");
    series.hook(
        "prepare-commit-msg",
        &format!("#!/bin/sh\n{}", log_append(&log, "prepare")),
    );
    let out = series.restack(Some("operator"));
    assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
    let stdout = text(&out.stdout);
    let rows = rows_of(&stdout);
    assert_eq!(rows.len(), 2, "{stdout}");
    for (n, row) in rows.iter().enumerate() {
        assert_eq!(row[0], series.changes[n]);
        assert_eq!(row[1], series.old[n]);
        assert_ne!(row[2], series.old[n]);
        assert_eq!(row[3], "unchanged");
        assert_eq!(
            commit_message(&series.repo, &row[2]),
            commit_message(&series.repo, &series.old[n])
        );
        assert_eq!(
            author_header(&series.repo, &row[2]),
            author_header(&series.repo, &series.old[n])
        );
    }
    assert_eq!(series.feature(), rows[1][2]);
    assert_eq!(
        git(&series.repo, &["rev-parse", "refs/heads/feature~2"]),
        series.onto
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), "prepare\nprepare\n");
    assert_only_main_worktree(&series.repo);
}

#[test]
fn refused_hooks_path_names_the_operator_mode() {
    let series = guarded_series();
    let out = series.restack(None);
    series.assert_stopped(&out, 2, "guard: another hooks path is refused");
    series.assert_stopped(&out, 2, "Set KITLINE_GIT_CONFIG=operator");
}

#[test]
fn operator_mode_stops_when_a_hook_drops_the_change_id() {
    let series = guarded_series();
    series.hook(
        "prepare-commit-msg",
        "#!/bin/sh\nprintf '%s\\n' 'rewritten' > \"$1\"\n",
    );
    let out = series.restack(Some("operator"));
    let needle = format!("a hook removed Kitline-Change {}", series.changes[0]);
    series.assert_stopped(&out, 1, &needle);
}

#[test]
fn operator_mode_stops_when_a_hook_changes_the_author() {
    let series = guarded_series();
    series.hook(
        "post-commit",
        "#!/bin/sh\n\
         new=$(git cat-file commit HEAD |\n\
         \tsed 's/^author .*/author Eve <eve@example.invalid> 1 +0000/' |\n\
         \tgit hash-object -t commit -w --stdin)\n\
         git update-ref HEAD \"$new\"\n",
    );
    let out = series.restack(Some("operator"));
    series.assert_stopped(
        &out,
        1,
        "a hook changed the author Ada <ada@example.invalid>",
    );
}

/// Puts one commit on `feature` whose id is only in the header, as jj writes it.
fn header_only(series: &mut Guarded, message: &str) -> String {
    let id = series.changes[1].clone();
    let old = git(&series.repo, &["cat-file", "commit", &series.old[0]]);
    let headers = old.split_once("\n\n").unwrap().0;
    let object = series.scratch.path().join("object");
    fs::write(&object, format!("{headers}\nchange-id {id}\n\n{message}")).unwrap();
    let path = object.to_str().unwrap();
    let jj = git(
        &series.repo,
        &["hash-object", "-t", "commit", "-w", "--no-filters", path],
    );
    git(&series.repo, &["update-ref", "refs/heads/feature", &jj]);
    series.old[1] = jj;
    id
}

/// With the caller's own `HOME`: a git guard can drop every `--trailer` when it
/// does not find the shared hooks there.
fn restack_feature(series: &Guarded, mode: &str) -> Output {
    let range = format!("{}..feature", series.base);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.arg("restack")
        .arg("--repo")
        .arg(&series.repo)
        .args([&range, "--onto", &series.onto])
        .env("KITLINE_GIT_CONFIG", mode);
    with_identity(&mut cmd);
    cmd.output().unwrap()
}

#[test]
fn an_id_in_the_header_only_becomes_a_line_in_both_modes() {
    let mut series = guarded_series();
    let log = series.scratch.path().join("hook.log");
    series.hook(
        "prepare-commit-msg",
        &format!("#!/bin/sh\n{}", log_append(&log, "prepare")),
    );
    // Keys that could move the line, leave it out, or add text to the message.
    for (key, value) in [
        ("trailer.where", "start"),
        ("trailer.ifmissing", "doNothing"),
        ("trailer.sign.key", "Signed-off-by"),
        ("trailer.sign.command", "echo Eve"),
        ("commit.verbose", "true"),
        ("commit.cleanup", "strip"),
    ] {
        git(&series.repo, &["config", key, value]);
    }
    for (message, before, after) in [
        ("feat: jj\n", "feat: jj\n\n", ""),
        ("feat: jj", "feat: jj\n\n", ""),
        (
            "feat: jj\n\n# kept\n\n\nend\n",
            "feat: jj\n\n# kept\n\n\nend\n\n",
            "",
        ),
        (
            "feat: jj\n\nSigned-off-by: Ada <ada@example.invalid>\n",
            "feat: jj\n\nSigned-off-by: Ada <ada@example.invalid>\n",
            "",
        ),
        (
            "feat: jj\n\nbody\n---\nnotes\n",
            "feat: jj\n\nbody\n\n",
            "---\nnotes\n",
        ),
    ] {
        let id = header_only(&mut series, message);
        let jj = series.old[1].clone();
        let want = format!("{before}Kitline-Change: {id}\n{after}");
        for mode in ["hermetic", "operator"] {
            let _ = fs::remove_file(&log);
            let out = restack_feature(&series, mode);
            assert_eq!(out.status.code(), Some(0), "{message:?} {}", combined(&out));
            let stdout = text(&out.stdout);
            let rows = rows_of(&stdout);
            assert_eq!(rows.len(), 1, "{stdout}");
            assert_eq!(rows[0][..2], [id.as_str(), jj.as_str()]);
            let new = &rows[0][2];
            assert_eq!(
                String::from_utf8(commit_message(&series.repo, new)).unwrap(),
                want
            );
            assert_eq!(
                author_header(&series.repo, new),
                author_header(&series.repo, &jj)
            );
            assert_eq!(
                fs::read_to_string(&log).unwrap_or_default(),
                if mode == "operator" { "prepare\n" } else { "" }
            );
        }
    }
}

#[test]
fn a_header_and_a_line_with_the_same_id_keep_the_message() {
    let mut series = guarded_series();
    let line = format!("Kitline-Change: {}", series.changes[1]);
    let message = format!("feat: jj\n\n{line}\nSigned-off-by: Ada <ada@example.invalid>\n");
    header_only(&mut series, &message);
    for mode in ["hermetic", "operator"] {
        let out = restack_feature(&series, mode);
        assert_eq!(out.status.code(), Some(0), "{}", combined(&out));
        let tip = tip_of(&text(&out.stdout)).unwrap();
        assert_eq!(commit_message(&series.repo, &tip), message.as_bytes());
    }
}

#[test]
fn operator_mode_stops_when_a_hook_touches_the_id_from_the_header() {
    let mut series = guarded_series();
    let id = header_only(&mut series, "feat: jj\n");
    let other = series.changes[0].clone();
    series.hook(
        "prepare-commit-msg",
        &format!("#!/bin/sh\nprintf '\\nKitline-Change: %s\\n' {other} >> \"$1\"\n"),
    );
    let out = restack_feature(&series, "operator");
    let needle = format!("a hook changed Kitline-Change {id} to {other}");
    series.assert_stopped(&out, 1, &needle);

    fs::remove_file(series.repo.join(".git/hooks/prepare-commit-msg")).unwrap();
    series.hook(
        "post-commit",
        "#!/bin/sh\n\
         new=$(git cat-file commit HEAD | sed '/^Kitline-Change/d' |\n\
         \tgit hash-object -t commit -w --stdin)\n\
         git update-ref HEAD \"$new\"\n",
    );
    let out = restack_feature(&series, "operator");
    let needle = format!("a hook removed Kitline-Change {id}");
    series.assert_stopped(&out, 1, &needle);
}
