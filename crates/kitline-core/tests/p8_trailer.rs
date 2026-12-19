#[path = "common/mod.rs"]
mod common;

use std::path::Path;

use kitline_core::{
    carry, mint, read, read_commit, read_lenient, stamp, work_id, ChangeId, Error, LandedSha,
    LenientTrailers, ReviewHandle, ReviewedHead, SetId,
};

fn read_at(repo: &Path, spec: &str) -> ChangeId {
    let raw = common::git_out(repo, &["cat-file", "commit", spec]);
    let text = String::from_utf8(raw).unwrap();
    read_commit(&text).unwrap().unwrap()
}

fn commit_at(repo: &Path, message: &str, when: &str) {
    common::commit(repo, message, "2020-01-02T00:00:00+0000", when);
}

#[test]
fn trailer_survives_rewrite_and_header_disagreement_is_refused() {
    let zero = ChangeId::parse(&"z".repeat(32)).unwrap();
    assert_eq!(zero.as_bytes(), &[0u8; 16]);
    let sample = ChangeId::parse("zyxwvutsrqponmlkzyxwvutsrqponmlk").unwrap();
    assert_eq!(&sample.as_bytes()[..8], b"\x01\x23\x45\x67\x89\xab\xcd\xef");
    assert!(ChangeId::parse(&"k".repeat(31)).is_err());
    assert!(ChangeId::parse(&format!("j{}", "k".repeat(31))).is_err());

    let review = ReviewHandle::parse("review/12").unwrap();
    assert_eq!(review.to_string(), "review/12");
    assert!(ReviewHandle::parse("12").is_err());
    let set = SetId::parse("set/3").unwrap();
    assert_eq!(set.to_string(), "set/3");
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let head = ReviewedHead::parse(sha).unwrap();
    let landed = LandedSha::parse(sha).unwrap();
    assert_eq!(head.to_string(), sha);
    assert_eq!(landed.to_string(), sha);
    assert!(ReviewedHead::parse("review/12").is_err());
    assert!(LandedSha::parse(&"z".repeat(32)).is_err());

    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "base.txt", "base\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );
    let base = common::head(&repo.path);

    let id = mint();
    let stamped = stamp("add the change\n", &id).unwrap();
    assert!(stamped.added);
    assert_eq!(stamped.id, id);
    let again = stamp(&stamped.message, &mint()).unwrap();
    assert!(!again.added);
    assert_eq!(again.id, id);
    assert_eq!(again.message, stamped.message);
    assert_eq!(read(&stamped.message).unwrap(), Some(id));

    let w1 = work_id(&id, "repo", "main");
    let w2 = work_id(&id, "repo", "main");
    assert_eq!(w1, w2);
    assert_ne!(w1, work_id(&id, "other", "main"));
    assert_eq!(w1.to_hex().len(), 32);

    common::write(&repo.path, "change.txt", "change\n");
    commit_at(&repo.path, &stamped.message, "2020-01-02T00:00:01+0000");
    let sha_commit = common::head(&repo.path);
    assert_eq!(read_at(&repo.path, "HEAD"), id);

    common::git(
        &repo.path,
        &["commit", "--amend", "--no-edit"],
        &[("GIT_COMMITTER_DATE", "2020-01-03T00:00:00+0000")],
    );
    let sha_amend = common::head(&repo.path);
    assert_ne!(sha_amend, sha_commit);
    assert_eq!(read_at(&repo.path, "HEAD"), id);

    common::git(&repo.path, &["branch", "side", &base], &[]);
    common::git(&repo.path, &["checkout", "-q", "side"], &[]);
    common::write(&repo.path, "other.txt", "other\n");
    common::commit(
        &repo.path,
        "side base\n",
        "2020-01-04T00:00:00+0000",
        "2020-01-04T00:00:00+0000",
    );
    common::git(&repo.path, &["checkout", "-q", "main"], &[]);
    common::git(
        &repo.path,
        &["rebase", "side"],
        &[("GIT_COMMITTER_DATE", "2020-01-05T00:00:00+0000")],
    );
    let sha_rebase = common::head(&repo.path);
    assert_ne!(sha_rebase, sha_amend);
    assert_eq!(read_at(&repo.path, "HEAD"), id);

    common::git(&repo.path, &["checkout", "-q", "-B", "pick", &base], &[]);
    common::git(
        &repo.path,
        &["cherry-pick", &sha_rebase],
        &[("GIT_COMMITTER_DATE", "2020-01-06T00:00:00+0000")],
    );
    let sha_pick = common::head(&repo.path);
    assert_ne!(sha_pick, sha_rebase);
    assert_eq!(read_at(&repo.path, "HEAD"), id);

    let patch = root.path().join("one.patch");
    let bytes = common::git_out(&repo.path, &["format-patch", "-1", "--stdout", "HEAD"]);
    std::fs::write(&patch, &bytes).unwrap();
    common::git(&repo.path, &["checkout", "-q", "-B", "ammed", &base], &[]);
    common::git(
        &repo.path,
        &["am", patch.to_str().unwrap()],
        &[("GIT_COMMITTER_DATE", "2020-01-07T00:00:00+0000")],
    );
    let sha_am = common::head(&repo.path);
    assert_ne!(sha_am, sha_pick);
    assert_eq!(read_at(&repo.path, "HEAD"), id);

    let bare = root.path().join("bare.git");
    common::git_here(&["init", "--bare", "-q", "-b", "main", bare.to_str().unwrap()]);
    common::git(
        &repo.path,
        &["push", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
        &[],
    );
    let fetched = root.path().join("fetched");
    common::git_here(&[
        "clone",
        "-q",
        bare.to_str().unwrap(),
        fetched.to_str().unwrap(),
    ]);
    let fetched_before = common::git(&fetched, &["rev-parse", "HEAD"], &[]);
    assert_eq!(fetched_before, sha_am);

    common::git(
        &repo.path,
        &["commit", "--amend", "--no-edit"],
        &[("GIT_COMMITTER_DATE", "2020-01-08T00:00:00+0000")],
    );
    let sha_force = common::head(&repo.path);
    assert_ne!(sha_force, sha_am);
    assert_eq!(read_at(&repo.path, "HEAD"), id);
    common::git(
        &repo.path,
        &[
            "push",
            "--force",
            bare.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
        &[],
    );
    common::git(&fetched, &["fetch", "-q", "origin"], &[]);
    let sha_fetch = common::git(&fetched, &["rev-parse", "origin/main"], &[]);
    assert_eq!(sha_fetch, sha_force);
    assert_ne!(sha_fetch, fetched_before);
    assert_eq!(read_at(&fetched, "origin/main"), id);

    let other = mint();
    let tree = common::git(&repo.path, &["rev-parse", "HEAD^{tree}"], &[]);
    let parent = common::git(&repo.path, &["rev-parse", "HEAD^"], &[]);
    let raw = format!(
        "tree {tree}\nparent {parent}\nauthor Kit Tester <kit@example.com> 0 +0000\ncommitter Kit Tester <kit@example.com> 0 +0000\nchange-id {other}\n\n{msg}",
        msg = stamped.message
    );
    match read_commit(&raw) {
        Err(Error::Disagree { header, trailer }) => {
            assert_eq!(header, other.to_string());
            assert_eq!(trailer, id.to_string());
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let agreed = format!(
        "tree {tree}\nparent {parent}\nauthor Kit Tester <kit@example.com> 0 +0000\ncommitter Kit Tester <kit@example.com> 0 +0000\nchange-id {id}\n\n{msg}",
        msg = stamped.message
    );
    assert_eq!(read_commit(&agreed).unwrap(), Some(id));
    let header_only = format!(
        "tree {tree}\nparent {parent}\nauthor Kit Tester <kit@example.com> 0 +0000\ncommitter Kit Tester <kit@example.com> 0 +0000\nchange-id {id}\n\nadd the change\n"
    );
    assert_eq!(read_commit(&header_only).unwrap(), Some(id));

    common::write(&repo.path, "follow.txt", "follow\n");
    commit_at(&repo.path, "follow up fix\n", "2020-01-09T00:00:00+0000");
    common::git(
        &repo.path,
        &["-c", "core.hooksPath=/dev/null", "rebase", "-i", "HEAD~2"],
        &[
            ("GIT_SEQUENCE_EDITOR", "sed -i -e 2s/^pick/squash/"),
            ("GIT_EDITOR", "true"),
            ("GIT_COMMITTER_DATE", "2020-01-10T00:00:00+0000"),
        ],
    );
    assert_eq!(read_at(&repo.path, "HEAD"), id);

    let old =
        String::from_utf8(common::git_out(&repo.path, &["cat-file", "commit", "HEAD"])).unwrap();
    common::git(
        &repo.path,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--amend",
            "-m",
            "replaced subject",
        ],
        &[("GIT_COMMITTER_DATE", "2020-01-11T00:00:00+0000")],
    );
    let carried = carry(&old, "replaced subject").unwrap();
    let msg = root.path().join("carried.txt");
    std::fs::write(&msg, &carried).unwrap();
    common::git(
        &repo.path,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--amend",
            "-F",
            msg.to_str().unwrap(),
        ],
        &[("GIT_COMMITTER_DATE", "2020-01-12T00:00:00+0000")],
    );
    assert_eq!(read_at(&repo.path, "HEAD"), id);
}

#[test]
fn stamp_keeps_minted_id_when_git_env_is_inherited() {
    let root = common::Tmp::new();
    let poison = root.path().join("poison");
    std::fs::create_dir_all(&poison).unwrap();
    common::git_here(&["init", "-q", "-b", "main", poison.to_str().unwrap()]);
    let z = "z".repeat(32);
    common::git(
        &poison,
        &[
            "config",
            "trailer.Kitline-Change.command",
            &format!("printf %s {z}"),
        ],
        &[],
    );
    let git_dir = poison.join(".git");
    common::reexec(
        "stamp_reads_back_under_poisoned_git_env",
        &[("GIT_DIR", git_dir.to_str().unwrap())],
    );
    common::reexec(
        "stamp_reads_back_under_poisoned_git_env",
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "trailer.Kitline-Change.command"),
            ("GIT_CONFIG_VALUE_0", &format!("printf %s {z}")),
        ],
    );
}

