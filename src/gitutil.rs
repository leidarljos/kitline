use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::store;

pub struct GitOut {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

pub struct GitRaw {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) fn git_cmd(dir: &Path) -> Command {
    let mut cmd = kitline_core::gitenv::command();
    cmd.arg("--no-pager").current_dir(dir);
    cmd
}

pub fn git_raw(dir: &Path, args: &[&OsStr]) -> GitRaw {
    let mut cmd = git_cmd(dir);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return GitRaw {
                status: 1,
                stdout: Vec::new(),
                stderr: err.to_string().into_bytes(),
            };
        }
    };
    let label = args.first().and_then(|a| a.to_str()).unwrap_or("git");
    match kitline_core::wait_output_with_timeout(child, None, kitline_core::git_timeout(), label) {
        Ok(out) => GitRaw {
            status: out.status.code().unwrap_or(1),
            stdout: out.stdout,
            stderr: out.stderr,
        },
        Err(err) => GitRaw {
            status: 1,
            stdout: Vec::new(),
            stderr: err.to_string().into_bytes(),
        },
    }
}

pub fn git(dir: &Path, args: &[&str]) -> GitOut {
    let os: Vec<&OsStr> = args.iter().copied().map(OsStr::new).collect();
    let raw = git_raw(dir, &os);
    GitOut {
        status: raw.status,
        stdout: String::from_utf8_lossy(&raw.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&raw.stderr).into_owned(),
    }
}

pub fn ok(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git(dir, args);
    if out.status == 0 {
        Some(out.stdout.trim().to_string())
    } else {
        None
    }
}

pub fn rev(dir: &Path, spec: &str) -> Option<String> {
    if let Some(got) = store::rev(dir, spec) {
        return got;
    }
    ok(dir, &["rev-parse", "--verify", "--end-of-options", spec])
}

pub fn tree_of(dir: &Path, spec: &str) -> Option<String> {
    rev(dir, &format!("{spec}^{{tree}}"))
}

pub fn is_ancestor(dir: &Path, older: &str, newer: &str) -> bool {
    if older.is_empty() || newer.is_empty() {
        return false;
    }
    if let Some(got) = store::is_ancestor(dir, older, newer) {
        return got;
    }
    git(
        dir,
        &[
            "merge-base",
            "--is-ancestor",
            "--end-of-options",
            older,
            newer,
        ],
    )
    .status
        == 0
}

pub fn strict_ancestor(dir: &Path, older: &str, newer: &str) -> bool {
    !older.is_empty() && older != newer && is_ancestor(dir, older, newer)
}

pub fn ahead_behind(dir: &Path, target: &str, head: &str) -> Option<(u64, u64)> {
    if target.is_empty() || head.is_empty() {
        return None;
    }
    if let Some(got) = store::ahead_behind(dir, target, head) {
        return Some(got);
    }
    let spec = format!("{target}...{head}");
    let text = ok(
        dir,
        &[
            "rev-list",
            "--left-right",
            "--count",
            "--end-of-options",
            &spec,
        ],
    )?;
    let mut parts = text.split_whitespace();
    let behind = parts.next()?.parse().ok()?;
    let ahead = parts.next()?.parse().ok()?;
    Some((ahead, behind))
}

pub fn show_text(dir: &Path, rev: &str, path: &str) -> Option<String> {
    if rev.is_empty() {
        return None;
    }
    let spec = format!("{rev}:{path}");
    match store::contents(dir, &spec) {
        Some(None) => return None,
        Some(Some((kind, body))) if kind == "blob" => {
            return Some(String::from_utf8_lossy(&body).trim().to_string())
        }
        _ => {}
    }
    ok(dir, &["show", &spec])
}

