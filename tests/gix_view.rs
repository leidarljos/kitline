//! The gix reads answer as git does: a plan with gix equals the plan with
//! git processes only (KITLINE_GIX=0), and the check mode (KITLINE_GIX_CHECK=1,
//! git asked as well for every gix answer) reports no difference, also in a
//! shallow clone whose boundary commit's parent was later fetched in full.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn tmp() -> PathBuf {
    let n = N.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("kitline-gix-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init(root: &Path, name: &str) -> PathBuf {
    let p = root.join(name);
    fs::create_dir_all(&p).unwrap();
    git(&p, &["init", "-q", "-b", "develop"]);
    git(&p, &["config", "user.email", "rgoswami@ieee.org"]);
    git(&p, &["config", "user.name", "Rohit Goswami"]);
    git(&p, &["config", "commit.gpgsign", "false"]);
    p
}

fn commit(dir: &Path, file: &str, body: &str, msg: &str) {
    fs::write(dir.join(file), body).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", msg]);
}

struct Run {
    report: String,
    script: String,
    stderr: String,
}

fn plan(root: &Path, ws: &str, env: &[(&str, &str)]) -> Run {
    let ws_path = root.join("workspace.toml");
    fs::write(&ws_path, ws).unwrap();
    let report = root.join("out.org");
    let script = root.join("out.sh");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kitline"));
    cmd.arg("--workspace")
        .arg(&ws_path)
        .arg("--report")
        .arg(&report)
        .arg("--script")
        .arg(&script);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    Run {
        report: fs::read_to_string(&report).unwrap_or_default(),
        script: fs::read_to_string(&script).unwrap_or_default(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn same_with_and_without_gix(root: &Path, ws: &str) {
    let with = plan(root, ws, &[]);
    let without = plan(root, ws, &[("KITLINE_GIX", "0")]);
    let check = plan(root, ws, &[("KITLINE_GIX_CHECK", "1")]);
    assert_eq!(with.report, without.report);
    assert_eq!(with.script, without.script);
    assert!(!check.stderr.contains("gix check"), "{}", check.stderr);
    assert_eq!(check.report, without.report);
}

#[test]
fn gix_plan_equals_git_plan() {
    let root = tmp();
    let a = init(&root, "a");
    commit(&a, "x.txt", "base\n", "base");
    git(&a, &["checkout", "-q", "-b", "one"]);
    commit(&a, "x.txt", "one\n", "one");
    commit(
        &a,
        "Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        "manifest",
    );
    git(&a, &["checkout", "-q", "-b", "two", "develop"]);
    commit(&a, "x.txt", "two\n", "two: conflicts with one");
    git(&a, &["checkout", "-q", "-b", "three", "one"]);
    commit(&a, "y.txt", "three\n", "three\n\nDepends-on: one");
    git(&a, &["checkout", "-q", "develop"]);
    let ws = r#"
[repos.a]
path = "a"

[[node]]
id = "one"
repo = "a"
base = "develop"
branch = "one"

[[node]]
id = "two"
repo = "a"
base = "develop"
branch = "two"

[[node]]
id = "three"
repo = "a"
base = "one"
branch = "three"
"#;
    same_with_and_without_gix(&root, ws);
}

#[test]
fn gix_graph_matches_git_in_a_shallow_clone() {
    let root = tmp();
    let up = init(&root, "up");
    commit(&up, "x.txt", "1\n", "c1");
    commit(&up, "x.txt", "2\n", "c2");
    let c2 = git(&up, &["rev-parse", "HEAD"]);
    commit(&up, "x.txt", "3\n", "c3");
    git(&up, &["checkout", "-q", "-b", "side", &c2]);
    commit(&up, "y.txt", "s\n", "side on c2");
    git(&up, &["checkout", "-q", "develop"]);
    let url = format!("file://{}", up.display());
    git(
        &root,
        &[
            "clone", "-q", "--depth", "1", "--branch", "develop", &url, "down",
        ],
    );
    let down = root.join("down");
    // side's history, c2 included, arrives in full after the shallow clone
    git(
        &down,
        &["fetch", "-q", "origin", "side:refs/remotes/origin/side"],
    );
    let ws = r#"
[repos.down]
path = "down"

[[node]]
id = "side"
repo = "down"
base = "origin/develop"
branch = "origin/side"
"#;
    same_with_and_without_gix(&root, ws);
}
