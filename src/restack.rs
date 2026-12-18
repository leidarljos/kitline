//! Replay a range of commits onto a new base.

use clap::Parser;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::gitutil;

#[derive(Parser)]
#[command(
    name = "kitline restack",
    about = "Replay each commit of BASE..TIP onto a new base"
)]
struct RestackCli {
    /// Commit range BASE..TIP. BASE must be an ancestor of TIP.
    range: String,
    /// Commit to replay onto.
    #[arg(long)]
    onto: String,
    /// Repository path. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// Move this ref to the new tip when every commit replays.
    /// Refused when the ref changes during the replay.
    #[arg(long)]
    update_ref: Option<String>,
    /// Replay a commit that has no Kitline-Change and list it as -.
    #[arg(long)]
    allow_unstamped: bool,
}

struct Prepared {
    repo: PathBuf,
    onto: String,
    commits: Vec<String>,
    changes: Vec<String>,
    update: Option<(String, String)>,
}

struct Row {
    change: String,
    old: String,
    new_sha: String,
    status: &'static str,
}

enum Outcome {
    Done {
        rows: Vec<Row>,
        tip: String,
    },
    Conflict {
        rows: Vec<Row>,
        change: String,
        old: String,
        paths: Vec<String>,
    },
    Failed {
        rows: Vec<Row>,
        message: String,
    },
}

enum PickError {
    Conflict(Vec<String>),
    Failed(String),
}

struct TempWt {
    repo: PathBuf,
    wt: PathBuf,
    tmp: tempfile::TempDir,
}

const IDENTITY: &[&str] = &[
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
];

pub fn run() -> i32 {
    let cli = match parsed() {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    match execute(&cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("{err}");
            2
        }
    }
}

fn parsed() -> Result<RestackCli, i32> {
    let mut argv = vec!["kitline restack".to_string()];
    match utf8_args(2) {
        Ok(rest) => argv.extend(rest),
        Err(err) => {
            eprintln!("restack: {err}");
            return Err(1);
        }
    }
    match RestackCli::try_parse_from(argv) {
        Ok(cli) => Ok(cli),
        Err(err) => {
            let code = err.exit_code();
            let _ = err.print();
            Err(code)
        }
    }
}

fn utf8_args(skip: usize) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for arg in std::env::args_os().skip(skip) {
        match arg.to_str() {
            Some(text) => out.push(text.to_string()),
            None => return Err("argument is not utf-8".into()),
        }
    }
    Ok(out)
}

fn execute(cli: &RestackCli) -> Result<i32, String> {
    let prepared = prepare(cli)?;
    let session = TempWt::open(&prepared.repo, &prepared.onto)?;
    let outcome = replay_series(
        &prepared.repo,
        &session.wt,
        &prepared.commits,
        &prepared.changes,
    )?;
    finish(&prepared, outcome)
}

fn prepare(cli: &RestackCli) -> Result<Prepared, String> {
    let repo = fs::canonicalize(&cli.repo).map_err(|e| format!("restack: repo: {e}"))?;
    let (base_rev, tip_rev) = split_range(&cli.range)?;
    let onto = resolve_commit(&repo, &cli.onto)
        .ok_or_else(|| format!("restack: onto does not resolve: {}", cli.onto))?;
    let base = resolve_commit(&repo, &base_rev)
        .ok_or_else(|| format!("restack: bad range: {}", cli.range))?;
    let tip = resolve_commit(&repo, &tip_rev)
        .ok_or_else(|| format!("restack: bad range: {}", cli.range))?;
    if !is_ancestor(&repo, &base, &tip) {
        return Err(format!("restack: not an ancestry range: {}", cli.range));
    }
    let commits = commits_first_parent(&repo, &base, &tip)?;
    if commits.is_empty() {
        return Err(format!("restack: empty range: {}", cli.range));
    }
    reject_merges(&repo, &commits)?;
    let changes = load_changes(&repo, &commits, cli.allow_unstamped)?;
    let update = match &cli.update_ref {
        Some(name) => {
            let old = ref_now(&repo, name).unwrap_or_else(|| absent_oid(&base));
            Some((name.clone(), old))
        }
        None => None,
    };
    Ok(Prepared {
        repo,
        onto,
        commits,
        changes,
        update,
    })
}

fn split_range(range: &str) -> Result<(String, String), String> {
    if range.contains("...") {
        return Err(format!("restack: not an ancestry range: {range}"));
    }
    let Some((base, tip)) = range.split_once("..") else {
        return Err(format!("restack: bad range: {range}"));
    };
    if base.is_empty() || tip.is_empty() || tip.contains("..") {
        return Err(format!("restack: bad range: {range}"));
    }
    Ok((base.to_string(), tip.to_string()))
}

fn resolve_commit(repo: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = gitutil::git(repo, &["rev-parse", "--verify", "--end-of-options", &spec]);
    if out.status == 0 {
        Some(out.stdout.trim().to_string())
    } else {
        None
    }
}