/// Fetch multiple blob texts from `rev` in one `git cat-file --batch` call.
pub fn show_texts(dir: &Path, rev: &str, paths: &[String]) -> Vec<Option<String>> {
    if rev.is_empty() || paths.is_empty() {
        return vec![None; paths.len()];
    }
    if paths.len() == 1 || paths.iter().any(|p| p.contains('\n') || p.contains('\r')) {
        return paths.iter().map(|p| show_text(dir, rev, p)).collect();
    }
    let mut input = Vec::with_capacity(paths.iter().map(|p| rev.len() + p.len() + 2).sum());
    for p in paths {
        input.extend_from_slice(rev.as_bytes());
        input.push(b':');
        input.extend_from_slice(p.as_bytes());
        input.push(b'\n');
    }
    let child = match git_cmd(dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return paths.iter().map(|p| show_text(dir, rev, p)).collect(),
    };
    let Ok(out) = kitline_core::wait_output_with_timeout(
        child,
        Some(&input),
        kitline_core::git_timeout(),
        "cat-file --batch",
    ) else {
        return paths.iter().map(|p| show_text(dir, rev, p)).collect();
    };
    if !out.status.success() {
        return paths.iter().map(|p| show_text(dir, rev, p)).collect();
    }
    let raw = &out.stdout;
    let mut results = Vec::with_capacity(paths.len());
    let mut pos = 0usize;
    for _ in paths {
        let Some(rel_nl) = raw[pos..].iter().position(|&b| b == b'\n') else {
            return paths.iter().map(|p| show_text(dir, rev, p)).collect();
        };
        let Ok(header) = std::str::from_utf8(&raw[pos..pos + rel_nl]) else {
            return paths.iter().map(|p| show_text(dir, rev, p)).collect();
        };
        pos += rel_nl + 1;
        let parts: Vec<&str> = header.split(' ').collect();
        if parts.len() == 2 && parts[1] == "missing" {
            results.push(None);
            continue;
        }
        if parts.len() != 3 {
            return paths.iter().map(|p| show_text(dir, rev, p)).collect();
        }
        let Ok(size) = parts[2].parse::<usize>() else {
            return paths.iter().map(|p| show_text(dir, rev, p)).collect();
        };
        if pos + size + 1 > raw.len() {
            return paths.iter().map(|p| show_text(dir, rev, p)).collect();
        }
        if parts[1] == "blob" {
            let text = String::from_utf8_lossy(&raw[pos..pos + size])
                .trim()
                .to_string();
            results.push(Some(text));
        } else {
            results.push(None);
        }
        pos += size + 1;
    }
    results
}

pub fn list_files(dir: &Path, rev: &str) -> Vec<String> {
    if rev.is_empty() {
        return Vec::new();
    }
    let gix = store::with_view(dir, |v| v.list_files(rev));
    if gix.is_some() {
        return store::checked(&format!("ls-tree {rev}"), gix, || list_files_once(dir, rev));
    }
    list_files_once(dir, rev)
}

fn list_files_once(dir: &Path, rev: &str) -> Vec<String> {
    ok(dir, &["ls-tree", "-r", "--name-only", rev])
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn ref_exists(dir: &Path, name: &str) -> bool {
    let gix = store::with_view(dir, |v| {
        Some(v.has_ref(&format!("refs/heads/{name}"))? || v.has_ref(&format!("refs/tags/{name}"))?)
    });
    store::checked(&format!("ref {name}"), gix, || ref_exists_once(dir, name))
}

fn ref_exists_once(dir: &Path, name: &str) -> bool {
    git(
        dir,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )
    .status
        == 0
        || git(
            dir,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/tags/{name}"),
            ],
        )
        .status
            == 0
}

pub fn tag_exists(dir: &Path, name: &str) -> bool {
    let gix = store::with_view(dir, |v| v.has_ref(&format!("refs/tags/{name}")));
    store::checked(&format!("tag {name}"), gix, || tag_exists_once(dir, name))
}

fn tag_exists_once(dir: &Path, name: &str) -> bool {
    git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/tags/{name}"),
        ],
    )
    .status
        == 0
}

