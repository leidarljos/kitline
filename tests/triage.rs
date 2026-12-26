use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn tmp() -> PathBuf {
    let n = N.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("kitline-triage-test-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_at(path: &Path) {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/triage/init.sh");
    let out = Command::new("sh").arg(&script).arg(path).output().unwrap();
    assert!(
        out.status.success(),
        "fixture\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fixture(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    init_at(&repo);
    repo
}

fn cells(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            cur.push(b'\\');
            cur.push(bytes[i + 1]);
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            out.push(trim_pad(&cur));
            cur.clear();
            i += 1;
            continue;
        }
        cur.push(bytes[i]);
        i += 1;
    }
    out.push(trim_pad(&cur));
    if out.first().is_some_and(String::is_empty) {
        out.remove(0);
    }
    if out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

fn trim_pad(raw: &[u8]) -> String {
    let mut start = 0;
    let mut end = raw.len();
    while start < end && (raw[start] == b' ' || raw[start] == b'\t') {
        start += 1;
    }
    while end > start && (raw[end - 1] == b' ' || raw[end - 1] == b'\t') {
        end -= 1;
    }
    std::str::from_utf8(&raw[start..end])
        .map(str::to_string)
        .unwrap_or_default()
}

fn cell_text(cell: &str) -> String {
    let raw = unescape_cell(cell);
    match String::from_utf8(raw) {
        Ok(text) => text,
        Err(err) => escape_cell(&err.into_bytes()),
    }
}

fn unescape_cell(cell: &str) -> Vec<u8> {
    let b = cell.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        assert!(i + 1 < b.len(), "truncated escape");
        i += 1;
        match b[i] {
            b'\\' => out.push(b'\\'),
            b'|' => out.push(b'|'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'0'..=b'7' => {
                assert!(i + 2 < b.len(), "truncated octal");
                let digits = &b[i..i + 3];
                assert!(
                    digits.iter().all(|d| (b'0'..=b'7').contains(d)),
                    "bad octal"
                );
                let val = u16::from(digits[0] - b'0') * 64
                    + u16::from(digits[1] - b'0') * 8
                    + u16::from(digits[2] - b'0');
                assert!(val <= 255, "octal out of range");
                out.push(val as u8);
                i += 2;
            }
            other => panic!("unknown escape {other}"),
        }
        i += 1;
    }
    out
}

fn escape_cell(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let end = raw.len().saturating_sub(1);
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b' ' && (i == 0 || i == end) {
            push_octal(&mut out, raw[i]);
            i += 1;
            continue;
        }
        match raw[i] {
            b'\\' => {
                out.push_str("\\\\");
                i += 1;
            }
            b'|' => {
                out.push_str("\\|");
                i += 1;
            }
            b'\n' => {
                out.push_str("\\n");
                i += 1;
            }
            b'\r' => {
                out.push_str("\\r");
                i += 1;
            }
            b'\t' => {
                out.push_str("\\t");
                i += 1;
            }
            b if b < 0x20 || b == 0x7f => {
                push_octal(&mut out, b);
                i += 1;
            }
            b if b < 0x80 => {
                out.push(b as char);
                i += 1;
            }
            _ => {
                let width = utf8_len(raw[i]);
                if width > 1
                    && i + width <= raw.len()
                    && std::str::from_utf8(&raw[i..i + width]).is_ok()
                {
                    out.push_str(std::str::from_utf8(&raw[i..i + width]).unwrap());
                    i += width;
                } else {
                    push_octal(&mut out, raw[i]);
                    i += 1;
                }
            }
        }
    }
    out
}

fn push_octal(out: &mut String, b: u8) {
    out.push('\\');
    out.push(char::from(b'0' + (b >> 6)));
    out.push(char::from(b'0' + ((b >> 3) & 7)));
    out.push(char::from(b'0' + (b & 7)));
}

fn utf8_len(b: u8) -> usize {
    match b {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 0,
    }
}

fn git_raw(dir: &Path, args: &[&[u8]]) -> Vec<u8> {
    let os: Vec<&OsStr> = args.iter().map(|a| OsStr::from_bytes(a)).collect();
    let out = Command::new("git")
        .args(os)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

// Keep ref names as bytes throughout the fixture, including the one
// that cannot be represented as a UTF-8 command argument.
fn set_branch_tip(repo: &Path, name: &[u8], oid: &[u8]) {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new("git")
        .args(["update-ref", "--stdin", "-z"])
        .current_dir(repo)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let request = [b"update ".as_slice(), name, b"\0", oid, b"\0\0"].concat();
    child.stdin.take().unwrap().write_all(&request).unwrap();
    assert!(child.wait().unwrap().success());
}

fn move_drop(repo: &Path, name: &[u8], base: &[u8]) {
    git_raw(repo, &[b"checkout", b"-q", b"--detach", base]);
    fs::write(repo.join("moved.txt"), b"moved\n").unwrap();
    git_raw(repo, &[b"add", b"moved.txt"]);
    git_raw(repo, &[b"commit", b"-qm", b"move the drop head"]);
    let tip = fs::read_to_string(repo.join(".git/HEAD")).unwrap();
    let tip = tip.trim().as_bytes().to_vec();
    assert_eq!(tip.len(), 40, "{}", String::from_utf8_lossy(&tip));
    set_branch_tip(repo, name, &tip);
}

fn verify_names(plan: &Path, needle: &str) {
    let again = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", plan.to_str().unwrap()])
        .output()
        .unwrap();
    assert_ne!(again.status.code(), Some(0));
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(err.contains(needle), "{err}");
}

fn dash(cell: &str) -> bool {
    !cell.is_empty() && cell.chars().all(|c| c == '-' || c == '+')
}

struct Plan {
    header: BTreeMap<String, String>,
    rows: BTreeMap<String, BTreeMap<String, String>>,
    section: BTreeMap<String, String>,
}

fn parse(text: &str) -> Plan {
    let mut header = BTreeMap::new();
    let mut rows = BTreeMap::new();
    let mut section_of = BTreeMap::new();
    let mut section = String::new();
    let mut cols: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#+") {
            if let Some((key, value)) = rest.split_once(':') {
                let value = value.strip_prefix(' ').unwrap_or(value);
                let value = if key == "repo" || key == "trunk" {
                    cell_text(value)
                } else {
                    value.to_string()
                };
                header.insert(key.to_string(), value);
            }
            continue;
        }
        if let Some(title) = line.strip_prefix("* ") {
            section = title.trim().to_string();
            cols.clear();
            continue;
        }
        if section.is_empty() || !line.starts_with('|') {
            continue;
        }
        let got = cells(line);
        if got.is_empty() || got.iter().all(|c| dash(c)) {
            continue;
        }
        let got: Vec<String> = got.iter().map(|c| cell_text(c)).collect();
        if cols.is_empty() {
            cols = got;
            continue;
        }
        let mut map = BTreeMap::new();
        for (i, cell) in got.iter().enumerate() {
            if let Some(name) = cols.get(i) {
                map.insert(name.clone(), cell.clone());
            }
        }
        let branch = map.get("branch").cloned().unwrap_or_default();
        assert!(!branch.is_empty(), "row without branch\n{text}");
        assert!(section_of.insert(branch.clone(), section.clone()).is_none());
        rows.insert(branch, map);
    }
    Plan {
        header,
        rows,
        section: section_of,
    }
}

fn triage(repo: &Path, out: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "grade/keep/*",
            "--out",
            out.to_str().unwrap(),
        ])
        .current_dir(out.parent().unwrap())
        .output()
        .unwrap()
}

/// grade/<grade>/<bucket>[/slug], plus the named heads this round adds.
fn label(short: &str) -> (String, String) {
    if short == "v1" {
        return ("patch-equal".into(), "drop".into());
    }
    if short == "HEAD" {
        return ("open".into(), "rest".into());
    }
    if short == "--output=x" || short == "grade/open/dates" {
        return ("open".into(), "rest".into());
    }
    if short == "grade/open/space" || short == "grade/open/lead" {
        return ("open".into(), "rebase".into());
    }
    if short.ends_with('\u{00a0}') {
        return ("ancestor".into(), "drop".into());
    }
    if short.chars().any(|c| c == '\u{00a0}') {
        return ("open".into(), "rest".into());
    }
    if short.contains('|') {
        return ("open".into(), "rest".into());
    }
    if short.contains('\\') {
        return ("ancestor".into(), "drop".into());
    }
    let mut parts = short.split('/');
    assert_eq!(parts.next(), Some("grade"), "{short}");
    let grade = parts.next().unwrap_or("").to_string();
    let bucket = parts.next().unwrap_or("").to_string();
    assert!(!grade.is_empty() && !bucket.is_empty(), "{short}");
    (grade, bucket)
}

fn bucket_title(bucket: &str) -> &'static str {
    match bucket {
        "keep" => "KEEP",
        "drop" => "DROP",
        "rebase" => "REBASE",
        "rest" => "REST",
        "unsorted" => "UNSORTED",
        other => panic!("bucket {other}"),
    }
}

/// P21: every labelled head lands in the grade its name says.
#[test]
fn p21_fixture_grades_match_labels() {
    let root = tmp();
    let repo = fixture(&root);
    let before_refs = fs::read(repo.join(".git/packed-refs")).unwrap_or_default();
    let before_head = fs::read(repo.join(".git/HEAD")).unwrap();
    let before_index = fs::read(repo.join(".git/index")).unwrap();
    let before_names = git(
        &repo,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    );
    let plan_path = root.join("plan.org");
    let ran = triage(&repo, &plan_path);
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(fs::read(repo.join(".git/HEAD")).unwrap(), before_head);
    assert_eq!(fs::read(repo.join(".git/index")).unwrap(), before_index);
    assert_eq!(
        fs::read(repo.join(".git/packed-refs")).unwrap_or_default(),
        before_refs
    );
    assert_eq!(
        git(
            &repo,
            &["for-each-ref", "--format=%(refname) %(objectname)"]
        ),
        before_names
    );
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");

    let text = fs::read_to_string(&plan_path).unwrap();
    let plan = parse(&text);
    assert_eq!(
        plan.header.get("version").map(String::as_str),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        plan.header.get("repo").map(String::as_str),
        repo.canonicalize().unwrap().to_str()
    );
    assert_eq!(plan.header.get("trunk").map(String::as_str), Some("main"));
    let trunk_sha = plan.header.get("trunk_sha").unwrap();
    assert_eq!(trunk_sha.len(), 40);
    let snap = plan.header.get("snapshot").unwrap();
    assert!(snap.starts_with("sha256:"), "{snap}");
    assert_eq!(snap.len(), "sha256:".len() + 64);

    let cwd = std::env::current_dir().unwrap();
    for path in [repo.join("x"), root.join("x"), cwd.join("x")] {
        assert!(!path.exists(), "created {}", path.display());
    }

    let mut seen = BTreeMap::new();
    for (branch, row) in &plan.rows {
        let section = plan.section.get(branch).unwrap();
        let short = branch
            .strip_prefix("refs/heads/")
            .unwrap_or_else(|| panic!("short name {branch}"));
        if short == "main" {
            assert_eq!(section, "KEEP");
            assert_eq!(row.get("grade").map(String::as_str), Some("keep"));
            assert_eq!(row.get("ahead").map(String::as_str), Some("0"));
            assert_eq!(row.get("behind").map(String::as_str), Some("0"));
            seen.insert(branch.clone(), section.clone());
            continue;
        }
        let (grade, bucket) = label(short);
        assert_eq!(
            row.get("grade").map(String::as_str),
            Some(grade.as_str()),
            "{branch}"
        );
        assert_eq!(section, bucket_title(&bucket), "{branch}");
        if grade != "unrelated" {
            assert!(!row.get("base").unwrap().is_empty(), "{branch}");
        }
        assert!(!row.get("author_old").unwrap().is_empty(), "{branch}");
        assert!(!row.get("author_new").unwrap().is_empty(), "{branch}");
        row.get("ahead").unwrap().parse::<u64>().unwrap();
        row.get("behind").unwrap().parse::<u64>().unwrap();
        seen.insert(branch.clone(), section.clone());
    }

    let noop = plan.rows.get("refs/heads/grade/no-op/drop").unwrap();
    assert!(noop.get("author_old").unwrap().starts_with("2020-01-07"));
    assert!(noop.get("author_new").unwrap().starts_with("2020-01-08"));
    assert_eq!(noop.get("check").map(String::as_str), Some("no-op"));
    assert!(!noop.get("evidence").unwrap().is_empty());

    let ancestor = plan.rows.get("refs/heads/grade/ancestor/drop").unwrap();
    assert_eq!(ancestor.get("ahead").map(String::as_str), Some("0"));
    assert_eq!(ancestor.get("check").map(String::as_str), Some("ancestor"));
    assert!(ancestor.get("evidence").unwrap().contains("is-ancestor"));

    let equal = plan.rows.get("refs/heads/grade/patch-equal/drop").unwrap();
    assert_eq!(equal.get("check").map(String::as_str), Some("patch-equal"));
    assert!(!equal.get("evidence").unwrap().is_empty());
    let reverted = plan.rows.get("refs/heads/grade/patch-equal/rest").unwrap();
    assert_eq!(reverted.get("check").map(String::as_str), Some(""));
    assert_eq!(
        reverted.get("reason").map(String::as_str),
        Some("merged then reverted or modified upstream")
    );

    let partial = plan.rows.get("refs/heads/grade/partial/rebase").unwrap();
    assert!(!partial.get("dropped").unwrap().is_empty());
    let conflict = plan.rows.get("refs/heads/grade/open/rebase").unwrap();
    assert_eq!(conflict.get("applies").map(String::as_str), Some("no"));
    assert!(conflict.get("conflicts").unwrap().contains("conflict.txt"));
    let applies = plan.rows.get("refs/heads/grade/open/rest").unwrap();
    assert_eq!(applies.get("applies").map(String::as_str), Some("yes"));
    assert!(applies.get("behind").unwrap().parse::<u64>().unwrap() > 0);

    for row in plan.rows.values() {
        if plan.section.get(row.get("branch").unwrap()).unwrap() == "DROP" {
            assert_eq!(row.get("grade"), row.get("check"));
            assert!(!row.get("evidence").unwrap().is_empty());
        }
    }

    let v1 = plan.rows.get("refs/heads/v1").unwrap();
    assert_eq!(v1.get("check").map(String::as_str), Some("patch-equal"));
    assert_ne!(
        v1.get("sha").map(String::as_str),
        Some(git(&repo, &["rev-parse", "refs/tags/v1"]).as_str()),
        "v1 was graded as the tag"
    );
    let span = plan.rows.get("refs/heads/grade/open/dates").unwrap();
    assert_eq!(
        span.get("author_old").map(String::as_str),
        Some("2020-01-02T00:00:00Z")
    );
    assert_eq!(
        span.get("author_new").map(String::as_str),
        Some("2020-01-01T23:00:00-05:00")
    );
    let space = plan.rows.get("refs/heads/grade/open/space").unwrap();
    assert_eq!(space.get("applies").map(String::as_str), Some("no"));
    assert!(
        space.get("conflicts").unwrap().contains("my file.txt"),
        "{space:?}"
    );
    let squashed = plan.rows.get("refs/heads/grade/squash-equal/rest").unwrap();
    assert_eq!(
        plan.section
            .get("refs/heads/grade/squash-equal/rest")
            .map(String::as_str),
        Some("REST")
    );
    assert_eq!(
        squashed.get("grade").map(String::as_str),
        Some("squash-equal")
    );
    let lead = plan.rows.get("refs/heads/grade/open/lead").unwrap();
    assert_eq!(
        plan.section
            .get("refs/heads/grade/open/lead")
            .map(String::as_str),
        Some("REBASE")
    );
    assert_eq!(lead.get("grade").map(String::as_str), Some("open"));
    assert_eq!(lead.get("conflicts").map(String::as_str), Some(" foo.txt"));
    let orphan = plan
        .rows
        .get("refs/heads/grade/unrelated/unsorted")
        .unwrap();
    assert_eq!(orphan.get("reason").map(String::as_str), Some("unrelated"));
    assert!(plan.rows.keys().any(|k| k.contains('\u{00a0}')));
    assert!(plan.rows.contains_key("refs/heads/--output=x"));
    assert!(plan.rows.contains_key("refs/heads/HEAD"));
    let trail = format!("refs/heads/trail{}", '\u{00a0}');
    assert_eq!(
        plan.section.get(&trail).map(String::as_str),
        Some("DROP"),
        "{trail:?}"
    );
    assert_eq!(
        plan.rows
            .get(&trail)
            .unwrap()
            .get("grade")
            .map(String::as_str),
        Some("ancestor")
    );
    assert_eq!(
        plan.section.get("refs/heads/foo|bar").map(String::as_str),
        Some("REST")
    );
    assert_eq!(
        plan.rows
            .get("refs/heads/foo|bar")
            .unwrap()
            .get("grade")
            .map(String::as_str),
        Some("open")
    );
    let bad = "refs/heads/bad\\377name";
    assert_eq!(plan.section.get(bad).map(String::as_str), Some("DROP"));
    assert_eq!(
        plan.rows.get(bad).unwrap().get("grade").map(String::as_str),
        Some("ancestor")
    );
    assert_eq!(unescape_cell(bad), b"refs/heads/bad\xffname");

    let listed = git_raw(
        &repo,
        &[b"for-each-ref", b"--format=%(refname)", b"refs/heads"],
    );
    let mut names: Vec<Vec<u8>> = listed
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| l.to_vec())
        .collect();
    names.sort();
    let mut planned: Vec<Vec<u8>> = plan.rows.keys().map(|k| unescape_cell(k)).collect();
    planned.sort();
    assert_eq!(planned, names);
    for key in ["keep", "drop", "rebase", "rest", "unsorted"] {
        let n = seen
            .values()
            .filter(|s| s.eq_ignore_ascii_case(key))
            .count();
        assert_eq!(
            plan.header.get(key).map(String::as_str),
            Some(n.to_string()).as_deref()
        );
    }
}