fn is_ancestor(repo: &Path, older: &str, newer: &str) -> bool {
    gitutil::git(
        repo,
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

fn commits_first_parent(repo: &Path, base: &str, tip: &str) -> Result<Vec<String>, String> {
    let range = format!("{base}..{tip}");
    let out = gitutil::git(
        repo,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            "--end-of-options",
            &range,
        ],
    );
    if out.status != 0 {
        return Err(format!(
            "restack: bad range: {}",
            first_line(&out.stderr, &out.stdout)
        ));
    }
    Ok(out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn reject_merges(repo: &Path, commits: &[String]) -> Result<(), String> {
    for sha in commits {
        if is_merge(repo, sha) {
            return Err(format!("restack: merge commit {sha}"));
        }
    }
    Ok(())
}

fn is_merge(repo: &Path, sha: &str) -> bool {
    let parent = format!("{sha}^2");
    gitutil::git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &parent,
        ],
    )
    .status
        == 0
}

fn load_changes(
    repo: &Path,
    commits: &[String],
    allow_unstamped: bool,
) -> Result<Vec<String>, String> {
    let mut ids = Vec::with_capacity(commits.len());
    for sha in commits {
        match one_change(repo, sha)? {
            Some(id) => ids.push(id),
            None if allow_unstamped => ids.push("-".to_string()),
            None => return Err(format!("restack: {sha} has no Kitline-Change")),
        }
    }
    Ok(ids)
}

fn one_change(repo: &Path, sha: &str) -> Result<Option<String>, String> {
    let out = gitutil::git(repo, &["cat-file", "commit", "--end-of-options", sha]);
    if out.status != 0 {
        return Err(format!(
            "restack: {sha}: {}",
            first_line(&out.stderr, &out.stdout)
        ));
    }
    match kitline_core::read_commit(&out.stdout) {
        Ok(found) => Ok(found.map(|id| id.to_string())),
        Err(err) => Err(format!("restack: {sha}: {err}")),
    }
}

fn replay_series(
    repo: &Path,
    wt: &Path,
    commits: &[String],
    changes: &[String],
) -> Result<Outcome, String> {
    let mut rows = Vec::with_capacity(commits.len());
    for (sha, change) in commits.iter().zip(changes.iter()) {
        match replay_one(wt, sha) {
            Ok(new_sha) => {
                let status = if same_patch(repo, sha, &new_sha)? {
                    "unchanged"
                } else {
                    "replayed"
                };
                rows.push(Row {
                    change: change.clone(),
                    old: sha.clone(),
                    new_sha,
                    status,
                });
            }
            Err(PickError::Conflict(paths)) => {
                rows.push(Row {
                    change: change.clone(),
                    old: sha.clone(),
                    new_sha: "-".to_string(),
                    status: "conflict",
                });
                return Ok(Outcome::Conflict {
                    rows,
                    change: change.clone(),
                    old: sha.clone(),
                    paths,
                });
            }
            Err(PickError::Failed(detail)) => {
                return Ok(Outcome::Failed {
                    rows,
                    message: format!("restack: replay {sha}: {detail}"),
                });
            }
        }
    }
    let tip = rows
        .last()
        .map(|row| row.new_sha.clone())
        .ok_or_else(|| "restack: empty range".to_string())?;
    Ok(Outcome::Done { rows, tip })
}

fn replay_one(wt: &Path, sha: &str) -> Result<String, PickError> {
    let out = git_replay(
        wt,
        &["cherry-pick", "--allow-empty", "--end-of-options", sha],
    );
    if out.status == 0 {
        return head_of(wt).map_err(PickError::Failed);
    }
    let paths = unmerged(wt);
    if paths.is_empty() {
        Err(PickError::Failed(first_line(&out.stderr, &out.stdout)))
    } else {
        Err(PickError::Conflict(paths))
    }
}

fn same_patch(repo: &Path, old: &str, new: &str) -> Result<bool, String> {
    let left = crate::stamp::stable_patch_id(repo, old)?;
    let right = crate::stamp::stable_patch_id(repo, new)?;
    Ok(left.is_some() && left == right)
}

fn head_of(wt: &Path) -> Result<String, String> {
    let out = gitutil::git(wt, &["rev-parse", "--verify", "--end-of-options", "HEAD"]);
    if out.status != 0 {
        return Err(first_line(&out.stderr, &out.stdout));
    }
    Ok(out.stdout.trim().to_string())
}

fn unmerged(wt: &Path) -> Vec<String> {
    let mut paths = diff_unmerged(wt);
    if paths.is_empty() {
        paths = index_unmerged(wt);
    }
    paths.sort();
    paths.dedup();
    paths
}

fn diff_unmerged(wt: &Path) -> Vec<String> {
    let out = gitutil::git(wt, &["diff", "--name-only", "--diff-filter=U"]);
    out.stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn index_unmerged(wt: &Path) -> Vec<String> {
    let out = gitutil::git(wt, &["ls-files", "-u"]);
    out.stdout
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(_, path)| path.to_string()))
        .filter(|path| !path.is_empty())
        .collect()
}

