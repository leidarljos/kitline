use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

struct Out {
    code: i32,
    report: String,
    script: String,
    script_path: PathBuf,
}

fn tmp() -> PathBuf {
    let n = N.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("kitline-{}-{n}", std::process::id()));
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
    git(&p, &["commit", "--allow-empty", "-qm", "root"]);
    p
}

fn rev(dir: &Path, spec: &str) -> String {
    git(dir, &["rev-parse", spec])
}

fn write_file(dir: &Path, rel: &str, body: &str) {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, body).unwrap();
}

fn commit_all(dir: &Path, msg: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", msg]);
}

fn branch_new(dir: &Path, name: &str) {
    git(dir, &["checkout", "-q", "-b", name]);
}

fn ahead(dir: &Path) {
    git(dir, &["commit", "--allow-empty", "-qm", "ahead"]);
}

fn checkout(dir: &Path, name: &str) {
    git(dir, &["checkout", "-q", name]);
}

fn grow(dir: &Path, n: u32, msg: &str) {
    let mut parent = rev(dir, "HEAD");
    let tree = rev(dir, "HEAD^{tree}");
    for i in 0..n {
        let m = format!("{msg}-{i}");
        parent = git(dir, &["commit-tree", &tree, "-p", &parent, "-m", &m]);
    }
    git(dir, &["update-ref", "HEAD", &parent]);
}

fn same_tree(dir: &Path) -> (String, String) {
    let new = rev(dir, "HEAD");
    let tree = rev(dir, "HEAD^{tree}");
    let parent = rev(dir, "HEAD^");
    let old = git(dir, &["commit-tree", &tree, "-p", &parent, "-m", "old"]);
    (old, new)
}

fn bundle_on_tip(dir: &Path, out: &Path) -> String {
    let tip = rev(dir, "HEAD");
    let tree = rev(dir, "HEAD^{tree}");
    let extra = git(dir, &["commit-tree", &tree, "-p", &tip, "-m", "extra"]);
    git(dir, &["update-ref", "refs/tmp/extra", &extra]);
    git(
        dir,
        &[
            "bundle",
            "create",
            &out.to_string_lossy(),
            "refs/tmp/extra",
            &format!("^{tip}"),
        ],
    );
    tip
}

fn plan(root: &Path, ws: &str, extra: &[&str]) -> Out {
    let ws_path = root.join("workspace.toml");
    fs::write(&ws_path, ws).unwrap();
    let report = root.join("out.org");
    let script = root.join("out.sh");
    let bin = env!("CARGO_BIN_EXE_kitline");
    let status = Command::new(bin)
        .arg("--workspace")
        .arg(&ws_path)
        .arg("--report")
        .arg(&report)
        .arg("--script")
        .arg(&script)
        .args(extra)
        .status()
        .unwrap();
    Out {
        code: status.code().unwrap_or(1),
        report: fs::read_to_string(&report).unwrap_or_default(),
        script: fs::read_to_string(&script).unwrap_or_default(),
        script_path: script,
    }
}

fn has(text: &str, needle: &str) {
    assert!(text.contains(needle), "missing {needle}\n{text}");
}

fn not_has(text: &str, needle: &str) {
    assert!(!text.contains(needle), "unexpected {needle}\n{text}");
}

fn cargo_pkg(name: &str, deps: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n{deps}")
}

#[test]
fn step_01_kit_lease_tree() {
    let root = tmp();
    let ttech = init(&root, "ttech");
    branch_new(&ttech, "land");
    git(&ttech, &["commit", "--allow-empty", "-qm", "land"]);
    let bundle = root.join("ttech.bundle");
    let tip = bundle_on_tip(&ttech, &bundle);

    let ridley = init(&root, "ridley");
    write_file(&ridley, "src/lib.rs", "pub fn core() {}\n");
    commit_all(&ridley, "core");
    let (old, new) = same_tree(&ridley);
    branch_new(&ridley, "main");

    let desk = init(&root, "desktop");
    write_file(
        &desk,
        "Cargo.toml",
        &cargo_pkg(
            "desktop",
            &format!("[dependencies]\nridley-core = {{ git = \"https://github.com/ttech/ridley\", rev = \"{old}\" }}\n"),
        ),
    );
    commit_all(&desk, "pin");
    branch_new(&desk, "desk");
    ahead(&desk);

    let bad = init(&root, "badtree");
    write_file(&bad, "f.txt", "hello\n");
    commit_all(&bad, "f");
    branch_new(&bad, "land");
    let actual = rev(&bad, "HEAD^{tree}");
    let bad_bundle = root.join("bad.bundle");
    bundle_on_tip(&bad, &bad_bundle);
    let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    let ws = format!(
        r#"
ci = "cargo test"

[[node]]
id = "ttech-land"
repo = "ttech"
path = "ttech"
base = "develop"
branch = "land"
lease_matches = "head"
source = "bundle"
bundle = "ttech.bundle"
open_pr = false

[[node]]
id = "ridley"
repo = "ridley"
path = "ridley"
base = "develop"
branch = "main"

[[node]]
id = "desktop"
repo = "desktop"
path = "desktop"
base = "develop"
branch = "desk"

[[node]]
id = "bad-tree"
repo = "badtree"
path = "badtree"
base = "develop"
branch = "land"
lease_matches = "head"
source = "bundle"
bundle = "bad.bundle"
tree = "{empty}"
"#
    );
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.script, "refs/heads/land'");
    not_has(&out.script, "--force");
    not_has(&out.script, "--no-verify");
    not_has(&out.script, "gh pr create");
    has(&out.script, &new);
    has(&out.report, &tip);
    has(&out.report, "edge: ridley -> desktop cargo");
    assert_eq!(
        out.report.matches("edge: ridley -> desktop cargo").count(),
        1
    );
    has(&out.report, &actual);
    has(&out.report, empty);
    has(&out.report, "refused:");
    has(&out.report, "bad-tree");

    let other = init(&root, "other");
    write_file(&other, "z", "z\n");
    commit_all(&other, "z");
    let missing = rev(&other, "HEAD");
    write_file(&other, "z", "zz\n");
    commit_all(&other, "zz");
    let bad_b = root.join("missing.bundle");
    git(
        &other,
        &[
            "bundle",
            "create",
            &bad_b.to_string_lossy(),
            "HEAD",
            &format!("^{missing}"),
        ],
    );
    let miss = plan(
        &root,
        r#"
[[node]]
id = "anneal-179"
repo = "ttech"
path = "ttech"
base = "develop"
branch = "land"
lease_matches = "head"
source = "bundle"
bundle = "missing.bundle"
"#,
        &[],
    );
    assert_eq!(miss.code, 1, "{}", miss.report);
    has(&miss.report, &missing);
    assert!(!miss.script_path.exists());

    let open = plan(
        &root,
        r#"
[[node]]
id = "ttech-pr"
repo = "ttech"
path = "ttech"
base = "develop"
branch = "land"
lease_matches = "head"
source = "bundle"
bundle = "ttech.bundle"
open_pr = true
"#,
        &[],
    );
    assert_eq!(open.code, 0, "{}", open.report);
    let list = open.script.find("gh pr list").unwrap();
    let create = open.script.find("gh pr create").unwrap();
    assert!(list < create);
    not_has(&open.script, "gh pr merge");
}

#[test]
fn step_02_stale_base_supersede() {
    let root = tmp();
    let eb = init(&root, "eb-local");
    branch_new(&eb, "fix/dev-locked-rpath-wrappers");
    grow(&eb, 3, "ahead");
    checkout(&eb, "develop");
    grow(&eb, 220, "behind");

    let cp = init(&root, "cpmdc");
    let tree = rev(&cp, "HEAD^{tree}");
    let orphan = git(&cp, &["commit-tree", &tree, "-m", "orphan"]);
    branch_new(&cp, "fix/mdi");

    let stack = init(&root, "stack");
    branch_new(&stack, "A");
    git(&stack, &["commit", "--allow-empty", "-qm", "A"]);
    branch_new(&stack, "B");
    git(&stack, &["commit", "--allow-empty", "-qm", "B"]);
    branch_new(&stack, "C");
    git(&stack, &["commit", "--allow-empty", "-qm", "C"]);

    let amsel = init(&root, "amsel");
    write_file(
        &amsel,
        "amsel-core/Cargo.toml",
        "[package]\nname = \"amsel-core\"\nversion = \"0.1.0\"\ntoken = \"base\"\n",
    );
    commit_all(&amsel, "base");
    branch_new(&amsel, "tica");
    write_file(
        &amsel,
        "amsel-core/Cargo.toml",
        "[package]\nname = \"amsel-core\"\nversion = \"0.1.0\"\ntoken = \"tica\"\n",
    );
    commit_all(&amsel, "tica");
    checkout(&amsel, "develop");
    branch_new(&amsel, "feat-70");
    write_file(
        &amsel,
        "amsel-core/Cargo.toml",
        "[package]\nname = \"amsel-core\"\nversion = \"0.1.0\"\ntoken = \"pr70\"\n",
    );
    commit_all(&amsel, "pr70");
    checkout(&amsel, "develop");
    branch_new(&amsel, "old-66");
    git(&amsel, &["commit", "--allow-empty", "-qm", "old"]);

    let anneal = init(&root, "anneal");
    branch_new(&anneal, "r251");
    git(&anneal, &["commit", "--allow-empty", "-qm", "251"]);
    checkout(&anneal, "develop");
    branch_new(&anneal, "r248");
    git(&anneal, &["commit", "--allow-empty", "-qm", "248"]);

    let rgpot = init(&root, "rgpot");
    branch_new(&rgpot, "open-505");
    git(&rgpot, &["commit", "--allow-empty", "-qm", "505"]);
    branch_new(&rgpot, "feat/md-session-nblib-r3");
    git(&rgpot, &["commit", "--allow-empty", "-qm", "r3"]);

    let ws = format!(
        r#"
ci = "cargo clippy --all-targets --all-features"

[[node]]
id = "eb-local-346"
repo = "eb-local"
path = "eb-local"
base = "develop"
branch = "fix/dev-locked-rpath-wrappers"
pr = 346
base_pr = 345
base_pr_state = "closed"

[[node]]
id = "cpmdc-191"
repo = "cpmdc"
path = "cpmdc"
base = "develop"
branch = "fix/mdi"
base_commit = "{orphan}"

[[node]]
id = "stack-a"
repo = "stack"
path = "stack"
base = "develop"
branch = "A"
pr = 405
pr_state = "open"

[[node]]
id = "stack-b"
repo = "stack"
path = "stack"
base = "A"
branch = "B"
pr_state = "open"
base_pr = 1
base_pr_state = "closed"

[[node]]
id = "stack-c"
repo = "stack"
path = "stack"
base = "B"
branch = "C"

[[node]]
id = "amsel-70"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "feat-70"
pr = 70
supersedes = "amsel-66"

[[node]]
id = "amsel-66"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "old-66"
pr = 66

[[node]]
id = "amsel-tica"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "tica"

[[node]]
id = "anneal-251"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "r251"
pr = 251
supersedes = "anneal-248"

[[node]]
id = "anneal-248"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "r248"
pr = 248

[[node]]
id = "rgpot-505"
repo = "rgpot"
path = "rgpot"
base = "develop"
branch = "open-505"
pr = 505
pr_state = "open"
merge = "merge"

[[node]]
id = "rgpot-r3"
repo = "rgpot"
path = "rgpot"
base = "open-505"
branch = "feat/md-session-nblib-r3"
"#
    );
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "ahead: 3");
    has(&out.report, "behind: 220");
    has(&out.report, "base pr state: closed");
    has(&out.report, "not an ancestor");
    has(&out.report, "edge: stack-a -> stack-b ancestry");
    has(&out.report, "edge: stack-b -> stack-c ancestry");
    not_has(&out.report, "edge: stack-a -> stack-c ancestry");
    not_has(&out.report, "base pull request 1 is closed");
    has(&out.report, "amsel-core/Cargo.toml");
    has(&out.report, "superseded-by: amsel-70");
    has(&out.report, "supersedes: amsel-66");
    has(&out.report, "superseded-by: anneal-251");
    has(&out.report, "supersedes: anneal-248");
    has(&out.report, "merge: merge");
    has(
        &out.report,
        "open-505 because stacked pull request rgpot-r3 still bases on it",
    );
    has(&out.report, "cargo clippy --all-targets --all-features");
    has(&out.script, "refs/heads/feat-70'");
    has(&out.script, "refs/heads/tica'");
    not_has(&out.script, "fix/dev-locked-rpath-wrappers");
    not_has(&out.script, "refs/heads/old-66'");
    not_has(&out.script, "refs/heads/r248'");
    not_has(&out.script, "gh pr close");
    not_has(&out.script, "--delete");
    not_has(&out.script, "branch -d");
    not_has(&out.script, "branch -D");
}

#[test]
fn step_03_zig_and_cargo_pins() {
    let root = tmp();
    let zig = init(&root, "zig-common");
    write_file(&zig, "src/root.zig", "pub const x = 1;\n");
    commit_all(&zig, "lib");
    let bare = rev(&zig, "HEAD");
    git(&zig, &["tag", "v0.9.0"]);
    let dev_sha = bare.clone();
    branch_new(&zig, "main");
    write_file(&zig, "src/root.zig", "pub const x = 2;\n");
    commit_all(&zig, "mainline");
    let main_sha = rev(&zig, "HEAD");
    checkout(&zig, "develop");

    let cons = init(&root, "eb-staged");
    let hash = "1220deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    let zon = |bare_sha: &str| {
        format!(
            r#"
.{{
    .name = .eb_staged,
    .version = "0.1.0",
    .dependencies = .{{
        .tagged = .{{ .url = "git+https://github.com/eessi/zig-common?ref=v0.9.0", .hash = "{hash}", }},
        .on_main = .{{ .url = "git+https://github.com/eessi/zig-common?ref=main#{main_sha}", .hash = "{hash}", }},
        .on_develop = .{{ .url = "git+https://github.com/eessi/zig-common?ref=develop#{dev_sha}", .hash = "{hash}", }},
        .bare = .{{ .url = "git+https://github.com/eessi/zig-common#{bare_sha}", .hash = "{hash}", }},
        .zig_common = .{{ .url = "git+https://github.com/eessi/zig-common?ref=v0.10.0", .hash = "{hash}", }},
    }},
}}
"#
        )
    };
    write_file(&cons, "build.zig.zon", &zon(&dev_sha));
    commit_all(&cons, "develop zon");
    branch_new(&cons, "main");
    write_file(&cons, "build.zig.zon", &zon(&main_sha));
    commit_all(&cons, "main zon");
    checkout(&cons, "develop");
    branch_new(&cons, "bump");
    ahead(&cons);

    let ws = r#"
[[node]]
id = "zig-v010"
kind = "gate"
gate = "tag"
repo = "zig-common"
path = "zig-common"
tag = "v0.10.0"

[[node]]
id = "eb-staged"
repo = "eb-staged"
path = "eb-staged"
base = "develop"
branch = "bump"
"#;
    let pending = plan(&root, ws, &[]);
    assert_eq!(pending.code, 0, "{}", pending.report);
    has(&pending.report, "spec: tag v0.9.0");
    has(&pending.report, "spec: branch main");
    has(&pending.report, "spec: branch develop");
    has(&pending.report, &format!("spec: commit {bare}"));
    has(&pending.report, &format!("develop pin: {dev_sha}"));
    has(&pending.report, &format!("main pin: {main_sha}"));
    has(&pending.script, "v0.10.0 is not present");
    not_has(&pending.script, "zig fetch");

    git(&zig, &["tag", "v0.10.0"]);
    let ready = plan(&root, ws, &[]);
    assert_eq!(ready.code, 0, "{}", ready.report);
    has(&ready.script, "zig fetch --save='zig_common'");
    not_has(&ready.script, hash);
    not_has(&ready.script, "is not present");

    let root = tmp();
    let ridley = init(&root, "ridley");
    write_file(&ridley, "src/lib.rs", "pub fn core() {}\n");
    commit_all(&ridley, "core");
    let (old, new) = same_tree(&ridley);
    branch_new(&ridley, "main");
    write_file(&ridley, "src/lib.rs", "pub fn fix() {}\n");
    commit_all(&ridley, "fix");
    let fix = rev(&ridley, "HEAD");
    git(&ridley, &["update-ref", "refs/heads/develop", &new]);
    git(&ridley, &["update-ref", "refs/heads/main", &new]);
    checkout(&ridley, "develop");

    let desk = init(&root, "desktop");
    write_file(
        &desk,
        "Cargo.toml",
        &cargo_pkg(
            "desktop",
            &format!("[dependencies]\nridley-core = {{ git = \"https://github.com/ttech/ridley\", rev = \"{old}\" }}\n"),
        ),
    );
    write_file(&desk, "Cargo.lock", &format!("ridley-core {old}\n"));
    write_file(&desk, "ridley-core.rev", &format!("{old}\n"));
    commit_all(&desk, "pin");
    branch_new(&desk, "desk");
    ahead(&desk);

    let bad = init(&root, "badcomp");
    write_file(
        &bad,
        "Cargo.toml",
        &cargo_pkg(
            "badcomp",
            &format!("[dependencies]\nridley-core = {{ git = \"https://github.com/ttech/ridley\", rev = \"{old}\" }}\n"),
        ),
    );
    write_file(
        &bad,
        "ridley-core.rev",
        "ffffffffffffffffffffffffffffffffffffffff\n",
    );
    commit_all(&bad, "bad");
    branch_new(&bad, "bad");
    ahead(&bad);

    let missing_sha = "0123456789abcdef0123456789abcdef01234567";
    let miss = init(&root, "missing");
    write_file(
        &miss,
        "Cargo.toml",
        &cargo_pkg(
            "missing",
            &format!("[dependencies]\nridley-core = {{ git = \"https://github.com/ttech/ridley\", rev = \"{missing_sha}\" }}\n"),
        ),
    );
    commit_all(&miss, "miss");
    branch_new(&miss, "missing");
    ahead(&miss);

    let fixc = init(&root, "fixpin");
    write_file(
        &fixc,
        "Cargo.toml",
        &cargo_pkg(
            "fixpin",
            &format!("[dependencies]\nridley-core = {{ git = \"https://github.com/ttech/ridley\", rev = \"{fix}\" }}\n"),
        ),
    );
    commit_all(&fixc, "fix");
    branch_new(&fixc, "fixpin");
    ahead(&fixc);

    let wsrepo = init(&root, "ws");
    write_file(
        &wsrepo,
        "Cargo.toml",
        &format!(
            "[workspace]\nmembers = [\"crates/extra\"]\n\n[patch.crates-io]\nlinkcell = {{ git = \"https://github.com/ttech/ridley\", rev = \"{old}\" }}\n"
        ),
    );
    write_file(
        &wsrepo,
        "crates/extra/Cargo.toml",
        &format!(
            "[package]\nname = \"extra\"\nversion = \"0.1.0\"\n\n[patch.crates-io]\nother = {{ git = \"https://github.com/ttech/ridley\", rev = \"{old}\" }}\n"
        ),
    );
    commit_all(&wsrepo, "ws");

    let ws = format!(
        r#"
fix_sha = ["{fix}"]

[[node]]
id = "ridley"
repo = "ridley"
path = "ridley"
base = "develop"
branch = "main"

[[node]]
id = "desktop"
repo = "desktop"
path = "desktop"
base = "develop"
branch = "desk"
companions = ["ridley-core.rev"]

[[node]]
id = "badcomp"
repo = "badcomp"
path = "badcomp"
base = "develop"
branch = "bad"
companions = ["ridley-core.rev"]

[[node]]
id = "missing"
repo = "missing"
path = "missing"
base = "develop"
branch = "missing"

[[node]]
id = "fixpin"
repo = "fixpin"
path = "fixpin"
base = "develop"
branch = "fixpin"

[[node]]
id = "ws"
repo = "ws"
path = "ws"
base = "develop"
branch = "develop"
"#
    );
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.script, "cargo update --workspace\n");
    has(&out.script, &new);
    let add = out
        .script
        .lines()
        .find(|l| {
            l.contains("Cargo.toml") && l.contains("Cargo.lock") && l.contains("ridley-core.rev")
        })
        .unwrap_or("");
    assert!(!add.is_empty(), "{}", out.script);
    has(&out.report, "ignored: crates/extra/Cargo.toml");
    has(&out.report, "rewrite: Cargo.toml");
    not_has(&out.script, "crates/extra/Cargo.toml");
    has(&out.report, "companions disagree");
    has(&out.report, "pin sha absent");
    has(&out.report, "fix sha");
    not_has(&out.script, "refs/heads/bad'");
    not_has(&out.script, "refs/heads/missing'");
    not_has(&out.script, "refs/heads/fixpin'");
}

