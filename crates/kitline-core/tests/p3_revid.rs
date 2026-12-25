#[path = "common/mod.rs"]
mod common;

use std::path::Path;

use kitline_core::{identical, patch_equal, revision, tree_equal, ObjectId};

fn series(parent: &Path, base_msg: &str, change_msg: &str) -> (common::Repo, String, String) {
    let repo = common::repo(parent);
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        base_msg,
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    common::commit(
        &repo.path,
        change_msg,
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    (repo, base, tip)
}

fn tree(repo: &Path) -> ObjectId {
    ObjectId::parse(&common::git(repo, &["rev-parse", "HEAD^{tree}"], &[])).unwrap()
}

#[test]
fn one_message_byte_changes_rev_and_moved_base_stays_patch_equal() {
    let root = common::Tmp::new();
    let (repo_a, base_a, tip_a) = series(root.path(), "base\n", "change the file\n");
    let (repo_b, base_b, tip_b) = series(&root.path().join("byte"), "base\n", "change the filf\n");
    let (repo_c, base_c, tip_c) = series(
        &root.path().join("moved"),
        "other base\n",
        "change the file\n",
    );

    let rev_a = revision(&repo_a.path, &base_a, &tip_a).unwrap();
    let rev_b = revision(&repo_b.path, &base_b, &tip_b).unwrap();
    let rev_c = revision(&repo_c.path, &base_c, &tip_c).unwrap();

    assert_ne!(rev_a.rev, rev_b.rev, "one message byte changes the rev");
    assert!(!identical(&rev_a, &rev_b));
    assert!(!patch_equal(&rev_a, &rev_b));
    assert!(tree_equal(&tree(&repo_a.path), &tree(&repo_b.path)));

    assert_eq!(rev_a.rev, rev_c.rev);
    assert_ne!(rev_a.base, rev_c.base);
    assert!(patch_equal(&rev_a, &rev_c));
    assert!(!identical(&rev_a, &rev_c));
}

#[test]
fn revision_requires_the_pinned_base_even_when_the_tip_has_a_patch() {
    let tmp = common::Tmp::new();
    let (repo, base, tip) = series(tmp.path(), "base", "right");
    assert!(revision(&repo.path, &tip, &base).is_err());
    assert!(revision(&repo.path, "--all", &tip).is_err());
    common::git(&repo.path, &["checkout", "-b", "other", &base], &[]);
    common::write(&repo.path, "g", "unrelated change\n");
    let date = "2020-01-03T00:00:00+0000";
    common::commit(&repo.path, "left", date, date);
    let other = common::head(&repo.path);
    assert!(revision(&repo.path, &other, &tip).is_err());
    assert!(revision(&repo.path, &tip, &other).is_err());
    assert!(revision(&repo.path, &base, &other).is_ok());
}

#[test]
fn revision_ignores_personal_diff_output_preferences() {
    let tmp = common::Tmp::new();
    let (repo, base, tip) = series(tmp.path(), "base", "patch");
    let expected = revision(&repo.path, &base, &tip).unwrap();
    for (key, value) in [
        ("diff.renames", "true"),
        ("diff.algorithm", "patience"),
        ("diff.noprefix", "true"),
        ("diff.context", "0"),
    ] {
        common::git(&repo.path, &["config", key, value], &[]);
    }
    assert_eq!(revision(&repo.path, &base, &tip).unwrap(), expected);
}
