//! `kitline land` applies each branch in a disposable worktree.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static N: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("kitline-land-{}-{n}", std::process::id()));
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
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_AUTHOR_DATE", "2026-12-05T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-12-05T12:00:00Z")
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

fn kit(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(args)
        .output()
        .unwrap()
}

fn land(repo: &Path, args: &[&str]) -> Output {
    let repo = repo.to_str().unwrap();
    let mut cmd = vec!["land", "--repo", repo];
    cmd.extend_from_slice(args);
    kit(&cmd)
}

fn land_env(repo: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.arg("land").arg("--repo").arg(repo).args(args);
    for (key, value) in env {
        cmd.env(key, value);
    }
    for key in [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_NOSYSTEM",
        "GIT_CONFIG_SYSTEM",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_AUTHOR_DATE",
        "GIT_COMMITTER_DATE",
    ] {
        cmd.env_remove(key);
    }
    cmd.output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn combined(out: &Output) -> String {
    format!(
        "status {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}\n",
        out.status.code(),
        stdout(out),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn assert_code(out: &Output, code: i32) {
    assert_eq!(out.status.code(), Some(code), "{}", combined(out));
}

fn init_repo(scratch: &Scratch) -> PathBuf {
    let repo = scratch.repo();
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test User"]);
    git(&repo, &["config", "user.email", "test@example.invalid"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "rerere.enabled", "false"]);
    repo
}

fn seeded() -> (Scratch, PathBuf) {
    let scratch = Scratch::new();
    let repo = init_repo(&scratch);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    (scratch, repo)
}

fn commit_file(repo: &Path, scratch: &Path, rel: &str, content: &str, message: &str) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
    commit_index(repo, scratch, message);
}

fn commit_index(repo: &Path, scratch: &Path, message: &str) {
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

fn show_file(repo: &Path, spec: &str) -> String {
    git_out(repo, &["show", spec])
}

fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn diverged(style: &str) -> (Scratch, PathBuf) {
    let (scratch, repo) = seeded();
    git(&repo, &["config", "merge.conflictStyle", style]);
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat");
    commit_file(&repo, scratch.path(), "f.txt", "theirs\n", "feat: theirs\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "ours\n", "feat: ours\n");
    (scratch, repo)
}

fn answer_file(path: &Path, ours: &str, theirs: &str) {
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{ours}\"\ntheirs_sha256 = \"{theirs}\"\nresolution = \"resolved\\n\"\n"
    );
    fs::write(path, body).unwrap();
}

fn stamped_message(subject: &str) -> String {
    let out = kit(&["stamp", "-m", subject]);
    assert_code(&out, 0);
    String::from_utf8(out.stdout).unwrap()
}

fn change_line(message: &str) -> String {
    message
        .lines()
        .find(|line| line.starts_with("Kitline-Change:"))
        .unwrap()
        .to_string()
}

fn add_branch(repo: &Path, scratch: &Path, branch: &str, rel: &str, content: &str) {
    checkout_new(repo, branch);
    commit_file(repo, scratch, rel, content, &format!("feat: {branch}\n"));
    checkout(repo, "main");
}

#[derive(Debug, Deserialize)]
struct DumpFile {
    answer: Vec<DumpAnswer>,
}

#[derive(Debug, Deserialize)]
struct DumpAnswer {
    branch: String,
    file: String,
    ours_sha256: String,
    theirs_sha256: String,
    resolution: String,
}

#[test]
fn clean_branch_lands_and_keeps_change_id() {
    let (scratch, repo) = seeded();
    let before = head(&repo);
    let message = stamped_message("feat: add widget");
    let marker = change_line(&message);
    checkout_new(&repo, "feat");
    fs::write(repo.join("widget.txt"), "widget\n").unwrap();
    commit_index(&repo, scratch.path(), &message);
    checkout(&repo, "main");

    let out = land(&repo, &["--branch", "feat"]);
    assert_code(&out, 0);
    let text = stdout(&out);
    assert!(text.contains("LANDED"), "{text}");
    assert_ne!(head(&repo), before);
    assert_eq!(show_file(&repo, "HEAD:widget.txt"), "widget\n");
    let log = git_out(&repo, &["log", "-1", "--format=%B"]);
    assert!(log.contains(&marker), "{log}");
}

#[test]
fn empty_branch_is_not_useful() {
    let (_scratch, repo) = seeded();
    git(&repo, &["branch", "same"]);
    let before = head(&repo);
    let out = land(&repo, &["--branch", "same"]);
    assert_code(&out, 0);
    let text = stdout(&out);
    assert!(text.contains("NOT-USEFUL"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), before);
}

#[test]
fn conflict_without_answers_dumps_real_hashes() {
    let (scratch, repo) = diverged("zdiff3");
    let before = head(&repo);
    let dump = scratch.path().join("dump");
    let out = land(
        &repo,
        &[
            "--branch",
            "feat",
            "--dump-conflicts",
            dump.to_str().unwrap(),
        ],
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("UNRESOLVED"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert!(!text.contains("STALE-ANSWER"), "{text}");
    let digest = sha256_hex(b"feat");
    let body = fs::read_to_string(dump.join(format!("feat-{}.toml", &digest[..8]))).unwrap();
    let parsed: DumpFile = toml::from_str(&body).unwrap();
    assert_eq!(parsed.answer.len(), 1);
    assert_eq!(parsed.answer[0].branch, "feat");
    assert_eq!(parsed.answer[0].file, "f.txt");
    assert_eq!(parsed.answer[0].ours_sha256, sha256_hex(b"ours\n"));
    assert_eq!(parsed.answer[0].theirs_sha256, sha256_hex(b"theirs\n"));
    assert_eq!(parsed.answer[0].resolution, "");
    assert_eq!(head(&repo), before);
}

#[test]
fn matching_hash_answer_splices_and_lands() {
    let (scratch, repo) = diverged("merge");
    let answers = scratch.path().join("answers.toml");
    answer_file(&answers, &sha256_hex(b"ours\n"), &sha256_hex(b"theirs\n"));
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "resolved\n");
}

#[test]
fn stale_answer_aborts_when_trunk_moves() {
    let (scratch, repo) = diverged("merge");
    let answers = scratch.path().join("answers.toml");
    answer_file(&answers, &sha256_hex(b"ours\n"), &sha256_hex(b"theirs\n"));
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        "ours-v2\n",
        "feat: move ours\n",
    );
    let tip = head(&repo);
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("UNRESOLVED"), "{text}");
    assert!(text.contains("STALE-ANSWER"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), tip);
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "ours-v2\n");
}

#[test]
fn hook_snapshot_ignores_later_edits() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "one", "a.txt", "a\n");
    add_branch(&repo, scratch.path(), "two", "b.txt", "b\n");
    let hook = scratch.path().join("hook.sh");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$KITLINE_LAND_BRANCH\" >> \"$KITLINE_LAND_WORKTREE/hooked.txt\"\ncat > '{}' << 'END'\n#!/bin/sh\nprintf 'MUTATED\\n' >> \"$KITLINE_LAND_WORKTREE/hooked.txt\"\nexit 99\nEND\n",
        hook.display()
    );
    fs::write(&hook, script).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let out = land(
        &repo,
        &[
            "--hook",
            hook.to_str().unwrap(),
            "--branch",
            "one",
            "--branch",
            "two",
        ],
    );
    assert_code(&out, 0);
    let text = stdout(&out);
    assert!(text.contains("LANDED"), "{text}");
    assert_eq!(show_file(&repo, "HEAD:hooked.txt"), "one\ntwo\n");
    assert!(!show_file(&repo, "HEAD:hooked.txt").contains("MUTATED"));
}

