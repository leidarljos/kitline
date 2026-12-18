#[path = "common/mod.rs"]
mod common;

use std::path::Path;

use kitline_core::{
    identical, kit_make, kit_verify, kit_verify_made, mint, revision, stamp, Error,
};

fn commit_with_id(repo: &Path, message: &str, author: &str, committer: &str) {
    let id = mint();
    let stamped = stamp(message, &id).unwrap();
    common::commit(repo, &stamped.message, author, committer);
}

fn text_edit(parent: &Path) -> (common::Repo, String, String) {
    let repo = common::repo(parent);
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    common::commit(
        &repo.path,
        "edit the text\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    (repo, base, tip)
}

fn sha256_repo(parent: &Path) -> common::Repo {
    let path = parent.join("repo");
    std::fs::create_dir_all(&path).unwrap();
    common::git_here(&[
        "init",
        "-q",
        "--object-format=sha256",
        "-b",
        "main",
        path.to_str().unwrap(),
    ]);
    common::git(&path, &["config", "user.name", "Kit Tester"], &[]);
    common::git(&path, &["config", "user.email", "kit@example.com"], &[]);
    common::Repo { path }
}

#[test]
fn bundle_and_mbox_share_one_rev_and_verify_rejects_a_flipped_byte() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    commit_with_id(
        &repo.path,
        "first\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    common::write(&repo.path, "f", "a\nb\nc\n");
    commit_with_id(
        &repo.path,
        "second\n",
        "2020-01-03T00:00:00+0000",
        "2020-01-03T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    let rev = revision(&repo.path, &base, &tip).unwrap();

    let out = root.path().join("kit");
    let store = root.path().join("store");
    let made = kit_make(&repo.path, &format!("{base}..{tip}"), &out, &store, None).unwrap();
    assert_eq!(made.revision.rev, rev.rev);
    assert_eq!(made.revision.base.as_str(), base);

    let checked = kit_verify(&repo.path, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked));
    let checked_made = kit_verify_made(&repo.path, &out, &store).unwrap();
    assert_eq!(checked_made.deed_id, made.deed_id);
    assert_eq!(checked_made.tip, made.tip);
    assert!(identical(&made.revision, &checked_made.revision));

    let out_b = root.path().join("kit-other");
    let again = kit_make(&repo.path, &format!("{base}..{tip}"), &out_b, &store, None).unwrap();
    assert_eq!(again.deed_id, made.deed_id);

    let fresh = root.path().join("fresh");
    common::git_here(&[
        "clone",
        "-q",
        "--local",
        repo.path.to_str().unwrap(),
        fresh.to_str().unwrap(),
    ]);
    common::git(&fresh, &["config", "user.name", "Kit Tester"], &[]);
    common::git(&fresh, &["config", "user.email", "kit@example.com"], &[]);
    common::git(&fresh, &["checkout", "-q", "--detach", &base], &[]);
    common::git(
        &fresh,
        &["am", out.join("series.mbox").to_str().unwrap()],
        &[("GIT_COMMITTER_DATE", "2020-02-01T00:00:00+0000")],
    );
    let applied = revision(&fresh, &base, "HEAD").unwrap();
    assert_eq!(applied.rev, rev.rev);
    assert_ne!(common::head(&fresh), tip);

    common::write(&repo.path, "f", "a\nb\nc\nd\n");
    commit_with_id(
        &repo.path,
        "third\n",
        "2020-01-04T00:00:00+0000",
        "2020-01-04T00:00:00+0000",
    );
    let tip2 = common::head(&repo.path);
    let out2 = root.path().join("kit2");
    let made2 = kit_make(
        &repo.path,
        &format!("{base}..{tip2}"),
        &out2,
        &store,
        Some(&made.deed_id),
    )
    .unwrap();
    assert_ne!(made2.revision.rev, made.revision.rev);
    let url = format!("file://{}", store.canonicalize().unwrap().display());
    let mut client = deedar::Client::open(&url).unwrap();
    let current = client.current(&made.deed_id).unwrap();
    assert_eq!(current.id, made2.deed_id);
    assert!(identical(
        &made2.revision,
        &kit_verify(&repo.path, &out2, &store).unwrap()
    ));

    let mbox_path = out.join("series.mbox");
    let mut bytes = std::fs::read(&mbox_path).unwrap();
    let i = bytes.len() / 2;
    bytes[i] ^= 0x01;
    std::fs::write(&mbox_path, bytes).unwrap();
    assert!(kit_verify(&repo.path, &out, &store).is_err());
}

#[test]
fn kit_make_refuses_a_symlink_outside_the_kit() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    commit_with_id(
        &repo.path,
        "first\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    let outside = root.path().join("outside.txt");
    std::fs::write(&outside, b"keep-these-bytes\n").unwrap();
    let out = root.path().join("kit");
    std::fs::create_dir_all(&out).unwrap();
    std::os::unix::fs::symlink(&outside, out.join("series.mbox")).unwrap();
    let made = kit_make(
        &repo.path,
        &format!("{base}..{tip}"),
        &out,
        &root.path().join("store"),
        None,
    );
    assert!(made.is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"keep-these-bytes\n");
}

#[test]
fn verify_refuses_a_divider_message_that_am_would_drop() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    commit_with_id(
        &repo.path,
        "subject\n\nbody\n---\nstill the message\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    let out = root.path().join("kit");
    let store = root.path().join("store");
    kit_make(&repo.path, &format!("{base}..{tip}"), &out, &store, None).unwrap();
    assert!(kit_verify(&repo.path, &out, &store).is_err());
}

#[test]
fn verify_accepts_a_rename_when_diff_renames_is_false() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::git(&repo.path, &["config", "diff.renames", "false"], &[]);
    common::git(&repo.path, &["config", "format.headers", "X-Kit: 1"], &[]);
    common::write(&repo.path, "old.txt", "same\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::git(&repo.path, &["mv", "old.txt", "new.txt"], &[]);
    commit_with_id(
        &repo.path,
        "rename\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    let out = root.path().join("kit");
    let store = root.path().join("store");
    let made = kit_make(&repo.path, &format!("{base}..{tip}"), &out, &store, None).unwrap();
    let checked = kit_verify(&repo.path, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked));
}

#[test]
fn info_attributes_minus_diff_keeps_one_rev_for_make_verify_and_clone() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    commit_with_id(
        &repo.path,
        "edit the text\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    let clean = revision(&repo.path, &base, &tip).unwrap();

    let info = repo.path.join(".git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("attributes"), "* -diff\n").unwrap();
    let rev = revision(&repo.path, &base, &tip).unwrap();
    assert!(identical(&clean, &rev));

    let out = root.path().join("kit");
    let store = root.path().join("store");
    let made = kit_make(&repo.path, &format!("{base}..{tip}"), &out, &store, None).unwrap();
    assert!(identical(&made.revision, &rev));
    let checked = kit_verify(&repo.path, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked));

    let fresh = root.path().join("fresh");
    common::git_here(&[
        "clone",
        "-q",
        "--local",
        repo.path.to_str().unwrap(),
        fresh.to_str().unwrap(),
    ]);
    let cloned = revision(&fresh, &base, &tip).unwrap();
    assert!(identical(&rev, &cloned));
    let checked_fresh = kit_verify(&fresh, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked_fresh));
}