#[test]
fn step_04_meson() {
    let root = tmp();
    let link = init(&root, "linkcell");
    write_file(&link, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&link, "lib");
    let (old, new) = same_tree(&link);
    branch_new(&link, "main");
    let seams = init(&root, "seams");
    write_file(
        &seams,
        "subprojects/linkcell.wrap",
        &format!(
            "[wrap-git]\nurl = https://github.com/lode-org/linkcell.git\nrevision = {old}\ndepth = 1\n"
        ),
    );
    write_file(
        &seams,
        "subprojects/eigen.wrap",
        "[wrap-git]\nurl = https://github.com/eigen/eigen.git\nrevision = v3.4.0\n",
    );
    commit_all(&seams, "wraps");
    branch_new(&seams, "bump");
    ahead(&seams);
    let ws = r#"
[[node]]
id = "linkcell"
repo = "linkcell"
path = "linkcell"
base = "develop"
branch = "main"

[[node]]
id = "seams"
repo = "seams"
path = "seams"
base = "develop"
branch = "bump"
"#;
    let out = plan(&root, ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "depth = 1");
    has(&out.report, &new);
    has(&out.script, &format!("revision = {new}"));
    has(&out.script, "# depth = '1'");
    let on_disk = fs::read_to_string(seams.join("subprojects/linkcell.wrap")).unwrap();
    has(&on_disk, "depth = 1");
    assert!(!out
        .report
        .lines()
        .any(|l| l.starts_with("edge:") && l.contains("eigen")));

    let root = tmp();
    let up = init(&root, "potentials-schema");
    write_file(&up, "README", "schema\n");
    commit_all(&up, "schema");
    let cons = init(&root, "cpmdc");
    let hash = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let wrap = format!(
        "[wrap-file]\nsource_url = https://github.com/lode-org/potentials-schema\nsource_hash = {hash}\n"
    );
    write_file(&cons, "subprojects/potentials.wrap", &wrap);
    commit_all(&cons, "wrap");
    branch_new(&cons, "bump");
    ahead(&cons);
    let before = fs::read(cons.join("subprojects/potentials.wrap")).unwrap();
    let stub = root.join("hash-stub");
    fs::write(&stub, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = fs::metadata(&stub).unwrap().permissions();
        p.set_mode(0o755);
        fs::set_permissions(&stub, p).unwrap();
    }
    let with = plan(
        &root,
        &format!(
            "hash_command = \"{}\"\n\n[[node]]\nid = \"potentials-schema\"\nrepo = \"potentials-schema\"\npath = \"potentials-schema\"\nbase = \"develop\"\nbranch = \"develop\"\n\n[[node]]\nid = \"cpmdc\"\nrepo = \"cpmdc\"\npath = \"cpmdc\"\nbase = \"develop\"\nbranch = \"bump\"\n",
            stub.display()
        ),
        &[],
    );
    assert_eq!(with.code, 0, "{}", with.report);
    has(&with.script, "hash-stub");
    not_has(&with.script, hash);

    let without = plan(
        &root,
        r#"
[[node]]
id = "potentials-schema"
repo = "potentials-schema"
path = "potentials-schema"
base = "develop"
branch = "develop"

[[node]]
id = "cpmdc"
repo = "cpmdc"
path = "cpmdc"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(without.code, 0, "{}", without.report);
    has(&without.report, "hash command is absent");
    assert_eq!(
        fs::read(cons.join("subprojects/potentials.wrap")).unwrap(),
        before
    );

    let root = tmp();
    let link = init(&root, "linkcell");
    branch_new(&link, "fix/exception-typeinfo-r3");
    write_file(&link, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&link, "a");
    let old = rev(&link, "HEAD");
    write_file(&link, "src/lib.rs", "pub fn b() {}\n");
    commit_all(&link, "b");
    let seams = init(&root, "seams");
    write_file(
        &seams,
        "subprojects/linkcell.wrap",
        &format!(
            "[wrap-git]\nurl = https://github.com/lode-org/linkcell.git\nrevision = {old}\ndepth = 1\ndiff_files = linkcell-exception-typeinfo.patch\n"
        ),
    );
    write_file(
        &seams,
        "conda/recipe.sh",
        "patch -p1 < linkcell-exception-typeinfo.patch\n",
    );
    commit_all(&seams, "wrap");
    branch_new(&seams, "bump");
    ahead(&seams);
    let open = plan(
        &root,
        r#"
[[node]]
id = "linkcell"
repo = "linkcell"
path = "linkcell"
base = "develop"
branch = "fix/exception-typeinfo-r3"

[[node]]
id = "seams"
repo = "seams"
path = "seams"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(open.code, 0, "{}", open.report);
    has(&open.report, "subprojects/linkcell.wrap");
    has(&open.report, "conda/recipe.sh");
    has(&open.report, "still required");
    not_has(&open.script, "linkcell-exception-typeinfo.patch");

    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"linkcell\"\nlanded = true\n",
    )
    .unwrap();
    let dropped = plan(
        &root,
        r#"
[[node]]
id = "linkcell"
repo = "linkcell"
path = "linkcell"
base = "develop"
branch = "fix/exception-typeinfo-r3"

[[node]]
id = "seams"
repo = "seams"
path = "seams"
base = "develop"
branch = "bump"
drop = true
"#,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(dropped.code, 0, "{}", dropped.report);
    has(&dropped.script, "diff_files");
    has(&dropped.script, "conda/recipe.sh");
    has(&dropped.script, "linkcell-exception-typeinfo.patch");
}

#[test]
fn step_05_registry_publish() {
    let root = tmp();
    let repo = init(&root, "rfc9162");
    write_file(&repo, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&repo, "lib");
    git(&repo, &["tag", "v0.8.1"]);
    let cons = init(&root, "eb-stack");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg("eb-stack", "[dependencies]\nrfc9162 = \"=0.8.1\"\n"),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let base = r#"
[[node]]
id = "publish-rfc9162"
kind = "gate"
gate = "publish"
repo = "rfc9162"
path = "rfc9162"
crate = "rfc9162"
version = "0.8.1"

[[node]]
id = "eb-stack"
repo = "eb-stack"
path = "eb-stack"
base = "develop"
branch = "bump"
"#;
    let empty = plan(&root, base, &[]);
    assert_eq!(empty.code, 0, "{}", empty.report);
    has(&empty.report, "tag is not a publish");
    not_has(&empty.script, "cargo update -p 'rfc9162'");

    let recorded = plan(
        &root,
        &format!("[[publish]]\ncrate = \"rfc9162\"\nversion = \"0.8.1\"\n{base}"),
        &[],
    );
    assert_eq!(recorded.code, 0, "{}", recorded.report);
    has(&recorded.script, "cargo update -p 'rfc9162'");

    let root = tmp();
    let core = init(&root, "readcon-core");
    write_file(&core, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&core, "lib");
    let db = init(&root, "readcon-db");
    write_file(
        &db,
        "Cargo.toml",
        &cargo_pkg("readcon-db", "[dependencies]\nreadcon-core = \"=0.23.2\"\n"),
    );
    commit_all(&db, "pin");
    branch_new(&db, "bump");
    ahead(&db);
    let out = plan(
        &root,
        r#"
[[node]]
id = "publish-readcon-core"
kind = "gate"
gate = "publish"
repo = "readcon-core"
path = "readcon-core"
crate = "readcon-core"
version = "0.23.2"

[[node]]
id = "readcon-db"
repo = "readcon-db"
path = "readcon-db"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(
        &out.report,
        "edge: publish-readcon-core -> readcon-db registry",
    );

    let root = tmp();
    let rgmin = init(&root, "rgmin");
    write_file(&rgmin, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&rgmin, "lib");
    let cons = init(&root, "rgflux");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg("rgflux", "[dependencies]\nrgmin = \"=0.8.0\"\n"),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let ok = root.join("ok");
    fs::write(&ok, "#!/bin/sh\nexit 0\n").unwrap();
    let bad = root.join("bad");
    fs::write(&bad, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for pth in [&ok, &bad] {
            let mut p = fs::metadata(pth).unwrap().permissions();
            p.set_mode(0o755);
            fs::set_permissions(pth, p).unwrap();
        }
    }
    let gate = r#"
[[node]]
id = "publish-rgmin"
kind = "gate"
gate = "publish"
repo = "rgmin"
path = "rgmin"
crate = "rgmin"
version = "0.8.0"

[[node]]
id = "rgflux"
repo = "rgflux"
path = "rgflux"
base = "develop"
branch = "bump"
"#;
    let pass = plan(
        &root,
        &format!("publish_check = \"{}\"\n{gate}", ok.display()),
        &[],
    );
    assert_eq!(pass.code, 0, "{}", pass.report);
    has(&pass.script, "cargo update -p 'rgmin'");

    git(&rgmin, &["tag", "v0.8.0"]);
    let fail = plan(
        &root,
        &format!("publish_check = \"{}\"\n{gate}", bad.display()),
        &[],
    );
    assert_eq!(fail.code, 0, "{}", fail.report);
    has(&fail.report, "tag is not a publish");
    not_has(&fail.script, "cargo update -p 'rgmin'");

    let root = tmp();
    let saddle = init(&root, "rgsaddle");
    branch_new(&saddle, "topic");
    write_file(&saddle, "src/lib.rs", "pub fn topic() {}\n");
    commit_all(&saddle, "topic");
    let topic = rev(&saddle, "HEAD");
    git(&saddle, &["tag", "v0.6.0"]);
    let amsel = init(&root, "amsel");
    write_file(
        &amsel,
        "Cargo.toml",
        &cargo_pkg(
            "amsel",
            &format!("[dependencies]\nrgsaddle = {{ git = \"https://github.com/lode-org/rgsaddle\", rev = \"{topic}\" }}\n"),
        ),
    );
    commit_all(&amsel, "pin");
    branch_new(&amsel, "bump");
    ahead(&amsel);
    let out = plan(
        &root,
        r#"
[[node]]
id = "publish-rgsaddle"
kind = "gate"
gate = "publish"
repo = "rgsaddle"
path = "rgsaddle"
crate = "rgsaddle"
version = "0.6.0"

[[node]]
id = "rgsaddle-260"
repo = "rgsaddle"
path = "rgsaddle"
base = "develop"
branch = "topic"

[[node]]
id = "amsel"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "edge: rgsaddle-260 -> amsel cargo");
    has(&out.report, "tag is not a publish");
    assert!(!out
        .report
        .lines()
        .any(|l| l.starts_with("edge:") && l.contains("rgsaddle-260") && l.contains("registry")));
}

#[test]
fn step_06_claims_records() {
    let root = tmp();
    let stack = init(&root, "eb-stack");
    write_file(
        &stack,
        "src/rebuild.h",
        "#define REBUILD_SET_SCHEMA_VERSION 5\n",
    );
    commit_all(&stack, "schema");
    let pipe = init(&root, "eb-pipeline");
    write_file(&pipe, "src/pipe.h", "#define REBUILD_SET_SCHEMA 5\n");
    commit_all(&pipe, "schema");
    let logs = init(&root, "eb-keep-logs");
    write_file(&logs, "src/logs.h", "schema_version = 5\n");
    commit_all(&logs, "logs");
    let matched = plan(
        &root,
        r#"
[[node]]
id = "eb-stack"
repo = "eb-stack"
path = "eb-stack"
base = "develop"
branch = "develop"

[[node]]
id = "eb-pipeline"
repo = "eb-pipeline"
path = "eb-pipeline"
base = "develop"
branch = "develop"

[[node]]
id = "eb-keep-logs"
repo = "eb-keep-logs"
path = "eb-keep-logs"
base = "develop"
branch = "develop"

[[contract]]
producer = "eb-stack"
consumer = "eb-pipeline"
compare = "exact"
producer_path = "src/rebuild.h"
producer_symbol = "REBUILD_SET_SCHEMA_VERSION"
consumer_path = "src/pipe.h"
consumer_symbol = "REBUILD_SET_SCHEMA"

[[contract]]
producer = "eb-stack"
consumer = "eb-keep-logs"
compare = "integer"
"#,
        &[],
    );
    assert_eq!(matched.code, 0, "{}", matched.report);
    has(&matched.report, "ungated: eb-keep-logs");

    write_file(&pipe, "src/pipe.h", "#define REBUILD_SET_SCHEMA 4\n");
    commit_all(&pipe, "synthetic");
    let bad = plan(
        &root,
        r#"
[[node]]
id = "eb-stack"
repo = "eb-stack"
path = "eb-stack"
base = "develop"
branch = "develop"

[[node]]
id = "eb-pipeline"
repo = "eb-pipeline"
path = "eb-pipeline"
base = "develop"
branch = "develop"

[[contract]]
producer = "eb-stack"
consumer = "eb-pipeline"
compare = "exact"
producer_path = "src/rebuild.h"
producer_symbol = "REBUILD_SET_SCHEMA_VERSION"
consumer_path = "src/pipe.h"
consumer_symbol = "REBUILD_SET_SCHEMA"
label = "synthetic"
"#,
        &[],
    );
    assert_eq!(bad.code, 2, "{}", bad.report);
    has(&bad.report, "src/rebuild.h");
    has(&bad.report, "src/pipe.h");
    has(&bad.report, "synthetic");
    assert!(!bad.script_path.exists());

    let root = tmp();
    let g = init(&root, "gpridge");
    write_file(&g, "include/abi.h", "#define GPR_C_ABI_MINOR 21\n");
    commit_all(&g, "base");
    branch_new(&g, "gpridge-418");
    write_file(&g, "include/abi.h", "#define GPR_C_ABI_MINOR 22\n");
    commit_all(&g, "22");
    checkout(&g, "develop");
    branch_new(&g, "gpridge-407");
    write_file(&g, "include/abi.h", "#define GPR_C_ABI_MINOR 23\n");
    commit_all(&g, "23");
    let claims = r#"
[[node]]
id = "gpridge-418"
repo = "gpridge"
path = "gpridge"
base = "develop"
branch = "gpridge-418"

[[node]]
id = "gpridge-407"
repo = "gpridge"
path = "gpridge"
base = "develop"
branch = "gpridge-407"

[[claim]]
node = "gpridge-418"
symbol = "GPR_C_ABI_MINOR"
path = "include/abi.h"

[[claim]]
node = "gpridge-407"
symbol = "GPR_C_ABI_MINOR"
path = "include/abi.h"
"#;
    let ordered = plan(&root, claims, &[]);
    assert_eq!(ordered.code, 0, "{}", ordered.report);
    has(&ordered.report, "re-merge");
    has(&ordered.report, "claim batch: gpridge-418 value 22");
    has(
        &ordered.report,
        "claim batch: gpridge-407 value 23 re-merge",
    );
    not_has(&ordered.script, "GPR_C_ABI_MINOR");

    checkout(&g, "develop");
    branch_new(&g, "capnp-a");
    write_file(&g, "include/capnp.h", "#define CAPNP_SCHEMA 6\n");
    commit_all(&g, "a");
    checkout(&g, "develop");
    branch_new(&g, "capnp-b");
    write_file(&g, "include/capnp.h", "#define CAPNP_SCHEMA 6\n");
    commit_all(&g, "b");
    let clash = plan(
        &root,
        r#"
[[node]]
id = "capnp-a"
repo = "gpridge"
path = "gpridge"
base = "develop"
branch = "capnp-a"

[[node]]
id = "capnp-b"
repo = "gpridge"
path = "gpridge"
base = "develop"
branch = "capnp-b"

[[claim]]
node = "capnp-a"
symbol = "CAPNP_SCHEMA"
path = "include/capnp.h"

[[claim]]
node = "capnp-b"
symbol = "CAPNP_SCHEMA"
path = "include/capnp.h"
"#,
        &[],
    );
    assert_eq!(clash.code, 2, "{}", clash.report);
    has(&clash.report, "capnp-a");
    has(&clash.report, "capnp-b");
    assert!(!clash.script_path.exists());

    checkout(&g, "develop");
    write_file(&g, "include/rgmin.h", "#define RGMIN_ABI_MINOR 17\n");
    commit_all(&g, "17");
    branch_new(&g, "rgmin-old");
    write_file(&g, "include/rgmin.h", "#define RGMIN_ABI_MINOR 16\n");
    commit_all(&g, "16");
    let taken = plan(
        &root,
        r#"
[[node]]
id = "rgmin-old"
repo = "gpridge"
path = "gpridge"
base = "develop"
branch = "rgmin-old"

[[claim]]
node = "rgmin-old"
symbol = "RGMIN_ABI_MINOR"
path = "include/rgmin.h"
"#,
        &[],
    );
    assert_eq!(taken.code, 0, "{}", taken.report);
    has(&taken.report, "already on the target");
    not_has(&taken.script, "RGMIN_ABI_MINOR");

    let root = tmp();
    let core = init(&root, "core");
    write_file(&core, "src/lib.rs", "pub fn library_id() {}\n");
    commit_all(&core, "base");
    branch_new(&core, "core-ls1");
    write_file(&core, "src/lib.rs", "pub fn library_id() { let _ = 1; }\n");
    commit_all(&core, "break");
    let desk = init(&root, "desktop");
    write_file(&desk, "README", "desktop\n");
    commit_all(&desk, "base");
    branch_new(&desk, "desktop-wait");
    write_file(&desk, "README", "desktop changed\n");
    commit_all(&desk, "readme");
    let quiet = plan(
        &root,
        r#"
[[node]]
id = "core"
repo = "core"
path = "core"
base = "develop"
branch = "core-ls1"

[[node]]
id = "desktop"
repo = "desktop"
path = "desktop"
base = "develop"
branch = "desktop-wait"
needs = ["core"]

[[contract]]
producer = "core"
consumer = "desktop"
compare = "callers"
paths = ["src/api.rs"]
"#,
        &[],
    );
    assert_eq!(quiet.code, 0, "{}", quiet.report);
    has(&quiet.script, "refs/heads/core-ls1'");
    not_has(&quiet.script, "refs/heads/desktop-wait'");

    branch_new(&desk, "desktop-touch");
    checkout(&desk, "desktop-touch");
    write_file(&desk, "src/api.rs", "pub fn repin() {}\n");
    commit_all(&desk, "touch");
    let waiting = plan(
        &root,
        r#"
[[node]]
id = "core"
repo = "core"
path = "core"
base = "develop"
branch = "core-ls1"

[[node]]
id = "desktop"
repo = "desktop"
path = "desktop"
base = "develop"
branch = "desktop-touch"
needs = ["core"]

[[contract]]
producer = "core"
consumer = "desktop"
compare = "callers"
paths = ["src/api.rs"]
"#,
        &[],
    );
    assert_eq!(waiting.code, 0, "{}", waiting.report);
    not_has(&waiting.script, "refs/heads/desktop-touch'");
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"core\"\nlanded = true\n",
    )
    .unwrap();
    let go = plan(
        &root,
        r#"
[[node]]
id = "core"
repo = "core"
path = "core"
base = "develop"
branch = "core-ls1"

[[node]]
id = "desktop"
repo = "desktop"
path = "desktop"
base = "develop"
branch = "desktop-touch"
needs = ["core"]

[[contract]]
producer = "core"
consumer = "desktop"
compare = "callers"
paths = ["src/api.rs"]
"#,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(go.code, 0, "{}", go.report);
    has(&go.script, "refs/heads/desktop-touch'");

    let root = tmp();
    let readcon = init(&root, "readcon");
    write_file(
        &readcon,
        "clause_coverage/writer-v5.json",
        "{ \"supersedes\": \"referee-r1\" }\n",
    );
    write_file(
        &readcon,
        "clause_coverage/reframe-v4.json",
        "{ \"supersedes\": \"referee-r1\" }\n",
    );
    commit_all(&readcon, "fork");
    let fork = plan(
        &root,
        r#"
[[node]]
id = "readcon"
repo = "readcon"
path = "readcon"
base = "develop"
branch = "develop"

[records]
repo = "readcon"
directory = "clause_coverage"
field = "supersedes"
"#,
        &[],
    );
    assert_eq!(fork.code, 2, "{}", fork.report);
    has(&fork.report, "clause_coverage/writer-v5.json");
    has(&fork.report, "clause_coverage/reframe-v4.json");
    assert!(!fork.script_path.exists());

    let root = tmp();
    let readcon = init(&root, "readcon");
    write_file(&readcon, "clause_coverage/root.json", "{ }\n");
    write_file(
        &readcon,
        "clause_coverage/mid.json",
        "{ \"supersedes\": \"root\" }\n",
    );
    write_file(
        &readcon,
        "clause_coverage/top.json",
        "{ \"supersedes\": \"mid\" }\n",
    );
    commit_all(&readcon, "line");
    let line = plan(
        &root,
        r#"
[[node]]
id = "readcon"
repo = "readcon"
path = "readcon"
base = "develop"
branch = "develop"

[records]
repo = "readcon"
directory = "clause_coverage"
field = "supersedes"
"#,
        &[],
    );
    assert_eq!(line.code, 0, "{}", line.report);
    has(&line.report, "record edge: root -> mid");
    has(&line.report, "record edge: mid -> top");
}

#[test]
fn step_07_patches_privacy_trailers() {
    let root = tmp();
    let cons = init(&root, "anneal");
    write_file(
        &cons,
        "Cargo.toml",
        "[package]\nname = \"anneal\"\nversion = \"0.1.0\"\n\n[patch.crates-io]\nmetatensor-sys = { path = \"vendor/metatensor-sys\" }\nlinkcell = { path = \"third_party/linkcell\" }\n",
    );
    commit_all(&cons, "patches");
    branch_new(&cons, "keep");
    let eon = init(&root, "eon");
    branch_new(&eon, "fix/amsel-gate-single-lid");
    git(&eon, &["commit", "--allow-empty", "-qm", "hold"]);
    let out = plan(
        &root,
        r#"
keep = ["metatensor-sys"]

[[crate_policy]]
crate = "metatensor-sys"
upstream = false
keep = true

[[node]]
id = "anneal"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "keep"

[[node]]
id = "eon"
repo = "eon"
path = "eon"
base = "develop"
branch = "fix/amsel-gate-single-lid"
land = false

[[node]]
id = "amsel-akmc"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "keep"
needs = ["eon"]
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    not_has(&out.script, "vendor/metatensor-sys");
    not_has(&out.script, "refs/heads/fix/amsel-gate-single-lid'");
    has(&out.report, "unmarked patch: linkcell");
    has(&out.report, "edge: eon -> amsel-akmc needs");
    not_has(&out.script, "refs/heads/keep'");

    let root = tmp();
    let rgmin = init(&root, "rgmin");
    branch_new(&rgmin, "rgmin-git");
    write_file(&rgmin, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&rgmin, "a");
    let old = rev(&rgmin, "HEAD");
    write_file(&rgmin, "src/lib.rs", "pub fn b() {}\n");
    commit_all(&rgmin, "b");
    let cons = init(&root, "rgflux");
    write_file(
        &cons,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"rgflux\"\nversion = \"0.1.0\"\n\n[patch.crates-io]\nrgmin = {{ git = \"https://github.com/lode-org/rgmin\", rev = \"{old}\" }}\n"
        ),
    );
    commit_all(&cons, "patch");
    branch_new(&cons, "bump");
    ahead(&cons);
    let nodes = r#"
[[node]]
id = "publish-rgmin"
kind = "gate"
gate = "publish"
repo = "rgmin"
path = "rgmin"
crate = "rgmin"
version = "0.8.0"

[[node]]
id = "rgmin"
repo = "rgmin"
path = "rgmin"
base = "develop"
branch = "rgmin-git"

[[node]]
id = "rgflux"
repo = "rgflux"
path = "rgflux"
base = "develop"
branch = "bump"
"#;
    let held = plan(&root, nodes, &[]);
    assert_eq!(held.code, 0, "{}", held.report);
    has(&held.report, "patch: rgmin");
    not_has(&held.script, "cargo update -p 'rgmin'");
    not_has(&held.script, &old);

    let refused = plan(
        &root,
        &format!("[[publish]]\ncrate = \"rgmin\"\nversion = \"0.8.0\"\n{nodes}"),
        &[],
    );
    assert_eq!(refused.code, 0, "{}", refused.report);
    has(&refused.report, "drop is not set");
    has(&refused.report, "refused:");

    let dropped = plan(
        &root,
        "[[publish]]\ncrate = \"rgmin\"\nversion = \"0.8.0\"\n\n[[node]]\nid = \"publish-rgmin\"\nkind = \"gate\"\ngate = \"publish\"\nrepo = \"rgmin\"\npath = \"rgmin\"\ncrate = \"rgmin\"\nversion = \"0.8.0\"\n\n[[node]]\nid = \"rgmin\"\nrepo = \"rgmin\"\npath = \"rgmin\"\nbase = \"develop\"\nbranch = \"rgmin-git\"\n\n[[node]]\nid = \"rgflux\"\nrepo = \"rgflux\"\npath = \"rgflux\"\nbase = \"develop\"\nbranch = \"bump\"\ndrop = true\n",
        &[],
    );
    assert_eq!(dropped.code, 0, "{}", dropped.report);
    has(&dropped.script, "patch\\.crates-io");
    has(&dropped.script, "drop patch");
    not_has(&dropped.script, &old);
    not_has(&dropped.script, "Depends-on");
    not_has(&dropped.script, "Co-authored-by");
    not_has(&dropped.script, "gpgsig");

    let root = tmp();
    let amsel = init(&root, "amsel");
    branch_new(&amsel, "fix/private-amsel");
    git(&amsel, &["commit", "--allow-empty", "-qm", "private"]);
    let public = init(&root, "public-kit");
    branch_new(&public, "fix/public-amsel");
    git(&public, &["commit", "--allow-empty", "-qm", "public"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "amsel-private"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "fix/private-amsel"
pr = 909090
private = true

[[node]]
id = "amsel-public"
repo = "public-kit"
path = "public-kit"
base = "develop"
branch = "fix/public-amsel"
needs = ["amsel-private"]
"#,
        &[
            "--public",
            "--public-report",
            root.join("public.org").to_str().unwrap(),
        ],
    );
    assert_eq!(out.code, 2, "{}", out.report);
    has(&out.report, "fix/private-amsel");
    has(&out.report, "909090");
    let public_txt = fs::read_to_string(root.join("public.org")).unwrap();
    not_has(&public_txt, "fix/private-amsel");
    not_has(&public_txt, "909090");
    assert!(!out.script_path.exists());
}

#[test]
fn step_08_order_cycles_rerun() {
    let root = tmp();
    let zig = init(&root, "zig-common");
    write_file(&zig, "src/root.zig", "pub const x = 1;\n");
    commit_all(&zig, "lib");
    let mut consumers = String::new();
    for name in ["eb-keep-logs", "eb-staged-rebuild"] {
        let cons = init(&root, name);
        write_file(
            &cons,
            "build.zig.zon",
            ".{\n.dependencies = .{\n.zig_common = .{ .url = \"git+https://github.com/eessi/zig-common?ref=v0.10.0\", .hash = \"1220abcd\", },\n},\n}\n",
        );
        commit_all(&cons, "pin");
        branch_new(&cons, "bump");
        ahead(&cons);
        consumers.push_str(&format!(
            "[[node]]\nid = \"{name}\"\nrepo = \"{name}\"\npath = \"{name}\"\nbase = \"develop\"\nbranch = \"bump\"\n\n"
        ));
    }
    let ws = format!(
        "[[node]]\nid = \"zig-v010\"\nkind = \"gate\"\ngate = \"tag\"\nrepo = \"zig-common\"\npath = \"zig-common\"\ntag = \"v0.10.0\"\n\n{consumers}"
    );
    let first = plan(&root, &ws, &[]);
    assert_eq!(first.code, 0, "{}", first.report);
    has(&first.script, "v0.10.0 is not present");
    not_has(&first.script, "zig fetch");
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"zig-v010\"\nlanded = true\n",
    )
    .unwrap();
    let second = plan(
        &root,
        &ws,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(second.code, 0, "{}", second.report);
    not_has(&second.script, "is not present");
    let keep = second.script.find("eb-keep-logs").unwrap();
    let staged = second.script.find("eb-staged-rebuild").unwrap();
    assert!(keep < staged, "{}", second.script);
    has(&second.script, "zig fetch --save='zig_common'");
    has(&second.report, "unordered");
    not_has(&second.report, "edge: eb-keep-logs -> eb-staged-rebuild");
    not_has(&second.report, "edge: eb-staged-rebuild -> eb-keep-logs");

    let root = tmp();
    let repo = init(&root, "cycle");
    branch_new(&repo, "left");
    git(&repo, &["commit", "--allow-empty", "-qm", "left"]);
    checkout(&repo, "develop");
    branch_new(&repo, "right");
    git(&repo, &["commit", "--allow-empty", "-qm", "right"]);
    let cyc = plan(
        &root,
        r#"
[[node]]
id = "left"
kind = "kit"
repo = "cycle"
path = "cycle"
base = "develop"
branch = "left"
needs = ["right"]

[[node]]
id = "right"
kind = "pr"
repo = "cycle"
path = "cycle"
base = "develop"
branch = "right"
needs = ["left"]
"#,
        &[],
    );
    assert_eq!(cyc.code, 3, "{}", cyc.report);
    has(&cyc.report, "left");
    has(&cyc.report, "right");
    has(&cyc.report, "kind: kit");
    has(&cyc.report, "kind: pr");
    assert!(!cyc.script_path.exists());

    let root = tmp();
    let up = init(&root, "lib");
    write_file(&up, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&up, "c");
    let sha = rev(&up, "HEAD");
    branch_new(&up, "alpha");
    branch_new(&up, "beta");
    checkout(&up, "develop");
    git(&up, &["branch", "-f", "alpha", &sha]);
    git(&up, &["branch", "-f", "beta", &sha]);
    git(&up, &["reset", "--hard", "HEAD~1"]);
    let cons = init(&root, "consumer");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "consumer",
            &format!("[dependencies]\nlib = {{ git = \"https://github.com/example/lib\", rev = \"{sha}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let amb = plan(
        &root,
        r#"
[[node]]
id = "alpha"
repo = "lib"
path = "lib"
base = "develop"
branch = "alpha"

[[node]]
id = "beta"
repo = "lib"
path = "lib"
base = "develop"
branch = "beta"

[[node]]
id = "consumer"
repo = "consumer"
path = "consumer"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(amb.code, 2, "{}", amb.report);
    has(&amb.report, "alpha");
    has(&amb.report, "beta");
    assert!(!amb.script_path.exists());

    let root = tmp();
    let up = init(&root, "upstream");
    write_file(&up, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&up, "new");
    let (old, new) = same_tree(&up);
    let tree = rev(&up, "HEAD^{tree}");
    branch_new(&up, "up");
    let cons = init(&root, "consumer");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "consumer",
            &format!("[dependencies]\nupstream = {{ git = \"https://github.com/example/upstream\", rev = \"{old}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    fs::write(
        root.join("run.toml"),
        format!("[[done]]\nid = \"upstream\"\nlanded = true\nsha = \"{new}\"\ntree = \"{tree}\"\n"),
    )
    .unwrap();
    let rerun = plan(
        &root,
        r#"
[[node]]
id = "upstream"
repo = "upstream"
path = "upstream"
base = "develop"
branch = "up"

[[node]]
id = "consumer"
repo = "consumer"
path = "consumer"
base = "develop"
branch = "bump"
"#,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(rerun.code, 0, "{}", rerun.report);
    not_has(&rerun.script, "git merge ");
    not_has(&rerun.script, "refs/heads/up'");
    let bump = rerun.script.find("cargo update").unwrap();
    if let Some(push) = rerun.script.find("git push") {
        assert!(bump < push, "{}", rerun.script);
    }

    let root = tmp();
    let repo = init(&root, "stack");
    branch_new(&repo, "parent");
    git(&repo, &["commit", "--allow-empty", "-qm", "p1"]);
    let p1 = rev(&repo, "HEAD");
    branch_new(&repo, "child");
    git(&repo, &["commit", "--allow-empty", "-qm", "child"]);
    checkout(&repo, "parent");
    git(&repo, &["commit", "--allow-empty", "-qm", "p2"]);
    let p2 = rev(&repo, "HEAD");
    let restack = plan(
        &root,
        &format!(
            r#"
[[node]]
id = "parent"
repo = "stack"
path = "stack"
base = "develop"
branch = "parent"

[[node]]
id = "child"
repo = "stack"
path = "stack"
base = "parent"
branch = "child"
lease = "{p1}"
lease_matches = "base"
"#
        ),
        &[],
    );
    assert_eq!(restack.code, 0, "{}", restack.report);
    has(&restack.report, "restack:");
    has(&restack.report, &p1);
    has(&restack.report, &p2);

    let root = tmp();
    let repo = init(&root, "landed");
    branch_new(&repo, "kit");
    git(&repo, &["commit", "--allow-empty", "-qm", "kit"]);
    checkout(&repo, "develop");
    git(&repo, &["merge", "--ff-only", "kit"]);
    let landed = plan(
        &root,
        r#"
[[node]]
id = "kit"
repo = "landed"
path = "landed"
base = "develop"
branch = "kit"
"#,
        &[],
    );
    assert_eq!(landed.code, 0, "{}", landed.report);
    has(&landed.report, "landed: yes");
    not_has(&landed.script, "git push");

    let root = tmp();
    let bare = root.join("bare.git");
    git(&root, &["init", "--bare", "-q", &bare.to_string_lossy()]);
    let repo = init(&root, "repo");
    git(&repo, &["remote", "add", "origin", &bare.to_string_lossy()]);
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "a"]);
    git(&repo, &["push", "-q", "origin", "land"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "b"]);
    git(&repo, &["push", "-q", "origin", "land"]);
    git(&repo, &["reset", "--hard", "HEAD~1"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "c"]);
    let pushed = plan(
        &root,
        r#"
[[node]]
id = "land"
repo = "repo"
path = "repo"
base = "develop"
branch = "land"
"#,
        &["--tickets"],
    );
    assert_eq!(pushed.code, 0, "{}", pushed.report);
    assert!(pushed.script_path.exists());
    has(&pushed.script, "refs/heads/land'");
    let ran = Command::new("sh")
        .arg(&pushed.script_path)
        .status()
        .unwrap();
    assert!(!ran.success());
}

fn mode_exec(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut p = fs::metadata(path).unwrap().permissions();
    p.set_mode(0o755);
    fs::set_permissions(path, p).unwrap();
}

fn bare_at(dir: &Path, bare: &Path) {
    git(dir, &["init", "--bare", "-q", &bare.to_string_lossy()]);
    git(dir, &["remote", "add", "origin", &bare.to_string_lossy()]);
}

#[test]
fn quoted_workspace_value_does_not_run() {
    let root = tmp();
    let repo = init(&root, "box");
    let mark = root.join("pwned");
    let nasty = format!("it's$(>{})", mark.display());
    git(&repo, &["branch", &nasty]);
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "land"]);
    let ws = format!(
        r#"
[[node]]
id = "box"
repo = "box"
path = "box"
base = "{nasty}"
branch = "land"
sync = "no-ff"
"#
    );
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    let syntax = Command::new("sh")
        .arg("-n")
        .arg(&out.script_path)
        .status()
        .unwrap();
    assert!(syntax.success(), "{}", out.script);
    has(
        &out.script,
        &format!("git merge --no-ff 'it'\\''s$(>{})'", mark.display()),
    );
    let ran = Command::new("sh").arg(&out.script_path).status().unwrap();
    assert!(!ran.success());
    assert!(!mark.exists(), "payload ran\n{}", out.script);
}

#[test]
fn unresolved_base_emits_no_push() {
    let root = tmp();
    let repo = init(&root, "box");
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "land"]);
    let named = plan(
        &root,
        r#"
[[node]]
id = "box"
repo = "box"
path = "box"
base = "missing-base"
branch = "land"
"#,
        &[],
    );
    assert_eq!(named.code, 0, "{}", named.report);
    has(&named.report, "unresolved base missing-base");
    not_has(&named.script, "git push");
    assert!(!named.script_path.exists());

    let known = rev(&repo, "develop");
    let pinned = plan(
        &root,
        &format!(
            r#"
[[node]]
id = "box"
repo = "box"
path = "box"
base = "missing-base"
base_commit = "{known}"
branch = "land"
"#
        ),
        &[],
    );
    assert_eq!(pinned.code, 0, "{}", pinned.report);
    has(&pinned.report, "unresolved base missing-base");
    not_has(&pinned.script, "git push");
    not_has(&pinned.report, "ancestor failure");
}

