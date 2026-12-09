#[path = "../crates/kitline-core/tests/common/mod.rs"]
mod common;

use std::path::PathBuf;
use std::process::Command;

#[test]
fn renamed_non_ascii_paths_keep_their_patch_ids_in_both_git_modes() {
    const RESULT: &str = "KITLINE_TEST_PATCH_IDS";
    if let Some(output) = std::env::var_os(RESULT) {
        let repo = std::env::current_dir().unwrap();
        let revision = kitline_core::revision(&repo, "HEAD^", "HEAD").unwrap();
        let triage = super::patch_id(&repo, "HEAD^", "HEAD").unwrap().unwrap();
        assert_eq!(triage, "80061edca6dd3f4f0bef37d4ac04611dd0d813e9");
        let head = common::head(&repo);
        let mut cache = super::PatchCache::new();
        super::bulk_patches(&repo, "HEAD^..HEAD", &mut cache).unwrap();
        let bulk = cache.get(&head).cloned().flatten().unwrap();
        assert_eq!(bulk, triage);
        std::fs::write(output, format!("{revision:?}\n{triage}\n{bulk}\n")).unwrap();
        return;
    }

    let tmp = common::Tmp::new();
    let repo = common::repo(tmp.path()).path;
    let date = "2020-01-01T00:00:00+0000";
    common::write(&repo, "before.txt", "surviving line\nsecond\n");
    common::commit(&repo, "base", date, date);
    common::git(&repo, &["mv", "before.txt", "épreuve.txt"], &[]);
    common::commit(&repo, "rename", date, date);

    let home = tmp.path().join("home");
    std::fs::create_dir(&home).unwrap();
    std::fs::write(home.join(".gitconfig"), "[core]\nquotePath = false\n[diff]\nrenames = false\nexternal = /missing-kitline-test-diff\n[color]\ndiff = always\n").unwrap();
    let run = |mode: &str| {
        let output: PathBuf = tmp.path().join(mode);
        let test = std::thread::current();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.name().unwrap()])
            .current_dir(&repo)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("KITLINE_GIT_CONFIG", mode)
            .env(RESULT, &output)
            .status()
            .unwrap();
        assert!(status.success(), "{mode}");
        std::fs::read(output).unwrap()
    };
    assert_eq!(run("hermetic"), run("operator"));
}