#[test]
fn range_tip_attributes_hold_on_another_branch_and_a_base_only_clone() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    std::fs::create_dir(repo.path.join("dir")).unwrap();
    common::write(&repo.path, "dir/h", "x\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::git(&repo.path, &["branch", "basepoint"], &[]);
    common::write(&repo.path, "f", "a\nb\n");
    common::write(&repo.path, "dir/h", "x\ny\n");
    commit_with_id(
        &repo.path,
        "edit the text\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    common::write(&repo.path, "dir/.gitattributes", "* -diff\n");
    commit_with_id(
        &repo.path,
        "mark the directory\n",
        "2020-01-03T00:00:00+0000",
        "2020-01-03T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    common::git(&repo.path, &["branch", "series"], &[]);
    let at_tip = revision(&repo.path, &base, &tip).unwrap();

    common::git(
        &repo.path,
        &["checkout", "-q", "-b", "other", "basepoint"],
        &[],
    );
    common::write(&repo.path, ".gitattributes", "* diff\n");
    common::commit(
        &repo.path,
        "other attributes\n",
        "2020-01-04T00:00:00+0000",
        "2020-01-04T00:00:00+0000",
    );
    std::fs::create_dir_all(repo.path.join("dir")).unwrap();
    common::write(&repo.path, "dir/.gitattributes", "* diff\n");
    let info = repo.path.join(".git/info");
    std::fs::create_dir_all(&info).unwrap();
    std::fs::write(info.join("attributes"), "* diff\n").unwrap();
    let forced = root.path().join("forced-attributes");
    std::fs::write(&forced, "* diff\n").unwrap();
    common::git(
        &repo.path,
        &["config", "core.attributesFile", forced.to_str().unwrap()],
        &[],
    );

    let away = revision(&repo.path, &base, &tip).unwrap();
    assert!(identical(&at_tip, &away));

    common::git(&repo.path, &["update-ref", "refs/kitline/tip", &tip], &[]);
    common::git(&repo.path, &["branch", "-D", "series"], &[]);
    let via_ref = revision(&repo.path, &base, "refs/kitline/tip").unwrap();
    assert!(identical(&at_tip, &via_ref));

    let bare = root.path().join("bare.git");
    common::git_here(&[
        "clone",
        "-q",
        "--bare",
        repo.path.to_str().unwrap(),
        bare.to_str().unwrap(),
    ]);
    let from_bare = revision(&bare, &base, &tip).unwrap();
    assert!(identical(&at_tip, &from_bare));

    let wt = root.path().join("wt");
    common::git(
        &repo.path,
        &[
            "worktree",
            "add",
            "--detach",
            "--quiet",
            wt.to_str().unwrap(),
            "other",
        ],
        &[],
    );
    let from_wt = revision(&wt, &base, &tip).unwrap();
    assert!(identical(&at_tip, &from_wt));

    let out = root.path().join("kit");
    let store = root.path().join("store");
    let made = kit_make(&repo.path, &format!("{base}..{tip}"), &out, &store, None).unwrap();
    assert!(identical(&made.revision, &at_tip));
    let mbox = std::fs::read(out.join("series.mbox")).unwrap();
    let text = String::from_utf8(mbox).unwrap();
    assert!(text.contains("GIT binary patch"), "{text}");
    assert!(text.contains("\n+b\n"), "{text}");
    assert!(!text.contains("+* -diff"), "{text}");
    assert!(!text.contains("\n+y\n"), "{text}");
    let checked = kit_verify(&repo.path, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked));
    let checked_bare = kit_verify(&bare, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked_bare));

    let base_only = root.path().join("base-only");
    common::git_here(&["init", "-q", "-b", "main", base_only.to_str().unwrap()]);
    common::git(
        &base_only,
        &[
            "fetch",
            "-q",
            "--update-head-ok",
            repo.path.to_str().unwrap(),
            "basepoint:refs/heads/main",
        ],
        &[],
    );
    common::git(&base_only, &["reset", "-q", "--hard", "main"], &[]);
    assert!(!base_only.join(".gitattributes").exists());
    assert!(!base_only.join("dir/.gitattributes").exists());
    let missing = std::process::Command::new("git")
        .arg("-C")
        .arg(&base_only)
        .args(["cat-file", "-e", &format!("{tip}^{{commit}}")])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(
        !missing.success(),
        "base-only clone contains the series tip"
    );
    let checked_base = kit_verify(&base_only, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked_base));
}