#[test]
fn pushed_branch_contains_the_edit() {
    let root = tmp();
    let link = init(&root, "linkcell");
    write_file(&link, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&link, "lib");
    let (old, new) = same_tree(&link);
    branch_new(&link, "main");
    let seams = init(&root, "seams");
    write_file(
        &seams,
        "subprojects/linkcell.wrap",
        &format!(
            "[wrap-git]\nurl = https://github.com/lode-org/linkcell.git\nrevision = {old}\ndepth = 1\n"
        ),
    );
    commit_all(&seams, "wrap");
    branch_new(&seams, "bump");
    ahead(&seams);
    let bare = root.join("seams.git");
    bare_at(&seams, &bare);
    let out = plan(
        &root,
        r#"
[[node]]
id = "linkcell"
repo = "linkcell"
path = "linkcell"
base = "develop"
branch = "main"

[[node]]
id = "seams"
repo = "seams"
path = "seams"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.script, "git commit -m");
    let ran = Command::new("sh").arg(&out.script_path).status().unwrap();
    assert!(ran.success(), "{}", out.script);
    let shown = git(&bare, &["show", "bump:subprojects/linkcell.wrap"]);
    has(&shown, &format!("revision = {new}"));
    has(&shown, "depth = 1");
    let msg = git(&bare, &["log", "-1", "--format=%B", "bump"]);
    has(&msg, "bump linkcell");
    not_has(&msg, "Depends-on");
    not_has(&msg, "Co-authored-by");
    let raw = git(&bare, &["cat-file", "commit", "bump"]);
    not_has(&raw, "gpgsig");

    let root = tmp();
    let up = init(&root, "potentials-schema");
    write_file(&up, "README", "schema\n");
    commit_all(&up, "schema");
    let cons = init(&root, "cpmdc");
    write_file(
        &cons,
        "subprojects/potentials.wrap",
        "[wrap-file]\nsource_url = https://github.com/lode-org/potentials-schema\nsource_hash = abcdef\n",
    );
    commit_all(&cons, "wrap");
    branch_new(&cons, "bump");
    ahead(&cons);
    let stub = root.join("hash-stub");
    fs::write(
        &stub,
        "#!/bin/sh\nprintf '%s\\n' 'source_hash = fedcba9876' > \"$1\"\n",
    )
    .unwrap();
    mode_exec(&stub);
    let bare = root.join("cpmdc.git");
    bare_at(&cons, &bare);
    let out = plan(
        &root,
        &format!(
            "hash_command = \"{}\"\n\n[[node]]\nid = \"potentials-schema\"\nrepo = \"potentials-schema\"\npath = \"potentials-schema\"\nbase = \"develop\"\nbranch = \"develop\"\n\n[[node]]\nid = \"cpmdc\"\nrepo = \"cpmdc\"\npath = \"cpmdc\"\nbase = \"develop\"\nbranch = \"bump\"\n",
            stub.display()
        ),
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let ran = Command::new("sh").arg(&out.script_path).status().unwrap();
    assert!(ran.success(), "{}", out.script);
    let shown = git(&bare, &["show", "bump:subprojects/potentials.wrap"]);
    has(&shown, "source_hash = fedcba9876");

    let root = tmp();
    let link = init(&root, "linkcell");
    branch_new(&link, "fix/exception-typeinfo-r3");
    write_file(&link, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&link, "a");
    let old = rev(&link, "HEAD");
    write_file(&link, "src/lib.rs", "pub fn b() {}\n");
    commit_all(&link, "b");
    let landed = rev(&link, "HEAD");
    let seams = init(&root, "seams");
    write_file(
        &seams,
        "subprojects/linkcell.wrap",
        &format!(
            "[wrap-git]\nurl = https://github.com/lode-org/linkcell.git\nrevision = {old}\ndepth = 1\ndiff_files = linkcell-exception-typeinfo.patch\n"
        ),
    );
    write_file(
        &seams,
        "conda/recipe.sh",
        "patch -p1 < linkcell-exception-typeinfo.patch\n",
    );
    commit_all(&seams, "wrap");
    branch_new(&seams, "bump");
    ahead(&seams);
    let bare = root.join("seams.git");
    bare_at(&seams, &bare);
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"linkcell\"\nlanded = true\n",
    )
    .unwrap();
    let out = plan(
        &root,
        r#"
[[node]]
id = "linkcell"
repo = "linkcell"
path = "linkcell"
base = "develop"
branch = "fix/exception-typeinfo-r3"

[[node]]
id = "seams"
repo = "seams"
path = "seams"
base = "develop"
branch = "bump"
drop = true
"#,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let ran = Command::new("sh").arg(&out.script_path).status().unwrap();
    assert!(ran.success(), "{}", out.script);
    let wrap = git(&bare, &["show", "bump:subprojects/linkcell.wrap"]);
    has(&wrap, &format!("revision = {landed}"));
    not_has(&wrap, "diff_files");
    let recipe = git(&bare, &["show", "bump:conda/recipe.sh"]);
    not_has(&recipe, "linkcell-exception-typeinfo.patch");
}

#[test]
fn branch_pins_order_and_rewrite() {
    let root = tmp();
    let zig = init(&root, "zig-common");
    write_file(&zig, "src/root.zig", "pub const x = 1;\n");
    commit_all(&zig, "base");
    git(&zig, &["branch", "main"]);
    branch_new(&zig, "feat-dev");
    git(&zig, &["commit", "--allow-empty", "-qm", "feat-dev"]);
    let dev_tip = rev(&zig, "HEAD");
    checkout(&zig, "main");
    branch_new(&zig, "feat-main");
    git(&zig, &["commit", "--allow-empty", "-qm", "feat-main"]);
    let main_tip = rev(&zig, "HEAD");
    checkout(&zig, "develop");
    let cons = init(&root, "eb");
    write_file(
        &cons,
        "build.zig.zon",
        ".{\n.dependencies = .{\n.on_main = .{ .url = \"git+https://github.com/eessi/zig-common?ref=main\", .hash = \"1220abcd\", },\n.on_develop = .{ .url = \"git+https://github.com/eessi/zig-common?ref=develop\", .hash = \"1220abcd\", },\n},\n}\n",
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let ws = r#"
[[node]]
id = "feat-dev"
repo = "zig-common"
path = "zig-common"
base = "develop"
branch = "feat-dev"

[[node]]
id = "feat-main"
repo = "zig-common"
path = "zig-common"
base = "main"
branch = "feat-main"

[[node]]
id = "eb"
repo = "eb"
path = "eb"
base = "develop"
branch = "bump"
"#;
    let open = plan(&root, ws, &[]);
    assert_eq!(open.code, 0, "{}", open.report);
    has(&open.report, "edge: feat-dev -> eb branch");
    has(&open.report, "edge: feat-main -> eb branch");
    not_has(&open.script, "zig fetch");
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"feat-dev\"\nlanded = true\n[[done]]\nid = \"feat-main\"\nlanded = true\n",
    )
    .unwrap();
    let ready = plan(
        &root,
        ws,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(ready.code, 0, "{}", ready.report);
    has(&ready.script, "ref=develop");
    has(&ready.script, "ref=main");
    has(&ready.script, "zig fetch --save='on_develop'");
    has(&ready.script, "zig fetch --save='on_main'");
    not_has(&ready.script, &dev_tip);
    not_has(&ready.script, &main_tip);

    let root = tmp();
    let up = init(&root, "topic-repo");
    write_file(&up, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&up, "a");
    branch_new(&up, "topic");
    write_file(&up, "src/lib.rs", "pub fn b() {}\n");
    commit_all(&up, "b");
    let sha = rev(&up, "HEAD");
    checkout(&up, "develop");
    git(&up, &["merge", "--ff-only", "topic"]);
    let cons = init(&root, "anneal");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "anneal",
            "[dependencies]\ntopic = { git = \"https://github.com/example/topic-repo\", branch = \"topic\" }\n",
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "topic-node"
repo = "topic-repo"
path = "topic-repo"
base = "develop"
branch = "topic"

[[node]]
id = "anneal"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "edge: topic-node -> anneal cargo");
    has(&out.script, &sha);
    has(&out.script, &format!("rev = \"{sha}\""));
}

#[test]
fn a_pin_on_a_remote_trunk_needs_no_local_branch() {
    let root = tmp();
    let source = init(&root, "source");
    write_file(&source, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&source, "a");
    let on_develop = rev(&source, "HEAD");
    git(&source, &["checkout", "-q", "--orphan", "main"]);
    commit_all(&source, "main");
    let on_main = rev(&source, "HEAD");
    git(&source, &["checkout", "-q", "-b", "side"]);
    write_file(&source, "src/side.rs", "pub fn side() {}\n");
    commit_all(&source, "side");
    let on_side = rev(&source, "HEAD");
    git(&source, &["checkout", "-q", "develop"]);

    git(&root, &["clone", "-q", "source", "lammpc"]);
    let up = root.join("lammpc");
    git(&up, &["checkout", "-q", "--detach"]);
    git(&up, &["branch", "-q", "-D", "develop"]);
    assert_eq!(git(&up, &["for-each-ref", "refs/heads"]), "");

    let cons = init(&root, "desk");
    branch_new(&cons, "bump");
    for (sha, refused) in [(&on_develop, false), (&on_main, false), (&on_side, true)] {
        write_file(
            &cons,
            "Cargo.toml",
            &cargo_pkg(
                "desk",
                &format!(
                    "[dependencies]\nlammpc = {{ git = \"https://github.com/example/lammpc\", rev = \"{sha}\" }}\n"
                ),
            ),
        );
        commit_all(&cons, "pin");
        let out = plan(
            &root,
            r#"
[[node]]
id = "lammpc"
repo = "lammpc"
path = "lammpc"
gate = "tag"
tag = "v1.0.0"

[[node]]
id = "desk"
repo = "desk"
path = "desk"
base = "develop"
branch = "bump"
"#,
            &[],
        );
        assert_eq!(out.code, 0, "{}", out.report);
        not_has(&out.report, "pin sha absent");
        let line = format!("refused: pin on no trunk or planned branch {sha}");
        if refused {
            has(&out.report, &line);
        } else {
            not_has(&out.report, "refused:");
        }
    }
}

#[test]
fn metadata_rev_resolves_unique_short_sha() {
    let root = tmp();
    let up = init(&root, "lammpc");
    write_file(&up, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&up, "a");
    let (old, new) = same_tree(&up);
    let short = &old[..8];
    branch_new(&up, "main");
    let cons = init(&root, "desk");
    write_file(
        &cons,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"desk\"\nversion = \"0.1.0\"\n\n[package.metadata]\nlammpc-rev = \"{short}\"\nlammpc-git = \"https://github.com/example/lammpc\"\n"
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let ws = r#"
metadata_rev = ["lammpc-rev"]

[[node]]
id = "lammpc"
repo = "lammpc"
path = "lammpc"
base = "develop"
branch = "main"

[[node]]
id = "desk"
repo = "desk"
path = "desk"
base = "develop"
branch = "bump"
"#;
    let out = plan(&root, ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, &format!("spec: commit {short}"));
    has(&out.report, "edge: lammpc -> desk cargo");
    has(&out.script, short);
    has(&out.script, &new);

    let missing = "0000aaaa";
    write_file(
        &cons,
        "Cargo.toml",
        &format!(
            "[package]\nname = \"desk\"\nversion = \"0.1.0\"\n\n[package.metadata]\nlammpc-rev = \"{missing}\"\nlammpc-git = \"https://github.com/example/lammpc\"\n"
        ),
    );
    commit_all(&cons, "missing pin");
    let absent = plan(&root, ws, &[]);
    assert_eq!(absent.code, 0, "{}", absent.report);
    has(&absent.report, &format!("pin sha absent {missing}"));
    assert!(
        !absent
            .report
            .split_whitespace()
            .any(|w| w.len() == 40 && w.starts_with(missing)),
        "{}",
        absent.report
    );
}

#[test]
fn script_omits_forbidden_commands() {
    let root = tmp();
    let repo = init(&root, "ttech");
    bare_at(&repo, &root.join("ttech.git"));
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "land"]);
    let open = plan(
        &root,
        r#"
[[node]]
id = "ttech"
repo = "ttech"
path = "ttech"
base = "develop"
branch = "land"
open_pr = true
sync = "no-ff"
"#,
        &[],
    );
    assert_eq!(open.code, 0, "{}", open.report);
    for bad in [
        "--force-with-lease",
        "--force",
        "gh pr merge",
        "gh pr edit --base",
        "gh pr close",
        "git tag",
        "cargo publish",
        "Depends-on",
        "Co-authored-by",
    ] {
        not_has(&open.script, bad);
    }
    has(&open.script, "refs/heads/land'");
    has(&open.script, "git merge --no-ff 'develop'");
    let list = open.script.find("gh pr list").unwrap();
    let create = open.script.find("gh pr create").unwrap();
    assert!(list < create, "{}", open.script);
    let saved = root.join("open.sh");
    fs::write(&saved, &open.script).unwrap();

    let closed = plan(
        &root,
        r#"
[[node]]
id = "ttech"
repo = "ttech"
path = "ttech"
base = "develop"
branch = "land"
open_pr = false
"#,
        &[],
    );
    not_has(&closed.script, "gh pr create");

    let stub_dir = root.join("bin");
    fs::create_dir_all(&stub_dir).unwrap();
    let gh = stub_dir.join("gh");
    fs::write(
        &gh,
        "#!/bin/sh\nif [ \"$1\" = pr ] && [ \"$2\" = list ]; then printf '%s\\n' \"$LIST\"; exit 0; fi\nif [ \"$1\" = pr ] && [ \"$2\" = create ]; then touch \"$MARK\"; exit 0; fi\nexit 0\n",
    )
    .unwrap();
    mode_exec(&gh);
    let path = format!("{}:{}", stub_dir.display(), std::env::var("PATH").unwrap());
    let found = root.join("created");
    let _ = fs::remove_file(&found);
    let listed = Command::new("sh")
        .arg(&saved)
        .env("PATH", &path)
        .env("LIST", "[{\"number\":7}]")
        .env("MARK", &found)
        .status()
        .unwrap();
    assert!(listed.success());
    assert!(!found.exists(), "create ran after a listed pull request");
    let empty = Command::new("sh")
        .arg(&saved)
        .env("PATH", &path)
        .env("LIST", "[]")
        .env("MARK", &found)
        .status()
        .unwrap();
    assert!(empty.success());
    assert!(
        found.exists(),
        "create did not run when the list was empty\n{}",
        open.script
    );
}