#[test]
fn per_branch_hook_receives_branch_name() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "alpha", "a.txt", "a\n");
    let dir = scratch.path().join("hooks");
    fs::create_dir_all(&dir).unwrap();
    let hook = dir.join("alpha.sh");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf '%s\\n' \"$KITLINE_LAND_BRANCH\" >> \"$KITLINE_LAND_WORKTREE/hooked.txt\"\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let out = land(
        &repo,
        &["--hooks-dir", dir.to_str().unwrap(), "--branch", "alpha"],
    );
    assert_code(&out, 0);
    assert_eq!(show_file(&repo, "HEAD:hooked.txt"), "alpha\n");
}

#[test]
fn baseline_check_rejects_only_new_failures() {
    let (scratch, repo) = seeded();
    commit_file(
        &repo,
        scratch.path(),
        "failures.txt",
        "test test_preexisting ... FAILED\n",
        "test: preexisting\n",
    );
    add_branch(&repo, scratch.path(), "keep", "feature.txt", "ok\n");
    checkout_new(&repo, "regress");
    commit_file(
        &repo,
        scratch.path(),
        "failures.txt",
        "test test_preexisting ... FAILED\ntest test_new_regression ... FAILED\n",
        "test: regression\n",
    );
    checkout(&repo, "main");
    let out = land(
        &repo,
        &[
            "--branch",
            "keep",
            "--branch",
            "regress",
            "--check-cmd",
            "cat failures.txt; exit 1",
        ],
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("LANDED"), "{text}");
    assert!(text.contains("TEST-FAILED"), "{text}");
    assert!(text.contains("test:test_new_regression"), "{text}");
    assert_eq!(show_file(&repo, "HEAD:feature.txt"), "ok\n");
    let failures = show_file(&repo, "HEAD:failures.txt");
    assert!(failures.contains("test_preexisting"), "{failures}");
    assert!(!failures.contains("test_new_regression"), "{failures}");
}

#[test]
fn pre_commit_hook_is_commit_failed() {
    let (scratch, repo) = seeded();
    let before = head(&repo);
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    let hook = repo.join(".git/hooks/pre-commit");
    fs::write(&hook, "#!/bin/sh\necho refuse-pre-commit >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let out = land(&repo, &["--branch", "feat"]);
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("COMMIT-FAILED"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), before);
}

#[test]
fn push_rejection_does_not_advance_trunk() {
    let (scratch, repo) = seeded();
    let before = head(&repo);
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    let bare = bare_remote(scratch.path(), "reject.git", "#!/bin/sh\nexit 1\n");
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let out = land(&repo, &["--branch", "feat", "--push", "--remote", "origin"]);
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("PUSH-FAILED"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), before);
    assert!(git(&repo, &["ls-remote", "origin", "refs/heads/main"]).is_empty());
}

#[test]
fn push_success_matches_remote_tip() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    let bare = bare_remote(scratch.path(), "accept.git", "#!/bin/sh\nexit 0\n");
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let out = land(&repo, &["--branch", "feat", "--push", "--remote", "origin"]);
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    let tip = head(&repo);
    let remote = git(&repo, &["ls-remote", "origin", "refs/heads/main"]);
    assert!(remote.starts_with(&tip), "{remote} vs {tip}");
}

#[test]
fn plan_checkbox_json_and_capnp_roundtrip() {
    let (scratch, repo) = seeded();
    let message = stamped_message("feat: from plan");
    let marker = change_line(&message);
    checkout_new(&repo, "feat");
    fs::write(repo.join("planned.txt"), "planned\n").unwrap();
    commit_index(&repo, scratch.path(), &message);
    checkout(&repo, "main");
    let plan = scratch.path().join("plan.org");
    fs::write(
        &plan,
        "* ORDER\n\n- [ ] land refs/heads/feat\n\n* REST\n\n| branch | sha |\n|---|---|\n| refs/heads/other | deadbeef |\n",
    )
    .unwrap();
    let capnp = scratch.path().join("land.capnp");
    let out = land(
        &repo,
        &[
            "--plan",
            plan.to_str().unwrap(),
            "--json",
            "--capnp-out",
            capnp.to_str().unwrap(),
        ],
    );
    assert_code(&out, 0);
    let json = stdout(&out);
    assert_json(&json);
    assert!(json.contains("\"verdict\":\"LANDED\""), "{json}");
    let tip = head(&repo);
    assert!(json.contains(&tip), "{json}");
    let wire = kitline_core::wire::decode_land_report(&fs::read(&capnp).unwrap()).unwrap();
    assert_eq!(
        wire.rows.len(),
        1,
        "REST row must not be landed when ORDER is set"
    );
    assert_eq!(
        wire.rows[0].verdict,
        kitline_core::wire::WireLandVerdict::Landed
    );
    assert_eq!(wire.rows[0].commit_sha, tip);
    assert_eq!(wire.rows[0].branch, "refs/heads/feat");
    assert_eq!(wire.trunk, "main");
    assert_eq!(wire.trunk_after, tip);
    assert_ne!(wire.trunk_before, wire.trunk_after);
    assert!(git_out(&repo, &["log", "-1", "--format=%B"]).contains(&marker));
}