#[test]
fn user_diff_attributes_do_not_change_the_rev() {
    let root = common::Tmp::new();
    let (repo, base, tip) = text_edit(root.path());
    let clean = revision(&repo.path, &base, &tip).unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(home.join(".config/git")).unwrap();
    std::fs::write(home.join(".gitattributes"), "* -diff\n").unwrap();
    std::fs::write(home.join(".config/git/attributes"), "* -diff\n").unwrap();
    let expect = clean.rev.to_string();
    common::reexec(
        "user_diff_attributes_keep_the_clean_rev",
        &[
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", home.join(".config").to_str().unwrap()),
            ("KITLINE_EXPECT_REV", expect.as_str()),
        ],
    );
}

#[test]
#[ignore]
fn user_diff_attributes_keep_the_clean_rev() {
    let expect = std::env::var("KITLINE_EXPECT_REV").unwrap();
    let root = common::Tmp::new();
    let (repo, base, tip) = text_edit(root.path());
    let got = revision(&repo.path, &base, &tip).unwrap();
    assert_eq!(got.rev.to_string(), expect);
}

#[test]
fn sha256_revision_make_and_verify_keep_tracked_attributes() {
    let root = common::Tmp::new();
    let repo = sha256_repo(root.path());
    common::write(&repo.path, "f", "a\n");
    std::fs::create_dir(repo.path.join("dir")).unwrap();
    common::write(&repo.path, "dir/h", "x\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    assert_eq!(base.len(), 64, "{base}");
    common::write(&repo.path, "f", "a\nb\n");
    common::write(&repo.path, "dir/h", "x\ny\n");
    commit_with_id(
        &repo.path,
        "edit the text\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    common::write(&repo.path, "dir/.gitattributes", "* -diff\n");
    commit_with_id(
        &repo.path,
        "mark the directory\n",
        "2020-01-03T00:00:00+0000",
        "2020-01-03T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    assert_eq!(tip.len(), 64, "{tip}");

    let rev = revision(&repo.path, &base, &tip).unwrap();
    let out = root.path().join("kit");
    let store = root.path().join("store");
    let made = kit_make(&repo.path, &format!("{base}..{tip}"), &out, &store, None).unwrap();
    assert!(identical(&made.revision, &rev));
    let text = String::from_utf8(std::fs::read(out.join("series.mbox")).unwrap()).unwrap();
    assert!(text.contains("GIT binary patch"), "{text}");
    assert!(text.contains("\n+b\n"), "{text}");
    assert!(!text.contains("+* -diff"), "{text}");
    assert!(!text.contains("\n+y\n"), "{text}");
    let checked = kit_verify(&repo.path, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked));
}

#[test]
fn kit_make_refuses_a_commit_with_no_change_id() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    common::commit(
        &repo.path,
        "unstamped subject\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    let err = kit_make(
        &repo.path,
        &format!("{base}..{tip}"),
        &root.path().join("kit"),
        &root.path().join("store"),
        None,
    )
    .unwrap_err();
    match err {
        Error::Kit(text) => {
            assert!(text.contains(&tip), "{text}");
            assert!(text.contains("unstamped subject"), "{text}");
        }
        other => panic!("expected a kit refusal, got {other:?}"),
    }
}

#[test]
fn kit_diff_classifies_rebased_modified_added_and_provenance_attests_files() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "base.txt", "v1\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base1 = common::head(&repo.path);

    let cid1 = kitline_core::mint();
    let cid2 = kitline_core::mint();
    let cid3 = kitline_core::mint();

    // Series A on base1: commit 1 (cid1) + commit 2 (cid2)
    common::write(&repo.path, "a.txt", "one\n");
    common::commit(
        &repo.path,
        &format!("first change\n\nKitline-Change: {cid1}\n"),
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    common::write(&repo.path, "b.txt", "two\n");
    common::commit(
        &repo.path,
        &format!("second change\n\nKitline-Change: {cid2}\n"),
        "2020-01-03T00:00:00+0000",
        "2020-01-03T00:00:00+0000",
    );
    let tip_a = common::head(&repo.path);
    let kit_a = root.path().join("kit-a");
    kitline_core::kit_pack(&repo.path, &format!("{base1}..{tip_a}"), &kit_a).unwrap();

    // Advance base to base2 (unrelated file), then replay cid1 identically, modify cid2, add cid3.
    common::git(&repo.path, &["checkout", "-q", "-b", "v2", &base1], &[]);
    common::write(&repo.path, "upstream.txt", "new upstream\n");
    common::commit(
        &repo.path,
        "upstream advance\n",
        "2020-01-04T00:00:00+0000",
        "2020-01-04T00:00:00+0000",
    );
    let base2 = common::head(&repo.path);

    common::write(&repo.path, "a.txt", "one\n");
    common::commit(
        &repo.path,
        &format!("first change\n\nKitline-Change: {cid1}\n"),
        "2020-01-05T00:00:00+0000",
        "2020-01-05T00:00:00+0000",
    );
    common::write(&repo.path, "b.txt", "two-revised\n");
    common::commit(
        &repo.path,
        &format!("second change\n\nKitline-Change: {cid2}\n"),
        "2020-01-06T00:00:00+0000",
        "2020-01-06T00:00:00+0000",
    );
    common::write(&repo.path, "c.txt", "three\n");
    common::commit(
        &repo.path,
        &format!("third change\n\nKitline-Change: {cid3}\n"),
        "2020-01-07T00:00:00+0000",
        "2020-01-07T00:00:00+0000",
    );
    let tip_b = common::head(&repo.path);
    let kit_b = root.path().join("kit-b");
    kitline_core::kit_pack(&repo.path, &format!("{base2}..{tip_b}"), &kit_b).unwrap();

    let diff = kitline_core::kit_diff(&kit_a, &kit_b).unwrap();
    assert_eq!(diff.relation, kitline_core::SeriesRelation::Diverged);
    assert_eq!(diff.items.len(), 3);
    assert_eq!(
        diff.items[0].status,
        kitline_core::PatchStatus::RebasedIdentical
    );
    assert_eq!(diff.items[1].status, kitline_core::PatchStatus::Modified);
    assert_eq!(diff.items[2].status, kitline_core::PatchStatus::Added);
    let json = diff.render_json();
    assert!(json.contains("\"rebased-identical\""), "{json}");
    assert!(json.contains("\"modified\""), "{json}");
    assert!(json.contains("\"added\""), "{json}");

    let prov = kitline_core::kit_provenance(&kit_b, "https://kitline.test/builder").unwrap();
    assert!(prov.contains("https://in-toto.io/Statement/v1"), "{prov}");
    assert!(prov.contains("https://slsa.dev/provenance/v1"), "{prov}");
    assert!(prov.contains("\"kit.bundle\""), "{prov}");
    assert!(prov.contains(&cid3.to_string()), "{prov}");
}

fn private_names(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let path = ent.path();
            if name.starts_with(".kitline-")
                || name.starts_with("kitline-kit-")
                || (name.starts_with('.') && name.contains(".tmp"))
            {
                out.push(path.display().to_string());
            }
            if path.is_dir() {
                stack.push(path);
            }
        }
    }
    out
}