struct MatrixRow {
    step: u8,
    name: &'static str,
    case: fn(),
}

fn matrix_table() -> Vec<MatrixRow> {
    vec![
        MatrixRow {
            step: 1,
            name: "ttech open_pr false",
            case: m_open_pr,
        },
        MatrixRow {
            step: 1,
            name: "zig-common tree mismatch",
            case: m_tree,
        },
        MatrixRow {
            step: 1,
            name: "anneal missing bundle",
            case: m_bundle,
        },
        MatrixRow {
            step: 2,
            name: "eb-local closed base",
            case: m_closed,
        },
        MatrixRow {
            step: 2,
            name: "anneal supersede",
            case: m_super,
        },
        MatrixRow {
            step: 2,
            name: "amsel sibling file",
            case: m_sibling,
        },
        MatrixRow {
            step: 3,
            name: "zig zon refs",
            case: m_zon,
        },
        MatrixRow {
            step: 3,
            name: "anneal cargo rev",
            case: m_cargo,
        },
        MatrixRow {
            step: 3,
            name: "fix sha",
            case: m_fix,
        },
        MatrixRow {
            step: 4,
            name: "linkcell wrap depth",
            case: m_wrap,
        },
        MatrixRow {
            step: 4,
            name: "hash command absent",
            case: m_hash_absent,
        },
        MatrixRow {
            step: 4,
            name: "eigen wrap unmatched",
            case: m_eigen,
        },
        MatrixRow {
            step: 5,
            name: "rfc9162 tag is not a publish",
            case: m_pub_empty,
        },
        MatrixRow {
            step: 5,
            name: "rfc9162 publish record",
            case: m_pub_record,
        },
        MatrixRow {
            step: 5,
            name: "cargo rev is not a publish",
            case: m_git_not_pub,
        },
        MatrixRow {
            step: 6,
            name: "integer consumer ungated",
            case: m_ungated,
        },
        MatrixRow {
            step: 6,
            name: "synthetic exact mismatch",
            case: m_synthetic,
        },
        MatrixRow {
            step: 6,
            name: "two claims",
            case: m_claims,
        },
        MatrixRow {
            step: 7,
            name: "path patch kept",
            case: m_path,
        },
        MatrixRow {
            step: 7,
            name: "land false",
            case: m_land,
        },
        MatrixRow {
            step: 7,
            name: "no trailers",
            case: m_trailers,
        },
        MatrixRow {
            step: 8,
            name: "cycle",
            case: m_cycle,
        },
        MatrixRow {
            step: 8,
            name: "rerun after landing",
            case: m_rerun,
        },
        MatrixRow {
            step: 8,
            name: "ambiguous pin",
            case: m_ambig,
        },
    ]
}

#[test]
fn matrix_each_step_has_three_cases() {
    let rows = matrix_table();
    for step in 1..=8 {
        let n = rows.iter().filter(|r| r.step == step).count();
        assert!(n >= 3, "step {step} has {n}");
    }
    for row in rows {
        let name = row.name;
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (row.case)())).unwrap_or_else(
            |err| {
                let msg = err
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| err.downcast_ref::<&str>().map(|m| (*m).to_string()))
                    .unwrap_or_else(|| "panic".into());
                panic!("matrix case failed: {name}: {msg}");
            },
        );
    }
}

fn m_open_pr() {
    let root = tmp();
    let repo = init(&root, "ttech");
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "land"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "ttech"
repo = "ttech"
path = "ttech"
base = "develop"
branch = "land"
open_pr = false
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.script, "refs/heads/land'");
    not_has(&out.script, "gh pr create");
    not_has(&out.script, "--force");
}

fn m_tree() {
    let root = tmp();
    let repo = init(&root, "zig-common");
    write_file(&repo, "f.txt", "a\n");
    commit_all(&repo, "a");
    branch_new(&repo, "land");
    let actual = rev(&repo, "HEAD^{tree}");
    let bundle = root.join("b.bundle");
    bundle_on_tip(&repo, &bundle);
    let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let out = plan(
        &root,
        &format!(
            r#"
[[node]]
id = "logs"
repo = "zig-common"
path = "zig-common"
base = "develop"
branch = "land"
source = "bundle"
bundle = "b.bundle"
lease_matches = "head"
tree = "{empty}"
"#
        ),
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "tree mismatch");
    has(&out.report, &actual);
    has(&out.report, empty);
    not_has(&out.script, "refs/heads/land'");
}

fn m_bundle() {
    let root = tmp();
    let holder = init(&root, "holder");
    git(&holder, &["commit", "--allow-empty", "-qm", "a"]);
    let missing = rev(&holder, "HEAD");
    git(&holder, &["commit", "--allow-empty", "-qm", "b"]);
    let bundle = root.join("a.bundle");
    git(
        &holder,
        &[
            "bundle",
            "create",
            &bundle.to_string_lossy(),
            "HEAD",
            &format!("^{missing}"),
        ],
    );
    let repo = init(&root, "anneal");
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "land"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "anneal-179"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "land"
source = "bundle"
bundle = "a.bundle"
lease_matches = "head"
"#,
        &[],
    );
    assert_eq!(out.code, 1, "{}", out.report);
    has(&out.report, &missing);
    assert!(!out.script_path.exists());
}

fn m_closed() {
    let root = tmp();
    let eb = init(&root, "eb-local");
    branch_new(&eb, "fix/wrappers");
    grow(&eb, 3, "ahead");
    checkout(&eb, "develop");
    grow(&eb, 4, "behind");
    let other = init(&root, "other");
    branch_new(&other, "land");
    git(&other, &["commit", "--allow-empty", "-qm", "land"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "eb-346"
repo = "eb-local"
path = "eb-local"
base = "develop"
branch = "fix/wrappers"
base_pr = 345
base_pr_state = "closed"

[[node]]
id = "other"
repo = "other"
path = "other"
base = "develop"
branch = "land"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "ahead: 3");
    has(&out.report, "behind: 4");
    has(&out.report, "base pull request 345 is closed");
    not_has(&out.script, "refs/heads/fix/wrappers'");
    not_has(&out.script, "gh pr close");
    has(&out.script, "refs/heads/land'");
}

fn m_super() {
    let root = tmp();
    let repo = init(&root, "anneal");
    branch_new(&repo, "old");
    git(&repo, &["commit", "--allow-empty", "-qm", "old"]);
    checkout(&repo, "develop");
    branch_new(&repo, "new");
    git(&repo, &["commit", "--allow-empty", "-qm", "new"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "anneal-251"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "new"
supersedes = "anneal-248"

[[node]]
id = "anneal-248"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "old"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "superseded-by: anneal-251");
    has(&out.report, "supersedes: anneal-248");
    not_has(&out.script, "refs/heads/old'");
    has(&out.script, "refs/heads/new'");
}

fn m_sibling() {
    let root = tmp();
    let repo = init(&root, "amsel");
    write_file(&repo, "amsel-core/Cargo.toml", "token = \"base\"\n");
    commit_all(&repo, "base");
    branch_new(&repo, "tica");
    write_file(&repo, "amsel-core/Cargo.toml", "token = \"tica\"\n");
    commit_all(&repo, "tica");
    checkout(&repo, "develop");
    branch_new(&repo, "feat-70");
    write_file(&repo, "amsel-core/Cargo.toml", "token = \"pr70\"\n");
    commit_all(&repo, "pr70");
    let out = plan(
        &root,
        r#"
[[node]]
id = "tica"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "tica"

[[node]]
id = "feat-70"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "feat-70"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "sibling:");
    has(&out.report, "amsel-core/Cargo.toml");
}

fn m_zon() {
    let root = tmp();
    let zig = init(&root, "zig-common");
    write_file(&zig, "src/root.zig", "pub const x = 1;\n");
    commit_all(&zig, "lib");
    let bare = rev(&zig, "HEAD");
    git(&zig, &["tag", "v0.9.0"]);
    git(&zig, &["branch", "main"]);
    let cons = init(&root, "eb");
    let hash = "1220deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    write_file(
        &cons,
        "build.zig.zon",
        &format!(
            ".{{\n.dependencies = .{{\n.tagged = .{{ .url = \"git+https://github.com/eessi/zig-common?ref=v0.9.0\", .hash = \"{hash}\", }},\n.on_main = .{{ .url = \"git+https://github.com/eessi/zig-common?ref=main#{bare}\", .hash = \"{hash}\", }},\n.on_develop = .{{ .url = \"git+https://github.com/eessi/zig-common?ref=develop#{bare}\", .hash = \"{hash}\", }},\n.bare = .{{ .url = \"git+https://github.com/eessi/zig-common#{bare}\", .hash = \"{hash}\", }},\n}},\n}}\n"
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "eb"
repo = "eb"
path = "eb"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "spec: tag v0.9.0");
    has(&out.report, "spec: branch main");
    has(&out.report, "spec: branch develop");
    has(&out.report, &format!("spec: commit {bare}"));
}

fn m_cargo() {
    let root = tmp();
    let up = init(&root, "rgpot");
    write_file(&up, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&up, "a");
    let (old, new) = same_tree(&up);
    branch_new(&up, "main");
    let cons = init(&root, "anneal");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "anneal",
            &format!("[dependencies]\nrgpot-pair = {{ git = \"https://github.com/example/rgpot\", rev = \"{old}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "rgpot"
repo = "rgpot"
path = "rgpot"
base = "develop"
branch = "main"

[[node]]
id = "anneal"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "edge: rgpot -> anneal cargo");
    has(&out.script, "cargo update -p 'rgpot-pair'");
    has(&out.script, &new);
}

fn m_fix() {
    let root = tmp();
    let up = init(&root, "rgsaddle");
    write_file(&up, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&up, "a");
    branch_new(&up, "bad");
    git(&up, &["commit", "--allow-empty", "-qm", "bad"]);
    let fix = rev(&up, "HEAD");
    let cons = init(&root, "si");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "si",
            &format!("[dependencies]\nrgsaddle = {{ git = \"https://github.com/example/rgsaddle\", rev = \"{fix}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        &format!(
            r#"
fix_sha = ["{fix}"]

[[node]]
id = "rgsaddle"
repo = "rgsaddle"
path = "rgsaddle"
base = "develop"
branch = "bad"

[[node]]
id = "si"
repo = "si"
path = "si"
base = "develop"
branch = "bump"
"#
        ),
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, &format!("fix sha {fix}"));
    not_has(&out.script, "refs/heads/bump'");
}

fn m_wrap() {
    let root = tmp();
    let link = init(&root, "linkcell");
    write_file(&link, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&link, "lib");
    let (old, new) = same_tree(&link);
    branch_new(&link, "main");
    let seams = init(&root, "seams");
    write_file(
        &seams,
        "subprojects/linkcell.wrap",
        &format!("[wrap-git]\nurl = https://github.com/lode-org/linkcell.git\nrevision = {old}\ndepth = 1\n"),
    );
    commit_all(&seams, "wrap");
    branch_new(&seams, "bump");
    ahead(&seams);
    let out = plan(
        &root,
        r#"
[[node]]
id = "linkcell"
repo = "linkcell"
path = "linkcell"
base = "develop"
branch = "main"

[[node]]
id = "seams"
repo = "seams"
path = "seams"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "depth = 1");
    has(&out.script, &format!("revision = {new}"));
    has(&out.script, "# depth = '1'");
    let on_disk = fs::read_to_string(seams.join("subprojects/linkcell.wrap")).unwrap();
    has(&on_disk, "depth = 1");
}

fn m_hash_absent() {
    let root = tmp();
    let up = init(&root, "potentials-schema");
    write_file(&up, "README", "schema\n");
    commit_all(&up, "schema");
    let cons = init(&root, "cpmdc");
    let body = "[wrap-file]\nsource_url = https://github.com/lode-org/potentials-schema\nsource_hash = abcdef\n";
    write_file(&cons, "subprojects/potentials.wrap", body);
    commit_all(&cons, "wrap");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "potentials-schema"
repo = "potentials-schema"
path = "potentials-schema"
base = "develop"
branch = "develop"

[[node]]
id = "cpmdc"
repo = "cpmdc"
path = "cpmdc"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "hash command is absent");
    assert_eq!(
        fs::read_to_string(cons.join("subprojects/potentials.wrap")).unwrap(),
        body
    );
}