#[test]
fn numbered_rebase_order_lands_the_branch() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "ordered.txt", "ordered\n");
    let plan = scratch.path().join("plan.org");
    fs::write(&plan, "* ORDER\n\n1. rebase refs/heads/feat\n").unwrap();
    let out = land(&repo, &["--plan", plan.to_str().unwrap()]);
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    assert_eq!(show_file(&repo, "HEAD:ordered.txt"), "ordered\n");
}

#[test]
fn rest_table_is_used_when_order_is_empty() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "rest.txt", "rest\n");
    let plan = scratch.path().join("plan.org");
    fs::write(
        &plan,
        "* ORDER\n\n* REST\n\n| branch | sha |\n|---|---|\n| refs/heads/feat | abcdef |\n",
    )
    .unwrap();
    let out = land(&repo, &["--plan", plan.to_str().unwrap()]);
    assert_code(&out, 0);
    assert!(
        stdout(&out).contains("LANDED refs/heads/feat"),
        "{}",
        combined(&out)
    );
    assert_eq!(show_file(&repo, "HEAD:rest.txt"), "rest\n");
}

#[test]
fn stop_on_error_skips_later_branches() {
    let (scratch, repo) = diverged("merge");
    add_branch(&repo, scratch.path(), "clean", "clean.txt", "clean\n");
    let before = head(&repo);
    let out = land(
        &repo,
        &["--branch", "feat", "--branch", "clean", "--stop-on-error"],
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("UNRESOLVED"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), before);
    let missing = Command::new("git")
        .args(["cat-file", "-e", "HEAD:clean.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(!missing.success(), "later branch was landed");
}

#[test]
fn symlink_conflict_does_not_follow_outside_target() {
    let (scratch, repo) = seeded();
    let secret = scratch.path().join("secret.txt");
    fs::write(&secret, "SENTINEL-SECRET\n").unwrap();
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat");
    fs::remove_file(repo.join("f.txt")).unwrap();
    symlink(&secret, repo.join("f.txt")).unwrap();
    git(&repo, &["add", "f.txt"]);
    commit_index(&repo, scratch.path(), "feat: symlink\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "ours\n", "feat: ours\n");
    add_branch(&repo, scratch.path(), "clean", "clean.txt", "clean\n");
    let hook = scratch.path().join("hook.sh");
    fs::write(
        &hook,
        r#"#!/bin/sh
wt=$KITLINE_LAND_WORKTREE
session=$(dirname "$wt")
{
printf '%s\n' "$0"
case "$0" in
"$session"|"$session"/*) printf 'INSIDE_SESSION\n' ;;
esac
case "$0" in
"$wt"|"$wt"/*) printf 'INSIDE_WT\n' ;;
esac
} > "$wt/hook-place.txt"
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let out = land(
        &repo,
        &[
            "--branch",
            "clean",
            "--branch",
            "feat",
            "--hook",
            hook.to_str().unwrap(),
        ],
    );
    assert_code(&out, 1);
    let text = combined(&out);
    assert!(text.contains("LANDED"), "{text}");
    assert!(text.contains("UNRESOLVED"), "{text}");
    assert!(text.contains("symlink"), "{text}");
    assert!(!text.contains("SENTINEL-SECRET"), "{text}");
    assert_eq!(fs::read_to_string(&secret).unwrap(), "SENTINEL-SECRET\n");
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "ours\n");
    let place = show_file(&repo, "HEAD:hook-place.txt");
    assert!(!place.contains("INSIDE_SESSION"), "{place}");
    assert!(!place.contains("INSIDE_WT"), "{place}");
    assert!(place.contains("kitline-land-hooks-"), "{place}");
}

#[test]
fn global_gitconfig_identity_lands() {
    let scratch = Scratch::new();
    let home = scratch.path().join("home");
    let xdg = scratch.path().join("xdg");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = Global User\n\temail = global@example.invalid\n[commit]\n\tgpgsign = false\n",
    )
    .unwrap();
    let repo = scratch.repo();
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    commit_file(&repo, scratch.path(), "base.txt", "base\n", "chore: base\n");
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    let out = land_env(
        &repo,
        &["--branch", "feat"],
        &[
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ],
    );
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    assert_eq!(
        git(&repo, &["log", "-1", "--format=%an <%ae>"]),
        "Global User <global@example.invalid>"
    );
}

#[test]
fn literal_markers_on_untouched_lines_still_splice() {
    let (scratch, repo) = seeded();
    git(&repo, &["config", "merge.conflictStyle", "merge"]);
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        "keep\nnote <<<<<<< literal\n",
        "chore: add f\n",
    );
    checkout_new(&repo, "feat");
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        "theirs\nnote <<<<<<< literal\n",
        "feat: theirs\n",
    );
    checkout(&repo, "main");
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        "ours\nnote <<<<<<< literal\n",
        "feat: ours\n",
    );
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\nresolution = \"resolved\\n\"\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"theirs\n"),
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 0);
    let text = show_file(&repo, "HEAD:f.txt");
    assert_eq!(text, "resolved\nnote <<<<<<< literal\n");
}

#[test]
fn unpinned_answers_land_both_branches_on_one_file() {
    let (scratch, repo) = seeded();
    git(&repo, &["config", "merge.conflictStyle", "merge"]);
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat-a");
    commit_file(&repo, scratch.path(), "f.txt", "alpha\n", "feat: alpha\n");
    checkout(&repo, "main");
    checkout_new(&repo, "feat-b");
    commit_file(&repo, scratch.path(), "f.txt", "beta\n", "feat: beta\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "trunk\n", "feat: trunk\n");
    let ours_trunk = sha256_hex(b"trunk\n");
    let theirs_a = sha256_hex(b"alpha\n");
    let ours_alpha = sha256_hex(b"alpha\n");
    let theirs_b = sha256_hex(b"beta\n");
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nfile = \"f.txt\"\nours_sha256 = \"{ours_trunk}\"\ntheirs_sha256 = \"{theirs_a}\"\nresolution = \"alpha\\n\"\n\n[[answer]]\nfile = \"f.txt\"\nours_sha256 = \"{ours_alpha}\"\ntheirs_sha256 = \"{theirs_b}\"\nresolution = \"beta\\n\"\n"
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &[
            "--branch",
            "feat-a",
            "--branch",
            "feat-b",
            "--answers",
            answers.to_str().unwrap(),
        ],
    );
    assert_code(&out, 0);
    let text = stdout(&out);
    assert!(text.contains("LANDED"), "{text}");
    assert!(!text.contains("STALE-ANSWER"), "{text}");
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "beta\n");
}

#[test]
fn check_timeout_kills_sleep_tree() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "slept.txt", "go\n");
    let started = Instant::now();
    let out = land(
        &repo,
        &[
            "--branch",
            "feat",
            "--check-cmd",
            "if [ -f slept.txt ]; then sleep 30; true; else true; fi",
            "--check-timeout",
            "1",
        ],
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "check hung for {elapsed:?}"
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("TEST-FAILED"), "{text}");
    assert!(text.contains("timed out"), "{text}");
}

#[test]
fn hooks_dir_does_not_promote_non_exec() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "alpha", "a.txt", "a\n");
    let dir = scratch.path().join("hooks");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("README"), "not a hook\n").unwrap();
    fs::write(
        dir.join("alpha"),
        "#!/bin/sh\nprintf 'PROMOTED\\n' >> \"$KITLINE_LAND_WORKTREE/hooked.txt\"\n",
    )
    .unwrap();
    fs::set_permissions(dir.join("alpha"), fs::Permissions::from_mode(0o644)).unwrap();
    let out = land(
        &repo,
        &["--hooks-dir", dir.to_str().unwrap(), "--branch", "alpha"],
    );
    assert_code(&out, 0);
    let missing = Command::new("git")
        .args(["cat-file", "-e", "HEAD:hooked.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(
        !missing.success(),
        "non-executable hook was snapshotted and run"
    );
}

#[test]
fn bad_remote_and_non_branch_trunk_exit_2() {
    let (_scratch, repo) = seeded();
    let remote = land(&repo, &["--branch", "main", "--remote=-bad"]);
    assert_code(&remote, 2);
    let remote_err = String::from_utf8_lossy(&remote.stderr);
    assert!(remote_err.contains("remote"), "{remote_err}");
    let trunk = land(
        &repo,
        &["--branch", "main", "--trunk", "refs/remotes/origin/main"],
    );
    assert_code(&trunk, 2);
    let trunk_err = String::from_utf8_lossy(&trunk.stderr);
    assert!(trunk_err.contains("trunk"), "{trunk_err}");
    for non_branch in ["HEAD", "main~1", "origin/main"] {
        let bad = land(&repo, &["--branch", "main", "--trunk", non_branch]);
        assert_code(&bad, 2);
        let err = String::from_utf8_lossy(&bad.stderr);
        assert!(err.contains("trunk"), "{non_branch}: {err}");
    }
}

#[test]
fn plan_octal_400_is_rejected_without_panic() {
    let (scratch, repo) = seeded();
    let plan = scratch.path().join("plan.org");
    fs::write(&plan, "* ORDER\n\n1. land br\\400\n").unwrap();
    let out = land(&repo, &["--plan", plan.to_str().unwrap()]);
    assert_code(&out, 2);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("out of range"), "{err}");
}

#[test]
fn bare_repository_advances_the_trunk_ref() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    let bare = scratch.path().join("bare.git");
    git(
        scratch.path(),
        &[
            "clone",
            "--bare",
            "-q",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    assert_eq!(git(&bare, &["rev-parse", "--is-bare-repository"]), "true");
    assert_eq!(git(&bare, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    git(&bare, &["config", "user.name", "Test User"]);
    git(&bare, &["config", "user.email", "test@example.invalid"]);
    git(&bare, &["config", "commit.gpgsign", "false"]);
    let before = git(&bare, &["rev-parse", "refs/heads/main"]);
    let out = land(&bare, &["--branch", "feat"]);
    assert_code(&out, 0);
    let text = stdout(&out);
    assert!(text.contains("LANDED"), "{text}");
    let after = git(&bare, &["rev-parse", "refs/heads/main"]);
    assert_ne!(after, before);
    assert_eq!(git(&bare, &["rev-parse", "HEAD"]), after);
    assert_eq!(show_file(&bare, "HEAD:widget.txt"), "widget\n");
}

#[test]
fn push_then_local_trunk_failure_keeps_the_local_tip() {
    let (scratch, repo) = seeded();
    let before = head(&repo);
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    add_branch(&repo, scratch.path(), "later", "later.txt", "later\n");
    let bare = bare_remote(scratch.path(), "accept.git", "#!/bin/sh\nexit 0\n");
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    let wrapper = scratch.path().join("git-ff-only-fails");
    let quoted = shell_quote(&real_git());
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprev=\nfor arg in \"$@\"; do\n  if [ \"$prev\" = merge ] && [ \"$arg\" = --ff-only ]; then\n    echo ff-only refused >&2\n    exit 1\n  fi\n  prev=$arg\ndone\nexec {quoted} \"$@\"\n",
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let out = land_git(
        &repo,
        &[
            "--branch", "feat", "--branch", "later", "--push", "--remote", "origin",
        ],
        &wrapper,
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("COMMIT-FAILED"), "{text}");
    assert!(text.contains("remote advanced to "), "{text}");
    assert!(
        text.contains(&format!("local trunk stayed at {before}")),
        "{text}"
    );
    assert!(text.contains(&format!("trunk_after {before}")), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert!(!text.contains("later"), "{text}");
    assert_eq!(head(&repo), before);
    let remote_sha = text
        .split("remote advanced to ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    assert_ne!(remote_sha, before);
    let listed = git(&repo, &["ls-remote", "origin", "refs/heads/main"]);
    assert!(listed.starts_with(remote_sha), "{listed} vs {remote_sha}");
    let missing = Command::new("git")
        .args(["cat-file", "-e", "HEAD:later.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(!missing.success(), "later branch was landed");
}

#[test]
fn git_add_failure_after_a_hook_is_unresolved() {
    let (scratch, repo) = seeded();
    let before = head(&repo);
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    let hook = scratch.path().join("hook.sh");
    fs::write(
        &hook,
        "#!/bin/sh\nidx=$(git rev-parse --path-format=absolute --git-path index)\nrm -rf \"$idx\"\nmkdir \"$idx\"\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--hook", hook.to_str().unwrap()],
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("UNRESOLVED"), "{text}");
    assert!(text.contains("git add"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), before);
}

#[test]
fn check_cmd_receives_the_branch_sha() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "widget.txt", "widget\n");
    let sha = git(&repo, &["rev-parse", "feat"]);
    let log = scratch.path().join("seen-sha.txt");
    assert!(!log.display().to_string().contains('\''));
    let cmd = format!("printf '%s\\n' \"$KITLINE_LAND_SHA\" > '{}'", log.display());
    let out = land(&repo, &["--branch", "feat", "--check-cmd", &cmd]);
    assert_code(&out, 0);
    assert_eq!(fs::read_to_string(&log).unwrap(), format!("{sha}\n"));
}

#[test]
fn per_branch_hook_prefers_the_full_ref_name() {
    let (scratch, repo) = seeded();
    checkout_new(&repo, "feature/foo");
    commit_file(&repo, scratch.path(), "a.txt", "a\n", "feat: feature/foo\n");
    checkout(&repo, "main");
    let dir = scratch.path().join("hooks");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("foo.sh"),
        "#!/bin/sh\nprintf 'WRONG\\n' >> \"$KITLINE_LAND_WORKTREE/hooked.txt\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("feature__foo"),
        "#!/bin/sh\nprintf 'RIGHT\\n' >> \"$KITLINE_LAND_WORKTREE/hooked.txt\"\n",
    )
    .unwrap();
    fs::set_permissions(dir.join("foo.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(dir.join("feature__foo"), fs::Permissions::from_mode(0o755)).unwrap();
    let out = land(
        &repo,
        &[
            "--hooks-dir",
            dir.to_str().unwrap(),
            "--branch",
            "feature/foo",
        ],
    );
    assert_code(&out, 0);
    assert_eq!(show_file(&repo, "HEAD:hooked.txt"), "RIGHT\n");
}

#[test]
fn modify_delete_answer_removes_the_file() {
    let (scratch, repo) = seeded();
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat");
    git(&repo, &["rm", "-q", "f.txt"]);
    commit_index(&repo, scratch.path(), "feat: delete f\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "ours\n", "feat: ours\n");
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\nresolution = \"\"\ndelete = true\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    let missing = Command::new("git")
        .args(["cat-file", "-e", "HEAD:f.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(!missing.success(), "deleted file is still on the trunk");
}

#[test]
fn delete_answer_with_a_resolution_is_unresolved() {
    let (scratch, repo) = seeded();
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat");
    git(&repo, &["rm", "-q", "f.txt"]);
    commit_index(&repo, scratch.path(), "feat: delete f\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "ours\n", "feat: ours\n");
    let tip = head(&repo);
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\nresolution = \"nope\\n\"\ndelete = true\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("UNRESOLVED"), "{text}");
    assert!(
        text.contains("delete answer cannot include a resolution"),
        "{text}"
    );
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), tip);
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "ours\n");
}

#[test]
fn empty_resolution_writes_an_empty_file() {
    let (scratch, repo) = diverged("merge");
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\nresolution = \"\"\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"theirs\n")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "");
    let present = Command::new("git")
        .args(["cat-file", "-e", "HEAD:f.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(present.success(), "empty resolution deleted the file");
}

#[test]
fn omitted_resolution_without_delete_exits_2() {
    let (scratch, repo) = diverged("merge");
    let before = head(&repo);
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\ndelete = false\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"theirs\n")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 2);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("resolution"), "{err}");
    assert!(!stdout(&out).contains("LANDED"), "{}", combined(&out));
    assert_eq!(head(&repo), before);
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "ours\n");
}

#[test]
fn omitted_resolution_deletes_a_modify_delete_file() {
    let (scratch, repo) = seeded();
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat");
    git(&repo, &["rm", "-q", "f.txt"]);
    commit_index(&repo, scratch.path(), "feat: delete f\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "ours\n", "feat: ours\n");
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\ndelete = true\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    let missing = Command::new("git")
        .args(["cat-file", "-e", "HEAD:f.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(!missing.success(), "deleted file is still on the trunk");
}

#[test]
fn delete_answer_drops_a_file_the_branch_modified() {
    let (scratch, repo) = seeded();
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat");
    commit_file(&repo, scratch.path(), "f.txt", "theirs\n", "feat: theirs\n");
    commit_file(
        &repo,
        scratch.path(),
        "widget.txt",
        "widget\n",
        "feat: widget\n",
    );
    checkout(&repo, "main");
    git(&repo, &["rm", "-q", "f.txt"]);
    commit_index(&repo, scratch.path(), "feat: delete f\n");
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\ndelete = true\n",
        sha256_hex(b""),
        sha256_hex(b"theirs\n")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    assert_eq!(show_file(&repo, "HEAD:widget.txt"), "widget\n");
    let missing = Command::new("git")
        .args(["cat-file", "-e", "HEAD:f.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(!missing.success(), "branch modification was restored");
}

#[test]
fn delete_on_a_text_hunk_is_unresolved() {
    let (scratch, repo) = diverged("merge");
    let before = head(&repo);
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\nresolution = \"\"\ndelete = true\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"theirs\n")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 1);
    let text = stdout(&out);
    assert!(text.contains("UNRESOLVED"), "{text}");
    assert!(text.contains("not a text hunk"), "{text}");
    assert!(!text.contains("LANDED"), "{text}");
    assert_eq!(head(&repo), before);
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "ours\n");
}

#[test]
fn empty_resolution_on_modify_delete_writes_an_empty_file() {
    let (scratch, repo) = seeded();
    commit_file(&repo, scratch.path(), "f.txt", "base\n", "chore: add f\n");
    checkout_new(&repo, "feat");
    git(&repo, &["rm", "-q", "f.txt"]);
    commit_index(&repo, scratch.path(), "feat: delete f\n");
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "f.txt", "ours\n", "feat: ours\n");
    let answers = scratch.path().join("answers.toml");
    let body = format!(
        "[[answer]]\nbranch = \"feat\"\nfile = \"f.txt\"\nours_sha256 = \"{}\"\ntheirs_sha256 = \"{}\"\nresolution = \"\"\ndelete = false\n",
        sha256_hex(b"ours\n"),
        sha256_hex(b"")
    );
    fs::write(&answers, body).unwrap();
    let out = land(
        &repo,
        &["--branch", "feat", "--answers", answers.to_str().unwrap()],
    );
    assert_code(&out, 0);
    assert!(stdout(&out).contains("LANDED"), "{}", combined(&out));
    assert_eq!(show_file(&repo, "HEAD:f.txt"), "");
    let present = Command::new("git")
        .args(["cat-file", "-e", "HEAD:f.txt"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(present.success(), "empty resolution deleted the file");
}

fn land_git(repo: &Path, args: &[&str], git_bin: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .arg("land")
        .arg("--repo")
        .arg(repo)
        .args(args)
        .env("KITLINE_GIT", git_bin)
        .output()
        .unwrap()
}

fn real_git() -> PathBuf {
    if let Some(path) = std::env::var_os("KITLINE_GIT").filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("git");
            if is_executable(&candidate) {
                return candidate;
            }
        }
    }
    for candidate in ["/usr/bin/git", "/bin/git"] {
        let path = Path::new(candidate);
        if is_executable(path) {
            return path.to_path_buf();
        }
    }
    panic!("git executable not found");
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && meta.permissions().mode() & 0o111 != 0
}

fn shell_quote(path: &Path) -> String {
    let text = path.to_str().expect("git path is utf-8");
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn bare_remote(scratch: &Path, name: &str, hook: &str) -> PathBuf {
    let bare = scratch.join(name);
    git(scratch, &["init", "--bare", "-q", bare.to_str().unwrap()]);
    let hooks = bare.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let pre = hooks.join("pre-receive");
    fs::write(&pre, hook).unwrap();
    fs::set_permissions(&pre, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = bare.join("config");
    let mut text = fs::read_to_string(&cfg).unwrap();
    text.push_str(&format!("\n[core]\n\thooksPath = {}\n", hooks.display()));
    fs::write(&cfg, text).unwrap();
    bare
}

fn assert_json(text: &str) {
    let bytes = text.trim().as_bytes();
    let mut idx = 0usize;
    json_value(bytes, &mut idx);
    skip_ws(bytes, &mut idx);
    assert_eq!(idx, bytes.len(), "trailing json: {text}");
}

fn skip_ws(bytes: &[u8], idx: &mut usize) {
    while bytes.get(*idx).is_some_and(u8::is_ascii_whitespace) {
        *idx += 1;
    }
}

fn json_value(bytes: &[u8], idx: &mut usize) {
    skip_ws(bytes, idx);
    match bytes.get(*idx).copied() {
        Some(b'{') => json_object(bytes, idx),
        Some(b'[') => json_array(bytes, idx),
        Some(b'"') => json_string(bytes, idx),
        Some(b't') => json_lit(bytes, idx, b"true"),
        Some(b'f') => json_lit(bytes, idx, b"false"),
        Some(b'n') => json_lit(bytes, idx, b"null"),
        Some(b'-') | Some(b'0'..=b'9') => json_number(bytes, idx),
        other => panic!("bad json at {idx}: {other:?}"),
    }
}

fn json_object(bytes: &[u8], idx: &mut usize) {
    *idx += 1;
    skip_ws(bytes, idx);
    if bytes.get(*idx) == Some(&b'}') {
        *idx += 1;
        return;
    }
    loop {
        json_string(bytes, idx);
        skip_ws(bytes, idx);
        assert_eq!(bytes.get(*idx), Some(&b':'));
        *idx += 1;
        json_value(bytes, idx);
        skip_ws(bytes, idx);
        match bytes.get(*idx) {
            Some(&b',') => *idx += 1,
            Some(&b'}') => {
                *idx += 1;
                break;
            }
            other => panic!("object at {idx}: {other:?}"),
        }
    }
}

fn json_array(bytes: &[u8], idx: &mut usize) {
    *idx += 1;
    skip_ws(bytes, idx);
    if bytes.get(*idx) == Some(&b']') {
        *idx += 1;
        return;
    }
    loop {
        json_value(bytes, idx);
        skip_ws(bytes, idx);
        match bytes.get(*idx) {
            Some(&b',') => *idx += 1,
            Some(&b']') => {
                *idx += 1;
                break;
            }
            other => panic!("array at {idx}: {other:?}"),
        }
    }
}

fn json_string(bytes: &[u8], idx: &mut usize) {
    assert_eq!(bytes.get(*idx), Some(&b'"'));
    *idx += 1;
    while let Some(byte) = bytes.get(*idx).copied() {
        *idx += 1;
        if byte == b'\\' {
            *idx += 1;
            continue;
        }
        if byte == b'"' {
            return;
        }
    }
    panic!("unterminated string");
}

fn json_lit(bytes: &[u8], idx: &mut usize, lit: &[u8]) {
    assert!(bytes[*idx..].starts_with(lit), "literal {}", *idx);
    *idx += lit.len();
}

fn json_number(bytes: &[u8], idx: &mut usize) {
    if bytes.get(*idx) == Some(&b'-') {
        *idx += 1;
    }
    assert!(bytes.get(*idx).is_some_and(u8::is_ascii_digit));
    while bytes.get(*idx).is_some_and(|byte| {
        byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-')
    }) {
        *idx += 1;
    }
}

/// `one`, `two` and `three`, each on top of the last, with main moved on.
fn stacked() -> (Scratch, PathBuf) {
    let (scratch, repo) = seeded();
    for name in ["one", "two", "three"] {
        checkout_new(&repo, name);
        let file = format!("{name}.txt");
        commit_file(
            &repo,
            scratch.path(),
            &file,
            "1\n",
            &format!("feat: {name}\n"),
        );
    }
    checkout(&repo, "main");
    commit_file(&repo, scratch.path(), "trunk.txt", "1\n", "feat: trunk\n");
    (scratch, repo)
}

fn first_parent_log(repo: &Path, range: &str) -> String {
    git(
        repo,
        &[
            "log",
            "--first-parent",
            "--reverse",
            "--format=%s %P",
            range,
        ],
    )
}

#[test]
fn merge_joins_a_stack_with_one_merge_commit_per_branch() {
    let (_scratch, repo) = stacked();
    let main = head(&repo);
    // Out of order, a branch would be on the target before its turn.
    let args = [
        "--merge", "--into", "joined", "--branch", "three", "--branch", "one", "--branch", "two",
    ];
    let out = land(&repo, &args);
    assert_code(&out, 0);
    assert_eq!(head(&repo), main);

    let mut want = Vec::new();
    let mut before = main.clone();
    let commits = git(
        &repo,
        &["rev-list", "--first-parent", "--reverse", "main..joined"],
    );
    for (name, commit) in ["one", "two", "three"].iter().zip(commits.lines()) {
        let tip = git(&repo, &["rev-parse", name]);
        want.push(format!("merge: {name} {before} {tip}"));
        before = commit.to_string();
    }
    assert_eq!(first_parent_log(&repo, "main..joined"), want.join("\n"));

    let again = land(&repo, &args);
    assert_code(&again, 0);
    let text = stdout(&again);
    assert_eq!(text.matches("already on joined").count(), 3, "{text}");
    assert_eq!(git(&repo, &["rev-parse", "joined"]), before);
}

#[test]
fn into_makes_no_branch_when_the_setup_fails() {
    let (scratch, repo) = stacked();
    let bad = scratch.path().join("bad.toml");
    fs::write(&bad, "not toml [").unwrap();
    let bad = bad.to_str().unwrap();
    for args in [
        ["--answers", bad],
        ["--answers", "missing.toml"],
        ["--hook", "missing-hook"],
        ["--hooks-dir", "missing-hooks"],
    ] {
        let mut all = vec!["--into", "joined", "--branch", "one"];
        all.extend(args);
        assert_code(&land(&repo, &all), 2);
        assert_eq!(git(&repo, &["branch", "--list", "joined"]), "", "{args:?}");
    }
    assert_code(&land(&repo, &["--into", "joined", "--branch", "one"]), 0);
}

#[test]
fn merge_stops_at_a_conflict_and_goes_on_once_it_is_resolved() {
    for by_hand in [true, false] {
        let (scratch, repo) = diverged("merge");
        add_branch(&repo, scratch.path(), "early", "early.txt", "1\n");
        add_branch(&repo, scratch.path(), "late", "late.txt", "1\n");
        let args = [
            "--merge", "--into", "joined", "--branch", "early", "--branch", "feat", "--branch",
            "late",
        ];
        let out = land(&repo, &args);
        assert_code(&out, 1);
        let text = combined(&out);
        assert!(text.contains("stopped at feat, 1 more to go"), "{text}");
        assert!(!stdout(&out).contains("late"), "{text}");
        assert_eq!(
            git(&repo, &["log", "-1", "--format=%s", "joined"]),
            "merge: early"
        );

        let answers = scratch.path().join("answers.toml");
        let mut args = args.to_vec();
        if by_hand {
            checkout(&repo, "joined");
            let merged = Command::new("git")
                .args(["merge", "--no-ff", "feat"])
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(!merged.status.success());
            commit_file(
                &repo,
                scratch.path(),
                "f.txt",
                "resolved\n",
                "merge: feat\n",
            );
        } else {
            answer_file(&answers, &sha256_hex(b"ours\n"), &sha256_hex(b"theirs\n"));
            args.extend(["--answers", answers.to_str().unwrap()]);
        }
        assert_code(&land(&repo, &args), 0);
        assert_eq!(show_file(&repo, "joined:f.txt"), "resolved\n");
        let subjects = git(
            &repo,
            &[
                "log",
                "--first-parent",
                "--reverse",
                "--format=%s",
                "main..joined",
            ],
        );
        assert_eq!(subjects, "merge: early\nmerge: feat\nmerge: late");
        for name in ["early", "feat", "late"] {
            git(&repo, &["merge-base", "--is-ancestor", name, "joined"]);
        }
    }
}

#[test]
fn merge_records_a_branch_whose_change_is_there_already() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "same.txt", "1\n");
    commit_file(
        &repo,
        scratch.path(),
        "same.txt",
        "1\n",
        "feat: by another way\n",
    );
    let before = head(&repo);
    let feat = git(&repo, &["rev-parse", "feat"]);
    assert_code(&land(&repo, &["--merge", "--branch", "feat"]), 0);
    assert_eq!(
        first_parent_log(&repo, &format!("{before}..main")),
        format!("merge: feat {before} {feat}")
    );
    assert_eq!(git(&repo, &["diff", &before, "HEAD"]), "");
}

#[test]
fn merge_that_loses_the_second_parent_does_not_land() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "feat.txt", "1\n");
    let before = head(&repo);
    let hook = scratch.path().join("hook.sh");
    fs::write(
        &hook,
        "#!/bin/sh\nrm -f \"$(git rev-parse --git-path MERGE_HEAD)\"\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let hook = hook.to_str().unwrap();
    let out = land(&repo, &["--merge", "--branch", "feat", "--hook", hook]);
    assert_code(&out, 1);
    assert!(
        stdout(&out).contains("is not a merge of"),
        "{}",
        combined(&out)
    );
    assert_eq!(head(&repo), before);
}

#[test]
fn into_starts_at_a_remote_trunk_and_pushes_the_side_branch() {
    let (scratch, repo) = stacked();
    let bare = scratch.path().join("bare.git");
    git(
        &repo,
        &["clone", "-q", "--bare", ".", bare.to_str().unwrap()],
    );
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["fetch", "-q", "origin"]);
    checkout(&repo, "one");
    git(&repo, &["branch", "-q", "-D", "main"]);
    let main = git(&bare, &["rev-parse", "main"]);

    let refused = land(&repo, &["--trunk", "origin/main", "--branch", "one"]);
    assert_code(&refused, 2);
    let args = [
        "--trunk",
        "origin/main",
        "--into",
        "joined",
        "--push",
        "--branch",
        "one",
    ];
    assert_code(&land(&repo, &args), 0);
    assert_eq!(git(&bare, &["rev-parse", "main"]), main);
    assert_eq!(
        first_parent_log(&bare, "main..joined"),
        format!("feat: one {main}")
    );

    let missing = land(
        &repo,
        &["--trunk", "nope", "--into", "other", "--branch", "one"],
    );
    assert_code(&missing, 2);
    let bad = land(
        &repo,
        &[
            "--trunk",
            "one",
            "--into",
            "refs/tags/v1",
            "--branch",
            "two",
        ],
    );
    assert_code(&bad, 2);
}

#[test]
fn merge_by_hand_is_pushed_by_the_next_run() {
    let (scratch, repo) = diverged("merge");
    let bare = bare_remote(scratch.path(), "accept.git", "#!/bin/sh\nexit 0\n");
    git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let args = ["--merge", "--into", "joined", "--push", "--branch", "feat"];
    assert_code(&land(&repo, &args), 1);
    checkout(&repo, "joined");
    let merged = Command::new("git")
        .args(["merge", "--no-ff", "feat"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(!merged.status.success());
    commit_file(
        &repo,
        scratch.path(),
        "f.txt",
        "resolved\n",
        "merge: feat\n",
    );
    let tip = head(&repo);

    let out = land(&repo, &args);
    assert_code(&out, 0);
    assert!(
        stdout(&out).contains("already on joined, pushed now"),
        "{}",
        combined(&out)
    );
    assert_eq!(git(&bare, &["rev-parse", "joined"]), tip);

    // The remote has it now, also when it is ahead of the local branch.
    commit_file(&repo, scratch.path(), "more.txt", "1\n", "feat: more\n");
    let ahead = head(&repo);
    git(&repo, &["push", "-q", "origin", "joined"]);
    git(&repo, &["reset", "-q", "--hard", &tip]);
    let out = land(&repo, &args);
    assert_code(&out, 0);
    assert!(!stdout(&out).contains("pushed now"), "{}", combined(&out));
    assert_eq!(git(&bare, &["rev-parse", "joined"]), ahead);

    // Someone else pushed on top of it, and this clone has not fetched that.
    let other = scratch.path().join("other");
    git(
        &repo,
        &[
            "clone",
            "-q",
            "-b",
            "joined",
            bare.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    commit_file(
        &other,
        scratch.path(),
        "theirs.txt",
        "1\n",
        "feat: theirs\n",
    );
    let theirs = head(&other);
    git(&other, &["push", "-q", "origin", "joined"]);
    let out = land(&repo, &args);
    assert_code(&out, 0);
    assert!(!stdout(&out).contains("pushed now"), "{}", combined(&out));
    assert_eq!(git(&bare, &["rev-parse", "joined"]), theirs);

    // A push that the remote refuses is no success.
    git(&bare, &["update-ref", "-d", "refs/heads/joined"]);
    fs::write(bare.join("hooks/pre-receive"), "#!/bin/sh\nexit 1\n").unwrap();
    let out = land(&repo, &args);
    assert_code(&out, 1);
    assert!(stdout(&out).contains("PUSH-FAILED"), "{}", combined(&out));
}

#[test]
fn merge_takes_an_annotated_tag() {
    let (scratch, repo) = seeded();
    add_branch(&repo, scratch.path(), "feat", "feat.txt", "1\n");
    let before = head(&repo);
    let feat = git(&repo, &["rev-parse", "feat"]);
    git(&repo, &["tag", "-a", "--no-sign", "-m", "v1", "v1", "feat"]);
    let out = land(&repo, &["--merge", "--branch", "v1"]);
    assert_code(&out, 0);
    let parents = git(&repo, &["log", "-1", "--format=%P", "main"]);
    assert_eq!(parents, format!("{before} {feat}"));
}

#[test]
fn into_refuses_a_name_that_stands_for_another_branch() {
    let (_scratch, repo) = stacked();
    let main = head(&repo);
    git(
        &repo,
        &["symbolic-ref", "refs/heads/joined", "refs/heads/main"],
    );
    let out = land(&repo, &["--into", "joined", "--branch", "one"]);
    assert_code(&out, 2);
    assert!(
        combined(&out).contains("joined stands for refs/heads/main"),
        "{}",
        combined(&out)
    );
    assert_eq!(head(&repo), main);
}