#[test]
#[ignore]
fn stamp_reads_back_under_poisoned_git_env() {
    let id = mint();
    let stamped = stamp("add the change\n", &id).unwrap();
    assert_eq!(stamped.id, id);
    assert_eq!(read(&stamped.message).unwrap(), Some(id));
    assert!(!stamped.message.contains(&"z".repeat(32)));
}

#[test]
fn stamp_keeps_divider_bytes_and_parse_lists_the_trailer() {
    let id = mint();
    let message = "subject\n\nReviewed-by: A <a@b.c>\n---\ndiff\n\n";
    let stamped = stamp(message, &id).unwrap();
    assert_eq!(stamped.id, id);
    assert_eq!(read(&stamped.message).unwrap(), Some(id));
    let line = format!("Kitline-Change: {id}\n");
    assert_eq!(stamped.message.replacen(&line, "", 1), message);

    let mut cmd = std::process::Command::new("git");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .args([
            "--no-pager",
            "-c",
            "trailer.separators=:",
            "interpret-trailers",
            "--parse",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), stamped.message.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed = String::from_utf8(out.stdout).unwrap();
    assert!(parsed
        .lines()
        .any(|item| item == format!("Kitline-Change: {id}")));
}

#[test]
fn stamp_without_final_lf_is_read_back_from_the_commit() {
    let root = common::Tmp::new();
    let repo = common::repo(root.path());
    common::write(&repo.path, "f", "a\n");
    common::commit(
        &repo.path,
        "base\n",
        "2020-01-01T00:00:00+0000",
        "2020-01-01T00:00:00+0000",
    );

    let id = mint();
    let stamped = stamp("subject\n\nbody", &id).unwrap();
    assert!(stamped.added);
    assert_eq!(stamped.id, id);
    assert_eq!(read(&stamped.message).unwrap(), Some(id));

    let msg = root.path().join("MSG");
    std::fs::write(&msg, &stamped.message).unwrap();
    common::write(&repo.path, "f", "b\n");
    common::git(&repo.path, &["add", "-A"], &[]);
    common::git(
        &repo.path,
        &["commit", "-F", msg.to_str().unwrap()],
        &[
            ("GIT_AUTHOR_DATE", "2020-01-02T00:00:00+0000"),
            ("GIT_COMMITTER_DATE", "2020-01-02T00:00:00+0000"),
        ],
    );
    assert_eq!(read_at(&repo.path, "HEAD"), id);
}

#[test]
fn read_lenient_collects_valid_ids_and_reports_legacy_values_without_aborting() {
    let id1 = mint();
    let id2 = mint();

    let slug = "fix(divacancy): move pair centre\n\nKitline-Change: divacancy-centre-hop\n";
    assert!(read(slug).is_err());
    assert_eq!(
        read_lenient(slug).unwrap(),
        LenientTrailers {
            ids: Vec::new(),
            invalid: vec!["divacancy-centre-hop".to_string()],
        }
    );

    let bad_hex = "docs: note potentials\n\nKitline-Change: rewwkjvovhoffwnzthsghxcmnemvtqoq\n";
    assert!(read(bad_hex).is_err());
    assert_eq!(
        read_lenient(bad_hex).unwrap(),
        LenientTrailers {
            ids: Vec::new(),
            invalid: vec!["rewwkjvovhoffwnzthsghxcmnemvtqoq".to_string()],
        }
    );

    let squashed = format!(
        "feat: combined PR (#42)\n\n* first change\n\nKitline-Change: {id1}\nSigned-off-by: Alice <a@b.c>\n\n* second change\n\nKitline-Change: {id2}\n"
    );
    assert_eq!(
        read_lenient(&squashed).unwrap(),
        LenientTrailers {
            ids: vec![id1, id2],
            invalid: Vec::new(),
        }
    );

    let disagree = format!("feat: combined\n\nKitline-Change: {id1}\nKitline-Change: {id2}\n");
    assert!(matches!(read(&disagree), Err(Error::Disagree { .. })));
    assert_eq!(
        read_lenient(&disagree).unwrap(),
        LenientTrailers {
            ids: vec![id1, id2],
            invalid: Vec::new(),
        }
    );

    let mixed = format!(
        "feat: mixed squash\n\nlegacy\n\nKitline-Change: legacy-slug\n\nnew\n\nKitline-Change: {id1}\n"
    );
    assert_eq!(
        read_lenient(&mixed).unwrap(),
        LenientTrailers {
            ids: vec![id1],
            invalid: vec!["legacy-slug".to_string()],
        }
    );

    let prose_and_divider = format!(
        "docs: mention Kitline-Change: not-a-trailer in body\n\n  Kitline-Change: indented-quote\n\nKitline-Change: {id1}\n---\ndiff --git a/f b/f\n+Kitline-Change: diff-line\n"
    );
    assert_eq!(
        read_lenient(&prose_and_divider).unwrap(),
        LenientTrailers {
            ids: vec![id1],
            invalid: Vec::new(),
        }
    );
}

#[test]
fn read_keeps_a_trailer_above_signed_off_and_refuses_distinct_ids() {
    let id1 = mint();
    let id2 = mint();
    let buried = format!(
        "feat: one\n\nKitline-Change: {id1}\nSigned-off-by: Alice <a@b.c>\n\nnotes after\n"
    );
    assert_eq!(read(&buried).unwrap(), Some(id1));

    let repeated = format!("feat: twice\n\nKitline-Change: {id1}\nKitline-Change: {id1}\n");
    assert_eq!(read(&repeated).unwrap(), Some(id1));

    let squashed = format!(
        "feat: combined\n\n* first\n\nKitline-Change: {id1}\nSigned-off-by: Alice <a@b.c>\n\n* second\n\nKitline-Change: {id2}\n"
    );
    assert!(matches!(read(&squashed), Err(Error::Disagree { .. })));

    let block = format!("feat: block\n\nKitline-Change: {id1}\nKitline-Change: {id2}\n\nnext\n");
    assert!(matches!(read(&block), Err(Error::Disagree { .. })));
}