fn m_eigen() {
    let root = tmp();
    let seams = init(&root, "seams");
    write_file(
        &seams,
        "subprojects/eigen.wrap",
        "[wrap-git]\nurl = https://github.com/eigen/eigen.git\nrevision = v3.4.0\n",
    );
    commit_all(&seams, "wrap");
    branch_new(&seams, "bump");
    ahead(&seams);
    let out = plan(
        &root,
        r#"
[[node]]
id = "seams"
repo = "seams"
path = "seams"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    assert!(!out
        .report
        .lines()
        .any(|l| l.starts_with("edge:") && l.contains("eigen")));
}

fn m_pub_empty() {
    let root = tmp();
    let repo = init(&root, "rfc9162");
    write_file(&repo, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&repo, "lib");
    git(&repo, &["tag", "v0.8.1"]);
    let cons = init(&root, "eb-stack");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg("eb-stack", "[dependencies]\nrfc9162 = \"=0.8.1\"\n"),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "publish-rfc9162"
kind = "gate"
gate = "publish"
repo = "rfc9162"
path = "rfc9162"
crate = "rfc9162"
version = "0.8.1"

[[node]]
id = "eb-stack"
repo = "eb-stack"
path = "eb-stack"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "tag is not a publish");
    not_has(&out.script, "cargo update -p 'rfc9162'");
}

fn m_pub_record() {
    let root = tmp();
    let repo = init(&root, "rfc9162");
    write_file(&repo, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&repo, "lib");
    let cons = init(&root, "eb-stack");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg("eb-stack", "[dependencies]\nrfc9162 = \"=0.8.1\"\n"),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[publish]]
crate = "rfc9162"
version = "0.8.1"

[[node]]
id = "publish-rfc9162"
kind = "gate"
gate = "publish"
repo = "rfc9162"
path = "rfc9162"
crate = "rfc9162"
version = "0.8.1"

[[node]]
id = "eb-stack"
repo = "eb-stack"
path = "eb-stack"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.script, "cargo update -p 'rfc9162'");
}

fn m_git_not_pub() {
    let root = tmp();
    let up = init(&root, "rgpot");
    write_file(&up, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&up, "a");
    let (sha, _new) = same_tree(&up);
    branch_new(&up, "topic");
    let cons = init(&root, "anneal");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "anneal",
            &format!("[dependencies]\nrgpot-pair = {{ git = \"https://github.com/example/rgpot\", rev = \"{sha}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "rgpot"
repo = "rgpot"
path = "rgpot"
base = "develop"
branch = "topic"

[[node]]
id = "anneal"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "edge: rgpot -> anneal cargo");
    not_has(&out.report, "registry");
    has(&out.script, "cargo update -p 'rgpot-pair'");
}

fn m_ungated() {
    let root = tmp();
    let stack = init(&root, "eb-stack");
    write_file(
        &stack,
        "src/rebuild.h",
        "#define REBUILD_SET_SCHEMA_VERSION 5\n",
    );
    commit_all(&stack, "schema");
    let logs = init(&root, "eb-keep-logs");
    write_file(&logs, "src/logs.h", "schema_version = 5\n");
    commit_all(&logs, "logs");
    let out = plan(
        &root,
        r#"
[[node]]
id = "eb-stack"
repo = "eb-stack"
path = "eb-stack"
base = "develop"
branch = "develop"

[[node]]
id = "eb-keep-logs"
repo = "eb-keep-logs"
path = "eb-keep-logs"
base = "develop"
branch = "develop"

[[contract]]
producer = "eb-stack"
consumer = "eb-keep-logs"
compare = "integer"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "ungated: eb-keep-logs");
}

fn m_synthetic() {
    let root = tmp();
    let stack = init(&root, "eb-stack");
    write_file(
        &stack,
        "src/rebuild.h",
        "#define REBUILD_SET_SCHEMA_VERSION 5\n",
    );
    commit_all(&stack, "schema");
    let pipe = init(&root, "eb-pipeline");
    write_file(&pipe, "src/pipe.h", "#define REBUILD_SET_SCHEMA 4\n");
    commit_all(&pipe, "synthetic");
    let out = plan(
        &root,
        r#"
[[node]]
id = "eb-stack"
repo = "eb-stack"
path = "eb-stack"
base = "develop"
branch = "develop"

[[node]]
id = "eb-pipeline"
repo = "eb-pipeline"
path = "eb-pipeline"
base = "develop"
branch = "develop"

[[contract]]
producer = "eb-stack"
consumer = "eb-pipeline"
compare = "exact"
producer_path = "src/rebuild.h"
producer_symbol = "REBUILD_SET_SCHEMA_VERSION"
consumer_path = "src/pipe.h"
consumer_symbol = "REBUILD_SET_SCHEMA"
label = "synthetic"
"#,
        &[],
    );
    assert_eq!(out.code, 2, "{}", out.report);
    has(&out.report, "src/rebuild.h");
    has(&out.report, "src/pipe.h");
    has(&out.report, "synthetic");
    assert!(!out.script_path.exists());
}

fn m_claims() {
    let root = tmp();
    let g = init(&root, "rgmin");
    write_file(&g, "include/abi.h", "#define RGMIN_ABI_MINOR 21\n");
    commit_all(&g, "base");
    branch_new(&g, "one");
    write_file(&g, "include/abi.h", "#define RGMIN_ABI_MINOR 22\n");
    commit_all(&g, "22");
    checkout(&g, "develop");
    branch_new(&g, "two");
    write_file(&g, "include/abi.h", "#define RGMIN_ABI_MINOR 22\n");
    commit_all(&g, "22b");
    let out = plan(
        &root,
        r#"
[[node]]
id = "one"
repo = "rgmin"
path = "rgmin"
base = "develop"
branch = "one"

[[node]]
id = "two"
repo = "rgmin"
path = "rgmin"
base = "develop"
branch = "two"

[[claim]]
node = "one"
symbol = "RGMIN_ABI_MINOR"
path = "include/abi.h"

[[claim]]
node = "two"
symbol = "RGMIN_ABI_MINOR"
path = "include/abi.h"
"#,
        &[],
    );
    assert_eq!(out.code, 2, "{}", out.report);
    has(&out.report, "claim conflict:");
    has(&out.report, "one");
    has(&out.report, "two");
    assert!(!out.script_path.exists());
}

fn m_path() {
    let root = tmp();
    let cons = init(&root, "anneal");
    write_file(
        &cons,
        "Cargo.toml",
        "[package]\nname = \"anneal\"\nversion = \"0.1.0\"\n\n[patch.crates-io]\nmetatensor-sys = { path = \"vendor/metatensor-sys\" }\n",
    );
    commit_all(&cons, "patch");
    branch_new(&cons, "keep");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[crate_policy]]
crate = "metatensor-sys"
upstream = false

[[node]]
id = "anneal"
repo = "anneal"
path = "anneal"
base = "develop"
branch = "keep"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    not_has(&out.script, "vendor/metatensor-sys");
    has(&out.script, "refs/heads/keep'");
}