pub fn diff_names(dir: &Path, base: &str, head: &str) -> Vec<String> {
    if base.is_empty() || head.is_empty() {
        return Vec::new();
    }
    ok(dir, &["diff", "--name-only", base, head])
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn merge_tree(dir: &Path, left: &str, right: &str) -> (bool, String, Vec<String>) {
    merge_tree_in(dir, None, left, right, &[])
}

pub fn merge_tree_in(
    dir: &Path,
    scratch_objects: Option<&Path>,
    left: &str,
    right: &str,
    clear_drivers: &[String],
) -> (bool, String, Vec<String>) {
    if left.is_empty() || right.is_empty() {
        return (true, String::new(), Vec::new());
    }
    // Neutralized merges are a different result from ones that ran an external
    // driver. Keep them out of the process-wide cache, both ways.
    let cached = if clear_drivers.is_empty() {
        store::merge_in(dir, scratch_objects, left, right)
    } else {
        None
    };
    if let Some(got) = cached {
        return got;
    }
    let got = merge_tree_once(dir, scratch_objects, left, right, clear_drivers);
    if clear_drivers.is_empty() && !got.1.is_empty() {
        store::keep_merge_in(dir, scratch_objects, left, right, &got);
    }
    got
}

/// Trial merges of many pairs in one git process; merge_tree then answers
/// them from memory.
pub fn prefetch_merges(dir: &Path, pairs: &[(String, String)]) {
    store::prefetch_merges(dir, pairs);
}

fn merge_tree_once(
    dir: &Path,
    scratch_objects: Option<&Path>,
    left: &str,
    right: &str,
    clear_drivers: &[String],
) -> (bool, String, Vec<String>) {
    let mut hold: Option<tempfile::TempDir> = None;
    let isolated = if clear_drivers.is_empty() {
        None
    } else {
        let git_dir = match scratch_objects.and_then(|path| path.parent().map(Path::to_path_buf)) {
            Some(dir) => dir,
            None => match tempfile::Builder::new().prefix("kitline-merge-").tempdir() {
                Ok(tmp) => {
                    let path = tmp.path().to_path_buf();
                    if let Err(err) = fs::write(
                        path.join("kitline.pid"),
                        format!("{}\n", std::process::id()),
                    ) {
                        return (true, String::new(), vec![format!("kitline.pid: {err}")]);
                    }
                    hold = Some(tmp);
                    path
                }
                Err(err) => {
                    return (
                        true,
                        String::new(),
                        vec![format!("isolated git dir: {err}")],
                    );
                }
            },
        };
        if let Err(err) = prepare_isolated_git(dir, &git_dir, clear_drivers) {
            return (true, String::new(), vec![err]);
        }
        Some(git_dir)
    };
    let mut cmd = git_cmd(dir);
    if let Some(git_dir) = &isolated {
        // Read objects through alternates and write the result tree here, not
        // into `dir`.
        cmd.current_dir(git_dir);
        cmd.arg("--bare").arg("--git-dir").arg(git_dir);
        cmd.args(["-c", "core.fsync=none"]);
    } else if let Some(objects) = scratch_objects {
        cmd.env("GIT_OBJECT_DIRECTORY", objects);
        cmd.args(["-c", "core.fsync=none"]);
    }
    cmd.args([
        "merge-tree",
        "--write-tree",
        "--name-only",
        "-z",
        "--end-of-options",
        left,
        right,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let out = match cmd.spawn().and_then(|child| {
        kitline_core::wait_output_with_timeout(
            child,
            None,
            kitline_core::git_timeout(),
            "merge-tree",
        )
    }) {
        Ok(out) => GitOut {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(err) => GitOut {
            status: 1,
            stdout: String::new(),
            stderr: err.to_string(),
        },
    };
    drop(hold);
    let mut parts = out.stdout.split('\0');
    let tree = parts.next().unwrap_or("").trim().to_string();
    if out.status == 0 {
        return (true, tree, Vec::new());
    }
    let mut files = Vec::new();
    for part in parts {
        if part.is_empty() {
            break;
        }
        files.push(part.to_string());
    }
    (false, tree, files)
}

/// Bare repository whose objects alternate to `repo` and whose config is
/// `repo`'s local config with external merge drivers removed.
///
/// `git -c merge.<name>.driver=` stores an empty command. Git then tries to
/// execute that command and reports a conflict even when its built-in 3-way
/// merge would be clean. A missing driver key is the case Git treats as "no
/// custom driver", so the built-in text merge runs in-process. Nothing here
/// is written into `repo`.
fn prepare_isolated_git(repo: &Path, git_dir: &Path, drivers: &[String]) -> Result<(), String> {
    let stamp = git_dir.join("kitline-isolated-drivers");
    let body = drivers.join("\n");
    if std::fs::read_to_string(&stamp).ok().as_deref() == Some(body.as_str()) {
        return Ok(());
    }
    std::fs::create_dir_all(git_dir).map_err(|e| format!("isolated git dir: {e}"))?;
    let init = git(git_dir, &["init", "--bare", "--quiet"]);
    if init.status != 0 {
        return Err(format!("init isolated: {}", init.stderr.trim()));
    }
    let objects = git_path(repo, "objects")?;
    let bytes = objects.as_os_str().as_bytes();
    if bytes.contains(&b'\n') || bytes.contains(&b'\r') {
        return Err("objects path contains a newline".into());
    }
    let info = git_dir.join("objects/info");
    std::fs::create_dir_all(&info).map_err(|e| format!("isolated alternates: {e}"))?;
    let mut alt = bytes.to_vec();
    alt.push(b'\n');
    std::fs::write(info.join("alternates"), &alt)
        .map_err(|e| format!("isolated alternates: {e}"))?;
    let src_config = git_path(repo, "config")?;
    if src_config.is_file() {
        std::fs::copy(&src_config, git_dir.join("config"))
            .map_err(|e| format!("isolated config: {e}"))?;
    }
    for key in drivers {
        let out = git(git_dir, &["config", "--unset-all", key]);
        if out.status != 0 && out.status != 5 {
            return Err(format!("unset {key}: {}", out.stderr.trim()));
        }
    }
    for (args, label) in [
        (["config", "core.bare", "true"], "core.bare"),
        (["config", "rerere.enabled", "false"], "rerere.enabled"),
    ] {
        let out = git(git_dir, &args);
        if out.status != 0 {
            return Err(format!("{label}: {}", out.stderr.trim()));
        }
    }
    let worktree = git(git_dir, &["config", "--unset-all", "core.worktree"]);
    if worktree.status != 0 && worktree.status != 5 {
        return Err(format!("unset core.worktree: {}", worktree.stderr.trim()));
    }
    std::fs::write(&stamp, body).map_err(|e| format!("isolated stamp: {e}"))?;
    Ok(())
}

fn git_path(dir: &Path, name: &str) -> Result<PathBuf, String> {
    let args = [
        OsStr::new("-c"),
        OsStr::new("core.quotePath=false"),
        OsStr::new("rev-parse"),
        OsStr::new("--path-format=absolute"),
        OsStr::new("--git-path"),
        OsStr::new(name),
    ];
    let out = git_raw(dir, &args);
    if out.status != 0 {
        let detail = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git-path {name}: {}", detail.trim()));
    }
    let path = trim_bytes(&out.stdout);
    if path.is_empty() {
        return Err(format!("git-path {name} is empty"));
    }
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

fn trim_bytes(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && matches!(bytes[start], b' ' | b'\t' | b'\n' | b'\r') {
        start += 1;
    }
    while end > start && matches!(bytes[end - 1], b' ' | b'\t' | b'\n' | b'\r') {
        end -= 1;
    }
    &bytes[start..end]
}

fn range_of(base: &str, tip: &str) -> String {
    if base.is_empty() {
        tip.to_string()
    } else {
        format!("{base}..{tip}")
    }
}

fn rev_list_once(dir: &Path, range: &str) -> Vec<String> {
    ok(dir, &["rev-list", range])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn commits_on(dir: &Path, base: &str, tip: &str) -> Vec<String> {
    if tip.is_empty() {
        return Vec::new();
    }
    let range = range_of(base, tip);
    store::rev_list(dir, &range, || {
        let gix = store::with_view(dir, |v| v.range(base, tip));
        store::checked(&format!("rev-list {range}"), gix, || {
            rev_list_once(dir, &range)
        })
    })
}

/// The commit lists of many (base, tip) pairs, run in parallel ahead of
/// commits_on.
pub fn prefetch_commits(dir: &Path, pairs: &[(String, String)]) {
    let ranges: Vec<String> = pairs
        .iter()
        .filter(|(_, t)| !t.is_empty())
        .map(|(b, t)| range_of(b, t))
        .collect();
    if store::with_view(dir, |_| Some(())).is_some() && !*store::GIX_CHECK {
        // in process: no git start-up to hide behind threads
        for (b, t) in pairs.iter().filter(|(_, t)| !t.is_empty()) {
            commits_on(dir, b, t);
        }
        return;
    }
    store::prefetch_ranges(dir, &ranges, |r| rev_list_once(dir, r));
}

/// Whether some commit reachable from `target` has the tree `tree`.
pub fn tree_on(dir: &Path, target: &str, tree: &str) -> bool {
    if let Some(hit) = store::tree_on(dir, target, tree) {
        return hit;
    }
    let out = git(dir, &["rev-list", "--format=%T", target]);
    out.stdout.lines().any(|l| l.trim() == tree)
}

pub fn commit_message(dir: &Path, sha: &str) -> String {
    if let Some(Some((kind, body))) = store::contents(dir, sha) {
        if kind == "commit" {
            let text = String::from_utf8_lossy(&body);
            if !text.contains("\nencoding ") {
                // The message follows the first empty line of a commit object.
                let msg = text.split_once("\n\n").map(|(_, m)| m).unwrap_or("");
                return msg.trim().to_string();
            }
        }
    }
    ok(dir, &["log", "-1", "--format=%B", sha]).unwrap_or_default()
}

pub fn bundle_prereqs(path: &Path) -> Vec<String> {
    let bytes = std::fs::read(path).unwrap_or_default();
    let mut prereq = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() {
            break;
        }
        if line.first() == Some(&b'#') {
            continue;
        }
        let s = String::from_utf8_lossy(line);
        if let Some(rest) = s.strip_prefix('-') {
            if let Some(sha) = rest.split_whitespace().next() {
                if !sha.is_empty() {
                    prereq.push(sha.to_string());
                }
            }
        }
    }
    prereq
}

pub fn verify_bundle(repo: &Path, bundle: &Path) -> Result<(), String> {
    let prereq = bundle_prereqs(bundle);
    let out = git(repo, &["bundle", "verify", &bundle.to_string_lossy()]);
    if out.status == 0 {
        return Ok(());
    }
    let sha = prereq.join(" ");
    Err(format!(
        "bundle prerequisite missing: {sha}\n{}{}",
        out.stderr, out.stdout
    ))
}

/// The branch that the HEAD of `origin` names, as the clone last saw it. A bare
/// clone has it as its own HEAD.
pub fn default_branch(dir: &Path) -> Option<String> {
    let remote = "refs/remotes/origin/";
    if let Some(name) = ok(dir, &["symbolic-ref", "-q", &format!("{remote}HEAD")]) {
        return name.trim().strip_prefix(remote).map(str::to_string);
    }
    if ok(dir, &["rev-parse", "--is-bare-repository"])?.trim() != "true" {
        return None;
    }
    let name = ok(dir, &["symbolic-ref", "-q", "HEAD"])?;
    let name = name.trim();
    rev(dir, name)?;
    name.strip_prefix("refs/heads/").map(str::to_string)
}

pub fn latest_tag(dir: &Path) -> Option<String> {
    let text = ok(dir, &["tag", "--sort=-v:refname"])?;
    text.lines().next().map(str::to_string)
}

pub fn expand(dir: &Path, spec: &str) -> String {
    rev(dir, spec).unwrap_or_else(|| spec.to_string())
}
