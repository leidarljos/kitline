//! `kitline triage` on branches whose work is on the trunk, where the trunk
//! has moved on: changed the same lines later, or took the work back.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

struct Repo {
    root: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

impl Repo {
    /// A trunk with `code.txt`, ten numbered lines, and `other.txt`.
    fn new() -> Self {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("kitline-landed-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("repo")).unwrap();
        let repo = Self { root };
        repo.git(&["init", "-q", "-b", "main"]);
        let lines: String = (1..=10).map(|i| format!("line {i}\n")).collect();
        repo.write("code.txt", &lines);
        repo.write("other.txt", "other\n");
        repo.commit("start");
        repo
    }

    fn dir(&self) -> PathBuf {
        self.root.join("repo")
    }

    fn git(&self, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.args(args).current_dir(self.dir());
        for who in ["AUTHOR", "COMMITTER"] {
            cmd.env(format!("GIT_{who}_NAME"), "Rohit Goswami")
                .env(format!("GIT_{who}_EMAIL"), "rgoswami@ieee.org");
        }
        let out = run(&mut cmd);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write(&self, file: &str, text: &str) {
        fs::write(self.dir().join(file), text).unwrap();
    }

    fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// Replace a line of `code.txt` and commit.
    fn change(&self, from: &str, to: &str, message: &str) -> String {
        self.edit(from, to);
        self.commit(message)
    }

    fn edit(&self, from: &str, to: &str) {
        let path = self.dir().join("code.txt");
        let text = fs::read_to_string(&path).unwrap();
        let from = format!("{from}\n");
        assert!(text.contains(&from), "{from:?} in {text}");
        fs::write(&path, text.replacen(&from, &format!("{to}\n"), 1)).unwrap();
    }

    /// Section, grade and reason of `topic` in a fresh plan. A contained
    /// branch must also pass `triage verify`.
    fn topic(&self) -> (String, String, String) {
        self.git(&["checkout", "-q", "main"]);
        let plan = self.root.join("plan.org");
        let kitline = env!("CARGO_BIN_EXE_kitline");
        run(Command::new(kitline)
            .args(["triage", ".", "--trunk", "main", "--out"])
            .arg(&plan)
            .current_dir(self.dir()));
        let text = fs::read_to_string(&plan).unwrap();
        let mut section = "";
        for line in text.lines() {
            if let Some(title) = line.strip_prefix("* ") {
                section = title;
            }
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            if cells.get(1) == Some(&"refs/heads/topic") {
                let column = |name: &str| column(&text, section, name);
                let row = (
                    section.to_string(),
                    cells[column("grade")].to_string(),
                    cells[column("reason")].to_string(),
                );
                if section == "DROP" {
                    run(Command::new(kitline)
                        .args(["triage", "verify"])
                        .arg(&plan)
                        .current_dir(self.dir()));
                }
                return row;
            }
        }
        panic!("no topic row in\n{text}");
    }
}

fn column(plan: &str, section: &str, name: &str) -> usize {
    plan.lines()
        .skip_while(|line| *line != format!("* {section}"))
        .find(|line| line.contains("| branch"))
        .unwrap()
        .split('|')
        .position(|cell| cell.trim() == name)
        .unwrap()
}

fn assert_contained(repo: &Repo, grade: &str) {
    let (section, got, reason) = repo.topic();
    assert_eq!(
        (section.as_str(), got.as_str()),
        ("DROP", grade),
        "{reason}"
    );
}

fn assert_reverted(repo: &Repo) {
    let (section, grade, reason) = repo.topic();
    assert_eq!(
        (section.as_str(), reason.as_str()),
        ("REST", "landed, then reverted"),
        "{grade}"
    );
}

fn stem(repo: &Repo) {
    repo.git(&["checkout", "-q", "-b", "topic"]);
}

/// `topic` changes line 5, and the trunk picks that commit.
fn picked() -> (Repo, String) {
    let repo = Repo::new();
    stem(&repo);
    let topic = repo.change("line 5", "five", "spell five");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("other.txt", "trunk moves\n");
    repo.commit("move the trunk");
    repo.git(&["cherry-pick", &topic]);
    let landed = repo.git(&["rev-parse", "HEAD"]);
    (repo, landed)
}

/// `topic` has two commits, and the trunk takes both as one.
fn squashed() -> (Repo, String) {
    let repo = Repo::new();
    stem(&repo);
    repo.change("line 5", "five", "spell five");
    repo.change("line 6", "six", "spell six");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("other.txt", "trunk moves\n");
    repo.commit("move the trunk");
    repo.git(&["merge", "--squash", "-q", "topic"]);
    let landed = repo.commit("spell numbers (#7)");
    (repo, landed)
}

#[test]
fn a_later_change_of_the_same_lines_keeps_a_branch_landed() {
    let (repo, _) = picked();
    repo.change("five", "FIVE", "shout five");
    assert_contained(&repo, "patch-equal");

    let (repo, _) = squashed();
    repo.change("six", "SIX", "shout six");
    assert_contained(&repo, "squash-equal");
}

#[test]
fn a_revert_ends_it() {
    let (repo, landed) = picked();
    repo.git(&["revert", "--no-edit", &landed]);
    assert_reverted(&repo);

    let (repo, landed) = squashed();
    repo.git(&["revert", "--no-edit", &landed]);
    assert_reverted(&repo);
}

#[test]
fn a_revert_without_a_message_ends_it() {
    let (repo, _) = picked();
    // Another change next to the line gives the reversal another patch id.
    repo.change("line 4", "four", "spell four");
    repo.edit("five", "line 5");
    repo.write("other.txt", "in the same commit\n");
    repo.commit("tidy");
    assert_reverted(&repo);
}

#[test]
fn a_revert_after_a_resolved_conflict_ends_it() {
    let (repo, landed) = picked();
    repo.change("five", "FIVE", "shout five");
    repo.change(
        "FIVE",
        "line five",
        &format!("undo it\n\nThis reverts commit {landed}."),
    );
    assert_reverted(&repo);
}

#[test]
fn a_squashed_revert_without_the_commit_id_ends_it() {
    let (repo, _) = squashed();
    repo.change("five", "FIVE", "shout five");
    repo.edit("FIVE", "line five");
    repo.edit("six", "line six");
    repo.commit("Revert \"spell numbers (#7)\" (#8)\n\nReverts o/r#7");
    assert_reverted(&repo);
}

#[test]
fn a_reverted_merge_ends_it() {
    let repo = Repo::new();
    stem(&repo);
    let topic = repo.change("line 5", "five", "spell five");
    repo.git(&["checkout", "-q", "-b", "side", "main"]);
    repo.write("other.txt", "side\n");
    repo.commit("move the side");
    repo.git(&["cherry-pick", &topic]);
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", "side"]);
    repo.change("line 10", "ten", "spell ten");
    assert_contained(&repo, "patch-equal");
    repo.git(&["revert", "--no-edit", "-m", "1", "HEAD^"]);
    assert_reverted(&repo);
}

#[test]
fn work_that_landed_again_after_its_revert_is_landed() {
    let (repo, landed) = picked();
    repo.git(&["revert", "--no-edit", &landed]);
    let revert = repo.git(&["rev-parse", "HEAD"]);
    repo.git(&["revert", "--no-edit", &revert]);
    repo.change("five", "FIVE", "shout five");
    assert_contained(&repo, "patch-equal");
}

#[test]
fn a_branch_taken_in_part_is_not_landed() {
    let (repo, _) = picked();
    repo.git(&["checkout", "-q", "topic"]);
    repo.change("line 8", "eight", "spell eight");
    repo.git(&["checkout", "-q", "main"]);
    repo.change("five", "FIVE", "shout five");
    let (section, grade, _) = repo.topic();
    assert_eq!((section.as_str(), grade.as_str()), ("REBASE", "partial"));
}

#[test]
fn a_merge_with_content_of_its_own_is_not_landed() {
    let (repo, _) = picked();
    repo.git(&["checkout", "-q", "-b", "helper", "topic^"]);
    repo.write("helper.txt", "help\n");
    let helper = repo.commit("add a helper");
    repo.git(&["checkout", "-q", "topic"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-commit", "helper"]);
    repo.edit("line 8", "eight");
    repo.commit("merge helper");
    repo.git(&["branch", "-D", "helper"]);
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["cherry-pick", &helper]);
    repo.change("five", "FIVE", "shout five");
    let (section, _, reason) = repo.topic();
    assert_eq!(section, "REST");
    assert_eq!(reason, "patch-equal without no-op");
}

#[test]
fn a_patch_that_differs_in_white_space_is_not_landed() {
    let repo = Repo::new();
    stem(&repo);
    repo.change("line 5", "if x:  five", "spell five");
    repo.git(&["checkout", "-q", "main"]);
    repo.change("line 5", "if x: five", "spell it");
    let (section, _, reason) = repo.topic();
    assert_eq!(section, "REST");
    assert_eq!(reason, "patch-equal without no-op");
}

#[test]
fn a_reverted_rewrite_is_not_landed() {
    let id = "Kitline-Change: vlzynumplpruprstuxskpzzuzrlptwly";
    for reverted in [false, true] {
        let repo = Repo::new();
        stem(&repo);
        repo.change("line 5", "five", &format!("spell five\n\n{id}"));
        repo.git(&["checkout", "-q", "main"]);
        let landed = repo.change("line 5", "Five", &format!("spell Five\n\n{id}"));
        if reverted {
            repo.git(&["revert", "--no-edit", &landed]);
            assert_reverted(&repo);
        } else {
            assert_contained(&repo, "change-id");
        }
    }
}

#[test]
fn a_tree_that_the_trunk_left_by_a_revert_is_not_landed() {
    for reverted in [false, true] {
        let repo = Repo::new();
        stem(&repo);
        repo.change("line 5", "five", "spell five");
        repo.change("line 6", "six", "spell six");
        repo.git(&["checkout", "-q", "main"]);
        repo.change("line 6", "six", "one");
        let landed = repo.change("line 5", "five", "two");
        repo.change("line 10", "ten", "spell ten");
        assert_ne!(landed, "");
        if reverted {
            repo.git(&["revert", "--no-edit", &landed]);
            repo.git(&["revert", "--no-edit", &format!("{landed}^")]);
            let (section, _, _) = repo.topic();
            assert_eq!(section, "REST");
        } else {
            let (section, _, _) = repo.topic();
            assert_eq!(section, "DROP");
        }
    }
}

#[test]
fn a_binary_file_replaced_later_stays_landed() {
    let repo = Repo::new();
    stem(&repo);
    fs::write(repo.dir().join("blob"), [0u8, 1, 2, 3]).unwrap();
    let topic = repo.commit("add a blob");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("other.txt", "trunk moves\n");
    repo.commit("move the trunk");
    repo.git(&["cherry-pick", &topic]);
    fs::write(repo.dir().join("blob"), [0u8, 9, 9, 9]).unwrap();
    repo.commit("another blob");
    assert_contained(&repo, "patch-equal");
    repo.git(&["rm", "-q", "blob"]);
    repo.commit("drop the blob");
    assert_contained(&repo, "patch-equal");
}

/// Three equal blocks, so that an edit has the same surroundings in each.
fn blocks(repo: &Repo) -> String {
    let block = "begin\none\ntwo\nthree\nvalue\nfour\nfive\nsix\nend\n";
    repo.write("code.txt", &block.repeat(3));
    repo.commit("start with blocks");
    block.to_string()
}

#[test]
fn the_same_edit_at_another_place_is_not_the_branch() {
    let repo = Repo::new();
    let block = blocks(&repo);
    let edited = block.replace("value", "VALUE");
    stem(&repo);
    repo.write("code.txt", &format!("{block}{block}{edited}"));
    repo.commit("shout the third value");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("code.txt", &format!("{edited}{block}{block}"));
    repo.commit("shout the first value");
    let (section, _, reason) = repo.topic();
    assert_eq!(section, "REST");
    assert_eq!(reason, "patch-equal without no-op");
}

#[test]
fn a_landing_below_new_lines_is_the_branch() {
    let repo = Repo::new();
    let block = blocks(&repo);
    let edited = block.replace("value", "VALUE");
    stem(&repo);
    repo.write("code.txt", &format!("{block}{block}{edited}"));
    let topic = repo.commit("shout the third value");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("code.txt", &format!("top\n{block}{block}{block}"));
    repo.commit("move the trunk");
    repo.git(&["cherry-pick", &topic]);
    let later = block.replace("value", "Value");
    repo.write("code.txt", &format!("top\n{block}{block}{later}"));
    repo.commit("only one capital");
    assert_contained(&repo, "patch-equal");
}

#[test]
fn two_commits_that_undo_each_other_side_by_side_end() {
    let repo = Repo::new();
    stem(&repo);
    let topic = repo.change("line 5", "five", "spell five");
    repo.git(&["checkout", "-q", "-b", "left", "main"]);
    repo.write("other.txt", "left\n");
    repo.commit("move the left");
    repo.git(&["cherry-pick", &topic]);
    repo.git(&["checkout", "-q", "-b", "right", "main"]);
    repo.change("line 5", "five", "try it");
    repo.change("five", "line 5", "not yet");
    // Without an edit that stays, git leaves this side out of the file's log.
    repo.change("line 1", "one", "spell one");
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", "left"]);
    repo.git(&["merge", "-q", "--no-ff", "--no-edit", "right"]);
    repo.change("five", "FIVE", "shout five");
    assert_contained(&repo, "patch-equal");
}

#[test]
fn a_branch_that_landed_as_a_merge_is_landed() {
    for revert in ["none", "merge", "commit"] {
        let repo = Repo::new();
        stem(&repo);
        repo.change("line 5", "five", "spell five");
        repo.change("line 6", "six", "spell six");
        repo.git(&["checkout", "-q", "-b", "side", "main"]);
        repo.change("line 6", "six", "six first");
        let last = repo.change("line 5", "five", "then five");
        repo.git(&["checkout", "-q", "main"]);
        repo.write("other.txt", "trunk moves\n");
        repo.commit("move the trunk");
        repo.git(&["merge", "-q", "--no-ff", "--no-edit", "side"]);
        let merge = repo.git(&["rev-parse", "HEAD"]);
        repo.change("line 10", "ten", "spell ten");
        match revert {
            "none" => {
                repo.change("six", "SIX", "shout six");
                assert_contained(&repo, "squash-equal");
            }
            "merge" => {
                repo.git(&["revert", "--no-edit", "-m", "1", &merge]);
                assert_reverted(&repo);
            }
            _ => {
                repo.git(&["revert", "--no-edit", &last]);
                assert_reverted(&repo);
            }
        }
    }
}

#[test]
fn a_revert_under_a_new_name_ends_it() {
    let (repo, _) = picked();
    repo.git(&["mv", "code.txt", "moved.txt"]);
    repo.commit("move the code");
    repo.git(&["mv", "moved.txt", "again.txt"]);
    repo.commit("move it again");
    let path = repo.dir().join("again.txt");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("line 4\nfive", "four\nfive")).unwrap();
    repo.commit("spell four");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.replace("five", "line 5")).unwrap();
    repo.write("other.txt", "in the same commit\n");
    repo.commit("tidy");
    assert_reverted(&repo);
}

#[test]
fn a_renamed_file_stays_landed() {
    // git quotes the last three names in a diff, each for another reason.
    for old in ["new.txt", "größe.txt", "tab\there.txt", "a \"b\" \\ c.txt"] {
        let repo = Repo::new();
        stem(&repo);
        repo.write(old, "a\nb\nc\n");
        let topic = repo.commit("add a file");
        repo.git(&["checkout", "-q", "main"]);
        repo.write("other.txt", "trunk moves\n");
        repo.commit("move the trunk");
        repo.git(&["cherry-pick", &topic]);
        repo.git(&["mv", old, "näme.txt"]);
        repo.commit("a better name");
        assert_contained(&repo, "patch-equal");
        repo.git(&["rm", "-q", "näme.txt"]);
        repo.commit("drop it");
        assert_reverted(&repo);
    }
}

#[test]
fn the_opposite_change_of_another_file_does_not_end_it() {
    // The branch changes two files. A later commit changes one of them the way
    // that would take back the change of the other one.
    let repo = Repo::new();
    repo.write("switch.txt", "off\n");
    repo.write("lamp.txt", "red\n");
    repo.commit("add a switch and a lamp");
    stem(&repo);
    repo.write("switch.txt", "on\n");
    repo.write("lamp.txt", "red\non\n");
    let topic = repo.commit("turn it on");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("other.txt", "trunk moves\n");
    repo.commit("move the trunk");
    repo.git(&["cherry-pick", &topic]);
    repo.write("lamp.txt", "red\noff\n");
    repo.commit("the lamp is broken");
    assert_contained(&repo, "patch-equal");
    repo.write("switch.txt", "off\n");
    repo.commit("turn it off");
    assert_reverted(&repo);
}

#[test]
fn restoring_something_else_does_not_undo_a_revert() {
    // The revert also touched another file, and only that file came back.
    let (repo, _) = picked();
    repo.edit("five", "line 5");
    repo.write("other.txt", "in the same commit\n");
    repo.commit("tidy");
    repo.write("other.txt", "trunk moves\n");
    repo.commit("restore the other file");
    assert_reverted(&repo);

    // The same line came back at another place.
    let repo = Repo::new();
    let block = blocks(&repo);
    let edited = block.replace("value", "VALUE");
    stem(&repo);
    repo.write("code.txt", &format!("{block}{block}{edited}"));
    let topic = repo.commit("shout the third value");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("other.txt", "trunk moves\n");
    repo.commit("move the trunk");
    repo.git(&["cherry-pick", &topic]);
    repo.write("code.txt", &block.repeat(3));
    repo.commit("calm down");
    repo.write("code.txt", &format!("{edited}{block}{block}"));
    repo.commit("shout the first value");
    assert_reverted(&repo);
}

#[test]
fn a_manual_revert_that_was_undone_does_not_count() {
    let (repo, _) = picked();
    repo.change("five", "line 5", "tidy");
    repo.write("other.txt", "in between\n");
    repo.commit("something else");
    repo.change("line 5", "five", "untidy");
    repo.change("five", "FIVE", "shout five");
    assert_contained(&repo, "patch-equal");
}

#[test]
fn another_commit_with_the_subject_does_not_hide_a_revert() {
    let subject = "spell the fifth line of the code in letters";
    for reverted in [false, true] {
        let repo = Repo::new();
        stem(&repo);
        repo.change("line 5", "five", subject);
        repo.git(&["checkout", "-q", "main"]);
        let landed = repo.change("line 5", "Five", subject);
        repo.change("line 9", "Nine", subject);
        if reverted {
            repo.change(
                "Five",
                "line 5",
                &format!("back to digits\n\nThis reverts commit {landed}."),
            );
            assert_reverted(&repo);
        } else {
            assert_contained(&repo, "subject");
        }
    }
}