/// P22: verify passes on a fresh plan and fails after a DROP head moves.
#[test]
fn p22_verify_fails_after_drop_moves() {
    let root = tmp();
    let repo = fixture(&root);
    let plan_path = root.join("plan.org");
    let ran = triage(&repo, &plan_path);
    assert_eq!(
        ran.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let verify = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", plan_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        verify.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );

    let text = fs::read_to_string(&plan_path).unwrap();
    let plan = parse(&text);
    assert_eq!(
        plan.section.get("refs/heads/v1").map(String::as_str),
        Some("DROP")
    );
    let trail = format!("refs/heads/trail{}", '\u{00a0}');
    assert_eq!(plan.section.get(&trail).map(String::as_str), Some("DROP"));
    let bad = "refs/heads/bad\\377name";
    assert_eq!(plan.section.get(bad).map(String::as_str), Some("DROP"));
    let trail_sha = plan
        .rows
        .get(&trail)
        .unwrap()
        .get("sha")
        .unwrap()
        .as_bytes()
        .to_vec();
    move_drop(&repo, trail.as_bytes(), &trail_sha);
    verify_names(&plan_path, &trail);
    set_branch_tip(&repo, trail.as_bytes(), &trail_sha);
    git_raw(&repo, &[b"checkout", b"-qf", b"main"]);
    let bad_sha = plan
        .rows
        .get(bad)
        .unwrap()
        .get("sha")
        .unwrap()
        .as_bytes()
        .to_vec();
    move_drop(&repo, b"refs/heads/bad\xffname", &bad_sha);
    verify_names(&plan_path, bad);
    set_branch_tip(&repo, b"refs/heads/bad\xffname", &bad_sha);
    git_raw(&repo, &[b"checkout", b"-qf", b"main"]);
    let tag = git(&repo, &["rev-parse", "refs/tags/v1"]);
    // checkout of the full ref detaches, so point the branch at the new commit.
    git(&repo, &["checkout", "-q", "--detach", "refs/heads/v1"]);
    fs::write(repo.join("moved.txt"), "moved\n").unwrap();
    git(&repo, &["add", "moved.txt"]);
    git(&repo, &["commit", "-qm", "move the drop head"]);
    let tip = fs::read_to_string(repo.join(".git/HEAD")).unwrap();
    let tip = tip.trim();
    assert_eq!(tip.len(), 40, "{tip}");
    git(&repo, &["update-ref", "refs/heads/v1", tip]);
    assert_eq!(git(&repo, &["rev-parse", "refs/tags/v1"]), tag);
    assert_ne!(git(&repo, &["rev-parse", "refs/heads/v1"]), tag);
    let again = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", plan_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_ne!(again.status.code(), Some(0));
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(err.contains("refs/heads/v1"), "{err}");

    // #+trunk is main plus U+00A0, a different head from main.
    let nbsp_trunk = format!("main{}", '\u{00a0}');
    let trunk_repo = root.join("trunk-repo");
    init_at(&trunk_repo);
    let main_sha = git(&trunk_repo, &["rev-parse", "refs/heads/main"]);
    let trunk_ref = format!("refs/heads/{nbsp_trunk}");
    git(&trunk_repo, &["update-ref", &trunk_ref, &main_sha]);
    let trunk_plan = root.join("trunk-plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            trunk_repo.to_str().unwrap(),
            "--trunk",
            &nbsp_trunk,
            "--keep",
            "grade/keep/*",
            "--out",
            trunk_plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let trunk_text = fs::read_to_string(&trunk_plan).unwrap();
    assert_eq!(
        parse(&trunk_text).header.get("trunk").map(String::as_str),
        Some(nbsp_trunk.as_str())
    );
    let tree = git(&trunk_repo, &["rev-parse", &format!("{main_sha}^{{tree}}")]);
    let orphan = git(&trunk_repo, &["commit-tree", &tree, "-m", "orphan"]);
    git(&trunk_repo, &["update-ref", &trunk_ref, &orphan]);
    assert_eq!(
        git(&trunk_repo, &["rev-parse", "refs/heads/main"]),
        main_sha
    );
    let moved_trunk = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", trunk_plan.to_str().unwrap()])
        .output()
        .unwrap();
    assert_ne!(moved_trunk.status.code(), Some(0));
    let err = String::from_utf8_lossy(&moved_trunk.stderr);
    assert!(err.contains("drop does not hold"), "{err}");

    // #+repo ends in U+00A0. The directory without that byte stays put.
    let plain_dir = root.join("rdir");
    let named_dir = root.join(format!("rdir{}", '\u{00a0}'));
    init_at(&plain_dir);
    init_at(&named_dir);
    let plain_v1 = git(&plain_dir, &["rev-parse", "refs/heads/v1"]);
    let repo_plan = root.join("repo-plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            named_dir.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "grade/keep/*",
            "--out",
            repo_plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let repo_text = fs::read_to_string(&repo_plan).unwrap();
    let recorded = parse(&repo_text).header.get("repo").unwrap().clone();
    assert_eq!(
        recorded.as_str(),
        named_dir.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(recorded.ends_with('\u{00a0}'), "{recorded}");
    let named_v1 = git(&named_dir, &["rev-parse", "--verify", "refs/heads/v1"]);
    move_drop(&named_dir, b"refs/heads/v1", named_v1.as_bytes());
    assert_ne!(git(&named_dir, &["rev-parse", "refs/heads/v1"]), named_v1);
    assert_eq!(git(&plain_dir, &["rev-parse", "refs/heads/v1"]), plain_v1);
    let moved_repo = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", repo_plan.to_str().unwrap()])
        .output()
        .unwrap();
    assert_ne!(moved_repo.status.code(), Some(0));
    let err = String::from_utf8_lossy(&moved_repo.stderr);
    assert!(err.contains("refs/heads/v1"), "{err}");
}

const ABSENT_SHA: &str = "fd1b44617b7bc06ff5de74efa74f204f9e81367c";

struct TopicPlan {
    root: PathBuf,
    plan: PathBuf,
    text: String,
    topic: String,
    main_sha: String,
    ahead: String,
    behind: String,
    snapshot: String,
}

fn verify_bin(plan: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", plan.to_str().unwrap()])
        .output()
        .unwrap()
}

fn commit_empty(repo: &Path, msg: &str) {
    git(repo, &["commit", "-q", "--allow-empty", "-m", msg]);
}

/// One topic commit on main. ahead is 1 and behind is 0.
fn topic_plan() -> TopicPlan {
    let root = tmp();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "rgoswami@ieee.org"]);
    git(&repo, &["config", "user.name", "Rohit Goswami"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    commit_empty(&repo, "root");
    commit_empty(&repo, "main");
    let main_sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "topic"]);
    commit_empty(&repo, "topic");
    let topic = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    assert_ne!(topic, main_sha);

    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan).unwrap();
    let fresh = verify_bin(&plan);
    assert_eq!(
        fresh.status.code(),
        Some(0),
        "fresh plan\n{}",
        String::from_utf8_lossy(&fresh.stderr)
    );
    let parsed = parse(&text);
    let row = parsed.rows.get("refs/heads/topic").expect(&text);
    let ahead = row.get("ahead").unwrap().clone();
    let behind = row.get("behind").unwrap().clone();
    assert_eq!(row.get("sha").map(String::as_str), Some(topic.as_str()));
    let counts = git(
        &repo,
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{main_sha}...{topic}"),
        ],
    );
    let mut parts = counts.split_whitespace();
    assert_eq!(parts.next(), Some(behind.as_str()));
    assert_eq!(parts.next(), Some(ahead.as_str()));
    assert_ne!(ahead, "99");
    assert_ne!(behind, "7");
    let snapshot = parsed.header.get("snapshot").unwrap().clone();
    assert!(snapshot.starts_with("sha256:"));
    TopicPlan {
        root,
        plan,
        text,
        topic,
        main_sha,
        ahead,
        behind,
        snapshot,
    }
}

fn join_row(cells: &[String]) -> String {
    let mut s = String::from("|");
    for cell in cells {
        s.push(' ');
        s.push_str(cell);
        s.push_str(" |");
    }
    s
}

fn set_cell(text: &str, branch: &str, column: &str, value: &str) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut header: Vec<String> = Vec::new();
    let mut found = false;
    for line in &mut lines {
        if line.starts_with("* ") {
            header.clear();
            continue;
        }
        if !line.starts_with('|') {
            continue;
        }
        let got = cells(line);
        if got.is_empty() || got.iter().all(|c| dash(c)) {
            continue;
        }
        if header.is_empty() {
            header = got;
            continue;
        }
        let Some(bi) = header.iter().position(|h| h == "branch") else {
            continue;
        };
        let Some(ci) = header.iter().position(|h| h == column) else {
            continue;
        };
        if got.get(bi).map(String::as_str) != Some(branch) {
            continue;
        }
        let mut next = got;
        next[ci] = value.to_string();
        *line = join_row(&next);
        found = true;
        break;
    }
    assert!(found, "no {column} cell for {branch}");
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn set_header(text: &str, key: &str, value: &str) -> String {
    let prefix = format!("#+{key}:");
    let mut out = String::new();
    let mut found = false;
    for line in text.lines() {
        if line.starts_with(&prefix) {
            out.push_str(&format!("#+{key}: {value}"));
            found = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    assert!(found, "no #+{key}");
    if !text.ends_with('\n') {
        out.pop();
    }
    out
}

fn assert_verify_names(plan: &Path, text: &str, needle: &str) {
    fs::write(plan, text).unwrap();
    let ran = verify_bin(plan);
    let err = String::from_utf8_lossy(&ran.stderr);
    assert_ne!(ran.status.code(), Some(0), "{err}");
    assert!(err.contains(needle), "{err}");
}

#[test]
fn verify_rejects_an_absent_branch_sha() {
    let fix = topic_plan();
    let object = Command::new("git")
        .args(["cat-file", "-e", ABSENT_SHA])
        .current_dir(fix.root.join("repo"))
        .status()
        .unwrap();
    assert!(!object.success());
    let text = set_cell(&fix.text, "refs/heads/topic", "sha", ABSENT_SHA);
    assert_verify_names(
        &fix.plan,
        &text,
        &format!("sha refs/heads/topic: plan {ABSENT_SHA} repo {}", fix.topic),
    );
}

#[test]
fn verify_rejects_a_zero_branch_sha() {
    let fix = topic_plan();
    let zeros = "0".repeat(40);
    let text = set_cell(&fix.text, "refs/heads/topic", "sha", &zeros);
    assert_verify_names(
        &fix.plan,
        &text,
        &format!("sha refs/heads/topic: plan {zeros} repo {}", fix.topic),
    );
}

#[test]
fn verify_rejects_a_stale_branch_tip() {
    let fix = topic_plan();
    let object = Command::new("git")
        .args(["cat-file", "-t", &fix.main_sha])
        .current_dir(fix.root.join("repo"))
        .output()
        .unwrap();
    assert!(object.status.success());
    assert_eq!(String::from_utf8_lossy(&object.stdout).trim(), "commit");
    let text = set_cell(&fix.text, "refs/heads/topic", "sha", &fix.main_sha);
    assert_verify_names(
        &fix.plan,
        &text,
        &format!(
            "sha refs/heads/topic: plan {} repo {}",
            fix.main_sha, fix.topic
        ),
    );
}

#[test]
fn verify_rejects_a_zero_snapshot() {
    let fix = topic_plan();
    let zeros = format!("sha256:{}", "0".repeat(64));
    assert_ne!(zeros, fix.snapshot);
    let text = set_header(&fix.text, "snapshot", &zeros);
    assert_verify_names(
        &fix.plan,
        &text,
        &format!("snapshot: plan {zeros} repo {}", fix.snapshot),
    );
}

#[test]
fn verify_rejects_ahead_behind_that_differ() {
    let fix = topic_plan();
    let text = set_cell(&fix.text, "refs/heads/topic", "ahead", "99");
    let text = set_cell(&text, "refs/heads/topic", "behind", "7");
    let bad = fix.root.join("counts.org");
    fs::write(&bad, &text).unwrap();
    let ran = verify_bin(&bad);
    let err = String::from_utf8_lossy(&ran.stderr);
    assert_ne!(ran.status.code(), Some(0), "{err}");
    assert!(
        err.contains(&format!(
            "ahead refs/heads/topic: plan 99 repo {}",
            fix.ahead
        )),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "behind refs/heads/topic: plan 7 repo {}",
            fix.behind
        )),
        "{err}"
    );
}

#[test]
fn verify_rejects_a_zero_base() {
    let fix = topic_plan();
    let zeros = "0".repeat(40);
    let text = set_cell(&fix.text, "refs/heads/topic", "base", &zeros);
    assert_verify_names(
        &fix.plan,
        &text,
        &format!("base refs/heads/topic: plan {zeros} repo unresolved"),
    );
}

fn keyword_values(text: &str, key: &str) -> Vec<String> {
    let prefix = format!("#+{key}:");
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(&prefix) {
            out.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    out
}

/// `main`, `topic-a` one commit ahead, and `other` one commit ahead.
fn two_topics() -> (PathBuf, PathBuf) {
    let root = tmp();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "rgoswami@ieee.org"]);
    git(&repo, &["config", "user.name", "Rohit Goswami"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "core.hooksPath", "/dev/null"]);
    commit_empty(&repo, "root");
    commit_empty(&repo, "main");
    git(&repo, &["checkout", "-q", "-b", "topic-a"]);
    commit_empty(&repo, "topic-a");
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["checkout", "-q", "-b", "other"]);
    commit_empty(&repo, "other");
    git(&repo, &["checkout", "-q", "main"]);
    (root, repo)
}

fn advance(repo: &Path, branch: &str) -> (String, String) {
    let old = git(repo, &["rev-parse", branch]);
    git(repo, &["checkout", "-q", branch]);
    commit_empty(repo, "again");
    let new = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "-q", "main"]);
    assert_ne!(old, new);
    (old, new)
}

struct Filtered {
    repo: PathBuf,
    plan: PathBuf,
    snapshot: String,
}

fn write_filtered(flag: &str, glob: &str) -> Filtered {
    let (root, repo) = two_topics();
    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            flag,
            glob,
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let tip = git(&repo, &["rev-parse", "topic-a"]);
    let row = parsed.rows.get("refs/heads/topic-a").expect(&text);
    assert_eq!(row.get("sha").map(String::as_str), Some(tip.as_str()));
    assert!(!parsed.rows.contains_key("refs/heads/other"), "{text}");
    let fresh = verify_bin(&plan);
    assert_eq!(
        fresh.status.code(),
        Some(0),
        "fresh plan\n{}",
        String::from_utf8_lossy(&fresh.stderr)
    );
    let key = flag.trim_start_matches('-');
    assert_eq!(keyword_values(&text, key), vec![glob.to_string()]);
    let other = if key == "include" {
        "exclude"
    } else {
        "include"
    };
    assert!(keyword_values(&text, other).is_empty(), "{text}");
    let snapshot = parsed.header.get("snapshot").unwrap().clone();
    Filtered {
        repo,
        plan,
        snapshot,
    }
}

fn verify_filtered(flag: &str, glob: &str) {
    let fix = write_filtered(flag, glob);
    let (old, new) = advance(&fix.repo, "topic-a");
    let moved = verify_bin(&fix.plan);
    let err = String::from_utf8_lossy(&moved.stderr);
    assert_ne!(moved.status.code(), Some(0), "{err}");
    assert!(
        err.contains(&format!("sha refs/heads/topic-a: plan {old} repo {new}")),
        "{err}"
    );
}

fn add_branch(repo: &Path, name: &str) {
    git(repo, &["checkout", "-q", "-b", name, "main"]);
    commit_empty(repo, name);
    git(repo, &["checkout", "-q", "main"]);
}

fn assert_snapshot_rejects(plan: &Path, snapshot: &str) {
    let ran = verify_bin(plan);
    let err = String::from_utf8_lossy(&ran.stderr);
    assert_ne!(ran.status.code(), Some(0), "{err}");
    assert!(
        err.contains(&format!("snapshot: plan {snapshot} repo ")),
        "{err}"
    );
    assert!(!err.contains("sha refs/heads/topic-a"), "{err}");
}

#[test]
fn verify_filtered_include_plan() {
    verify_filtered("--include", "topic-*");
}

#[test]
fn verify_filtered_exclude_plan() {
    verify_filtered("--exclude", "other");
}

#[test]
fn verify_filtered_plan_rejects_a_new_head() {
    let included = write_filtered("--include", "topic-*");
    add_branch(&included.repo, "topic-b");
    assert_snapshot_rejects(&included.plan, &included.snapshot);
    let excluded = write_filtered("--exclude", "other");
    add_branch(&excluded.repo, "wip");
    assert_snapshot_rejects(&excluded.plan, &excluded.snapshot);
}

const CHANGE: &str = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
const LONG_SUBJECT: &str = "adjust landing order after formatting pass";
const FIVE_WORDS: &str = "adjust landing order after formatting";

fn init_empty(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.email", "rgoswami@ieee.org"]);
    git(repo, &["config", "user.name", "Rohit Goswami"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    git(repo, &["config", "core.hooksPath", "/dev/null"]);
}

fn commit_file(repo: &Path, name: &str, body: &str, message: &[&str]) {
    fs::write(repo.join(name), body).unwrap();
    git(repo, &["add", "--", name]);
    let mut args = vec!["commit", "-q"];
    for para in message {
        args.push("-m");
        args.push(para);
    }
    git(repo, &args);
}

fn branch_from(repo: &Path, base: &str, name: &str, file: &str, body: &str, message: &[&str]) {
    git(repo, &["checkout", "-q", "-b", name, base]);
    commit_file(repo, file, body, message);
    git(repo, &["checkout", "-q", "main"]);
}

/// A formatting rewrite keeps the change id or a long subject, and a short
/// subject such as "style: fmt" does not.
#[test]
fn rewritten_trunk_grades_change_id_and_subject() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "root.txt", "root\n", &["root"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let id_line = format!("Kitline-Change: {CHANGE}");
    commit_file(
        &repo,
        "id-trunk.txt",
        "trunk-id\n",
        &["record the parser change on the trunk", &id_line],
    );
    commit_file(&repo, "subj.txt", "trunk-subj\n", &[LONG_SUBJECT]);
    commit_file(&repo, "five.txt", "trunk-five\n", &[FIVE_WORDS]);
    commit_file(&repo, "fmt.txt", "trunk-fmt\n", &["style: fmt"]);

    branch_from(
        &repo,
        &base,
        "by-id",
        "id-side.txt",
        "side-id\n",
        &["record the parser change on the trunk", &id_line],
    );
    branch_from(
        &repo,
        &base,
        "by-subject",
        "subj-side.txt",
        "side-subj\n",
        &[LONG_SUBJECT],
    );
    branch_from(
        &repo,
        &base,
        "short-fmt",
        "fmt-side.txt",
        "side-fmt\n",
        &["style: fmt"],
    );
    branch_from(
        &repo,
        &base,
        "five-words",
        "five-side.txt",
        "side-five\n",
        &[FIVE_WORDS],
    );
    branch_from(
        &repo,
        &base,
        "not-on-trunk",
        "fresh.txt",
        "fresh\n",
        &["six words do not match trunk"],
    );
    git(&repo, &["checkout", "-q", "-b", "partial-up", &base]);
    commit_file(
        &repo,
        "p1.txt",
        "p1\n",
        &["record the parser change on the trunk", &id_line],
    );
    commit_file(
        &repo,
        "p2.txt",
        "p2\n",
        &["unique work that stays off the trunk"],
    );
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["checkout", "-q", "-b", "mixed", &base]);
    commit_file(
        &repo,
        "m1.txt",
        "m1\n",
        &["record the parser change on the trunk", &id_line],
    );
    commit_file(&repo, "m2.txt", "m2\n", &[LONG_SUBJECT]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["checkout", "-q", "-b", "with-merge", &base]);
    commit_file(
        &repo,
        "merge-side.txt",
        "merge-side\n",
        &["record the parser change on the trunk", &id_line],
    );
    git(
        &repo,
        &[
            "merge",
            "--no-ff",
            "-m",
            "merge trunk into the side branch",
            "main",
        ],
    );
    git(&repo, &["checkout", "-q", "main"]);
    branch_from(
        &repo,
        &base,
        "kept",
        "kept.txt",
        "kept\n",
        &["record the parser change on the trunk", &id_line],
    );

    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "kept",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let row = |name: &str| {
        parsed
            .rows
            .get(&format!("refs/heads/{name}"))
            .unwrap_or_else(|| panic!("missing {name}\n{text}"))
            .clone()
    };
    let section = |name: &str| {
        parsed
            .section
            .get(&format!("refs/heads/{name}"))
            .cloned()
            .unwrap_or_default()
    };

    let by_id = row("by-id");
    assert_eq!(section("by-id"), "DROP");
    assert_eq!(by_id.get("grade").map(String::as_str), Some("change-id"));
    assert_eq!(by_id.get("check").map(String::as_str), Some("change-id"));
    assert_eq!(
        by_id.get("reason").map(String::as_str),
        Some("change-id on trunk")
    );
    assert_eq!(by_id.get("evidence").map(String::as_str), Some("1"));

    let by_subject = row("by-subject");
    assert_eq!(section("by-subject"), "DROP");
    assert_eq!(by_subject.get("grade").map(String::as_str), Some("subject"));
    assert_eq!(
        by_subject.get("reason").map(String::as_str),
        Some("subject on trunk (rewritten)")
    );
    assert_eq!(by_subject.get("evidence").map(String::as_str), Some("1"));

    let mixed = row("mixed");
    assert_eq!(section("mixed"), "DROP");
    assert_eq!(mixed.get("grade").map(String::as_str), Some("subject"));
    assert_eq!(
        mixed.get("reason").map(String::as_str),
        Some("subject on trunk (rewritten)")
    );
    assert_eq!(mixed.get("evidence").map(String::as_str), Some("2"));

    let merged = row("with-merge");
    assert_eq!(section("with-merge"), "DROP");
    assert_eq!(merged.get("grade").map(String::as_str), Some("change-id"));
    assert_eq!(merged.get("evidence").map(String::as_str), Some("1"));

    let partial = row("partial-up");
    assert_eq!(section("partial-up"), "REST");
    assert_eq!(partial.get("grade").map(String::as_str), Some("open"));
    assert_eq!(
        partial.get("evidence").map(String::as_str),
        Some("1 of 2 upstream by change-id/subject")
    );

    for name in ["short-fmt", "five-words", "not-on-trunk"] {
        let got = row(name);
        assert_eq!(section(name), "REST", "{name}");
        assert_eq!(got.get("grade").map(String::as_str), Some("open"), "{name}");
        assert_eq!(got.get("evidence").map(String::as_str), Some(""), "{name}");
    }

    let kept = row("kept");
    assert_eq!(section("kept"), "KEEP");
    assert_eq!(kept.get("grade").map(String::as_str), Some("keep"));

    let mut partial_path = plan.as_os_str().to_os_string();
    partial_path.push(".partial");
    assert!(!Path::new(&partial_path).exists(), "partial file survived");

    let fresh = verify_bin(&plan);
    assert_eq!(
        fresh.status.code(),
        Some(0),
        "fresh plan\n{}",
        String::from_utf8_lossy(&fresh.stderr)
    );

    git(&repo, &["checkout", "-q", "by-id"]);
    commit_file(
        &repo,
        "extra.txt",
        "extra\n",
        &["another unique commit that is not upstream yet"],
    );
    git(&repo, &["checkout", "-q", "main"]);
    let moved = verify_bin(&plan);
    let err = String::from_utf8_lossy(&moved.stderr);
    assert_ne!(moved.status.code(), Some(0), "{err}");
    assert!(err.contains("drop does not hold"), "{err}");
}

#[test]
fn held_heads_drop_and_one_of_equal_tips_stays() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "root.txt", "root\n", &["root"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    commit_file(&repo, "trunk.txt", "trunk\n", &["move the trunk on"]);

    git(&repo, &["checkout", "-q", "-b", "parent", &base]);
    commit_file(&repo, "p.txt", "p\n", &["first step of a stack"]);
    git(&repo, &["checkout", "-q", "-b", "child"]);
    commit_file(&repo, "c.txt", "c\n", &["second step of a stack"]);
    git(&repo, &["checkout", "-q", "-b", "twin-a", &base]);
    commit_file(&repo, "t.txt", "t\n", &["one change under two names"]);
    git(&repo, &["branch", "twin-b"]);
    branch_from(
        &repo,
        &base,
        "alone",
        "a.txt",
        "a\n",
        &["work nothing else holds"],
    );
    git(&repo, &["checkout", "-q", "main"]);

    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--drop-held",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stderr {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let section = |name: &str| {
        parsed
            .section
            .get(&format!("refs/heads/{name}"))
            .cloned()
            .unwrap_or_default()
    };
    let field = |name: &str, key: &str| {
        parsed.rows[&format!("refs/heads/{name}")]
            .get(key)
            .cloned()
            .unwrap_or_default()
    };

    assert_eq!(section("parent"), "DROP", "{text}");
    assert_eq!(field("parent", "grade"), "contained");
    assert!(
        field("parent", "evidence").starts_with("contained in child "),
        "{text}"
    );
    assert_ne!(section("child"), "DROP", "{text}");
    assert_eq!(section("twin-b"), "DROP", "{text}");
    assert!(
        field("twin-b", "evidence").starts_with("same tip as twin-a "),
        "{text}"
    );
    assert_ne!(section("twin-a"), "DROP", "{text}");
    assert_ne!(section("alone"), "DROP", "{text}");

    let verified = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", plan.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        verified.status.code(),
        Some(0),
        "stderr {}",
        String::from_utf8_lossy(&verified.stderr)
    );
}

#[test]
fn without_drop_held_a_stack_keeps_its_parent_but_twins_still_merge() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "root.txt", "root\n", &["root"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    commit_file(&repo, "trunk.txt", "trunk\n", &["move the trunk on"]);
    git(&repo, &["checkout", "-q", "-b", "parent", &base]);
    commit_file(&repo, "p.txt", "p\n", &["first step of a stack"]);
    git(&repo, &["checkout", "-q", "-b", "child"]);
    commit_file(&repo, "c.txt", "c\n", &["second step of a stack"]);
    git(&repo, &["branch", "child-copy"]);
    git(&repo, &["checkout", "-q", "main"]);
    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stderr {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let section = |name: &str| {
        parsed
            .section
            .get(&format!("refs/heads/{name}"))
            .cloned()
            .unwrap_or_default()
    };
    assert_ne!(section("parent"), "DROP", "{text}");
    assert_ne!(section("child"), "DROP", "{text}");
    assert_eq!(section("child-copy"), "DROP", "{text}");
}

/// `fork/feat` sorts before `origin/feat`, but the primary remote keeps the tip.
#[test]
fn same_tip_on_secondary_remote_does_not_drop_primary_remote() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "root.txt", "root\n", &["root"]);
    git(&repo, &["checkout", "-q", "-b", "feat"]);
    commit_file(
        &repo,
        "feat.txt",
        "feat\n",
        &["work published on two remotes"],
    );
    let tip = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-D", "feat"]);
    git(&repo, &["update-ref", "refs/remotes/origin/feat", &tip]);
    git(&repo, &["update-ref", "refs/remotes/fork/feat", &tip]);

    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--remote",
            "origin",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stderr {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let section = |name: &str| parsed.section.get(name).cloned().unwrap_or_default();
    let field = |name: &str, key: &str| parsed.rows[name].get(key).cloned().unwrap_or_default();
    assert_ne!(section("refs/remotes/origin/feat"), "DROP", "{text}");
    assert_eq!(section("refs/remotes/fork/feat"), "DROP", "{text}");
    assert!(
        field("refs/remotes/fork/feat", "evidence").starts_with("same tip as origin/feat "),
        "{text}"
    );

    let verified = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "verify", plan.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        verified.status.code(),
        Some(0),
        "stderr {}",
        String::from_utf8_lossy(&verified.stderr)
    );
}

/// `--drop-held` must not treat a secondary remote as the holder of the primary.
#[test]
fn drop_held_secondary_remote_does_not_drop_primary_remote() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "root.txt", "root\n", &["root"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "parent", &base]);
    commit_file(&repo, "p.txt", "p\n", &["first step of a stack"]);
    let parent = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "child"]);
    commit_file(&repo, "c.txt", "c\n", &["second step of a stack"]);
    let child = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", "-D", "child"]);
    git(&repo, &["branch", "-D", "parent"]);
    git(
        &repo,
        &["update-ref", "refs/remotes/origin/parent", &parent],
    );
    git(&repo, &["update-ref", "refs/remotes/fork/child", &child]);

    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--remote",
            "origin",
            "--drop-held",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stderr {}",
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let section = |name: &str| parsed.section.get(name).cloned().unwrap_or_default();
    let field = |name: &str, key: &str| parsed.rows[name].get(key).cloned().unwrap_or_default();
    assert_ne!(section("refs/remotes/origin/parent"), "DROP", "{text}");
    assert_ne!(
        field("refs/remotes/origin/parent", "grade"),
        "contained",
        "{text}"
    );
    assert!(
        !field("refs/remotes/origin/parent", "evidence").contains("fork/"),
        "{text}"
    );
    assert_ne!(section("refs/remotes/fork/child"), "DROP", "{text}");
}

fn section_lines(text: &str, title: &str) -> Vec<String> {
    let mut on = false;
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("* ") {
            on = name == title;
            continue;
        }
        if on && !line.is_empty() {
            out.push(line.to_string());
        }
    }
    out
}

fn triage_main(repo: &Path, plan: &Path) -> String {
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    fs::read_to_string(plan).unwrap()
}

fn assert_verifies(plan: &Path) {
    let verified = verify_bin(plan);
    assert_eq!(
        verified.status.code(),
        Some(0),
        "stderr {}",
        String::from_utf8_lossy(&verified.stderr)
    );
}

const RUN: [(&str, &str, &str); 3] = [
    (
        "run1.txt",
        "one\n",
        "open the audit with the census of pools",
    ),
    (
        "run2.txt",
        "two\n",
        "record the blocking pool liveness checks",
    ),
    (
        "run3.txt",
        "three\n",
        "close the audit with the snapshot of citations",
    ),
];

/// Main moves on from `base`; `first` carries the run and one commit of its
/// own. Returns the base sha.
fn run_fixture(repo: &Path) -> String {
    init_empty(repo);
    commit_file(repo, "root.txt", "root\n", &["root"]);
    let base = git(repo, &["rev-parse", "HEAD"]);
    commit_file(repo, "trunk.txt", "trunk\n", &["move the trunk on"]);
    git(repo, &["checkout", "-q", "-b", "first", &base]);
    for (file, body, subject) in RUN {
        commit_file(repo, file, body, &[subject]);
    }
    commit_file(
        repo,
        "first.txt",
        "first\n",
        &["own work on the first branch"],
    );
    git(repo, &["checkout", "-q", "main"]);
    base
}

/// A copy of the run under other shas: the extra paragraph changes the
/// commit and leaves the patch-id alone. `drift` swaps the body of one file.
fn copy_run(repo: &Path, base: &str, name: &str, drift: Option<&str>) {
    git(repo, &["checkout", "-q", "-b", name, base]);
    for (file, body, subject) in RUN {
        let body = if drift == Some(file) {
            "drifted\n"
        } else {
            body
        };
        commit_file(repo, file, body, &[subject, "cut from a rebased copy"]);
    }
    git(repo, &["checkout", "-q", "main"]);
}

fn rev(repo: &Path, spec: &str) -> String {
    git(repo, &["rev-parse", spec])
}

/// Two heads on one merge base carry the same run under different shas.
/// Ancestry sees two stacks; the run makes them one, with `first` as the
/// reference and each tail counted.
#[test]
fn rebased_run_under_two_heads_is_one_stack() {
    let root = tmp();
    let repo = root.join("repo");
    let base = run_fixture(&repo);
    copy_run(&repo, &base, "second", None);
    git(&repo, &["checkout", "-q", "second"]);
    commit_file(
        &repo,
        "second-a.txt",
        "a\n",
        &["own work on the second branch"],
    );
    commit_file(
        &repo,
        "second-b.txt",
        "b\n",
        &["more work on the second branch"],
    );
    git(&repo, &["checkout", "-q", "main"]);
    assert_ne!(rev(&repo, "first~3"), rev(&repo, "second~4"));

    let plan = root.join("plan.org");
    let text = triage_main(&repo, &plan);
    assert!(text.contains("#+stacks: 1\n"), "{text}");
    assert!(text.contains("#+runs: 1\n"), "{text}");
    let stacks = section_lines(&text, "STACKS");
    assert_eq!(
        stacks,
        vec![
            "- 1. land refs/heads/first".to_string(),
            "  - 2. land refs/heads/second shares 3 with refs/heads/first".to_string(),
        ],
        "{text}"
    );
    let order = section_lines(&text, "ORDER");
    assert_eq!(
        order,
        vec![
            "1. land refs/heads/first".to_string(),
            "2. land refs/heads/second shares 3 with refs/heads/first".to_string(),
        ],
        "{text}"
    );
    let runs = section_lines(&text, "RUNS");
    assert_eq!(
        runs,
        vec![
            format!(
                "- run refs/heads/first base {base} shares 3 last {} tail 1",
                rev(&repo, "first~1")
            ),
            format!(
                "  - copy refs/heads/second shares 3 last {} tail 2",
                rev(&repo, "second~2")
            ),
        ],
        "{text}"
    );
    assert_verifies(&plan);

    // verify re-derives the run, not only the refs.
    let wrong = root.join("wrong.org");
    fs::write(
        &wrong,
        text.replace(
            "copy refs/heads/second shares 3",
            "copy refs/heads/second shares 2",
        ),
    )
    .unwrap();
    verify_names(&wrong, "run does not hold: refs/heads/second");
    let swapped = root.join("swapped.org");
    let order_text =
        "1. land refs/heads/first\n2. land refs/heads/second shares 3 with refs/heads/first\n";
    assert!(text.contains(order_text));
    fs::write(
        &swapped,
        text.replace(
            order_text,
            "1. land refs/heads/second shares 3 with refs/heads/first\n2. land refs/heads/first\n",
        ),
    )
    .unwrap();
    verify_names(
        &swapped,
        "order puts refs/heads/first after refs/heads/second",
    );
}

/// A copy whose second commit changed content but kept its subject still
/// shares the run, and RUNS names the drifted position. A head whose only
/// match is a subject is not a copy.
#[test]
fn drifted_copy_is_reported_and_a_subject_alone_is_not_a_run() {
    let root = tmp();
    let repo = root.join("repo");
    let base = run_fixture(&repo);
    copy_run(&repo, &base, "second", Some("run2.txt"));
    git(&repo, &["checkout", "-q", "-b", "lookalike", &base]);
    commit_file(&repo, "look.txt", "look\n", &[RUN[0].2]);
    git(&repo, &["checkout", "-q", "main"]);

    let plan = root.join("plan.org");
    let text = triage_main(&repo, &plan);
    assert!(text.contains("#+runs: 1\n"), "{text}");
    let runs = section_lines(&text, "RUNS");
    assert_eq!(
        runs,
        vec![
            format!(
                "- run refs/heads/first base {base} shares 3 last {} tail 1",
                rev(&repo, "first~1")
            ),
            format!(
                "  - copy refs/heads/second shares 3 last {} tail 0",
                rev(&repo, "second")
            ),
            format!(
                "    - drifted 2 {} {} {}",
                rev(&repo, "first~2"),
                rev(&repo, "second~1"),
                RUN[1].2
            ),
        ],
        "{text}"
    );
    let stacks = section_lines(&text, "STACKS");
    let look = stacks
        .iter()
        .find(|l| l.contains("refs/heads/lookalike"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(look.starts_with("- "), "{text}");
    assert!(!look.contains("shares"), "{text}");
    let second = stacks
        .iter()
        .find(|l| l.contains("refs/heads/second"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(second.starts_with("  - "), "{text}");
    assert_verifies(&plan);

    let wrong = root.join("wrong.org");
    fs::write(&wrong, text.replace("    - drifted 2 ", "    - drifted 3 ")).unwrap();
    verify_names(&wrong, "run does not hold: refs/heads/second");
}

/// Heads related by ancestry keep the stack they had, with no RUNS section,
/// and a copy of the parent's run does not move the ancestry child.
#[test]
fn ancestry_stacks_are_unchanged_by_runs() {
    let root = tmp();
    let repo = root.join("repo");
    let base = run_fixture(&repo);
    git(&repo, &["checkout", "-q", "-b", "child", "first"]);
    commit_file(
        &repo,
        "child.txt",
        "child\n",
        &["stack a child on the first branch"],
    );
    git(&repo, &["checkout", "-q", "main"]);
    branch_from(
        &repo,
        &base,
        "alone",
        "alone.txt",
        "alone\n",
        &["work nothing else holds"],
    );

    let plan = root.join("plan.org");
    let text = triage_main(&repo, &plan);
    assert!(!text.contains("* RUNS"), "{text}");
    assert!(!text.contains("#+runs"), "{text}");
    assert!(!text.contains("shares"), "{text}");
    assert!(text.contains("#+stacks: 2\n"), "{text}");
    let stacks = section_lines(&text, "STACKS");
    let first = stacks
        .iter()
        .find(|l| l.contains("refs/heads/first"))
        .unwrap();
    let child = stacks
        .iter()
        .find(|l| l.contains("refs/heads/child"))
        .unwrap();
    let alone = stacks
        .iter()
        .find(|l| l.contains("refs/heads/alone"))
        .unwrap();
    assert!(first.starts_with("- "), "{text}");
    assert!(child.starts_with("  - "), "{text}");
    assert!(alone.starts_with("- "), "{text}");
    assert_verifies(&plan);

    copy_run(&repo, &base, "second", None);
    let again = root.join("again.org");
    let text = triage_main(&repo, &again);
    let stacks = section_lines(&text, "STACKS");
    let child = stacks
        .iter()
        .find(|l| l.contains("refs/heads/child"))
        .unwrap();
    let second = stacks
        .iter()
        .find(|l| l.contains("refs/heads/second"))
        .unwrap();
    assert!(
        child.starts_with("  - ") && !child.contains("shares"),
        "{text}"
    );
    assert!(
        second.starts_with("  - ") && second.contains("shares 3 with refs/heads/first"),
        "{text}"
    );
    let runs = section_lines(&text, "RUNS");
    assert_eq!(runs.len(), 2, "{text}");
    assert!(runs[0].starts_with("- run refs/heads/first "), "{text}");
    assert!(runs[1].starts_with("  - copy refs/heads/second "), "{text}");
    assert_verifies(&again);
}

/// Two heads forked from a commit no head sits on share that history under
/// the same shas. Neither tip holds the other, so ancestry leaves them apart;
/// the shared run stacks them.
#[test]
fn siblings_forked_off_an_unnamed_commit_share_a_run() {
    let root = tmp();
    let repo = root.join("repo");
    let base = run_fixture(&repo);
    git(&repo, &["checkout", "-q", "-b", "sibling", "first~1"]);
    commit_file(
        &repo,
        "sibling.txt",
        "sibling\n",
        &["own work on the sibling branch"],
    );
    git(&repo, &["checkout", "-q", "main"]);

    let plan = root.join("plan.org");
    let text = triage_main(&repo, &plan);
    assert!(text.contains("#+stacks: 1\n"), "{text}");
    let runs = section_lines(&text, "RUNS");
    let last = rev(&repo, "first~1");
    assert_eq!(
        runs,
        vec![
            format!("- run refs/heads/first base {base} shares 3 last {last} tail 1"),
            format!("  - copy refs/heads/sibling shares 3 last {last} tail 1"),
        ],
        "{text}"
    );
    assert_verifies(&plan);
}

/// Legacy/malformed `Kitline-Change` trailers (slugs or non-reverse-hex) and
/// multi-trailer squash commits on trunk or side branches must warn and keep
/// triaging instead of aborting the whole repository.
#[test]
fn triage_tolerates_legacy_malformed_and_squashed_change_ids() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "root.txt", "root\n", &["root"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);

    let id_one = "kkkkkkkkkkkkkkkkkkkkkkkkkkkkkkkk";
    let id_two = "mmmmmmmmmmmmmmmmmmmmmmmmmmmmmmmm";
    let id_off = "nnnnnnnnnnnnnnnnnnnnnnnnnnnnnnnn";
    let legacy_subj = "move the pair centre by half the hop";

    // Trunk carries a legacy human-slug trailer, a non-reverse-hex trailer, and
    // a squash-merge commit carrying two distinct valid Kitline-Change trailers.
    commit_file(
        &repo,
        "slug.txt",
        "trunk-slug\n",
        &[legacy_subj, "Kitline-Change: divacancy-centre-hop"],
    );
    let slug_sha = git(&repo, &["rev-parse", "HEAD"]);
    commit_file(
        &repo,
        "badhex.txt",
        "trunk-badhex\n",
        &[
            "note on-the-fly potentials for ice VII",
            "Kitline-Change: rewwkjvovhoffwnzthsghxcmnemvtqoq",
        ],
    );
    let badhex_sha = git(&repo, &["rev-parse", "HEAD"]);
    commit_file(
        &repo,
        "squash.txt",
        "trunk-squash\n",
        &[
            "squash two stamped changes onto trunk",
            &format!("first part\n\nKitline-Change: {id_one}"),
            &format!("second part\n\nKitline-Change: {id_two}"),
        ],
    );

    // Branch matching one of the squashed ids on trunk -> DROP by change-id.
    branch_from(
        &repo,
        &base,
        "from-squash",
        "from-squash.txt",
        "side-one\n",
        &[
            "first change rewritten",
            &format!("Kitline-Change: {id_one}"),
        ],
    );
    // Branch carrying the legacy slug trailer with matching long subject -> DROP by subject.
    branch_from(
        &repo,
        &base,
        "legacy-match",
        "legacy-side.txt",
        "side-slug\n",
        &[legacy_subj, "Kitline-Change: divacancy-centre-hop"],
    );
    // Branch carrying an unlanded legacy slug -> stays REST (not aborted).
    branch_from(
        &repo,
        &base,
        "legacy-open",
        "legacy-open.txt",
        "open-slug\n",
        &[
            "unlanded branch with legacy slug trailer",
            "Kitline-Change: catalog-arrhenius-rate",
        ],
    );
    let legacy_open_sha = git(&repo, &["rev-parse", "legacy-open"]);
    // Branch squash with one landed id and one unlanded id -> must NOT falsely drop.
    branch_from(
        &repo,
        &base,
        "partial-squash",
        "partial-squash.txt",
        "partial\n",
        &[
            "partial squash that still has unlanded work",
            &format!("part one\n\nKitline-Change: {id_two}"),
            &format!("part two\n\nKitline-Change: {id_off}"),
        ],
    );

    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stdout {}\nstderr {stderr}",
        String::from_utf8_lossy(&ran.stdout)
    );
    assert!(
        stderr.contains("divacancy-centre-hop") && stderr.contains(&slug_sha),
        "{stderr}"
    );
    assert!(
        stderr.contains("rewwkjvovhoffwnzthsghxcmnemvtqoq") && stderr.contains(&badhex_sha),
        "{stderr}"
    );
    assert!(
        stderr.contains("catalog-arrhenius-rate") && stderr.contains(&legacy_open_sha),
        "{stderr}"
    );

    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let section = |name: &str| {
        parsed
            .section
            .get(&format!("refs/heads/{name}"))
            .cloned()
            .unwrap_or_default()
    };
    let grade = |name: &str| {
        parsed.rows[&format!("refs/heads/{name}")]
            .get("grade")
            .cloned()
            .unwrap_or_default()
    };

    assert_eq!(section("from-squash"), "DROP", "{text}");
    assert_eq!(grade("from-squash"), "change-id", "{text}");
    assert_eq!(section("legacy-match"), "DROP", "{text}");
    assert_eq!(grade("legacy-match"), "subject", "{text}");
    assert_eq!(section("legacy-open"), "REST", "{text}");
    assert_eq!(grade("legacy-open"), "open", "{text}");
    assert_eq!(section("partial-squash"), "REST", "{text}");
    assert_eq!(grade("partial-squash"), "open", "{text}");

    assert_verifies(&plan);
}

#[test]
fn unrelated_history_grades_tree_equal_rewritten_root_and_partial() {
    let root = tmp();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "rgoswami@ieee.org"]);
    git(&repo, &["config", "user.name", "Rohit Goswami"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);

    // Build trunk history: root -> mid -> tip.
    fs::write(repo.join("a.txt"), "root\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(
        &repo,
        &["commit", "-qm", "initial snapshot of project files"],
    );
    let trunk_root_tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);

    fs::write(repo.join("b.txt"), "feature one\n").unwrap();
    git(&repo, &["add", "b.txt"]);
    git(
        &repo,
        &["commit", "-qm", "add feature one onto rewritten trunk"],
    );
    let trunk_mid_tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);

    fs::write(repo.join("c.txt"), "feature two\n").unwrap();
    git(&repo, &["add", "c.txt"]);
    git(
        &repo,
        &["commit", "-qm", "add feature two onto rewritten trunk"],
    );

    // 1. Orphan branch whose tip tree equals historical trunk_mid_tree -> DROP (tree-equal).
    let tree_eq_sha = git(
        &repo,
        &[
            "commit-tree",
            &trunk_mid_tree,
            "-m",
            "old pre-rewrite snapshot",
        ],
    );
    git(
        &repo,
        &["update-ref", "refs/heads/old-tree-equal", &tree_eq_sha],
    );

    // 2. Orphan branch with rewritten root (same root tree) + one commit whose patch-id matches trunk -> DROP (rewritten-root).
    let rw_root = git(&repo, &["commit-tree", &trunk_root_tree, "-m", "old root"]);
    git(
        &repo,
        &["checkout", "-q", "-b", "old-rewritten-root", &rw_root],
    );
    fs::write(repo.join("b.txt"), "feature one\n").unwrap();
    git(&repo, &["add", "b.txt"]);
    git(&repo, &["commit", "-qm", "short msg"]);
    // Also add a commit whose tree does not equal trunk_mid_tree? No, b.txt matches trunk_mid_tree,
    // so change a harmless second commit? Wait: if tip tree == trunk_mid_tree, tree-equal fires first!
    // To specifically test rewritten-root (where tip tree differs from any trunk commit),
    // apply feature two directly on top of rw_root (skipping b.txt): root matches tree, second matches patch-id!
    git(
        &repo,
        &["checkout", "-q", "-B", "old-rewritten-root", &rw_root],
    );
    fs::write(repo.join("c.txt"), "feature two\n").unwrap();
    git(&repo, &["add", "c.txt"]);
    git(&repo, &["commit", "-qm", "short msg"]);

    // 3. Orphan branch with rewritten root + unlanded unique commit -> UNSORTED (unrelated-partial).
    git(&repo, &["checkout", "-q", "-b", "old-partial", &rw_root]);
    fs::write(repo.join("unlanded.txt"), "still needed\n").unwrap();
    git(&repo, &["add", "unlanded.txt"]);
    git(
        &repo,
        &["commit", "-qm", "unique unlanded work on old history"],
    );

    // 4. Orphan branch explicitly kept via --keep -> KEEP.
    git(&repo, &["checkout", "-q", "--orphan", "gh-pages"]);
    git(&repo, &["rm", "-rfq", "."]);
    fs::write(repo.join("index.html"), "<h1>docs</h1>\n").unwrap();
    git(&repo, &["add", "index.html"]);
    git(&repo, &["commit", "-qm", "publish static docs"]);

    git(&repo, &["checkout", "-q", "main"]);

    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "gh-pages",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );

    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let section = |name: &str| {
        parsed
            .section
            .get(&format!("refs/heads/{name}"))
            .cloned()
            .unwrap_or_default()
    };
    let grade = |name: &str| {
        parsed.rows[&format!("refs/heads/{name}")]
            .get("grade")
            .cloned()
            .unwrap_or_default()
    };

    assert_eq!(section("gh-pages"), "KEEP", "{text}");
    assert_eq!(section("old-tree-equal"), "DROP", "{text}");
    assert_eq!(grade("old-tree-equal"), "tree-equal", "{text}");
    assert_eq!(section("old-rewritten-root"), "DROP", "{text}");
    assert_eq!(grade("old-rewritten-root"), "rewritten-root", "{text}");
    assert_eq!(section("old-partial"), "UNSORTED", "{text}");
    assert_eq!(grade("old-partial"), "unrelated-partial", "{text}");

    assert_verifies(&plan);
}

#[test]
fn triage_check_enforces_literal_keeps_and_zero_non_kept_heads() {
    let root = tmp();
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "rgoswami@ieee.org"]);
    git(&repo, &["config", "user.name", "Rohit Goswami"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    fs::write(repo.join("f.txt"), "v1\n").unwrap();
    git(&repo, &["add", "f.txt"]);
    git(&repo, &["commit", "-qm", "root"]);

    // Missing required literal `--keep develop` must fail.
    let miss = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "check",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "develop",
        ])
        .output()
        .unwrap();
    assert_eq!(miss.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&miss.stderr).contains("missing required keep head: develop"),
        "{}",
        String::from_utf8_lossy(&miss.stderr)
    );

    // Add `develop` plus a stray branch `stale` -> must fail on stray branch.
    git(&repo, &["branch", "develop", "main"]);
    git(&repo, &["branch", "stale", "main"]);
    let stray = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "check",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "develop",
        ])
        .output()
        .unwrap();
    assert_eq!(stray.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&stray.stderr).contains("refs/heads/stale"),
        "{}",
        String::from_utf8_lossy(&stray.stderr)
    );

    // Delete `stale` -> strictly `main` + `develop` -> must exit 0!
    git(&repo, &["branch", "-D", "stale"]);
    let ok = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "check",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "develop",
        ])
        .output()
        .unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ok.stdout).contains("ok: 2 kept (develop, main), 0 non-kept"),
        "{}",
        String::from_utf8_lossy(&ok.stdout)
    );
}

#[test]
fn triage_prune_backs_up_verifies_and_deletes_atomically_local_and_remote() {
    let root = tmp();
    let origin = root.join("origin.git");
    let work = root.join("work");
    fs::create_dir_all(&origin).unwrap();
    fs::create_dir_all(&work).unwrap();
    git(&origin, &["init", "--bare", "-q", "-b", "main"]);

    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "user.email", "rgoswami@ieee.org"]);
    git(&work, &["config", "user.name", "Rohit Goswami"]);
    git(&work, &["config", "commit.gpgsign", "false"]);
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    fs::write(work.join("a.txt"), "one\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "-qm", "root commit"]);
    git(&work, &["branch", "old-merged", "HEAD"]);
    fs::write(work.join("b.txt"), "two\n").unwrap();
    git(&work, &["add", "b.txt"]);
    git(&work, &["commit", "-qm", "second commit"]);
    git(&work, &["branch", "develop", "HEAD"]);
    git(
        &work,
        &["push", "-q", "origin", "main", "develop", "old-merged"],
    );

    // Clone bare mirror of origin, triage it, dry-run prune, then --apply --remote origin.
    let mirror = root.join("mirror.git");
    git(
        &root,
        &[
            "clone",
            "--mirror",
            "-q",
            origin.to_str().unwrap(),
            mirror.to_str().unwrap(),
        ],
    );
    let plan = root.join("mirror-plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            mirror.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "develop",
            "--out",
            plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(ran.status.code(), Some(0));

    let bundle = root.join("backup.bundle");
    let manifest = root.join("backup.tsv");

    // Dry-run must NOT mutate origin or create bundle yet.
    let dry = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "prune",
            plan.to_str().unwrap(),
            "--remote",
            "origin",
            "--bundle",
            bundle.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(dry.status.code(), Some(0));
    assert!(!bundle.exists());
    assert!(
        git(&origin, &["for-each-ref", "--format=%(refname)"]).contains("refs/heads/old-merged")
    );

    // --apply creates verified bundle + manifest and atomically deletes on origin!
    let applied = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "prune",
            plan.to_str().unwrap(),
            "--remote",
            "origin",
            "--bundle",
            bundle.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
            "--apply",
        ])
        .output()
        .unwrap();
    assert_eq!(
        applied.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(
        !bundle.exists(),
        "ancestor drops are recorded in the manifest only"
    );
    assert!(manifest.exists());
    let manifest_text = fs::read_to_string(&manifest).unwrap();
    assert!(
        manifest_text.contains("# bundle: none\n"),
        "{manifest_text}"
    );
    assert!(
        manifest_text.contains("# bundle_mode: manifest-only\n"),
        "{manifest_text}"
    );
    assert!(manifest_text.contains("# trunk_sha: "), "{manifest_text}");
    assert!(
        !manifest_text.contains("# bundle_sha256:"),
        "{manifest_text}"
    );
    assert!(manifest_text.contains("refs/heads/old-merged"));

    // Verify origin now has ONLY develop and main and passes `triage check`!
    let check = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "check",
            origin.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "develop",
        ])
        .output()
        .unwrap();
    assert_eq!(
        check.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );

    // Re-running prune with the stale plan must be refused by the verify gate.
    let stale = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "prune", plan.to_str().unwrap(), "--apply"])
        .output()
        .unwrap();
    assert_eq!(stale.status.code(), Some(1));

    // Also test local atomic prune directly on `work` (which still has local `old-merged`).
    let work_plan = root.join("work-plan.org");
    let work_triage = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            work.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "develop",
            "--out",
            work_plan.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(work_triage.status.code(), Some(0));
    let local_bundle = root.join("local.bundle");
    let local_manifest = root.join("local.tsv");
    let local_applied = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "prune",
            work_plan.to_str().unwrap(),
            "--bundle",
            local_bundle.to_str().unwrap(),
            "--manifest",
            local_manifest.to_str().unwrap(),
            "--apply",
        ])
        .output()
        .unwrap();
    assert_eq!(
        local_applied.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&local_applied.stdout),
        String::from_utf8_lossy(&local_applied.stderr)
    );
    assert!(
        !local_bundle.exists(),
        "ancestor drops are recorded in the manifest only"
    );
    let local_text = fs::read_to_string(&local_manifest).unwrap();
    assert!(
        local_text.contains("# bundle_mode: manifest-only\n"),
        "{local_text}"
    );
    let local_check = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            "check",
            work.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "develop",
        ])
        .output()
        .unwrap();
    assert_eq!(
        local_check.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&local_check.stdout),
        String::from_utf8_lossy(&local_check.stderr)
    );
}

fn same_grade(plan: &Plan, left: &str, right: &str, keys: &[&str]) {
    let a = plan
        .rows
        .get(&format!("refs/heads/{left}"))
        .unwrap_or_else(|| panic!("missing {left}"));
    let b = plan
        .rows
        .get(&format!("refs/heads/{right}"))
        .unwrap_or_else(|| panic!("missing {right}"));
    for key in keys {
        assert_eq!(
            a.get(*key),
            b.get(*key),
            "{key} {left} vs {right}\n{a:?}\n{b:?}"
        );
    }
}

fn commit_dated(repo: &Path, name: &str, body: &str, message: &str, date: &str) {
    fs::write(repo.join(name), body).unwrap();
    git(repo, &["add", "--", name]);
    let out = Command::new("git")
        .args(["commit", "-q", "-m", message])
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "commit {message}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn commit_many_dated(repo: &Path, files: &[(&str, &str)], message: &str, date: &str) {
    for (name, body) in files {
        fs::write(repo.join(name), body).unwrap();
        git(repo, &["add", "--", name]);
    }
    let out = Command::new("git")
        .args(["commit", "-q", "-m", message])
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "commit {message}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `--max-list` collapses long `dropped` and `conflicts` cells, `verify` accepts
/// the trailing `+N more` summary, and two refs at one sha share a grade.
#[test]
fn bounded_lists_duplicate_tips_and_batched_verify() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_dated(&repo, "base.txt", "base\n", "base", "2020-01-01T00:00:00Z");
    let base = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["branch", "old", &base]);
    git(&repo, &["branch", "old-copy", &base]);

    for i in 0..4 {
        let name = format!("up{i}.txt");
        commit_dated(
            &repo,
            &name,
            &format!("u{i}\n"),
            &format!("upstream file {i}"),
            &format!("2020-01-02T00:00:0{i}Z"),
        );
    }

    git(&repo, &["checkout", "-q", "-b", "partial", &base]);
    for i in 0..4 {
        let name = format!("up{i}.txt");
        commit_dated(
            &repo,
            &name,
            &format!("u{i}\n"),
            &format!("upstream file {i}"),
            &format!("2020-02-02T00:00:0{i}Z"),
        );
    }
    commit_dated(
        &repo,
        "new.txt",
        "new\n",
        "add a unique tail commit",
        "2020-02-03T00:00:00Z",
    );
    git(&repo, &["checkout", "-q", "main"]);

    git(&repo, &["checkout", "-q", "-b", "conflict", "main"]);
    let branch_files: Vec<(String, String)> = (0..5)
        .map(|i| (format!("c{i}.txt"), "branch\n".to_string()))
        .collect();
    let branch_refs: Vec<(&str, &str)> = branch_files
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    commit_many_dated(
        &repo,
        &branch_refs,
        "branch side conflicts",
        "2020-03-01T00:00:00Z",
    );
    git(&repo, &["branch", "conflict-copy"]);
    git(&repo, &["checkout", "-q", "main"]);
    let main_files: Vec<(String, String)> = (0..5)
        .map(|i| (format!("c{i}.txt"), "main\n".to_string()))
        .collect();
    let main_refs: Vec<(&str, &str)> = main_files
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    commit_many_dated(
        &repo,
        &main_refs,
        "main side conflicts",
        "2020-03-02T00:00:00Z",
    );

    let plan_path = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--max-list",
            "2",
            "--jobs",
            "2",
            "--out",
            plan_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    let text = fs::read_to_string(&plan_path).unwrap();
    let parsed = parse(&text);
    let grade_keys = [
        "sha",
        "base",
        "ahead",
        "behind",
        "author_old",
        "author_new",
        "grade",
        "check",
        "evidence",
        "applies",
        "conflicts",
        "dropped",
        "reason",
    ];
    same_grade(&parsed, "old", "old-copy", &grade_keys);
    let old = parsed.rows.get("refs/heads/old").unwrap();
    assert_eq!(old.get("ahead").map(String::as_str), Some("0"));
    assert_eq!(old.get("grade").map(String::as_str), Some("ancestor"));
    assert_eq!(
        parsed.section.get("refs/heads/old").map(String::as_str),
        Some("DROP")
    );
    assert_eq!(
        parsed
            .section
            .get("refs/heads/old-copy")
            .map(String::as_str),
        Some("DROP")
    );

    let shared = [
        "sha",
        "base",
        "ahead",
        "behind",
        "author_old",
        "author_new",
        "applies",
        "conflicts",
        "dropped",
    ];
    same_grade(&parsed, "conflict", "conflict-copy", &shared);
    let conflict = parsed.rows.get("refs/heads/conflict").unwrap();
    assert_eq!(
        conflict.get("conflicts").map(String::as_str),
        Some("c0.txt,c1.txt,+3 more")
    );
    let partial = parsed.rows.get("refs/heads/partial").unwrap();
    let dropped = partial.get("dropped").unwrap();
    assert!(dropped.ends_with(",+2 more"), "dropped {dropped}\n{text}");
    assert_eq!(partial.get("grade").map(String::as_str), Some("partial"));
    assert_verifies(&plan_path);

    let bogus = set_cell(&text, "refs/heads/partial", "dropped", ABSENT_SHA);
    assert_verify_names(
        &plan_path,
        &bogus,
        &format!("dropped refs/heads/partial: plan {ABSENT_SHA} repo unresolved"),
    );
    let garbage = set_cell(&text, "refs/heads/partial", "dropped", "not-a-sha");
    assert_verify_names(
        &plan_path,
        &garbage,
        "dropped refs/heads/partial: plan not-a-sha repo unresolved",
    );
    let mid = format!("+1 more,{ABSENT_SHA}");
    let misplaced = set_cell(&text, "refs/heads/partial", "dropped", &mid);
    assert_verify_names(
        &plan_path,
        &misplaced,
        "dropped refs/heads/partial: plan +1 more repo unresolved",
    );
}

/// A custom merge driver that would fail must not run during triage. The
/// built-in 3-way merge still reports a clean result for non-overlapping edits.
#[test]
fn triage_neutralizes_external_merge_drivers() {
    use std::os::unix::fs::PermissionsExt;

    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    let marker = root.join("driver-invoked");
    let script = root.join("slow-driver.sh");
    let marker_path = marker.to_str().unwrap();
    let script_path = script.to_str().unwrap();
    assert!(
        !marker_path.contains('\'') && !script_path.contains('\''),
        "temp path is not shell-safe"
    );
    fs::write(
        &script,
        format!("#!/bin/sh\nprintf '%s\\n' invoked >> '{marker_path}'\nexit 1\n"),
    )
    .unwrap();
    let mut perms = fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).unwrap();

    fs::write(repo.join(".gitattributes"), "*.txt merge=slow\n").unwrap();
    fs::write(repo.join("file.txt"), "alpha\nbeta\n").unwrap();
    git(&repo, &["add", "--", ".gitattributes", "file.txt"]);
    git(&repo, &["commit", "-qm", "base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);

    git(&repo, &["checkout", "-q", "-b", "topic-a", &base]);
    fs::write(repo.join("file.txt"), "alpha\nbeta\ntopic-a\n").unwrap();
    git(&repo, &["add", "--", "file.txt"]);
    git(&repo, &["commit", "-qm", "topic a"]);

    git(&repo, &["checkout", "-q", "-b", "topic-b", &base]);
    fs::write(repo.join("file.txt"), "alpha\nbeta\ntopic-b\n").unwrap();
    git(&repo, &["add", "--", "file.txt"]);
    git(&repo, &["commit", "-qm", "topic b"]);

    git(&repo, &["checkout", "-q", "main"]);
    fs::write(repo.join("file.txt"), "trunk\nalpha\nbeta\n").unwrap();
    git(&repo, &["add", "--", "file.txt"]);
    git(&repo, &["commit", "-qm", "trunk side"]);
    git(
        &repo,
        &[
            "config",
            "merge.slow.driver",
            &format!("{script_path} %O %A %B"),
        ],
    );

    let trunk = git(&repo, &["rev-parse", "HEAD"]);
    let topic = git(&repo, &["rev-parse", "topic-a"]);
    let probe = Command::new("git")
        .args(["merge-tree", "--write-tree", &trunk, &topic])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        marker.is_file(),
        "probe did not invoke the merge driver\nstatus {:?}\nstderr {}",
        probe.status.code(),
        String::from_utf8_lossy(&probe.stderr)
    );
    fs::remove_file(&marker).unwrap();

    let plan_path = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--jobs",
            "2",
            "--out",
            plan_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!marker.exists(), "triage invoked the external merge driver");
    assert_eq!(
        ran.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr)
    );
    let parsed = parse(&fs::read_to_string(&plan_path).unwrap());
    for branch in ["refs/heads/topic-a", "refs/heads/topic-b"] {
        let row = parsed
            .rows
            .get(branch)
            .unwrap_or_else(|| panic!("missing {branch}"));
        assert_eq!(
            row.get("applies").map(String::as_str),
            Some("yes"),
            "{branch} {row:?}"
        );
    }
    let still = git(&repo, &["config", "--get", "merge.slow.driver"]);
    assert!(
        still.contains(script_path),
        "triage rewrote the repo config: {still}"
    );
}

fn kit(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(args)
        .env_remove("KITLINE_BACKUP_DIR")
        .env_remove("KITLINE_BACKUP_MAX_AGE_DAYS")
        .env_remove("KITLINE_BACKUP_MAX_MB")
        .env_remove("KITLINE_BACKUP_MAX_COUNT")
        .output()
        .unwrap()
}

fn ref_names(repo: &Path) -> String {
    git(repo, &["for-each-ref", "--format=%(refname)"])
}

fn worktree_of(repo: &Path, branch: &str) -> String {
    let text = git(repo, &["worktree", "list", "--porcelain"]);
    let mut path = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("worktree ") {
            path = rest.to_string();
        } else if line == format!("branch {branch}") {
            return path;
        }
    }
    panic!("no worktree for {branch}\n{text}");
}

fn write_exec(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    let mut mode = fs::metadata(path).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    mode.set_mode(0o755);
    fs::set_permissions(path, mode).unwrap();
}

#[test]
fn triage_include_full_ref_prefixes() {
    let root = tmp();
    let origin = root.join("origin.git");
    let other = root.join("other.git");
    let work = root.join("work");
    fs::create_dir_all(&origin).unwrap();
    fs::create_dir_all(&other).unwrap();
    git(&origin, &["init", "--bare", "-q", "-b", "main"]);
    git(&other, &["init", "--bare", "-q", "-b", "main"]);
    init_empty(&work);
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&work, &["remote", "add", "other", other.to_str().unwrap()]);
    commit_file(&work, "a.txt", "one\n", &["root"]);
    git(&work, &["branch", "local-only", "HEAD"]);
    git(&work, &["push", "-q", "origin", "main"]);
    git(&work, &["push", "-q", "other", "main"]);
    git(&origin, &["branch", "remote-only", "main"]);
    git(&other, &["branch", "foreign", "main"]);
    git(&work, &["fetch", "-q", "origin"]);
    git(&work, &["fetch", "-q", "other"]);

    let heads_plan = root.join("heads.org");
    let heads = kit(&[
        "triage",
        work.to_str().unwrap(),
        "--trunk",
        "main",
        "--include",
        "refs/heads/*",
        "--out",
        heads_plan.to_str().unwrap(),
    ]);
    assert_eq!(
        heads.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&heads.stdout),
        String::from_utf8_lossy(&heads.stderr)
    );
    let heads_text = fs::read_to_string(&heads_plan).unwrap();
    let heads_rows: Vec<_> = parse(&heads_text).rows.into_keys().collect();
    assert_eq!(
        heads_rows,
        vec![
            "refs/heads/local-only".to_string(),
            "refs/heads/main".to_string(),
        ],
        "{heads_text}"
    );
    assert_eq!(
        keyword_values(&heads_text, "include"),
        vec!["refs/heads/*".to_string()]
    );

    let remote_plan = root.join("origin.org");
    let remote = kit(&[
        "triage",
        work.to_str().unwrap(),
        "--trunk",
        "main",
        "--include",
        "refs/remotes/origin/*",
        "--out",
        remote_plan.to_str().unwrap(),
    ]);
    assert_eq!(
        remote.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&remote.stdout),
        String::from_utf8_lossy(&remote.stderr)
    );
    let remote_text = fs::read_to_string(&remote_plan).unwrap();
    let remote_rows: Vec<_> = parse(&remote_text).rows.into_keys().collect();
    assert_eq!(
        remote_rows,
        vec![
            "refs/heads/main".to_string(),
            "refs/remotes/origin/main".to_string(),
            "refs/remotes/origin/remote-only".to_string(),
        ],
        "{remote_text}"
    );

    let heads_ok = kit(&[
        "triage",
        "check",
        work.to_str().unwrap(),
        "--trunk",
        "main",
        "--include",
        "refs/heads/*",
        "--keep",
        "local-only",
    ]);
    assert_eq!(
        heads_ok.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&heads_ok.stdout),
        String::from_utf8_lossy(&heads_ok.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&heads_ok.stderr).contains("refs/remotes/"),
        "{}",
        String::from_utf8_lossy(&heads_ok.stderr)
    );

    let remote_miss = kit(&[
        "triage",
        "check",
        work.to_str().unwrap(),
        "--trunk",
        "main",
        "--include",
        "refs/remotes/origin/*",
    ]);
    let remote_err = String::from_utf8_lossy(&remote_miss.stderr);
    assert_eq!(remote_miss.status.code(), Some(1), "{remote_err}");
    assert!(
        remote_err.contains("refs/remotes/origin/remote-only"),
        "{remote_err}"
    );
    assert!(
        !remote_err.contains("refs/heads/local-only"),
        "{remote_err}"
    );
    assert!(!remote_err.contains("refs/remotes/other/"), "{remote_err}");

    let remote_ok = kit(&[
        "triage",
        "check",
        work.to_str().unwrap(),
        "--trunk",
        "main",
        "--include",
        "refs/remotes/origin/*",
        "--keep",
        "main",
        "--keep",
        "remote-only",
    ]);
    assert_eq!(
        remote_ok.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&remote_ok.stdout),
        String::from_utf8_lossy(&remote_ok.stderr)
    );
}

#[test]
fn prune_remote_filters_non_target_refs_and_chunks() {
    let root = tmp();
    let origin = root.join("origin.git");
    let other = root.join("other.git");
    let work = root.join("work");
    fs::create_dir_all(&origin).unwrap();
    fs::create_dir_all(&other).unwrap();
    git(&origin, &["init", "--bare", "-q", "-b", "main"]);
    git(&other, &["init", "--bare", "-q", "-b", "main"]);
    init_empty(&work);
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&work, &["remote", "add", "other", other.to_str().unwrap()]);
    commit_file(&work, "a.txt", "one\n", &["root"]);
    for name in [
        "drop-1",
        "drop-2",
        "drop-3",
        "drop-4",
        "drop-5",
        "local-only",
    ] {
        git(&work, &["branch", name, "HEAD"]);
    }
    commit_file(&work, "b.txt", "two\n", &["second"]);
    git(
        &work,
        &[
            "push", "-q", "origin", "main", "drop-1", "drop-2", "drop-3", "drop-4", "drop-5",
        ],
    );
    git(
        &work,
        &[
            "push", "-q", "other", "main", "drop-1", "drop-2", "drop-3", "drop-4", "drop-5",
        ],
    );
    git(&other, &["branch", "foreign", "main"]);
    git(&work, &["fetch", "-q", "other"]);

    let plan = root.join("plan.org");
    let triaged = kit(&[
        "triage",
        work.to_str().unwrap(),
        "--trunk",
        "main",
        "--keep",
        "main",
        "--out",
        plan.to_str().unwrap(),
    ]);
    assert_eq!(
        triaged.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&triaged.stdout),
        String::from_utf8_lossy(&triaged.stderr)
    );

    let log = root.join("push-batches");
    let mut hook = String::from("#!/bin/sh\n");
    hook.push_str("n=0\n");
    hook.push_str("while read -r _old _new _ref; do\n");
    hook.push_str("  n=$((n + 1))\n");
    hook.push_str("done\n");
    hook.push_str(&format!("printf '%s\\n' \"$n\" >> '{}'\n", log.display()));
    hook.push_str("if [ \"$n\" -gt 2 ]; then\n");
    hook.push_str("  echo \"batch larger than 2: $n\" >&2\n");
    hook.push_str("  exit 1\n");
    hook.push_str("fi\n");
    write_exec(&origin.join("hooks").join("pre-receive"), &hook);
    let other_before = ref_names(&other);
    let local_before = ref_names(&work);

    let bundle = root.join("backup.bundle");
    let manifest = root.join("backup.tsv");
    let applied = kit(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--remote",
        "origin",
        "--chunk",
        "2",
        "--bundle",
        bundle.to_str().unwrap(),
        "--manifest",
        manifest.to_str().unwrap(),
        "--apply",
    ]);
    assert_eq!(
        applied.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&applied.stdout),
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(
        String::from_utf8_lossy(&applied.stdout).contains("pruned 5 DROP heads"),
        "{}",
        String::from_utf8_lossy(&applied.stdout)
    );
    assert_eq!(fs::read_to_string(&log).unwrap(), "2\n2\n1\n");
    assert_eq!(ref_names(&other), other_before);
    let origin_refs = ref_names(&origin);
    assert!(origin_refs.lines().eq(["refs/heads/main"]), "{origin_refs}");
    let local_after = ref_names(&work);
    for name in ["drop-1", "drop-2", "drop-3", "drop-4", "drop-5"] {
        assert!(
            !origin_refs.contains(&format!("refs/heads/{name}")),
            "{origin_refs}"
        );
        assert!(local_before.contains(&format!("refs/heads/{name}")));
        assert!(local_after.contains(&format!("refs/heads/{name}")));
        assert!(local_before.contains(&format!("refs/remotes/origin/{name}")));
        assert!(other_before.contains(&format!("refs/heads/{name}")));
        assert!(local_after.contains(&format!("refs/remotes/other/{name}")));
    }
    assert!(other_before.contains("refs/heads/foreign"));
    assert!(
        !bundle.exists(),
        "ancestor drops are recorded in the manifest only"
    );
    let manifest_text = fs::read_to_string(&manifest).unwrap();
    assert!(
        manifest_text.contains("# bundle_mode: manifest-only\n"),
        "{manifest_text}"
    );
    for name in ["drop-1", "drop-2", "drop-3", "drop-4", "drop-5"] {
        let remote_ref = format!("refs/remotes/origin/{name}");
        assert!(manifest_text.contains(&remote_ref), "{manifest_text}");
    }
    assert!(!manifest_text.contains("refs/heads/"), "{manifest_text}");
    assert!(
        !manifest_text.contains("refs/remotes/other/"),
        "{manifest_text}"
    );
}

#[test]
fn prune_local_only_guards_checked_out_worktree() {
    let root = tmp();
    let origin = root.join("origin.git");
    let work = root.join("work");
    let linked = root.join("linked");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-q", "-b", "main"]);
    init_empty(&work);
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    commit_file(&work, "a.txt", "one\n", &["root"]);
    git(&work, &["branch", "merged-a", "HEAD"]);
    git(&work, &["branch", "merged-b", "HEAD"]);
    commit_file(&work, "b.txt", "two\n", &["second"]);
    git(
        &work,
        &["push", "-q", "origin", "main", "merged-a", "merged-b"],
    );
    git(
        &work,
        &[
            "worktree",
            "add",
            "-q",
            linked.to_str().unwrap(),
            "merged-a",
        ],
    );
    let wt = worktree_of(&work, "refs/heads/merged-a");

    let plan = root.join("plan.org");
    let triaged = kit(&[
        "triage",
        work.to_str().unwrap(),
        "--trunk",
        "main",
        "--keep",
        "main",
        "--out",
        plan.to_str().unwrap(),
    ]);
    assert_eq!(
        triaged.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&triaged.stdout),
        String::from_utf8_lossy(&triaged.stderr)
    );
    let before = ref_names(&work);
    let blocked_bundle = root.join("blocked.bundle");
    let blocked = kit(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--local-only",
        "--bundle",
        blocked_bundle.to_str().unwrap(),
        "--apply",
    ]);
    let blocked_err = String::from_utf8_lossy(&blocked.stderr);
    assert_eq!(blocked.status.code(), Some(1), "{blocked_err}");
    assert!(
        blocked_err.contains(&format!(
            "cannot prune checked-out branch refs/heads/merged-a (worktree {wt})"
        )),
        "{blocked_err}"
    );
    assert!(!blocked_bundle.exists());
    assert_eq!(ref_names(&work), before);

    let bundle = root.join("backup.bundle");
    let applied = kit(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--local-only",
        "--skip-checked-out",
        "--bundle",
        bundle.to_str().unwrap(),
        "--apply",
    ]);
    let err = String::from_utf8_lossy(&applied.stderr);
    let out = String::from_utf8_lossy(&applied.stdout);
    assert_eq!(applied.status.code(), Some(0), "stdout {out}\nstderr {err}");
    assert!(
        err.contains(&format!(
            "prune: skipping checked-out branch refs/heads/merged-a (worktree {wt})"
        )),
        "{err}"
    );
    assert!(out.contains("pruned 1 DROP heads"), "{out}");
    assert!(
        !bundle.exists(),
        "ancestor drops are recorded in the manifest only"
    );
    let manifest_text = fs::read_to_string(root.join("plan.prune-backup.tsv")).unwrap();
    assert!(
        manifest_text.contains("# bundle_mode: manifest-only\n"),
        "{manifest_text}"
    );
    assert!(
        manifest_text.contains("refs/heads/merged-b"),
        "{manifest_text}"
    );
    assert!(
        !manifest_text.contains("refs/heads/merged-a"),
        "{manifest_text}"
    );
    assert!(!manifest_text.contains("refs/remotes/"), "{manifest_text}");
    let refs = ref_names(&work);
    assert!(refs.contains("refs/heads/main"), "{refs}");
    assert!(refs.contains("refs/heads/merged-a"), "{refs}");
    assert!(
        !refs.lines().any(|line| line == "refs/heads/merged-b"),
        "{refs}"
    );
    assert!(refs.contains("refs/remotes/origin/main"), "{refs}");
    assert!(refs.contains("refs/remotes/origin/merged-a"), "{refs}");
    assert!(refs.contains("refs/remotes/origin/merged-b"), "{refs}");
}

fn kit_ok(args: &[&str]) -> std::process::Output {
    let out = kit(args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn kit_tmpdir(tmp: &Path, args: &[&str]) -> std::process::Output {
    let out = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(args)
        .env("TMPDIR", tmp)
        .env_remove("KITLINE_BACKUP_DIR")
        .env_remove("KITLINE_BACKUP_MAX_AGE_DAYS")
        .env_remove("KITLINE_BACKUP_MAX_MB")
        .env_remove("KITLINE_BACKUP_MAX_COUNT")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn touch_ago(path: &Path, spec: &str) {
    let out = Command::new("touch")
        .args(["-d", spec])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "touch {spec}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn prune_backup_tsvs(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".prune-backup.tsv") {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

fn manifest_sha(text: &str, branch: &str) -> String {
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') || line.starts_with("ref\t") {
            continue;
        }
        let mut cols = line.split('\t');
        let name = cols.next().unwrap_or("");
        let sha = cols.next().unwrap_or("");
        if name == branch {
            return sha.to_string();
        }
    }
    panic!("missing {branch}\n{text}");
}

fn ancestor_drop(root: &Path) -> (PathBuf, PathBuf) {
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "a.txt", "one\n", &["root"]);
    git(&repo, &["branch", "old", "HEAD"]);
    commit_file(&repo, "b.txt", "two\n", &["second"]);
    let plan = root.join("plan.org");
    kit_ok(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--keep",
        "main",
        "--out",
        plan.to_str().unwrap(),
    ]);
    (repo, plan)
}

fn landed_side(root: &Path) -> (PathBuf, PathBuf, String) {
    let repo = root.join("repo");
    init_empty(&repo);
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut big = Vec::with_capacity(256 * 1024);
    for _ in 0..(256 * 1024) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        big.push((state >> 56) as u8);
    }
    fs::write(repo.join("big.bin"), &big).unwrap();
    git(&repo, &["add", "big.bin"]);
    git(&repo, &["commit", "-qm", "root"]);
    commit_file(&repo, "extra.txt", "side\n", &["second"]);
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    let parent = git(&repo, &["rev-parse", "HEAD^"]);
    let sha = git(
        &repo,
        &[
            "commit-tree",
            &tree,
            "-p",
            &parent,
            "-m",
            "landed differently",
        ],
    );
    git(&repo, &["branch", "topic", &sha]);
    let plan = root.join("plan.org");
    kit_ok(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--keep",
        "main",
        "--out",
        plan.to_str().unwrap(),
    ]);
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    assert_eq!(
        parsed.section.get("refs/heads/topic").map(String::as_str),
        Some("DROP"),
        "{text}"
    );
    (repo, plan, sha)
}

#[test]
fn prune_ancestor_is_manifest_only_and_restores_with_update_ref() {
    let root = tmp();
    let (repo, plan) = ancestor_drop(&root);
    let bundle = root.join("backup.bundle");
    let manifest = root.join("backup.tsv");
    let applied = kit_ok(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--bundle",
        bundle.to_str().unwrap(),
        "--manifest",
        manifest.to_str().unwrap(),
        "--no-auto-prune-backups",
        "--apply",
    ]);
    let stdout = String::from_utf8_lossy(&applied.stdout);
    assert!(stdout.contains("backup: none"), "{stdout}");
    assert!(!bundle.exists());
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(text.contains("# bundle: none\n"), "{text}");
    assert!(text.contains("# bundle_mode: manifest-only\n"), "{text}");
    assert!(text.contains("# trunk_sha: "), "{text}");
    let sha = manifest_sha(&text, "refs/heads/old");
    git(&repo, &["update-ref", "refs/heads/old", &sha]);
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/old"]), sha);
}

#[test]
fn prune_non_ancestor_writes_a_thin_bundle_smaller_than_full() {
    let thin_root = tmp();
    let (repo, plan, sha) = landed_side(&thin_root);
    let trunk = parse(&fs::read_to_string(&plan).unwrap())
        .header
        .get("trunk_sha")
        .cloned()
        .unwrap();
    let thin = thin_root.join("thin.bundle");
    let thin_manifest = thin_root.join("thin.tsv");
    kit_ok(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--bundle",
        thin.to_str().unwrap(),
        "--manifest",
        thin_manifest.to_str().unwrap(),
        "--no-auto-prune-backups",
        "--apply",
    ]);
    let text = fs::read_to_string(&thin_manifest).unwrap();
    assert!(text.contains("# bundle_mode: thin\n"), "{text}");
    assert!(
        text.contains(&format!("# bundle_base: {trunk}\n")),
        "{text}"
    );
    assert!(text.contains("# bundle_bytes: "), "{text}");
    let digest = Sha256::digest(fs::read(&thin).unwrap());
    let expected: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert!(
        text.contains(&format!("# bundle_sha256: {expected}\n")),
        "{text}"
    );
    git(&repo, &["bundle", "verify", thin.to_str().unwrap()]);
    git(
        &repo,
        &[
            "fetch",
            "--update-head-ok",
            thin.to_str().unwrap(),
            "refs/heads/topic:refs/heads/restored",
        ],
    );
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/restored"]), sha);
    let thin_len = fs::metadata(&thin).unwrap().len();

    let full_root = tmp();
    let (full_repo, full_plan, _) = landed_side(&full_root);
    let full = full_root.join("full.bundle");
    let full_manifest = full_root.join("full.tsv");
    let args = full_prune_args(&full_plan, &full, &full_manifest);
    if !git_makes_whole_bundles(&full_root, &full_repo) {
        assert_full_prune_refused(&full_repo, &full_root, &kit(&args));
        return;
    }
    kit_ok(&args);
    let full_text = fs::read_to_string(&full_manifest).unwrap();
    assert!(full_text.contains("# bundle_mode: full\n"), "{full_text}");
    git(&full_repo, &["bundle", "verify", full.to_str().unwrap()]);
    let full_len = fs::metadata(&full).unwrap().len();
    assert!(thin_len * 4 < full_len, "thin {thin_len} full {full_len}");
    if let Some(path) = std::env::var_os("KITLINE_SIZE_NOTE") {
        fs::write(path, format!("thin {thin_len}\nfull {full_len}\n")).unwrap();
    }
}

fn full_prune_args<'a>(plan: &'a Path, bundle: &'a Path, manifest: &'a Path) -> [&'a str; 10] {
    [
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--full-bundle",
        "--bundle",
        bundle.to_str().unwrap(),
        "--manifest",
        manifest.to_str().unwrap(),
        "--no-auto-prune-backups",
        "--apply",
    ]
}

/// False on a machine whose git guard refuses a bundle of a whole repository.
fn git_makes_whole_bundles(root: &Path, repo: &Path) -> bool {
    let probe = root.join("probe.bundle");
    let made = Command::new("git")
        .args(["bundle", "create", "-q", probe.to_str().unwrap(), "HEAD"])
        .current_dir(repo)
        .output()
        .unwrap();
    let _ = fs::remove_file(&probe);
    made.status.success()
}

fn assert_full_prune_refused(repo: &Path, root: &Path, out: &std::process::Output) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{err}");
    for want in ["nothing was deleted", "--full-bundle", "--no-bundle"] {
        assert!(err.contains(want), "{err}");
    }
    assert!(
        ref_names(repo).contains("refs/heads/topic"),
        "topic is gone"
    );
    assert!(!root.join("full.bundle").exists(), "a bundle was left");
    assert!(!root.join("full.tsv").exists(), "a manifest was left");
}

#[test]
fn relative_bundle_path_is_taken_from_the_current_directory() {
    let root = tmp();
    let (repo, plan, _) = landed_side(&root);
    let out = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", "prune", plan.to_str().unwrap()])
        .args(["--bundle", "b.bundle", "--manifest", "b.tsv", "--apply"])
        .current_dir(&root)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    let bundle = root.join("b.bundle");
    git(&repo, &["bundle", "verify", bundle.to_str().unwrap()]);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[test]
fn full_bundle_behind_a_guard_deletes_nothing() {
    let root = tmp();
    let (repo, plan, _) = landed_side(&root);
    let guard = root.join("git-guard");
    write_exec(
        &guard,
        "#!/bin/sh\n\
         case \" $* \" in\n\
         *' bundle create '*' ^'*) ;;\n\
         *' bundle create '*) echo 'guard: whole bundle refused' >&2; exit 1 ;;\n\
         esac\n\
         exec git \"$@\"\n",
    );
    let prune = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_kitline"))
            .args(args)
            .env("KITLINE_GIT", &guard)
            .output()
            .unwrap()
    };
    let bundle = root.join("full.bundle");
    let manifest = root.join("full.tsv");
    let args = full_prune_args(&plan, &bundle, &manifest);
    let refused = prune(&args);
    assert_full_prune_refused(&repo, &root, &refused);
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("guard: whole bundle refused"), "{err}");

    let normal: Vec<&str> = args
        .iter()
        .copied()
        .filter(|arg| *arg != "--full-bundle")
        .collect();
    let pruned = prune(&normal);
    let err = String::from_utf8_lossy(&pruned.stderr);
    assert_eq!(pruned.status.code(), Some(0), "{err}");
    assert!(!ref_names(&repo).contains("refs/heads/topic"));
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(text.contains("# bundle_mode: thin\n"), "{text}");
}

#[test]
fn prune_apply_enforces_backup_count_age_and_size() {
    let count_root = tmp();
    let (_repo, plan) = ancestor_drop(&count_root);
    let dir = count_root.join("backups");
    fs::create_dir_all(&dir).unwrap();
    for (name, ago) in [("a", "3 days ago"), ("b", "2 days ago"), ("c", "1 day ago")] {
        let path = dir.join(format!("{name}.prune-backup.tsv"));
        fs::write(&path, b"seed\n").unwrap();
        touch_ago(&path, ago);
    }
    let counted = kit_ok(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--backup-dir",
        dir.to_str().unwrap(),
        "--keep-backups-count",
        "1",
        "--keep-backups-days",
        "3650",
        "--max-backup-mb",
        "1000",
        "--apply",
    ]);
    let counted_out = String::from_utf8_lossy(&counted.stdout);
    assert!(
        counted_out.contains("backups: kept 1, removed 3,"),
        "{counted_out}"
    );
    assert!(!dir.join("a.prune-backup.tsv").exists());
    assert!(!dir.join("b.prune-backup.tsv").exists());
    assert!(!dir.join("c.prune-backup.tsv").exists());
    assert_eq!(prune_backup_tsvs(&dir).len(), 1);

    let age_root = tmp();
    let (_repo, plan) = ancestor_drop(&age_root);
    let dir = age_root.join("backups");
    fs::create_dir_all(&dir).unwrap();
    let old = dir.join("old.prune-backup.tsv");
    let recent = dir.join("recent.prune-backup.tsv");
    fs::write(&old, b"old\n").unwrap();
    fs::write(&recent, b"recent\n").unwrap();
    touch_ago(&old, "30 days ago");
    touch_ago(&recent, "1 day ago");
    kit_ok(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--backup-dir",
        dir.to_str().unwrap(),
        "--keep-backups-count",
        "20",
        "--keep-backups-days",
        "14",
        "--max-backup-mb",
        "1000",
        "--apply",
    ]);
    assert!(!old.exists());
    assert!(recent.exists());
    assert_eq!(prune_backup_tsvs(&dir).len(), 2);

    let size_root = tmp();
    let (_repo, plan) = ancestor_drop(&size_root);
    let dir = size_root.join("backups");
    fs::create_dir_all(&dir).unwrap();
    let big = dir.join("big.prune-backup.tsv");
    fs::write(&big, vec![b'z'; 2 * 1024 * 1024]).unwrap();
    touch_ago(&big, "1 day ago");
    kit_ok(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--backup-dir",
        dir.to_str().unwrap(),
        "--keep-backups-count",
        "20",
        "--keep-backups-days",
        "3650",
        "--max-backup-mb",
        "1",
        "--apply",
    ]);
    assert!(!big.exists());
    assert_eq!(prune_backup_tsvs(&dir).len(), 1);
}

#[test]
fn prune_auto_retention_stays_inside_an_explicit_managed_parent() {
    let root = tmp();
    let (_repo, plan) = ancestor_drop(&root);
    let managed = root.join("managed");
    let parent = managed.join("repo");
    let other = managed.join("other");
    let outside = root.join("outside");
    fs::create_dir_all(&parent).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let inside = parent.join("old.prune-backup.tsv");
    let stay = other.join("stay.prune-backup.tsv");
    let outer = outside.join("stay.prune-backup.tsv");
    for path in [&inside, &stay, &outer] {
        fs::write(path, b"seed\n").unwrap();
        touch_ago(path, "2 days ago");
    }
    let manifest = parent.join("plan.prune-backup.tsv");
    let bundle = parent.join("plan.prune-backup.bundle");
    kit_ok(&[
        "triage",
        "prune",
        plan.to_str().unwrap(),
        "--backup-dir",
        managed.to_str().unwrap(),
        "--manifest",
        manifest.to_str().unwrap(),
        "--bundle",
        bundle.to_str().unwrap(),
        "--keep-backups-count",
        "1",
        "--keep-backups-days",
        "3650",
        "--max-backup-mb",
        "1000",
        "--apply",
    ]);
    assert!(manifest.exists());
    assert!(!bundle.exists());
    assert!(!inside.exists());
    assert!(stay.exists());
    assert!(outer.exists());
}

#[test]
fn backups_prune_removes_old_backups_and_dead_scratch_only() {
    let root = tmp();
    let temp = root.join("temp");
    fs::create_dir_all(&temp).unwrap();
    let pid = std::process::id();
    let dead = temp.join(format!("kitline-triage-dead-{pid}"));
    let live = temp.join(format!("kitline-triage-live-{pid}"));
    let young = temp.join(format!("kitline-merge-young-{pid}"));
    let old = temp.join(format!("kitline-merge-old-{pid}"));
    let tests = temp.join(format!("kitline-triage-test-keep-{pid}"));
    for dir in [&dead, &live, &young, &old, &tests] {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("blob"), b"x").unwrap();
    }
    fs::write(dead.join("kitline.pid"), "4294967294\n").unwrap();
    fs::write(live.join("kitline.pid"), format!("{pid}\n")).unwrap();
    touch_ago(&old, "3 hours ago");

    let backup = root.join("backups");
    fs::create_dir_all(&backup).unwrap();
    let stale = backup.join("stale.prune-backup.tsv");
    let fresh = backup.join("fresh.prune-backup.tsv");
    fs::write(&stale, b"old\n").unwrap();
    fs::write(&fresh, b"new\n").unwrap();
    touch_ago(&stale, "30 days ago");

    let listed = kit_tmpdir(
        &temp,
        &[
            "triage",
            "backups",
            "--dir",
            backup.to_str().unwrap(),
            "--include-scratch",
        ],
    );
    let listed_out = String::from_utf8_lossy(&listed.stdout);
    assert!(listed_out.contains("backups: 2 items"), "{listed_out}");
    assert!(listed_out.contains("dead pid"), "{listed_out}");
    assert!(listed_out.contains("live pid"), "{listed_out}");
    assert!(listed_out.contains(young.to_str().unwrap()), "{listed_out}");
    assert!(listed_out.contains(old.to_str().unwrap()), "{listed_out}");
    assert!(dead.exists(), "list must not delete scratch dirs");
    assert!(old.exists(), "list must not delete scratch dirs");
    assert!(young.exists());
    assert!(live.exists());

    let preview = kit_tmpdir(
        &temp,
        &[
            "triage",
            "backups",
            "--dir",
            backup.to_str().unwrap(),
            "--prune",
            "--include-scratch",
            "--max-age",
            "14",
            "--keep",
            "20",
            "--max-mb",
            "100",
        ],
    );
    let preview_out = String::from_utf8_lossy(&preview.stdout);
    assert!(
        preview_out.contains("backups: kept 1, would remove 1,"),
        "{preview_out}"
    );
    assert!(
        preview_out.contains("scratch: would remove 2 dirs,"),
        "{preview_out}"
    );
    assert!(dead.exists(), "dry-run must not delete scratch dirs");
    assert!(old.exists(), "dry-run must not delete scratch dirs");

    let pruned = kit_tmpdir(
        &temp,
        &[
            "triage",
            "backups",
            "--dir",
            backup.to_str().unwrap(),
            "--prune",
            "--apply",
            "--include-scratch",
            "--max-age",
            "14",
            "--keep",
            "20",
            "--max-mb",
            "100",
        ],
    );
    let pruned_out = String::from_utf8_lossy(&pruned.stdout);
    assert!(
        pruned_out.contains("backups: kept 1, removed 1,"),
        "{pruned_out}"
    );
    assert!(
        pruned_out.contains("scratch: removed 2 dirs,"),
        "{pruned_out}"
    );
    assert!(!stale.exists());
    assert!(fresh.exists());
    assert!(!dead.exists());
    assert!(!old.exists());
    assert!(young.exists());
    assert!(live.exists());
    assert!(tests.exists());

    // Triage startup sweeps stale scratch directories automatically.
    let dead_startup = temp.join(format!("kitline-triage-startup-{pid}"));
    fs::create_dir_all(&dead_startup).unwrap();
    fs::write(dead_startup.join("kitline.pid"), "4294967294\n").unwrap();
    let repo = root.join("startup-repo");
    init_empty(&repo);
    commit_file(&repo, "a.txt", "one\n", &["root"]);
    let plan = root.join("startup.org");
    kit_tmpdir(
        &temp,
        &[
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--keep",
            "main",
            "--out",
            plan.to_str().unwrap(),
        ],
    );
    assert!(!dead_startup.exists(), "triage startup sweeps dead pid");

    kit_tmpdir(
        &temp,
        &[
            "triage",
            "backups",
            "--dir",
            backup.to_str().unwrap(),
            "--prune",
            "--all",
            "--apply",
            "--include-scratch",
        ],
    );
    assert!(!fresh.exists());
    assert!(!young.exists());
    assert!(live.exists());
    assert!(tests.exists());
    let _ = fs::remove_dir_all(&live);
    let _ = fs::remove_dir_all(&tests);
}

const PARTIAL_COLS: &[&str] = &[
    "branch",
    "sha",
    "base",
    "ahead",
    "behind",
    "author_old",
    "author_new",
    "author_new_epoch",
    "grade",
    "bucket",
    "check",
    "evidence",
    "applies",
    "builds",
    "conflicts",
    "dropped",
    "reason",
];

fn run_triage(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(args)
        .env("KITLINE_MIN_FREE_BYTES", "0")
        .output()
        .unwrap()
}

fn assert_triage_ok(out: &std::process::Output) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout {}\nstderr {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn partial_of(out: &Path) -> PathBuf {
    let mut name = out.as_os_str().to_os_string();
    name.push(".partial");
    PathBuf::from(name)
}

fn org_cells(cells: &[String]) -> String {
    let mut line = String::from("|");
    for cell in cells {
        line.push(' ');
        line.push_str(cell);
        line.push_str(" |");
    }
    line
}

fn partial_text(trunk: &str, trunk_ref: &str, cmd: &str, rows: &[Vec<String>]) -> String {
    let mut buf = String::new();
    buf.push_str("#+partial_version: 1\n");
    buf.push_str(&format!("#+trunk_sha: {trunk}\n"));
    buf.push_str(&format!("#+trunk_ref: {trunk_ref}\n"));
    buf.push_str(&format!("#+check_cmd: {cmd}\n"));
    let cols: Vec<String> = PARTIAL_COLS.iter().map(|col| (*col).to_string()).collect();
    buf.push_str(&org_cells(&cols));
    buf.push('\n');
    buf.push_str(&org_cells(&vec!["---".to_string(); PARTIAL_COLS.len()]));
    buf.push('\n');
    for row in rows {
        assert_eq!(row.len(), PARTIAL_COLS.len());
        buf.push_str(&org_cells(row));
        buf.push('\n');
    }
    buf
}

fn open_row(
    branch: &str,
    sha: &str,
    base: &str,
    ahead: &str,
    behind: &str,
    evidence: &str,
    builds: &str,
) -> Vec<String> {
    vec![
        branch.to_string(),
        sha.to_string(),
        base.to_string(),
        ahead.to_string(),
        behind.to_string(),
        "2020-01-01T00:00:00Z".to_string(),
        "2020-01-02T00:00:00Z".to_string(),
        "1".to_string(),
        "open".to_string(),
        "rest".to_string(),
        String::new(),
        evidence.to_string(),
        "yes".to_string(),
        builds.to_string(),
        String::new(),
        String::new(),
        "applies".to_string(),
    ]
}

fn tip_counts(repo: &Path, trunk: &str, tip: &str) -> (String, String, String) {
    let base = git(repo, &["merge-base", trunk, tip]);
    let ahead = git(repo, &["rev-list", "--count", &format!("{base}..{tip}")]);
    let behind = git(repo, &["rev-list", "--count", &format!("{tip}..{trunk}")]);
    (base, ahead, behind)
}

fn check_log_cmd(log: &Path) -> String {
    let path = log.to_str().unwrap();
    assert!(!path.contains('\''), "temp path is not shell-safe");
    format!("echo \"$KITLINE_CHECK_BRANCH\" >> '{path}'")
}

fn drop_column(text: &str, column: &str) -> String {
    let mut out = String::new();
    let mut drop_at: Option<usize> = None;
    for line in text.lines() {
        if !line.starts_with('|') {
            out.push_str(line);
            out.push('\n');
            if line.starts_with("* ") {
                drop_at = None;
            }
            continue;
        }
        let got = cells(line);
        if got.iter().any(|cell| cell == column) {
            drop_at = got.iter().position(|cell| cell == column);
        }
        let Some(index) = drop_at else {
            out.push_str(line);
            out.push('\n');
            continue;
        };
        let mut rebuilt = String::from("|");
        for (i, cell) in got.iter().enumerate() {
            if i == index {
                continue;
            }
            rebuilt.push(' ');
            rebuilt.push_str(cell);
            rebuilt.push_str(" |");
        }
        out.push_str(&rebuilt);
        out.push('\n');
    }
    out
}

/// A cached `(branch, sha)` is not checked again. A new branch and a moved tip are.
#[test]
fn resume_reuses_a_cached_row_and_grades_the_rest() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "base.txt", "base\n", &["base"]);
    let trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "cached", &trunk]);
    commit_file(&repo, "cached.txt", "cached\n", &["cached"]);
    let cached = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "fresh", &trunk]);
    commit_file(&repo, "fresh.txt", "fresh\n", &["fresh"]);
    git(&repo, &["checkout", "-q", "-b", "moved", &trunk]);
    commit_file(&repo, "moved.txt", "v1\n", &["moved v1"]);
    let moved_old = git(&repo, &["rev-parse", "HEAD"]);
    commit_file(&repo, "moved.txt", "v2\n", &["moved v2"]);
    git(&repo, &["checkout", "-q", "main"]);

    let (base, ahead, behind) = tip_counts(&repo, &trunk, &cached);
    let log = root.join("checks.log");
    let cmd = check_log_cmd(&log);
    let plan = root.join("plan.org");
    let partial = partial_of(&plan);
    let mut body = partial_text(
        &trunk,
        "refs/heads/main",
        &cmd,
        &[
            open_row(
                "refs/heads/cached",
                &cached,
                &base,
                &ahead,
                &behind,
                "from-partial",
                "yes",
            ),
            open_row(
                "refs/heads/moved",
                &moved_old,
                &base,
                &ahead,
                &behind,
                "old-tip",
                "yes",
            ),
        ],
    )
    .into_bytes();
    body.extend_from_slice(b"| refs/heads/cut");
    fs::write(&partial, body).unwrap();

    let ran = run_triage(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--jobs",
        "2",
        "--resume",
        "--check-cmd",
        &cmd,
        "--out",
        plan.to_str().unwrap(),
    ]);
    assert_triage_ok(&ran);
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(err.contains("ignoring truncated trailing line"), "{err}");
    assert!(!partial.exists(), "partial plan was left behind");
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    let cached_row = parsed.rows.get("refs/heads/cached").unwrap();
    assert_eq!(
        cached_row.get("evidence").map(String::as_str),
        Some("from-partial")
    );
    assert_eq!(cached_row.get("builds").map(String::as_str), Some("yes"));
    assert_eq!(
        cached_row.get("sha").map(String::as_str),
        Some(cached.as_str())
    );
    let moved = parsed.rows.get("refs/heads/moved").unwrap();
    assert_ne!(
        moved.get("sha").map(String::as_str),
        Some(moved_old.as_str())
    );
    assert_ne!(moved.get("evidence").map(String::as_str), Some("old-tip"));
    let logged = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !logged.contains("refs/heads/cached"),
        "cached row was checked again\n{logged}"
    );
    assert!(
        logged.contains("refs/heads/fresh"),
        "fresh branch was not graded\n{logged}"
    );
    assert!(
        logged.contains("refs/heads/moved"),
        "moved tip was not graded\n{logged}"
    );
}

#[test]
fn resume_ignores_a_stale_trunk() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "base.txt", "base\n", &["base"]);
    let trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "topic", &trunk]);
    commit_file(&repo, "topic.txt", "topic\n", &["topic"]);
    let topic = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    let (base, ahead, behind) = tip_counts(&repo, &trunk, &topic);
    let log = root.join("checks.log");
    let cmd = check_log_cmd(&log);
    let plan = root.join("plan.org");
    let partial = partial_of(&plan);
    fs::write(
        &partial,
        partial_text(
            &"a".repeat(40),
            "refs/heads/main",
            &cmd,
            &[open_row(
                "refs/heads/topic",
                &topic,
                &base,
                &ahead,
                &behind,
                "from-partial",
                "yes",
            )],
        ),
    )
    .unwrap();
    let ran = run_triage(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--resume",
        "--check-cmd",
        &cmd,
        "--out",
        plan.to_str().unwrap(),
    ]);
    assert_triage_ok(&ran);
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(err.contains("ignoring stale partial plan"), "{err}");
    assert!(!partial.exists());
    let parsed = parse(&fs::read_to_string(&plan).unwrap());
    assert_ne!(
        parsed
            .rows
            .get("refs/heads/topic")
            .unwrap()
            .get("evidence")
            .map(String::as_str),
        Some("from-partial")
    );
    let logged = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        logged.contains("refs/heads/topic"),
        "stale partial skipped the grade\n{logged}"
    );
}

/// `main` and `develop` can share a tip. A partial recorded against `main`
/// must not be reused when the resume asks for `develop`.
#[test]
fn resume_ignores_a_partial_from_another_trunk_at_the_same_sha() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "base.txt", "base\n", &["base"]);
    let trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["branch", "develop"]);
    git(&repo, &["checkout", "-q", "-b", "topic", &trunk]);
    commit_file(&repo, "topic.txt", "topic\n", &["topic"]);
    let topic = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "main"]);
    assert_eq!(git(&repo, &["rev-parse", "develop"]), trunk);
    let (base, ahead, behind) = tip_counts(&repo, &trunk, &topic);
    let log = root.join("checks.log");
    let cmd = check_log_cmd(&log);
    let plan = root.join("plan.org");
    let partial = partial_of(&plan);
    fs::write(
        &partial,
        partial_text(
            &trunk,
            "refs/heads/main",
            &cmd,
            &[open_row(
                "refs/heads/topic",
                &topic,
                &base,
                &ahead,
                &behind,
                "from-partial",
                "yes",
            )],
        ),
    )
    .unwrap();
    let ran = run_triage(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "develop",
        "--resume",
        "--check-cmd",
        &cmd,
        "--out",
        plan.to_str().unwrap(),
    ]);
    assert_triage_ok(&ran);
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(err.contains("ignoring stale partial plan"), "{err}");
    assert!(err.contains("trunk_ref"), "{err}");
    assert!(!partial.exists());
    let parsed = parse(&fs::read_to_string(&plan).unwrap());
    assert_ne!(
        parsed
            .rows
            .get("refs/heads/topic")
            .unwrap()
            .get("evidence")
            .map(String::as_str),
        Some("from-partial")
    );
    let logged = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        logged.contains("refs/heads/topic"),
        "same-sha trunk ref was reused\n{logged}"
    );
}

#[test]
fn check_cmd_sets_builds_and_the_land_verb() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "app.txt", "base\n", &["base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    branch_from(&repo, &base, "pass", "app.txt", "ok\n", &["pass"]);
    branch_from(&repo, &base, "fail", "app.txt", "BROKEN\n", &["fail"]);
    branch_from(
        &repo,
        &base,
        "conflict",
        "conflict.txt",
        "side\n",
        &["conflict"],
    );
    commit_file(&repo, "conflict.txt", "trunk\n", &["trunk side"]);

    let plan = root.join("plan.org");
    let capnp = root.join("plan.capnp");
    let cmd = "! grep -q BROKEN app.txt";
    let ran = run_triage(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--jobs",
        "2",
        "--check-cmd",
        cmd,
        "--out",
        plan.to_str().unwrap(),
        "--capnp-out",
        capnp.to_str().unwrap(),
    ]);
    assert_triage_ok(&ran);
    let text = fs::read_to_string(&plan).unwrap();
    let parsed = parse(&text);
    assert_eq!(
        parsed.header.get("check_cmd").map(String::as_str),
        Some(cmd)
    );
    let row = |name: &str| parsed.rows.get(name).unwrap().clone();
    let pass = row("refs/heads/pass");
    let fail = row("refs/heads/fail");
    let conflict = row("refs/heads/conflict");
    let pass_behind: u64 = pass.get("behind").unwrap().parse().unwrap();
    let fail_behind: u64 = fail.get("behind").unwrap().parse().unwrap();
    assert!(pass_behind > 0, "pass is not diverged: {pass_behind}");
    assert!(fail_behind > 0, "fail is not diverged: {fail_behind}");
    assert_eq!(pass.get("applies").map(String::as_str), Some("yes"));
    assert_eq!(pass.get("builds").map(String::as_str), Some("yes"));
    assert_eq!(
        parsed.section.get("refs/heads/pass").map(String::as_str),
        Some("REST")
    );
    assert_eq!(fail.get("applies").map(String::as_str), Some("yes"));
    assert_eq!(fail.get("builds").map(String::as_str), Some("no"));
    assert_eq!(
        parsed.section.get("refs/heads/fail").map(String::as_str),
        Some("REST")
    );
    assert_eq!(conflict.get("applies").map(String::as_str), Some("no"));
    assert_eq!(conflict.get("builds").map(String::as_str), Some("skip"));
    assert_eq!(
        parsed
            .section
            .get("refs/heads/conflict")
            .map(String::as_str),
        Some("REBASE")
    );
    assert!(text.contains("land refs/heads/pass"), "{text}");
    assert!(text.contains("rebase refs/heads/fail"), "{text}");
    assert!(text.contains("rebase refs/heads/conflict"), "{text}");
    assert!(!text.contains("land refs/heads/fail"), "{text}");
    assert!(!text.contains("land refs/heads/conflict"), "{text}");
    assert_eq!(verify_bin(&plan).status.code(), Some(0));

    let wire = kitline_core::wire::decode_triage_plan(&fs::read(&capnp).unwrap()).unwrap();
    let builds = |name: &str| {
        wire.rows
            .iter()
            .find(|row| row.branch == name.as_bytes())
            .unwrap_or_else(|| panic!("missing {name}"))
            .builds
            .clone()
    };
    assert_eq!(builds("refs/heads/pass"), "yes");
    assert_eq!(builds("refs/heads/fail"), "no");
    assert_eq!(builds("refs/heads/conflict"), "skip");
    assert_eq!(builds("refs/heads/main"), "");
}

/// A background sleep keeps the shell's stdout open. The timeout has to kill
/// the process group, or `join` waits out the full 30 seconds.
#[test]
fn check_timeout_kills_a_background_sleep() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "app.txt", "base\n", &["base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    branch_from(&repo, &base, "slow", "app.txt", "slow\n", &["slow"]);
    commit_file(&repo, "trunk.txt", "trunk\n", &["trunk moves"]);
    let plan = root.join("plan.org");
    let started = std::time::Instant::now();
    let ran = run_triage(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--jobs",
        "2",
        "--check-cmd",
        "sleep 30 & wait",
        "--check-timeout",
        "1",
        "--out",
        plan.to_str().unwrap(),
    ]);
    let elapsed = started.elapsed();
    assert_triage_ok(&ran);
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "check-cmd hung for {elapsed:?}"
    );
    let parsed = parse(&fs::read_to_string(&plan).unwrap());
    let slow = parsed.rows.get("refs/heads/slow").unwrap();
    assert_eq!(slow.get("builds").map(String::as_str), Some("timeout"));
    let behind: u64 = slow.get("behind").unwrap().parse().unwrap();
    assert!(behind > 0, "slow is not diverged: {behind}");
}

#[test]
fn check_timeout_zero_is_rejected() {
    let root = tmp();
    let repo = root.join("missing");
    let ran = run_triage(&["triage", repo.to_str().unwrap(), "--check-timeout", "0"]);
    assert_ne!(ran.status.code(), Some(0));
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(
        err.contains("check-timeout must be greater than 0"),
        "{err}"
    );

    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args(["triage", repo.to_str().unwrap()])
        .env("KITLINE_CHECK_TIMEOUT_SECS", "0")
        .env("KITLINE_MIN_FREE_BYTES", "0")
        .output()
        .unwrap();
    assert_ne!(ran.status.code(), Some(0));
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(
        err.contains("check-timeout must be greater than 0"),
        "{err}"
    );
}

/// The partial file published for `--resume` is mode `0o600` and already
/// contains the reused row. A symlink at that path is refused.
#[test]
fn partial_plan_is_private_and_keeps_resumed_rows() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "base.txt", "base\n", &["base"]);
    let trunk = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "cached", &trunk]);
    commit_file(&repo, "cached.txt", "cached\n", &["cached"]);
    let cached = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "-b", "fresh", &trunk]);
    commit_file(&repo, "fresh.txt", "fresh\n", &["fresh"]);
    git(&repo, &["checkout", "-q", "main"]);
    commit_file(&repo, "trunk.txt", "trunk\n", &["trunk moves"]);
    let trunk = git(&repo, &["rev-parse", "HEAD"]);
    let (base, ahead, behind) = tip_counts(&repo, &trunk, &cached);
    let plan = root.join("plan.org");
    let partial = partial_of(&plan);
    let cmd = "sleep 3";
    fs::write(
        &partial,
        partial_text(
            &trunk,
            "refs/heads/main",
            cmd,
            &[open_row(
                "refs/heads/cached",
                &cached,
                &base,
                &ahead,
                &behind,
                "from-partial",
                "yes",
            )],
        ),
    )
    .unwrap();
    let before = fs::metadata(&partial).unwrap().ino();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--jobs",
            "2",
            "--resume",
            "--check-cmd",
            cmd,
            "--check-timeout",
            "30",
            "--out",
            plan.to_str().unwrap(),
        ])
        .env("KITLINE_MIN_FREE_BYTES", "0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut saw = false;
    while std::time::Instant::now() < deadline {
        if let Ok(meta) = fs::metadata(&partial) {
            if meta.ino() != before {
                let mode = meta.permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "partial mode {mode:o}");
                let text = fs::read_to_string(&partial).unwrap();
                assert!(text.contains("from-partial"), "{text}");
                assert!(text.contains("refs/heads/cached"), "{text}");
                saw = true;
                break;
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                panic!("triage exited before the private partial was observed: {status}");
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(err) => panic!("try_wait: {err}"),
        }
    }
    if !saw {
        let _ = child.kill();
        let _ = child.wait();
        panic!("replaced partial plan was not observed");
    }
    let out = child.wait_with_output().unwrap();
    assert_triage_ok(&out);
    assert!(!partial.exists(), "partial plan was left behind");
    let parsed = parse(&fs::read_to_string(&plan).unwrap());
    assert_eq!(
        parsed
            .rows
            .get("refs/heads/cached")
            .unwrap()
            .get("evidence")
            .map(String::as_str),
        Some("from-partial")
    );
    assert_eq!(
        parsed
            .rows
            .get("refs/heads/fresh")
            .unwrap()
            .get("builds")
            .map(String::as_str),
        Some("yes")
    );
}

#[test]
fn partial_symlink_is_refused() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "app.txt", "base\n", &["base"]);
    let plan = root.join("plan.org");
    let partial = partial_of(&plan);
    let victim = root.join("victim");
    fs::write(&victim, b"keep-me").unwrap();
    std::os::unix::fs::symlink(&victim, &partial).unwrap();
    let ran = run_triage(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--out",
        plan.to_str().unwrap(),
    ]);
    assert_ne!(ran.status.code(), Some(0));
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(err.contains("symlink"), "{err}");
    assert_eq!(fs::read(&victim).unwrap(), b"keep-me");
    assert!(partial.symlink_metadata().unwrap().file_type().is_symlink());
}

#[test]
fn builds_column_is_optional_for_verify() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "app.txt", "base\n", &["base"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    branch_from(&repo, &base, "topic", "topic.txt", "topic\n", &["topic"]);
    let plan = root.join("plan.org");
    let ran = run_triage(&[
        "triage",
        repo.to_str().unwrap(),
        "--trunk",
        "main",
        "--out",
        plan.to_str().unwrap(),
    ]);
    assert_triage_ok(&ran);
    let text = fs::read_to_string(&plan).unwrap();
    assert!(text.contains("| applies | builds |"), "{text}");
    let parsed = parse(&text);
    assert_eq!(
        parsed
            .rows
            .get("refs/heads/topic")
            .unwrap()
            .get("builds")
            .map(String::as_str),
        Some("")
    );
    assert_eq!(verify_bin(&plan).status.code(), Some(0));
    let stripped = drop_column(&text, "builds");
    assert!(!stripped.contains("| builds |"), "{stripped}");
    fs::write(&plan, &stripped).unwrap();
    assert_eq!(
        verify_bin(&plan).status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&verify_bin(&plan).stderr)
    );
}

#[test]
fn min_free_bytes_fails_before_scratch_work() {
    let root = tmp();
    let repo = root.join("repo");
    init_empty(&repo);
    commit_file(&repo, "app.txt", "base\n", &["base"]);
    let plan = root.join("plan.org");
    let ran = Command::new(env!("CARGO_BIN_EXE_kitline"))
        .args([
            "triage",
            repo.to_str().unwrap(),
            "--trunk",
            "main",
            "--out",
            plan.to_str().unwrap(),
        ])
        .env("KITLINE_MIN_FREE_BYTES", u64::MAX.to_string())
        .output()
        .unwrap();
    assert_ne!(ran.status.code(), Some(0));
    let err = String::from_utf8_lossy(&ran.stderr);
    assert!(err.contains("not enough free space"), "{err}");
    assert!(err.contains("KITLINE_MIN_FREE_BYTES"), "{err}");
    assert!(
        !plan.exists(),
        "plan was written after a tight-disk refusal"
    );
}