fn finish(prep: &Prepared, outcome: Outcome) -> Result<i32, String> {
    match outcome {
        Outcome::Conflict {
            rows,
            change,
            old,
            paths,
        } => {
            print_rows(&rows);
            eprintln!("restack: conflict in {change} ({old})");
            for path in paths {
                eprintln!("{path}");
            }
            Ok(1)
        }
        Outcome::Failed { rows, message } => {
            print_rows(&rows);
            eprintln!("{message}");
            Ok(1)
        }
        Outcome::Done { rows, tip } => {
            print_rows(&rows);
            println!("tip {tip}");
            if let Some((name, old)) = &prep.update {
                move_ref(&prep.repo, name, &tip, old)?;
            }
            Ok(0)
        }
    }
}

fn print_rows(rows: &[Row]) {
    for row in rows {
        println!(
            "{}\t{}\t{}\t{}",
            row.change, row.old, row.new_sha, row.status
        );
    }
}

fn move_ref(repo: &Path, name: &str, new: &str, old: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with('-') {
        return Err(format!("restack: bad ref: {name}"));
    }
    let out = gitutil::git(repo, &["update-ref", name, new, old]);
    if out.status == 0 {
        return Ok(());
    }
    if ref_moved(repo, name, old) {
        Err(format!("restack: {name} moved"))
    } else {
        Err(format!(
            "restack: {name}: {}",
            first_line(&out.stderr, &out.stdout)
        ))
    }
}

fn ref_moved(repo: &Path, name: &str, old: &str) -> bool {
    match ref_now(repo, name) {
        Some(sha) => sha != old,
        None => !old.chars().all(|c| c == '0') || old.is_empty(),
    }
}

fn ref_now(repo: &Path, name: &str) -> Option<String> {
    let out = gitutil::git(repo, &["rev-parse", "--verify", "--end-of-options", name]);
    if out.status == 0 {
        Some(out.stdout.trim().to_string())
    } else {
        None
    }
}

fn absent_oid(sample: &str) -> String {
    "0".repeat(sample.len())
}

fn first_line(stderr: &str, stdout: &str) -> String {
    for text in [stderr, stdout] {
        if let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty()) {
            return line.to_string();
        }
    }
    "git failed".to_string()
}

/// The hermetic git wrapper clears inherited `GIT_*` values.
/// A caller-supplied committer identity is put back so the replay date stays fixed.
fn keep_identity(cmd: &mut std::process::Command) {
    for key in IDENTITY {
        if let Some(value) = std::env::var_os(key) {
            if !value.is_empty() {
                cmd.env(key, value);
            }
        }
    }
}

fn git_replay(dir: &Path, args: &[&str]) -> gitutil::GitOut {
    let mut cmd = gitutil::git_cmd(dir);
    keep_identity(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return gitutil::GitOut {
                status: 1,
                stdout: String::new(),
                stderr: err.to_string(),
            };
        }
    };
    match kitline_core::wait_output_with_timeout(
        child,
        None,
        kitline_core::git_timeout(),
        "cherry-pick",
    ) {
        Ok(out) => gitutil::GitOut {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(err) => gitutil::GitOut {
            status: 1,
            stdout: String::new(),
            stderr: err.to_string(),
        },
    }
}

fn path_text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("restack: path is not utf-8: {}", path.display()))
}

fn private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("restack: tempdir: {e}"))?;
    }
    Ok(())
}

impl TempWt {
    fn open(repo: &Path, onto: &str) -> Result<Self, String> {
        let tmp = tempfile::Builder::new()
            .prefix("kitline-restack-")
            .tempdir()
            .map_err(|e| format!("restack: tempdir: {e}"))?;
        private_dir(tmp.path())?;
        let wt = tmp.path().join("wt");
        let spec = path_text(&wt)?;
        let added = gitutil::git(repo, &["worktree", "add", "--detach", "--", &spec, onto]);
        if added.status != 0 {
            let _ = gitutil::git(repo, &["worktree", "remove", "--", &spec]);
            let _ = gitutil::git(repo, &["worktree", "prune"]);
            return Err(format!(
                "restack: worktree: {}",
                first_line(&added.stderr, &added.stdout)
            ));
        }
        Ok(Self {
            repo: repo.to_path_buf(),
            wt,
            tmp,
        })
    }
}

impl Drop for TempWt {
    fn drop(&mut self) {
        retire(&self.repo, &self.wt);
        // Keep the temporary directory alive until the worktree registration is gone.
        let _hold = &self.tmp;
    }
}

fn retire(repo: &Path, wt: &Path) {
    if wt.exists() {
        abort_pick(wt);
        if let Some(spec) = wt.to_str() {
            let removed = gitutil::git(repo, &["worktree", "remove", "--", spec]);
            if removed.status != 0 {
                if let Some(parent) = wt.parent() {
                    let _ = fs::rename(wt, parent.join("left"));
                }
            }
        }
    }
    let _ = gitutil::git(repo, &["worktree", "prune"]);
}

fn abort_pick(wt: &Path) {
    let head = gitutil::git(
        wt,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "CHERRY_PICK_HEAD",
        ],
    );
    if head.status == 0 {
        let _ = gitutil::git(wt, &["cherry-pick", "--abort"]);
    }
}