fn sha256_file(path: &Path) -> String {
    let out = std::process::Command::new("sha256sum")
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn private_temps_are_removed_after_verify() {
    let root = common::Tmp::new();
    let scratch = root.path().join("isolated-tmp");
    std::fs::create_dir_all(&scratch).unwrap();
    common::reexec(
        "private_temps_are_removed_after_verify_inner",
        &[("TMPDIR", scratch.to_str().unwrap())],
    );
    let left = private_names(&scratch);
    assert!(left.is_empty(), "{left:?}");
}

#[test]
#[ignore]
fn private_temps_are_removed_after_verify_inner() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);
    common::write(&repo.path, "f", "a\nb\n");
    commit_with_id(
        &repo.path,
        "first\n",
        "2020-01-02T00:00:00+0000",
        "2020-01-02T00:00:00+0000",
    );
    let tip = common::head(&repo.path);
    let out = root.path().join("kit");
    let store = root.path().join("store");

    let made = kit_make(&repo.path, &format!("{base}..{tip}"), &out, &store, None).unwrap();
    let checked = kit_verify(&repo.path, &out, &store).unwrap();
    assert!(identical(&made.revision, &checked));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in [
            "MSG.txt",
            "manifest.toml",
            "series.mbox",
            "SHA256SUMS",
            "kit.bundle",
        ] {
            let mode = std::fs::metadata(out.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{name}");
        }
    }
    let after_ok = private_names(root.path());
    assert!(after_ok.is_empty(), "{after_ok:?}");
    let after_tmp = private_names(&std::env::temp_dir());
    assert!(after_tmp.is_empty(), "{after_tmp:?}");

    let sums = out.join("SHA256SUMS");
    let original = std::fs::read_to_string(&sums).unwrap();
    std::fs::write(&sums, "00".repeat(32) + "  kit.bundle\n").unwrap();
    assert!(kit_verify(&repo.path, &out, &store).is_err());
    std::fs::write(&sums, &original).unwrap();

    let bundle = out.join("kit.bundle");
    let mut bytes = std::fs::read(&bundle).unwrap();
    let i = bytes.len() / 2;
    bytes[i] ^= 0x01;
    std::fs::write(&bundle, &bytes).unwrap();
    let hex = sha256_file(&bundle);
    let mut lines = String::new();
    for line in original.lines() {
        if let Some((_, name)) = line.split_once("  ") {
            if name == "kit.bundle" {
                lines.push_str(&hex);
                lines.push_str("  kit.bundle\n");
                continue;
            }
        }
        lines.push_str(line);
        lines.push('\n');
    }
    std::fs::write(&sums, lines).unwrap();
    assert!(kit_verify(&repo.path, &out, &store).is_err());
    let after_fail = private_names(root.path());
    assert!(after_fail.is_empty(), "{after_fail:?}");
    let after_fail_tmp = private_names(&std::env::temp_dir());
    assert!(after_fail_tmp.is_empty(), "{after_fail_tmp:?}");
}