fn m_land() {
    let root = tmp();
    let eon = init(&root, "eon");
    branch_new(&eon, "fix/amsel-gate-single-lid");
    git(&eon, &["commit", "--allow-empty", "-qm", "hold"]);
    let cons = init(&root, "amsel");
    branch_new(&cons, "bump");
    git(&cons, &["commit", "--allow-empty", "-qm", "bump"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "eon"
repo = "eon"
path = "eon"
base = "develop"
branch = "fix/amsel-gate-single-lid"
land = false

[[node]]
id = "amsel"
repo = "amsel"
path = "amsel"
base = "develop"
branch = "bump"
needs = ["eon"]
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "edge: eon -> amsel needs");
    not_has(&out.script, "fix/amsel-gate-single-lid");
    not_has(&out.script, "refs/heads/bump'");
}

fn m_trailers() {
    let root = tmp();
    let up = init(&root, "ridley");
    write_file(&up, "src/lib.rs", "pub fn a() {}\n");
    commit_all(&up, "a");
    let (old, _new) = same_tree(&up);
    branch_new(&up, "main");
    let cons = init(&root, "desktop");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "desktop",
            &format!("[dependencies]\nridley-core = {{ git = \"https://github.com/ttech/ridley\", rev = \"{old}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "ridley"
repo = "ridley"
path = "ridley"
base = "develop"
branch = "main"

[[node]]
id = "desktop"
repo = "desktop"
path = "desktop"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.script, "git commit -m");
    not_has(&out.script, "Depends-on");
    not_has(&out.script, "Co-authored-by");
    not_has(&out.script, "gpgsig");
}

fn m_cycle() {
    let root = tmp();
    let repo = init(&root, "cycle");
    branch_new(&repo, "left");
    git(&repo, &["commit", "--allow-empty", "-qm", "left"]);
    checkout(&repo, "develop");
    branch_new(&repo, "right");
    git(&repo, &["commit", "--allow-empty", "-qm", "right"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "left"
repo = "cycle"
path = "cycle"
base = "develop"
branch = "left"
needs = ["right"]

[[node]]
id = "right"
repo = "cycle"
path = "cycle"
base = "develop"
branch = "right"
needs = ["left"]
"#,
        &[],
    );
    assert_eq!(out.code, 3, "{}", out.report);
    has(&out.report, "left");
    has(&out.report, "right");
    assert!(!out.script_path.exists());
}

fn m_rerun() {
    let root = tmp();
    let up = init(&root, "upstream");
    write_file(&up, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&up, "new");
    let (old, new) = same_tree(&up);
    let tree = rev(&up, "HEAD^{tree}");
    branch_new(&up, "up");
    let cons = init(&root, "consumer");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "consumer",
            &format!("[dependencies]\nupstream = {{ git = \"https://github.com/example/upstream\", rev = \"{old}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    fs::write(
        root.join("run.toml"),
        format!("[[done]]\nid = \"upstream\"\nlanded = true\nsha = \"{new}\"\ntree = \"{tree}\"\n"),
    )
    .unwrap();
    let out = plan(
        &root,
        r#"
[[node]]
id = "upstream"
repo = "upstream"
path = "upstream"
base = "develop"
branch = "up"

[[node]]
id = "consumer"
repo = "consumer"
path = "consumer"
base = "develop"
branch = "bump"
"#,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    not_has(&out.script, "refs/heads/up'");
    has(&out.script, "cargo update -p 'upstream'");
    has(&out.script, &new);
}

fn m_ambig() {
    let root = tmp();
    let up = init(&root, "lib");
    write_file(&up, "src/lib.rs", "pub fn x() {}\n");
    commit_all(&up, "c");
    let sha = rev(&up, "HEAD");
    git(&up, &["branch", "alpha"]);
    git(&up, &["branch", "beta"]);
    git(&up, &["reset", "--hard", "HEAD~1"]);
    let cons = init(&root, "consumer");
    write_file(
        &cons,
        "Cargo.toml",
        &cargo_pkg(
            "consumer",
            &format!("[dependencies]\nlib = {{ git = \"https://github.com/example/lib\", rev = \"{sha}\" }}\n"),
        ),
    );
    commit_all(&cons, "pin");
    branch_new(&cons, "bump");
    ahead(&cons);
    let out = plan(
        &root,
        r#"
[[node]]
id = "alpha"
repo = "lib"
path = "lib"
base = "develop"
branch = "alpha"

[[node]]
id = "beta"
repo = "lib"
path = "lib"
base = "develop"
branch = "beta"

[[node]]
id = "consumer"
repo = "consumer"
path = "consumer"
base = "develop"
branch = "bump"
"#,
        &[],
    );
    assert_eq!(out.code, 2, "{}", out.report);
    has(&out.report, "alpha");
    has(&out.report, "beta");
    assert!(!out.script_path.exists());
}

#[test]
fn pr_lookup_treats_any_state_and_stops_on_error() {
    let root = tmp();
    let repo = init(&root, "ttech");
    bare_at(&repo, &root.join("ttech.git"));
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "land"]);
    let out = plan(
        &root,
        r#"
[[node]]
id = "ttech"
repo = "ttech"
path = "ttech"
base = "develop"
branch = "land"
open_pr = true
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(
        &out.script,
        "gh pr list --head 'land' --base 'develop' --state all --json number",
    );
    has(&out.script, "|| exit 1");
    let list = out.script.find("gh pr list").unwrap();
    let create = out.script.find("gh pr create").unwrap();
    assert!(list < create, "{}", out.script);

    let stub_dir = root.join("bin");
    fs::create_dir_all(&stub_dir).unwrap();
    let gh = stub_dir.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
set -eu
state=open
prev=
for a in "$@"; do
    if [ "$prev" = "--state" ]; then
        state=$a
    fi
    prev=$a
done
if [ "$1" = pr ] && [ "$2" = list ]; then
    if [ "$state" != all ]; then
        printf '%s\n' '[]'
        exit 0
    fi
    if [ "${FAIL:-}" = 1 ]; then
        exit 1
    fi
    printf '%s\n' "$LIST"
    exit 0
fi
if [ "$1" = pr ] && [ "$2" = create ]; then
    touch "$MARK"
    exit 0
fi
exit 0
"#,
    )
    .unwrap();
    mode_exec(&gh);
    let path = format!("{}:{}", stub_dir.display(), std::env::var("PATH").unwrap());
    let mark = root.join("created");
    let run = |list: &str, fail: bool| {
        let _ = fs::remove_file(&mark);
        let mut cmd = Command::new("sh");
        cmd.arg(&out.script_path)
            .env("PATH", &path)
            .env("LIST", list)
            .env("MARK", &mark);
        if fail {
            cmd.env("FAIL", "1");
        }
        let status = cmd.status().unwrap();
        (status.success(), mark.exists())
    };
    let (ok, created) = run(r#"[{"number":4,"state":"CLOSED"}]"#, false);
    assert!(ok);
    assert!(
        !created,
        "create ran for a closed pull request\n{}",
        out.script
    );
    let (ok, created) = run(r#"[{"number":5,"state":"MERGED"}]"#, false);
    assert!(ok);
    assert!(
        !created,
        "create ran for a merged pull request\n{}",
        out.script
    );
    let (ok, created) = run("[]", true);
    assert!(!ok);
    assert!(!created, "create ran after a failed lookup\n{}", out.script);
    let (ok, created) = run("[]", false);
    assert!(ok);
    assert!(
        created,
        "create did not run when no pull request exists\n{}",
        out.script
    );
}

#[test]
fn head_is_pushed_before_gh_runs() {
    let gh = r#"#!/bin/sh
echo "$2" >> "$CALLS"
case $2 in
list) echo '[]' ;;
create) git --git-dir="$BARE" rev-parse -q --verify "refs/heads/$4" ;;
esac
"#;
    for sync in ["", "sync = \"no-ff\"\n"] {
        let root = tmp();
        let repo = init(&root, "app");
        let bare = root.join("app.git");
        bare_at(&repo, &bare);
        branch_new(&repo, "land");
        write_file(&repo, "land.txt", "1\n");
        commit_all(&repo, "land");
        checkout(&repo, "develop");
        write_file(&repo, "base.txt", "1\n");
        commit_all(&repo, "base");
        let ws = format!(
            "{}\nopen_pr = true\n{sync}",
            node("app", "app", "develop", "land").trim_end()
        );
        let out = plan(&root, &ws, &[]);
        assert_eq!(out.code, 0, "{}", out.report);
        assert_eq!(
            out.script.contains("git merge --no-ff"),
            !sync.is_empty(),
            "{}",
            out.script
        );
        let bin = root.join("bin");
        write_file(&bin, "gh", gh);
        mode_exec(&bin.join("gh"));
        let calls = root.join("calls");
        let run = || {
            Command::new("sh")
                .arg(&out.script_path)
                .env(
                    "PATH",
                    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
                )
                .env("CALLS", &calls)
                .env("BARE", &bare)
                .status()
                .unwrap()
                .success()
        };
        // Not a pre-receive hook: a git guard may set another core.hooksPath.
        git(&bare, &["config", "receive.hideRefs", "refs/heads/land"]);
        assert!(!run(), "{}", out.script);
        assert!(!calls.exists(), "gh ran after a refused push");
        git(&bare, &["config", "--unset", "receive.hideRefs"]);
        assert!(run(), "{}", out.script);
        assert_eq!(fs::read_to_string(&calls).unwrap(), "list\ncreate\n");
    }
}

#[test]
fn second_run_goes_on_from_the_pushed_commit() {
    let root = tmp();
    let link = init(&root, "link");
    write_file(&link, "lib.rs", "pub fn x() {}\n");
    commit_all(&link, "lib");
    let (old, new) = same_tree(&link);
    branch_new(&link, "main");
    bare_at(&link, &root.join("link.git"));
    let app = init(&root, "app");
    let wrap = "subprojects/link.wrap";
    write_file(
        &app,
        wrap,
        &format!("[wrap-git]\nurl = https://github.com/lode-org/link.git\nrevision = {old}\n"),
    );
    commit_all(&app, "wrap");
    let bare = root.join("app.git");
    bare_at(&app, &bare);
    branch_new(&app, "bump");
    write_file(&app, "bump.txt", "1\n");
    commit_all(&app, "work");
    let head = rev(&app, "HEAD");
    checkout(&app, "develop");
    write_file(&app, "base.txt", "1\n");
    commit_all(&app, "base");
    let calls = root.join("calls");
    let bin = root.join("bin");
    write_file(
        &bin,
        "gh",
        "#!/bin/sh\necho \"$2\" >> \"$CALLS\"\n[ -z \"$FAIL\" ] || exit 1\n[ \"$2\" != list ] || echo '[]'\n",
    );
    mode_exec(&bin.join("gh"));
    // The date gives the commits of each run their own hash.
    let run = |script: &Path, day: u32, fail: &str| {
        let _ = fs::remove_file(&calls);
        let ok = Command::new("sh")
            .arg(script)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("CALLS", &calls)
            .env("FAIL", fail)
            .env("GIT_COMMITTER_DATE", format!("2026-01-{day:02}T00:00:00Z"))
            .status()
            .unwrap()
            .success();
        (ok, fs::read_to_string(&calls).unwrap_or_default())
    };
    for sync in ["", "sync = \"no-ff\"\n"] {
        let ws = format!(
            "{}{}\nopen_pr = true\n{sync}",
            node("link", "link", "develop", "main"),
            node("app", "app", "develop", "bump").trim_end()
        );
        let first = plan(&root, &ws, &[]);
        assert_eq!(first.code, 0, "{}", first.report);
        assert_eq!(run(&first.script_path, 1, "1"), (false, "list\n".into()));
        let pushed = git(&bare, &["rev-parse", "bump"]);
        assert_ne!(pushed, head);
        has(
            &git(&bare, &["show", &format!("bump:{wrap}")]),
            &format!("revision = {new}"),
        );

        let done = (true, "list\ncreate\n".to_string());
        assert_eq!(run(&first.script_path, 2, ""), done, "{}", first.script);
        assert_eq!(git(&bare, &["rev-parse", "bump"]), pushed);
        let again = plan(&root, &ws, &[]);
        assert_eq!(again.code, 0, "{}", again.report);
        assert_eq!(run(&again.script_path, 3, ""), done, "{}", again.script);
        assert_eq!(git(&bare, &["rev-parse", "bump"]), pushed);

        // A branch that is behind still gets the push.
        git(&bare, &["update-ref", "refs/heads/bump", &head]);
        assert_eq!(run(&again.script_path, 4, ""), done, "{}", again.script);
        assert_ne!(git(&bare, &["rev-parse", "bump"]), head);

        // A commit of someone else on the branch is neither lost nor skipped over.
        checkout(&app, "develop");
        let tree = git(&app, &["rev-parse", "develop^{tree}"]);
        let other = git(&app, &["commit-tree", &tree, "-p", &head, "-m", "other"]);
        git(
            &app,
            &["push", "-qf", "origin", &format!("{other}:refs/heads/bump")],
        );
        assert_eq!(run(&again.script_path, 5, ""), (false, String::new()));
        assert_eq!(git(&bare, &["rev-parse", "bump"]), other);
        git(&bare, &["update-ref", "-d", "refs/heads/bump"]);
    }
}

#[test]
fn push_uses_the_verified_branch_object() {
    let root = tmp();
    let repo = init(&root, "box");
    branch_new(&repo, "land");
    git(&repo, &["commit", "--allow-empty", "-qm", "land"]);
    let land = rev(&repo, "HEAD");
    checkout(&repo, "develop");
    git(&repo, &["commit", "--allow-empty", "-qm", "other"]);
    let other = rev(&repo, "HEAD");
    assert_ne!(land, other);
    let bare = root.join("box.git");
    bare_at(&repo, &bare);
    let out = plan(
        &root,
        r#"
[[node]]
id = "box"
repo = "box"
path = "box"
base = "develop"
branch = "land"
"#,
        &[],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    has(
        &out.script,
        &format!("git push origin '{land}:refs/heads/land'"),
    );
    has(
        &out.script,
        &format!("test \"$(git rev-parse --verify 'refs/heads/land')\" = '{land}'"),
    );
    not_has(&out.script, "HEAD");
    let ran = Command::new("sh").arg(&out.script_path).status().unwrap();
    assert!(ran.success(), "{}", out.script);
    assert_eq!(git(&bare, &["rev-parse", "land"]), land);
    assert_ne!(git(&bare, &["rev-parse", "land"]), other);
}

#[test]
fn workspace_push_uses_the_exact_local_branch() {
    let root = tmp();
    let repo = init(&root, "app");
    let base = rev(&repo, "HEAD");
    git(&repo, &["update-ref", "refs/remotes/origin/develop", &base]);
    branch_new(&repo, "fix/replay");
    ahead(&repo);
    let tip = rev(&repo, "HEAD");
    git(&repo, &["tag", "fix/replay", &base]);
    git(
        &repo,
        &["update-ref", "refs/remotes/origin/fix/replay", &tip],
    );
    let plan_for = |branch: &str| {
        plan(
            &root,
            &format!(
                r#"
[[node]]
id = "app"
path = "app"
base = "refs/remotes/origin/develop"
branch = "{branch}"
lease = "{tip}"
"#
            ),
            &[],
        )
    };
    for branch in ["fix/replay", "refs/heads/fix/replay"] {
        let out = plan_for(branch);
        assert_eq!(out.code, 0, "{}", out.report);
        has(
            &out.script,
            &format!("git push origin '{tip}:refs/heads/fix/replay'"),
        );
        has(
            &out.script,
            "git rev-parse --verify 'refs/heads/fix/replay'",
        );
    }
    for branch in [
        "refs/remotes/origin/fix/replay",
        "origin/fix/replay",
        "refs/tags/fix/replay",
        "HEAD~0",
    ] {
        let out = plan_for(branch);
        assert_eq!(out.code, 1, "{}", out.report);
        has(&out.report, "local branch");
        assert!(!out.script_path.exists());
    }
    let observe = plan(
        &root,
        r#"
[[node]]
id = "app"
path = "app"
base = "refs/remotes/origin/develop"
branch = "refs/remotes/origin/fix/replay"
land = false
open_pr = false
"#,
        &[],
    );
    assert_eq!(observe.code, 0, "{}", observe.report);
    has(&observe.report, &format!("head sha: {tip}"));
    not_has(&observe.script, "git push");
}

fn node(id: &str, repo: &str, base: &str, branch: &str) -> String {
    format!(
        "[[node]]\nid = \"{id}\"\nrepo = \"{repo}\"\npath = \"{repo}\"\nbase = \"{base}\"\nbranch = \"{branch}\"\n\n"
    )
}

/// `develop` pins `old`, and one topic branch per name pins the rev beside it.
fn pin_heads(dir: &Path, old: &str, heads: &[(&str, &str)]) {
    let manifest = |sha: &str| {
        cargo_pkg(
            "app",
            &format!(
                "[dependencies]\nlinkcell = {{ git = \"https://github.com/lode-org/linkcell\", rev = \"{sha}\" }}\nserde = \"=1.0.0\"\nouter = {{ git = \"https://github.com/example/outer\", rev = \"{}\" }}\n",
                "ab".repeat(20)
            ),
        )
    };
    write_file(dir, "Cargo.toml", &manifest(old));
    write_file(dir, "Cargo.lock", "version = 4\n");
    commit_all(dir, "pins");
    for (name, sha) in heads {
        checkout(dir, "develop");
        branch_new(dir, name);
        write_file(dir, "Cargo.toml", &manifest(sha));
        write_file(dir, &format!("{name}.txt"), name);
        commit_all(dir, name);
    }
}

#[test]
fn every_node_of_one_clone_lists_its_pins() {
    let root = tmp();
    let link = init(&root, "linkcell");
    let old = rev(&link, "HEAD");
    branch_new(&link, "walk");
    ahead(&link);
    let walk = rev(&link, "HEAD");
    checkout(&link, "develop");
    branch_new(&link, "widths");
    git(&link, &["commit", "--allow-empty", "-qm", "widths"]);
    let widths = rev(&link, "HEAD");
    let app = init(&root, "app");
    pin_heads(&app, &old, &[("one", &walk), ("two", &widths)]);

    let ws = [
        node("walk", "linkcell", "develop", "walk"),
        node("widths", "linkcell", "develop", "widths"),
        node("one", "app", "develop", "one"),
        node("two", "app", "develop", "two"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    for (id, sha) in [("one", &walk), ("two", &widths)] {
        let want = format!("spec: commit {sha} dep: linkcell");
        assert!(
            out.report
                .lines()
                .any(|l| l.starts_with(&format!("pin: {id} ")) && l.ends_with(&want)),
            "{}",
            out.report
        );
    }
    has(&out.report, "edge: walk -> one cargo");
    has(&out.report, "edge: widths -> two cargo");
    not_has(&out.report, "edge: walk -> two");
    has(&out.report, "wave 1: walk, widths\nwave 2: one, two\n");
    assert_eq!(
        out.report
            .lines()
            .filter(|l| *l == "pin unmatched: outer")
            .count(),
        1,
        "{}",
        out.report
    );
}

#[test]
fn bumps_in_one_clone_keep_each_lock_on_its_own_branch() {
    let root = tmp();
    let link = init(&root, "linkcell");
    branch_new(&link, "walk");
    ahead(&link);
    let old = rev(&link, "HEAD");
    git(&link, &["commit", "--allow-empty", "-qm", "tip"]);
    let tip = rev(&link, "HEAD");
    let app = init(&root, "app");
    pin_heads(&app, &old, &[("one", &old), ("two", &old)]);
    let bare = root.join("app.git");
    bare_at(&app, &bare);
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"walk\"\nlanded = true\n",
    )
    .unwrap();
    let ws = [
        node("walk", "linkcell", "develop", "walk"),
        node("one", "app", "develop", "one"),
        node("two", "app", "develop", "two"),
    ]
    .concat();
    let out = plan(
        &root,
        &ws,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(out.code, 0, "{}", out.report);

    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        bin.join("cargo"),
        "#!/bin/sh\ngit log -1 --format=%s >> Cargo.lock\n",
    )
    .unwrap();
    mode_exec(&bin.join("cargo"));
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let ran = Command::new("sh")
        .arg(&out.script_path)
        .env("PATH", path)
        .status()
        .unwrap();
    assert!(ran.success(), "{}", out.script);
    for name in ["one", "two"] {
        has(&git(&bare, &["show", &format!("{name}:Cargo.toml")]), &tip);
        assert_eq!(
            git(&bare, &["show", &format!("{name}:Cargo.lock")]),
            format!("version = 4\n{name}")
        );
    }
    assert_eq!(
        git(&app, &["status", "--porcelain", "--untracked-files=no"]),
        ""
    );
}

#[test]
fn heads_that_follow_their_own_trunk_do_not_wait_for_each_other() {
    let root = tmp();
    let app = init(&root, "app");
    write_file(
        &app,
        "examples/use/Cargo.toml",
        &cargo_pkg(
            "use",
            "[dependencies]\napp = { git = \"https://github.com/example/app\", branch = \"develop\" }\n",
        ),
    );
    commit_all(&app, "example");
    for name in ["one", "two"] {
        checkout(&app, "develop");
        branch_new(&app, name);
        write_file(&app, name, name);
        commit_all(&app, name);
    }
    let ws = [
        node("one", "app", "develop", "one"),
        node("two", "app", "develop", "two"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "wave 1: one, two\n");
}

#[test]
fn wrap_file_waits_for_every_node_of_its_upstream() {
    let root = tmp();
    let up = init(&root, "potentials");
    for name in ["left", "right"] {
        checkout(&up, "develop");
        branch_new(&up, name);
        write_file(&up, name, name);
        commit_all(&up, name);
    }
    let cons = init(&root, "cpmdc");
    write_file(
        &cons,
        "subprojects/potentials.wrap",
        "[wrap-file]\nsource_url = https://github.com/lode-org/potentials\nsource_hash = abcdef\n",
    );
    commit_all(&cons, "wrap");
    branch_new(&cons, "bump");
    ahead(&cons);
    let ws = [
        "hash_command = \"true\"\n\n".to_string(),
        node("left", "potentials", "develop", "left"),
        node("right", "potentials", "develop", "right"),
        node("cpmdc", "cpmdc", "develop", "bump"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "edge: left -> cpmdc meson");
    has(&out.report, "edge: right -> cpmdc meson");

    // Nodes that will not land beside `left` do not hold the consumer back.
    let left = node("left", "potentials", "develop", "left");
    let right = node("right", "potentials", "develop", "right");
    let cpmdc = node("cpmdc", "cpmdc", "develop", "bump");
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"left\"\nlanded = true\n",
    )
    .unwrap();
    for extra in ["land = false", "pr_state = \"closed\""] {
        let held = format!("{}\n{extra}\n\n", right.trim_end());
        let gate = "[[node]]\nid = \"release\"\nrepo = \"potentials\"\npath = \"potentials\"\ngate = \"tag\"\ntag = \"v9\"\n\n";
        let out = plan(
            &root,
            &format!("hash_command = \"true\"\n\n{gate}{held}{left}{cpmdc}"),
            &["--run", root.join("run.toml").to_str().unwrap()],
        );
        assert_eq!(out.code, 0, "{}", out.report);
        has(&out.report, "edge: left -> cpmdc meson");
        not_has(&out.report, "edge: right -> cpmdc");
        not_has(&out.report, "edge: release -> cpmdc");
        has(&out.script, "refs/heads/bump'");
    }
}

#[test]
fn records_fork_across_two_heads_of_one_clone() {
    let root = tmp();
    let repo = init(&root, "readcon");
    for name in ["writer", "reframe"] {
        checkout(&repo, "develop");
        branch_new(&repo, name);
        write_file(
            &repo,
            &format!("records/{name}.json"),
            "{ \"supersedes\": \"referee\" }\n",
        );
        commit_all(&repo, name);
    }
    let records =
        "[records]\nrepo = \"readcon\"\ndirectory = \"records\"\nfield = \"supersedes\"\n";
    let writer = node("writer", "readcon", "develop", "writer");
    let reframe = node("reframe", "readcon", "develop", "reframe");
    let fork = plan(&root, &format!("{writer}{reframe}{records}"), &[]);
    assert_eq!(fork.code, 2, "{}", fork.report);
    has(
        &fork.report,
        "supersedes fork: records/reframe.json records/writer.json",
    );

    let closed = reframe.trim_end().to_string() + "\npr_state = \"closed\"\n\n";
    let one = plan(&root, &format!("{writer}{closed}{records}"), &[]);
    assert_eq!(one.code, 0, "{}", one.report);
    has(&one.report, "record edge: referee -> writer");
}

#[test]
fn child_behind_its_parent_lands_in_a_later_wave() {
    let root = tmp();
    let app = init(&root, "app");
    branch_new(&app, "parent");
    write_file(&app, "parent.txt", "1\n");
    commit_all(&app, "parent");
    branch_new(&app, "child");
    write_file(&app, "child.txt", "1\n");
    commit_all(&app, "child");
    let head = rev(&app, "HEAD");
    branch_new(&app, "grandchild");
    write_file(&app, "grandchild.txt", "1\n");
    commit_all(&app, "grandchild");
    checkout(&app, "parent");
    write_file(&app, "parent.txt", "2\n");
    commit_all(&app, "parent moves");
    let tip = rev(&app, "HEAD");

    // Both spellings of the parent's branch name the same local head.
    for base in ["parent", "refs/heads/parent"] {
        let ws = [
            node("child", "app", base, "child"),
            node("grandchild", "app", "child", "grandchild"),
            node("parent", "app", "develop", "parent"),
        ]
        .concat();
        let out = plan(&root, &ws, &[]);
        assert_eq!(out.code, 0, "{}", out.report);
        has(&out.report, "behind: 1\nmerge-tree: clean\n");
        has(&out.report, &format!("restack: child {head} {tip}\n"));
        has(&out.report, "edge: parent -> child restack\n");
        has(
            &out.report,
            "wave 1: parent\nwave 2: child\nwave 3: grandchild\n",
        );
        has(&out.report, "batch 1 unordered: parent\n");
        not_has(&out.script, "refs/heads/child'");
    }
}

#[test]
fn child_already_inside_its_parent_makes_no_cycle() {
    let root = tmp();
    let app = init(&root, "app");
    branch_new(&app, "child");
    ahead(&app);
    branch_new(&app, "parent");
    git(&app, &["commit", "--allow-empty", "-qm", "parent"]);
    let ws = [
        node("child", "app", "parent", "child"),
        node("parent", "app", "develop", "parent"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    not_has(&out.report, "edge: parent -> child restack");
    has(&out.report, "edge: child -> parent ancestry");
}

/// `parent` and `child` stacked in one clone, and `last` on top of the child.
fn stack_of_three(root: &Path) -> String {
    let app = init(root, "app");
    for name in ["parent", "child", "last"] {
        branch_new(&app, name);
        write_file(&app, &format!("{name}.txt"), name);
        commit_all(&app, name);
    }
    checkout(&app, "develop");
    branch_new(&app, "free");
    ahead(&app);
    [
        node("child", "app", "parent", "child"),
        node("last", "app", "child", "last"),
        node("free", "app", "develop", "free"),
        node("parent", "app", "develop", "parent"),
    ]
    .concat()
}

#[test]
fn child_of_a_parent_that_cannot_land_is_in_no_wave() {
    let root = tmp();
    let ws = stack_of_three(&root);
    let open = plan(&root, &ws, &[]);
    has(
        &open.report,
        "wave 1: free, parent\nwave 2: child\nwave 3: last\n",
    );
    not_has(&open.report, "waits for: ");
    for (extra, why) in [
        ("pr_state = \"closed\"", "pull request is closed"),
        ("land = false", "land = false"),
        ("fix = true", "fix node"),
    ] {
        let out = plan(&root, &format!("{}\n{extra}\n", ws.trim_end()), &[]);
        assert_eq!(out.code, 0, "{}", out.report);
        has(&out.report, "waves: 1 max parallelism: 1\n");
        has(&out.report, "critical path: free\nwave 1: free\n\n");
        has(&out.report, &format!("waits for: parent ({why})\n"));
        has(&out.report, "waits for: child (waits too)\n");
        has(&out.report, "batch 1 unordered: free\n");
    }

    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"parent\"\nlanded = true\n",
    )
    .unwrap();
    let landed = plan(
        &root,
        &format!("{}\nland = false\n", ws.trim_end()),
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    has(&landed.report, "wave 1: child, free\nwave 2: last\n");
    not_has(&landed.report, "waits for: ");
}

/// `old` conflicts with develop, and `join` holds it merged with develop.
fn joined_pull_request(root: &Path) -> PathBuf {
    let app = init(root, "app");
    write_file(&app, "shared.txt", "one\n");
    commit_all(&app, "shared");
    branch_new(&app, "old");
    write_file(&app, "shared.txt", "old\n");
    commit_all(&app, "old");
    branch_new(&app, "next");
    write_file(&app, "next.txt", "next\n");
    commit_all(&app, "next");
    checkout(&app, "develop");
    write_file(&app, "shared.txt", "trunk\n");
    commit_all(&app, "trunk moves");
    checkout(&app, "old");
    git(&app, &["checkout", "-qb", "join"]);
    git(&app, &["merge", "-q", "-s", "ours", "develop"]);
    write_file(&app, "join.txt", "join\n");
    commit_all(&app, "join");
    app
}

#[test]
fn head_inside_a_pull_request_that_lands_is_covered_by_it() {
    let root = tmp();
    let app = joined_pull_request(&root);
    let tag = "[[node]]\nid = \"cut\"\nrepo = \"app\"\ngate = \"tag\"\ntag = \"v9\"\n\n";
    let old = node("old", "app", "develop", "old");
    let join = node("join", "app", "develop", "join");
    let next = node("next", "app", "old", "next");
    let ws = format!("{}\nneeds = [\"cut\"]\n\n{join}{next}{tag}", old.trim_end());
    let out = plan(&root, &ws, &["--strict"]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(
        &out.report,
        "covered by: join contains this head (merge-tree conflict)\n",
    );
    not_has(&out.report, "refused: ");
    not_has(&out.report, "waits for: ");
    // The gate that `old` needs holds up the node that brings `old` in, and
    // the pull request on top of `old` comes after it.
    has(&out.report, "wave 1: cut\nwave 2: join\nwave 3: next\n");
    not_has(&out.script, "refs/heads/old'");

    // Alone, or with a join that cannot land either, it stays refused.
    has(
        &plan(&root, &old, &[]).report,
        "refused: merge-tree conflict\n",
    );
    let held = format!("{old}{}\nland = false\n", join.trim_end());
    has(
        &plan(&root, &held, &[]).report,
        "refused: merge-tree conflict\n",
    );

    let secret = join.replace("\"join\"\nrepo", "\"secret\"\nrepo");
    let secret = format!("{old}{}\nprivate = true\n", secret.trim_end());
    plan(&root, &secret, &["--public"]);
    let public = fs::read_to_string(root.join("out.public.org")).unwrap();
    has(&public, "covered by: a private node contains this head");
    not_has(&public, "covered by: secret");

    // A stack is no cover: its tip lands on the branch that conflicts.
    checkout(&app, "develop");
    let stack = plan(&root, &format!("{old}{next}"), &[]);
    has(&stack.report, "waits for: old (merge-tree conflict)\n");
    not_has(&stack.report, "covered by: ");
}

#[test]
fn stack_whose_cover_contains_the_follow_up_has_no_cycle() {
    let root = tmp();
    let app = joined_pull_request(&root);
    // `all` holds `old`, `next` on top of it, and `tip` on top of that.
    checkout(&app, "next");
    branch_new(&app, "tip");
    write_file(&app, "tip.txt", "tip\n");
    commit_all(&app, "tip");
    git(&app, &["checkout", "-qb", "all"]);
    git(&app, &["merge", "-q", "-s", "ours", "develop"]);
    write_file(&app, "all.txt", "all\n");
    commit_all(&app, "all");
    checkout(&app, "develop");

    let old = node("old", "app", "develop", "old");
    let next = node("next", "app", "old", "next");
    let tip = node("tip", "app", "next", "tip");
    let all = node("all", "app", "develop", "all");
    let out = plan(&root, &format!("{old}{next}{tip}{all}"), &["--strict"]);
    assert_eq!(out.code, 0, "{}", out.report);
    not_has(&out.report, "cycle");
    has(&out.report, "wave 1: all\n");
    has(&out.report, "waves: 1 ");
    has(
        &out.report,
        "covered by: all contains this head (and one that it waits for)\n",
    );

    // A held follow-up holds the cover up, and makes no cycle either.
    for held in ["land = false", "lease = \"HEAD~1\"", "fix = true"] {
        let next = format!("{}\n{held}\n\n", next.trim_end());
        let out = plan(&root, &format!("{old}{next}{tip}{all}"), &[]);
        assert_ne!(out.code, 3, "{held}: {}", out.report);
        not_has(&out.report, "cycle");
        has(&out.report, "waits for: next (");
    }

    // Based on the trunk, but declared to come after `old`.
    let next = format!(
        "{}\nneeds = [\"old\"]\n\n",
        node("next", "app", "develop", "tip").trim_end()
    );
    let out = plan(&root, &format!("{old}{next}{all}"), &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "wave 1: all\n");
    has(&out.report, "waves: 1 ");
}

#[test]
fn cover_inside_a_larger_cover_passes_its_place_on() {
    let root = tmp();
    let app = joined_pull_request(&root);
    // `join` covers `old`, and `all` brings in `join` with the `other` it needs.
    checkout(&app, "develop");
    let first = git(&app, &["rev-list", "--max-parents=0", "HEAD"]);
    git(&app, &["checkout", "-qb", "other", first.trim()]);
    write_file(&app, "shared.txt", "other\n");
    commit_all(&app, "other");
    checkout(&app, "develop");
    branch_new(&app, "side");
    write_file(&app, "side.txt", "side\n");
    commit_all(&app, "side");
    checkout(&app, "join");
    git(&app, &["checkout", "-qb", "all"]);
    git(&app, &["merge", "-q", "-s", "ours", "other", "side"]);
    write_file(&app, "all.txt", "all\n");
    commit_all(&app, "all");
    checkout(&app, "develop");
    branch_new(&app, "later");
    write_file(&app, "later.txt", "later\n");
    commit_all(&app, "later");

    let needs = |id: &str, on: &str| {
        let text = node(id, "app", "develop", id);
        format!("{}\nneeds = [\"{on}\"]\n\n", text.trim_end())
    };
    let ws = [
        node("old", "app", "develop", "old"),
        node("other", "app", "develop", "other"),
        needs("join", "other"),
        node("all", "app", "develop", "all"),
        needs("later", "old"),
        // Inside `all`, but not inside `join`.
        node("side", "app", "develop", "side")
            .trim_end()
            .to_string()
            + "\nneeds = [\"old\"]\n",
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "wave 1: all\nwave 2: later\n");
    not_has(&out.report, "waits for: ");
}

#[test]
fn cover_that_is_held_later_gives_way_to_one_that_lands() {
    let root = tmp();
    let app = joined_pull_request(&root);
    checkout(&app, "old");
    git(&app, &["checkout", "-qb", "large"]);
    git(&app, &["merge", "-q", "-s", "ours", "develop"]);
    for name in ["large", "larger"] {
        write_file(&app, &format!("{name}.txt"), name);
        commit_all(&app, name);
    }
    checkout(&app, "develop");
    let old = node("old", "app", "develop", "old");
    let join = node("join", "app", "develop", "join");
    let large = node("large", "app", "develop", "large");
    // A contract holds `join`, which is known only after the pins were read.
    let held = "[[contract]]\nproducer = \"old\"\nconsumer = \"join\"\ncompare = \"callers\"\npaths = [\"none.h\"]\n";
    let out = plan(&root, &format!("{old}{join}{large}{held}"), &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "covered by: large contains this head");
    not_has(&out.report, "covered by: join");
    has(&out.report, "wave 1: large\n");
    assert_eq!(out.report.matches("caller paths untouched").count(), 1);

    let out = plan(&root, &format!("{old}{join}{held}"), &[]);
    has(&out.report, "refused: merge-tree conflict\n");
    not_has(&out.report, "covered by: ");
}

#[test]
fn trunk_with_a_pull_request_of_its_own_is_no_stack() {
    let root = tmp();
    let app = joined_pull_request(&root);
    git(&app, &["branch", "main", "develop~1"]);
    let ws = [
        node("release", "app", "main", "develop"),
        node("old", "app", "develop", "old"),
        node("join", "app", "develop", "join"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "covered by: join contains this head");
    not_has(&out.report, "refused: ");
}

#[test]
fn head_inside_a_cover_keeps_its_wait_when_it_lands_elsewhere() {
    let root = tmp();
    let app = joined_pull_request(&root);
    git(&app, &["branch", "release", "develop"]);
    checkout(&app, "develop");
    branch_new(&app, "side");
    write_file(&app, "side.txt", "side\n");
    commit_all(&app, "side");
    checkout(&app, "join");
    git(&app, &["merge", "-q", "side", "-m", "side"]);
    checkout(&app, "develop");
    let side = node("side", "app", "release", "side");
    let ws = [
        node("old", "app", "develop", "old"),
        format!("{}\nneeds = [\"old\"]\n\n", side.trim_end()),
        node("join", "app", "develop", "join"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "wave 1: join\nwave 2: side\n");
}

#[test]
fn cover_of_a_waiting_head_comes_in_with_the_larger_cover() {
    let root = tmp();
    let app = joined_pull_request(&root);
    // `mid` covers `other`, which needs `old`. `all` holds all three.
    let first = git(&app, &["rev-list", "--max-parents=0", "HEAD"]);
    git(&app, &["checkout", "-qb", "other", first.trim()]);
    write_file(&app, "shared.txt", "other\n");
    commit_all(&app, "other");
    git(&app, &["checkout", "-qb", "mid"]);
    git(&app, &["merge", "-q", "-s", "ours", "develop"]);
    write_file(&app, "mid.txt", "mid\n");
    commit_all(&app, "mid");
    checkout(&app, "join");
    git(&app, &["checkout", "-qb", "all"]);
    git(&app, &["merge", "-q", "-s", "ours", "mid"]);
    write_file(&app, "all.txt", "all\n");
    commit_all(&app, "all");
    checkout(&app, "develop");
    let other = node("other", "app", "develop", "other");
    let ws = [
        node("old", "app", "develop", "old"),
        format!("{}\nneeds = [\"old\"]\n\n", other.trim_end()),
        node("mid", "app", "develop", "mid"),
        node("all", "app", "develop", "all"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "wave 1: all\n");
    has(&out.report, "waves: 1 ");
}

#[test]
fn trunk_of_origin_is_the_trunk_for_a_covered_node() {
    let root = tmp();
    let app = joined_pull_request(&root);
    git(
        &app,
        &["update-ref", "refs/remotes/origin/develop", "develop"],
    );
    git(&app, &["update-ref", "refs/remotes/origin/join", "join"]);
    for (old, join) in [
        ("origin/develop", "develop"),
        ("develop", "origin/develop"),
        ("refs/remotes/origin/develop", "refs/heads/develop"),
    ] {
        let ws = node("old", "app", old, "old") + &node("join", "app", join, "join");
        let out = plan(&root, &ws, &[]);
        has(&out.report, "covered by: join contains this head");
        has(&out.report, "wave 1: join\n");
    }

    // A node that brings the trunk itself to origin is no stack below `join`.
    let trunk = node("trunk", "app", "origin/develop", "develop");
    let ws = node("old", "app", "origin/develop", "old")
        + &node("join", "app", "origin/develop", "join")
        + &trunk;
    has(
        &plan(&root, &ws, &[]).report,
        "covered by: join contains this head",
    );

    // Both land on the branch of an open node, also when origin names it.
    let mid = node("mid", "app", "develop", "develop-2");
    git(&app, &["branch", "develop-2", "develop"]);
    git(
        &app,
        &["update-ref", "refs/remotes/origin/develop-2", "develop"],
    );
    let join = node("join", "app", "origin/develop-2", "join");
    let old = node("old", "app", "develop-2", "old");
    let same = plan(&root, &format!("{old}{join}{mid}"), &[]);
    has(&same.report, "covered by: join contains this head");

    // `old` was to go to a branch that has ended, and `join` goes on a stack.
    git(&app, &["branch", "ended", "develop"]);
    let old = node("old", "app", "ended", "old");
    let old = format!(
        "{}\nbase_pr = 7\nbase_pr_state = \"closed\"\n\n",
        old.trim_end()
    );
    let stack = plan(&root, &format!("{old}{join}{mid}"), &[]);
    not_has(&stack.report, "covered by: ");
    let trunk = plan(&root, &format!("{old}{join}"), &[]);
    has(&trunk.report, "covered by: join contains this head");
}

#[test]
fn head_for_another_trunk_is_not_covered() {
    let root = tmp();
    let app = joined_pull_request(&root);
    git(&app, &["branch", "release", "develop"]);
    let join = node("join", "app", "develop", "join");
    let old = node("old", "app", "release", "old");
    let out = plan(&root, &format!("{old}{join}"), &[]);
    has(&out.report, "refused: merge-tree conflict\n");
    not_has(&out.report, "covered by: ");

    let ended = format!(
        "{}\nbase_pr = 7\nbase_pr_state = \"closed\"\n\n{join}",
        old.trim_end()
    );
    let out = plan(&root, &ended, &[]);
    has(
        &out.report,
        "covered by: join contains this head (base pull request 7 is closed, merge-tree conflict)\n",
    );
    has(&out.report, "wave 1: join\n");
}

#[test]
fn public_report_does_not_name_the_private_node_waited_for() {
    let root = tmp();
    let ws = stack_of_three(&root);
    let ws = format!(
        "{}\nland = false\nprivate = true\n",
        ws.replace("\"parent\"\nrepo", "\"secret\"\nrepo")
            .trim_end()
    );
    let out = plan(&root, &ws, &["--public"]);
    assert_eq!(out.code, 2, "{}", out.report);
    has(&out.report, "waits for: a private node\n");
    let public = fs::read_to_string(root.join("out.public.org")).unwrap();
    has(&public, "waits for: a private node\n");
    not_has(&public, "secret");
}

#[test]
fn public_report_names_no_private_repository() {
    let root = tmp();
    for repo in ["shop", "vault"] {
        let dir = init(&root, repo);
        branch_new(&dir, "fix/a");
        git(&dir, &["commit", "--allow-empty", "-qm", "a"]);
    }
    let ws = format!(
        "manual = [\"tell the owners of vault and vault-docs\"]\n\n{}\n{}\nprivate = true\n",
        node("shop-1", "shop", "develop", "fix/a"),
        node("vault-1", "vault", "develop", "fix/a").trim_end(),
    );
    let out = plan(&root, &ws, &["--public"]);
    assert_eq!(out.code, 0, "{}", out.report);
    has(&out.report, "batch 1 unordered: shop-1, vault-1\n");
    has(
        &out.report,
        "manual: tell the owners of vault and vault-docs\n",
    );
    let public = fs::read_to_string(root.join("out.public.org")).unwrap();
    has(&public, "batch 1 unordered: shop-1\n");
    has(
        &public,
        "manual: tell the owners of (private) and vault-docs\n",
    );
    not_has(&public, "vault-1");

    let ws = ws.replace("id = \"shop-1\"", "id = \"shop-1\"\nprivate = true");
    plan(&root, &ws, &["--public"]);
    let public = fs::read_to_string(root.join("out.public.org")).unwrap();
    not_has(&public, "* Batches");
}

#[test]
fn depends_on_names_whole_ids() {
    let root = tmp();
    let app = init(&root, "app");
    let ids = ["d-1", "d-12", "walk", "feat/walk", "v1"];
    for id in ids {
        checkout(&app, "develop");
        branch_new(&app, &format!("b-{}", id.replace('/', "-")));
        write_file(&app, &format!("{}.txt", id.replace('/', "-")), id);
        commit_all(&app, "work");
    }
    let nodes: String = ids
        .iter()
        .map(|id| node(id, "app", "develop", &format!("b-{}", id.replace('/', "-"))))
        .collect();
    for (line, want) in [
        ("Depends-on: d-12", vec!["d-12"]),
        ("Depends-on: d-1", vec!["d-1"]),
        ("depends-on d-1, d-12.", vec!["d-1", "d-12"]),
        ("Depends-on: feat/walk", vec!["feat/walk"]),
        ("Depends-on: lode-org/walk", vec!["walk"]),
        ("Depends-on: d-123 v1.2 walker", vec![]),
    ] {
        checkout(&app, "develop");
        git(&app, &["checkout", "-q", "-B", "user"]);
        write_file(&app, "user.txt", line);
        commit_all(&app, &format!("user\n\n{line}"));
        let ws = format!("{nodes}{}", node("user", "app", "develop", "user"));
        let out = plan(&root, &ws, &[]);
        assert_eq!(out.code, 0, "{}", out.report);
        let got: Vec<&str> = out
            .report
            .lines()
            .filter_map(|l| l.strip_prefix("edge: ")?.strip_suffix(" -> user needs"))
            .collect();
        assert_eq!(got, want, "{line}");
    }
}

/// The `file:line` of every pin of `id`, with its spec and name.
fn pins_of(report: &str, id: &str) -> Vec<String> {
    report
        .lines()
        .filter_map(|l| l.strip_prefix(&format!("pin: {id} ")))
        .map(str::to_string)
        .collect()
}

#[test]
fn branch_pins_of_one_manifest_are_all_rewritten() {
    let root = tmp();
    let mut nodes = String::new();
    let mut shas = Vec::new();
    for name in ["grid", "walk"] {
        let up = init(&root, name);
        branch_new(&up, "topic");
        write_file(&up, "x.txt", name);
        commit_all(&up, name);
        shas.push(rev(&up, "HEAD"));
        checkout(&up, "develop");
        git(&up, &["merge", "-q", "--ff-only", "topic"]);
        nodes += &node(name, name, "develop", "topic");
    }
    let tool = init(&root, "tool");
    branch_new(&tool, "topic");
    git(&tool, &["commit", "--allow-empty", "-qm", "early"]);
    let mid = rev(&tool, "HEAD");
    git(&tool, &["commit", "--allow-empty", "-qm", "late"]);
    let late = rev(&tool, "HEAD");
    nodes += &node("tool", "tool", "develop", "topic");

    let app = init(&root, "app");
    let manifest = |grid: &str, walk: &str, dev: &str, tool: &str| {
        cargo_pkg(
            "app",
            &format!(
                "# grid and walk follow a topic\n[dependencies]\ngrid = {{ git = \"https://github.com/example/grid\", {grid} }}\ntool = {{ git = \"https://github.com/example/tool\", rev = \"{tool}\" }}\n\n[dependencies.walk]\ngit = \"https://github.com/example/walk\"\n{walk}\n\n[dev-dependencies]\ngrid = {{ git = \"https://github.com/example/grid\", {dev} }}\n"
            ),
        )
    };
    let text = manifest(
        "branch = \"topic\"",
        "branch=\"topic\"",
        "branch = 'topic'",
        &mid,
    );
    write_file(&app, "Cargo.toml", &text);
    commit_all(&app, "pins");
    branch_new(&app, "bump");
    write_file(&app, "bump.txt", "1\n");
    commit_all(&app, "bump");
    checkout(&app, "develop");
    write_file(
        &app,
        "Cargo.toml",
        &format!("{text}\n[features]\nextra = []\n"),
    );
    commit_all(&app, "a feature");
    checkout(&app, "bump");
    let bare = root.join("app.git");
    bare_at(&app, &bare);
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"tool\"\nlanded = true\n",
    )
    .unwrap();
    let ws = format!(
        "{nodes}{}\nsync = \"no-ff\"\n",
        node("app", "app", "develop", "bump").trim_end()
    );
    let out = plan(
        &root,
        &ws,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let line = |want: &str, nth: usize| {
        text.lines()
            .enumerate()
            .filter(|(_, l)| l.contains(want))
            .nth(nth)
            .unwrap()
            .0
            + 1
    };
    assert_eq!(
        pins_of(&out.report, "app"),
        [
            format!(
                "Cargo.toml:{} spec: branch topic dep: grid",
                line("grid = {", 0)
            ),
            format!(
                "Cargo.toml:{} spec: commit {mid} dep: tool",
                line("tool = {", 0)
            ),
            format!(
                "Cargo.toml:{} spec: branch topic dep: walk",
                line("branch=", 0)
            ),
            format!(
                "Cargo.toml:{} spec: branch topic dep: grid",
                line("grid = {", 1)
            ),
        ]
    );

    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("cargo"), "#!/bin/sh\n").unwrap();
    mode_exec(&bin.join("cargo"));
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let ran = Command::new("sh")
        .arg(&out.script_path)
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}\n{}",
        out.script,
        String::from_utf8_lossy(&ran.stderr)
    );
    let rev_of = |sha: &str| format!("rev = \"{sha}\"");
    assert_eq!(
        git(&bare, &["show", "bump:Cargo.toml"]).trim_end(),
        format!(
            "{}\n[features]\nextra = []",
            manifest(
                &rev_of(&shas[0]),
                &rev_of(&shas[1]),
                &rev_of(&shas[0]),
                &late
            )
        )
    );
}

#[test]
fn cargo_pins_are_on_their_own_lines() {
    let root = tmp();
    let app = init(&root, "app");
    let sha = "ab".repeat(20);
    write_file(
        &app,
        "Cargo.toml",
        &format!(
            "# one, two and serde\n[package]\nname = \"app\"\nversion = \"0.1.0\"\ndescription = \"serde\"\n\n[package.metadata]\none-rev = \"{sha}\"\ntwo-rev = \"{sha}\"\n\n[dependencies]\none = {{ git = \"https://github.com/example/pair\", rev = \"{sha}\" }}\nserde_json = \"=1.0.1\"\nserde = \"=1.0.0\"\nlocal = {{ path = \"local\" }}\n\n[dependencies.two]\ngit = \"https://github.com/example/pair\"\nrev = \"{sha}\"\n"
        ),
    );
    commit_all(&app, "pins");
    branch_new(&app, "bump");
    ahead(&app);
    let ws = format!(
        "metadata_rev = [\"one-rev\", \"two-rev\"]\n\n{}",
        node("app", "app", "develop", "bump")
    );
    let out = plan(&root, &ws, &[]);
    let mut lines: Vec<String> = pins_of(&out.report, "app")
        .iter()
        .map(|p| {
            let at = p
                .split(' ')
                .next()
                .unwrap()
                .trim_start_matches("Cargo.toml:");
            format!("{at} {}", p.rsplit(' ').next().unwrap())
        })
        .collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            "12 one",
            "13 serde_json",
            "14 serde",
            "15 local",
            "19 two",
            "8 one",
            "9 two"
        ],
        "{}",
        out.report
    );
}

#[test]
fn vendored_pin_files_are_listed_and_ordered() {
    let root = tmp();
    let conf = init(&root, "rgconf");
    branch_new(&conf, "axes");
    ahead(&conf);
    let axes = rev(&conf, "HEAD");
    git(&conf, &["commit", "--allow-empty", "-qm", "more"]);
    let tip = rev(&conf, "HEAD");
    let cell = init(&root, "linkcell");
    branch_new(&cell, "walk");
    ahead(&cell);
    let walk = rev(&cell, "HEAD");
    let far = "cd".repeat(20);

    let app = init(&root, "app");
    write_file(
        &app,
        "rpc/schema.pin",
        &format!(
            "# a comment = here\n[rgconf]\nurl = https://github.com/example/rgconf.git\nrevision = {axes}\nschema = a.capnp\n\n[other]\nurl = https://github.com/example/other\nrevision = v2\n"
        ),
    );
    write_file(
        &app,
        "third_party/linkcell/PIN",
        &format!(
            "linkcell {walk}\npath include/linkcell.h\nurl https://github.com/example/linkcell\n"
        ),
    );
    write_file(
        &app,
        "sub/third_party/lepton/PIN",
        &format!("# engine\nopenmm 8.6.0 {far}\nurl https://github.com/openmm/openmm\n"),
    );
    write_file(&app, "third_party/kernel/PIN", &format!("kernel {far}\n"));
    write_file(&app, "third_party/PIN", &format!("stray {far}\n"));
    write_file(&app, "docs/PIN", &format!("stray {far}\n"));
    commit_all(&app, "pins");
    branch_new(&app, "bump");
    ahead(&app);
    let ws = [
        node("axes", "rgconf", "develop", "axes"),
        node("walk", "linkcell", "develop", "walk"),
        node("app", "app", "develop", "bump"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    let mut pins = pins_of(&out.report, "app");
    pins.sort();
    assert_eq!(
        pins,
        [
            format!("rpc/schema.pin:4 spec: commit {axes} dep: rgconf"),
            "rpc/schema.pin:9 spec: tag v2 dep: other".to_string(),
            format!("sub/third_party/lepton/PIN:2 spec: commit {far} dep: openmm"),
            format!("third_party/kernel/PIN:1 spec: commit {far} dep: kernel"),
            format!("third_party/linkcell/PIN:1 spec: commit {walk} dep: linkcell"),
        ]
    );
    has(&out.report, "edge: axes -> app vendored\n");
    has(&out.report, "edge: walk -> app vendored\n");
    has(
        &out.report,
        &format!("vendored: rpc/schema.pin is at {axes}, axes is at {tip}\n"),
    );
    has(&out.report, "wave 1: axes, walk\nwave 2: app\n");
    has(&out.report, "pin unmatched: openmm\n");

    // The copied files move with the pin, so the script leaves both alone.
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"axes\"\nlanded = true\n[[done]]\nid = \"walk\"\nlanded = true\n",
    )
    .unwrap();
    let ready = plan(
        &root,
        &ws,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(ready.code, 0, "{}", ready.report);
    has(&ready.script, "refs/heads/bump'");
    not_has(&ready.script, "schema.pin");
}

#[test]
fn a_bump_brings_the_cargo_lock_along() {
    let root = tmp();
    let lib = |name: &str| {
        let repo = init(&root, name);
        let links = format!("version = \"0.1.0\"\nlinks = \"{name}\"\n");
        write_file(
            &repo,
            "Cargo.toml",
            &cargo_pkg(name, "").replace("version = \"0.1.0\"\n", &links),
        );
        write_file(&repo, "build.rs", "fn main() {}\n");
        write_file(&repo, "src/lib.rs", "");
        commit_all(&repo, "lib");
        branch_new(&repo, "topic");
        write_file(&repo, "one.txt", "1\n");
        commit_all(&repo, "one");
        let mid = rev(&repo, "HEAD");
        write_file(&repo, "two.txt", "2\n");
        commit_all(&repo, "two");
        (
            format!("git = \"file://{}\"", repo.display()),
            mid,
            rev(&repo, "HEAD"),
        )
    };
    let (grid, _, grid_tip) = lib("grid");
    let (walk, walk_mid, walk_tip) = lib("walk");

    let cargo_home = root.join("cargo-home");
    let cargo = |dir: &Path, args: &[&str]| {
        let out = Command::new("cargo")
            .args(args)
            .current_dir(dir)
            .env("CARGO_HOME", &cargo_home)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?} {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    // `links` lets one lock hold only one grid, so both members have to move
    // before cargo finds a lock. The tool has a lock of its own.
    let app = init(&root, "app");
    let on_topic = format!("[dependencies]\ngrid = {{ {grid}, branch = \"topic\" }}\n");
    write_file(
        &app,
        "Cargo.toml",
        &cargo_pkg(
            "app",
            &format!(
                "[workspace]\nmembers = [\"part\"]\nexclude = [\"tool\"]\n\n[workspace.dependencies]\nwalk = {{ {walk}, rev = \"{}\" }}\n\n{on_topic}walk.workspace = true\n",
                &walk_mid[..7]
            ),
        ),
    );
    write_file(&app, "src/lib.rs", "");
    write_file(&app, "part/Cargo.toml", &cargo_pkg("part", &on_topic));
    write_file(&app, "part/src/lib.rs", "");
    write_file(
        &app,
        "tool/Cargo.toml",
        &cargo_pkg("tool", &on_topic.replace("[dep", "[target.'cfg(unix)'.dep")),
    );
    write_file(&app, "tool/src/lib.rs", "");
    cargo(&app, &["generate-lockfile"]);
    cargo(&app.join("tool"), &["generate-lockfile"]);
    // Cargo does not read a lock inside a member.
    write_file(&app, "part/Cargo.lock", "version = 4\n");
    commit_all(&app, "app");
    branch_new(&app, "bump");
    write_file(&app, "bump.txt", "1\n");
    commit_all(&app, "bump");
    let bare = root.join("app.git");
    bare_at(&app, &bare);

    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"grid\"\nlanded = true\n[[done]]\nid = \"walk\"\nlanded = true\n",
    )
    .unwrap();
    let ws = [
        node("grid", "grid", "develop", "topic"),
        node("walk", "walk", "develop", "topic"),
        node("app", "app", "develop", "bump").replace(
            "id = \"app\"",
            "id = \"app\"\ncompanions = [\"Cargo.lock\"]",
        ),
    ]
    .concat();
    let out = plan(
        &root,
        &ws,
        &["--run", root.join("run.toml").to_str().unwrap()],
    );
    assert_eq!(out.code, 0, "{}", out.report);
    let ran = Command::new("sh")
        .arg(&out.script_path)
        .env("CARGO_HOME", &cargo_home)
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}\n{}",
        out.script,
        String::from_utf8_lossy(&ran.stderr)
    );

    let pushed = root.join("pushed");
    let from = bare.to_str().unwrap();
    let to = pushed.to_str().unwrap();
    git(&root, &["clone", "-q", "-b", "bump", from, to]);
    for dir in [pushed.clone(), pushed.join("tool")] {
        let lock = fs::read_to_string(dir.join("Cargo.lock")).unwrap();
        has(&lock, &format!("?rev={grid_tip}#{grid_tip}"));
        not_has(&lock, "branch=topic");
        cargo(&dir, &["check", "--locked", "--quiet"]);
    }
    let lock = fs::read_to_string(pushed.join("Cargo.lock")).unwrap();
    has(&lock, &format!("?rev={walk_tip}#{walk_tip}"));
    let left = fs::read_to_string(pushed.join("part/Cargo.lock")).unwrap();
    assert_eq!(left, "version = 4\n");
    assert_eq!(git(&app, &["status", "--porcelain"]), "");
}

#[test]
fn a_landed_tag_updates_the_lock_of_a_cargo_pin() {
    let root = tmp();
    init(&root, "grid");
    let gate =
        "[[node]]\nid = \"gate\"\nkind = \"gate\"\nrepo = \"grid\"\ngate = \"tag\"\ntag = \"v1\"\n";
    let app = init(&root, "app");
    let pin = "grid = { git = \"https://github.com/example/grid\", tag = \"v1\" }\n";
    write_file(
        &app,
        "Cargo.toml",
        &cargo_pkg("app", &format!("[dependencies]\n{pin}")),
    );
    write_file(
        &app,
        "subprojects/grid.wrap",
        "[wrap-git]\nurl = https://github.com/example/grid\nrevision = v1\n",
    );
    commit_all(&app, "pins");
    branch_new(&app, "bump");
    ahead(&app);
    fs::write(
        root.join("run.toml"),
        "[[done]]\nid = \"gate\"\nlanded = true\n",
    )
    .unwrap();
    let run = root.join("run.toml");
    let ws = format!("{gate}{}", node("app", "app", "develop", "bump"));
    let bare = plan(&root, &ws, &["--run", run.to_str().unwrap()]);
    assert_eq!(bare.code, 0, "{}", bare.report);
    has(&bare.report, "edge: gate -> app tag\n");
    not_has(&bare.script, "cargo ");
    not_has(&bare.script, "zig ");

    write_file(&app, "Cargo.lock", "version = 4\n");
    commit_all(&app, "lock");
    let locked = plan(&root, &ws, &["--run", run.to_str().unwrap()]);
    assert_eq!(locked.code, 0, "{}", locked.report);
    has(
        &locked.script,
        "cargo update --workspace\ngit add -- 'Cargo.lock'\n",
    );
    not_has(&locked.script, "zig ");
}

#[test]
fn pins_of_every_cargo_section_and_pin_file_are_read() {
    let root = tmp();
    let grid = init(&root, "grid");
    branch_new(&grid, "topic");
    ahead(&grid);
    let sha = rev(&grid, "HEAD");
    let far = "cd".repeat(20);
    let app = init(&root, "app");
    let git_at = |name: &str, key: &str| {
        format!("{name} = {{ git = \"https://github.com/example/{name}\", {key} }}\n")
    };
    write_file(
        &app,
        "Cargo.toml",
        &format!(
            "[workspace]\n[workspace.dependencies]\n{}[target.'cfg(unix)'.dependencies]\n{}[target.x86_64-pc-windows-msvc.dev-dependencies]\n{}[target.'cfg(windows)'.build-dependencies]\n{}",
            git_at("grid", &format!("rev = \"{sha}\"")),
            git_at("walk", "branch = \"topic\""),
            git_at("cell", "tag = \"v2\""),
            "serde = \"=1.0.0\"\n",
        ),
    );
    write_file(
        &app,
        "engine/orcac.h.pin",
        &format!("# copied\nupstream: example/grid include/grid.h\nabi: 1\ncommit: {sha}\n"),
    );
    write_file(
        &app,
        "docs/stills.pin",
        &format!("example/stills {far} v5\n"),
    );
    write_file(&app, "docs/engine.pin", &format!("commit = {far}\n"));
    write_file(
        &app,
        "docs/tight.pin",
        &format!("[cell]\nurl=https://github.com/example/grid\nrevision={sha}\n"),
    );
    write_file(&app, "docs/other.pin", "just words: here\n");
    commit_all(&app, "pins");
    branch_new(&app, "bump");
    ahead(&app);
    let ws = [
        node("grid", "grid", "develop", "topic"),
        node("app", "app", "develop", "bump"),
    ]
    .concat();
    let out = plan(&root, &ws, &[]);
    assert_eq!(out.code, 0, "{}", out.report);
    let mut pins = pins_of(&out.report, "app");
    pins.sort();
    assert_eq!(
        pins,
        [
            format!("Cargo.toml:3 spec: commit {sha} dep: grid"),
            "Cargo.toml:5 spec: branch topic dep: walk".to_string(),
            "Cargo.toml:7 spec: tag v2 dep: cell".to_string(),
            "Cargo.toml:9 spec: version =1.0.0 dep: serde".to_string(),
            format!("docs/engine.pin:1 spec: commit {far} dep: engine"),
            format!("docs/stills.pin:1 spec: commit {far} dep: stills"),
            format!("docs/tight.pin:3 spec: commit {sha} dep: cell"),
            format!("engine/orcac.h.pin:4 spec: commit {sha} dep: grid"),
        ]
    );
    has(&out.report, "edge: grid -> app cargo\n");
    has(&out.report, "edge: grid -> app vendored\n");
    not_has(&out.report, "pin unmatched: cell");
    not_has(&out.report, "pin unmatched: grid");
}

#[test]
fn a_git_pin_without_a_ref_follows_the_default_branch() {
    let root = tmp();
    let grid = init(&root, "grid");
    let bare = root.join("grid.git");
    bare_at(&grid, &bare);
    git(&grid, &["push", "-q", "origin", "develop"]);
    branch_new(&grid, "topic");
    ahead(&grid);
    let app = init(&root, "app");
    let text = cargo_pkg(
        "app",
        "[dependencies]\nfar = { git = \"https://github.com/example/far\", version = \"=1.0.0\" }\n\n[dependencies.cells]\npackage = \"grid\"\ngit = \"https://github.com/example/grid\"\n",
    );
    write_file(&app, "Cargo.toml", &text);
    write_file(&app, "Cargo.lock", "version = 4\n");
    commit_all(&app, "pins");
    branch_new(&app, "bump");
    ahead(&app);
    let line = |want: &str| text.lines().position(|l| l.contains(want)).unwrap() + 1;
    let pins = |report: &str, branch: &str| {
        assert_eq!(
            pins_of(report, "app"),
            [
                format!(
                    "Cargo.toml:{} spec: branch {branch} dep: cells",
                    line("example/grid")
                ),
                format!("Cargo.toml:{} spec: branch HEAD dep: far", line("far =")),
            ]
        );
    };
    let app_node = node("app", "app", "develop", "bump");
    let topic = format!("{}{app_node}", node("grid", "grid", "develop", "topic"));

    let unknown = plan(&root, &topic, &[]);
    assert_eq!(unknown.code, 0, "{}", unknown.report);
    pins(&unknown.report, "HEAD");
    has(&unknown.report, "pin unmatched: far\n");
    has(&unknown.report, "default branch unknown: cells\n");
    not_has(&unknown.report, "edge: grid -> app");

    git(
        &grid,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/develop",
        ],
    );
    let known = plan(&root, &topic, &[]);
    assert_eq!(known.code, 0, "{}", known.report);
    pins(&known.report, "develop");
    has(&known.report, "edge: grid -> app branch\n");
    has(&known.report, "wave 1: grid\nwave 2: app\n");
    not_has(&known.report, "default branch unknown");

    // The node lands the default branch itself.
    let run = root.join("run.toml");
    fs::write(&run, "[[done]]\nid = \"grid\"\nlanded = true\n").unwrap();
    git(&grid, &["branch", "release", "develop"]);
    checkout(&grid, "develop");
    ahead(&grid);
    let trunk = format!("{}{app_node}", node("grid", "grid", "release", "develop"));
    let landed = plan(&root, &trunk, &["--run", run.to_str().unwrap()]);
    assert_eq!(landed.code, 0, "{}", landed.report);
    has(&landed.report, "edge: grid -> app cargo\n");
    has(&landed.script, "cargo update -p 'grid'\n");
    has(&landed.script, "git add -- 'Cargo.toml' 'Cargo.lock'\n");
    not_has(&landed.script, "rev = ");

    // A bare clone has the default branch as its HEAD.
    fs::remove_dir_all(&grid).unwrap();
    git(&bare, &["symbolic-ref", "HEAD", "refs/heads/develop"]);
    let cloned = topic
        .replace("path = \"grid\"", "path = \"grid.git\"")
        .replace("branch = \"topic\"", "branch = \"develop\"");
    let cloned = plan(&root, &cloned, &[]);
    assert_eq!(cloned.code, 0, "{}", cloned.report);
    pins(&cloned.report, "develop");
}

#[test]
fn a_branch_pin_matches_every_spelling_of_the_branch() {
    let root = tmp();
    let grid = init(&root, "grid");
    let trunk = rev(&grid, "develop");
    git(
        &grid,
        &["update-ref", "refs/remotes/origin/develop", &trunk],
    );
    git(&grid, &["update-ref", "refs/remotes/fork/develop", &trunk]);
    branch_new(&grid, "topic");
    ahead(&grid);
    for (name, branch) in [("app", "develop"), ("near", "topic")] {
        let app = init(&root, name);
        let pin = format!(
            "[dependencies]\ngrid = {{ git = \"https://github.com/example/grid\", branch = \"{branch}\" }}\n"
        );
        write_file(&app, "Cargo.toml", &cargo_pkg(name, &pin));
        commit_all(&app, "pin");
        branch_new(&app, "bump");
        ahead(&app);
    }
    let report = |name: &str, base: &str, branch: &str| {
        let ws = [
            node("grid", "grid", base, branch),
            node("app", name, "develop", "bump"),
        ]
        .concat();
        let out = plan(&root, &ws, &[]);
        assert_eq!(out.code, 0, "{}", out.report);
        out.report
    };
    for base in [
        "develop",
        "refs/heads/develop",
        "refs/remotes/origin/develop",
        "refs/remotes/fork/develop",
        "origin/develop",
    ] {
        let got = report("app", base, "topic");
        has(&got, "edge: grid -> app branch\n");
        has(&got, "wave 1: grid\nwave 2: app\n");
    }
    for branch in ["topic", "refs/heads/topic"] {
        let got = report("near", "develop", branch);
        has(&got, "edge: grid -> app cargo\n");
    }

    // The trunk against itself lands nothing, but a local trunk that is ahead of
    // the remote one does.
    for (base, branch) in [
        ("develop", "refs/heads/develop"),
        ("refs/heads/develop", "develop"),
    ] {
        not_has(&report("app", base, branch), "edge: grid -> app");
    }
    let tracking = "refs/remotes/origin/develop";
    for base in [tracking, "develop"] {
        let ws = [
            node("grid", "grid", base, tracking).replace("\n\n", "\nland = false\n\n"),
            node("app", "app", "develop", "bump"),
        ]
        .concat();
        let out = plan(&root, &ws, &[]);
        assert_eq!(out.code, 0, "{}", out.report);
        not_has(&out.report, "edge: grid -> app");
        has(&out.script, "git push origin");
    }
    checkout(&grid, "develop");
    ahead(&grid);
    let got = report("app", "refs/remotes/origin/develop", "develop");
    has(&got, "edge: grid -> app cargo\n");
}

#[test]
fn gh_gets_the_branch_name_of_the_base() {
    let root = tmp();
    let app = init(&root, "app");
    branch_new(&app, "parent");
    ahead(&app);
    let tip = rev(&app, "HEAD");
    git(&app, &["update-ref", "refs/remotes/origin/parent", &tip]);
    branch_new(&app, "child");
    write_file(&app, "child.txt", "1\n");
    commit_all(&app, "child");
    // The remote parent is a commit of its own, whatever the local one is at.
    checkout(&app, "parent");
    write_file(&app, "parent.txt", "1\n");
    commit_all(&app, "more");
    let parent = node("parent", "app", "develop", "parent");
    for base in [
        "parent",
        "refs/heads/parent",
        "refs/remotes/origin/parent",
        "origin/parent",
    ] {
        let child = node("child", "app", base, "child");
        let alone = plan(
            &root,
            &format!("{}\nopen_pr = true\n", child.trim_end()),
            &[],
        );
        assert_eq!(alone.code, 0, "{}", alone.report);
        has(
            &alone.script,
            "gh pr list --head 'child' --base 'parent' --state all",
        );
        has(
            &alone.script,
            "gh pr create --head 'child' --base 'parent' --title 'child'\n",
        );
        let both = plan(&root, &format!("{parent}{child}"), &[]);
        assert_eq!(both.code, 0, "{}", both.report);
        assert_eq!(
            both.report.contains("edge: parent -> child restack\n"),
            !base.contains("origin/"),
            "{}",
            both.report
        );
    }
}
