//! Land branches on a trunk in a disposable worktree.
//!
//! Each branch is applied with `git merge --squash`, or with `--merge` as a
//! commit whose second parent is the head of the branch, which is what a forge
//! looks for when it marks a pull request as merged. `--into` lands on a side
//! branch and leaves the trunk where it is. With `--merge` the run stops at the
//! first branch that does not land. The same command goes on from there,
//! because a branch that the target already contains is skipped. Conflict hunks are
//! replaced only when a `--answers` entry matches that hunk's
//! `(ours_sha256, theirs_sha256)`. A hash that no longer matches, or a
//! branch-pinned answer whose file no longer conflicts, is `STALE-ANSWER`
//! and is not applied. The commit is accepted only when `HEAD` moves and
//! repo hooks were allowed to run. With `--push`, the remote tip has to
//! equal that commit before the local trunk moves. If that push landed and
//! the local trunk cannot move, the recorded trunk stays put and later
//! branches are not attempted.

use clap::Parser;
use kitline_core::gitenv;
use kitline_core::wire::{encode_land_report, WireLandReport, WireLandRow, WireLandVerdict};
use kitline_core::{
    git_timeout, set_process_group, wait_output_with_timeout, wait_pgrp_output_with_timeout,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const HEX: &[u8; 16] = b"0123456789abcdef";

#[derive(Parser)]
#[command(name = "kitline land", about = "Squash or merge branches onto a trunk")]
struct LandCli {
    /// Repository path.
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    /// Trunk branch name.
    #[arg(long, default_value = "main")]
    trunk: String,
    /// Land on this branch and leave the trunk alone. It is made at the trunk
    /// when it does not exist. The trunk can then be a remote one, such as
    /// origin/main.
    #[arg(long, value_name = "BRANCH")]
    into: Option<String>,
    /// Make a merge commit for each branch in place of a squash. A branch that
    /// another one contains goes first. Stops at the first that does not land.
    #[arg(long)]
    merge: bool,
    /// Remote name for --push verification.
    #[arg(long, default_value = "origin")]
    remote: String,
    /// Triage plan.org. Ordered branches come from * ORDER, otherwise REBASE and REST rows.
    #[arg(long)]
    plan: Option<PathBuf>,
    /// Branch or ref to land. Repeatable. When omitted, branches are read from --plan.
    #[arg(long = "branch")]
    branch: Vec<String>,
    /// TOML file of hash-keyed conflict resolutions.
    #[arg(long)]
    answers: Option<PathBuf>,
    /// Post-splice hook script. Snapshotted before any branch runs.
    #[arg(long)]
    hook: Option<PathBuf>,
    /// Directory of per-branch post-splice hooks. Snapshotted before any branch runs.
    #[arg(long)]
    hooks_dir: Option<PathBuf>,
    /// Shell check command. Compared with the trunk baseline.
    #[arg(long)]
    check_cmd: Option<String>,
    /// Timeout per check command and post-splice hook, in seconds.
    #[arg(long, env = "KITLINE_CHECK_TIMEOUT_SECS", default_value_t = 300)]
    check_timeout: u64,
    /// Pre-recorded baseline failure keys, one per line. Comments start with #.
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Push each landed commit and require the remote tip to match it.
    #[arg(long)]
    push: bool,
    /// Stop after the first verdict other than LANDED or NOT-USEFUL.
    #[arg(long)]
    stop_on_error: bool,
    /// Write TOML answer templates for unresolved conflicts.
    #[arg(long)]
    dump_conflicts: Option<PathBuf>,
    /// Write the landing report to this file.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Print the landing report as JSON on stdout.
    #[arg(long)]
    json: bool,
    /// Write the Cap'n Proto LandReport to stdout.
    #[arg(long)]
    capnp: bool,
    /// Write the Cap'n Proto LandReport to this file.
    #[arg(long)]
    capnp_out: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Landed,
    NotUseful,
    Unresolved,
    TestFailed,
    CommitFailed,
    PushFailed,
}

impl Verdict {
    fn label(self) -> &'static str {
        match self {
            Self::Landed => "LANDED",
            Self::NotUseful => "NOT-USEFUL",
            Self::Unresolved => "UNRESOLVED",
            Self::TestFailed => "TEST-FAILED",
            Self::CommitFailed => "COMMIT-FAILED",
            Self::PushFailed => "PUSH-FAILED",
        }
    }

    fn ok(self) -> bool {
        matches!(self, Self::Landed | Self::NotUseful)
    }

    fn wire(self) -> WireLandVerdict {
        match self {
            Self::Landed => WireLandVerdict::Landed,
            Self::NotUseful => WireLandVerdict::NotUseful,
            Self::Unresolved => WireLandVerdict::Unresolved,
            Self::TestFailed => WireLandVerdict::TestFailed,
            Self::CommitFailed => WireLandVerdict::CommitFailed,
            Self::PushFailed => WireLandVerdict::PushFailed,
        }
    }
}

struct Row {
    branch: String,
    verdict: Verdict,
    commit_sha: String,
    detail: String,
}

struct Report {
    repo: String,
    trunk: String,
    remote: String,
    trunk_before: String,
    trunk_after: String,
    rows: Vec<Row>,
}

#[derive(Debug, Deserialize)]
struct AnswersFile {
    #[serde(default)]
    answer: Vec<AnswerEntry>,
}

#[derive(Clone, Debug, Deserialize)]
struct AnswerEntry {
    #[serde(default)]
    branch: Option<String>,
    file: String,
    ours_sha256: String,
    theirs_sha256: String,
    /// Replacement bytes. Required when `delete` is false: an empty string
    /// writes an empty file, and an omitted or mistyped field is refused.
    /// A modify/delete conflict uses `delete` instead and may omit this.
    #[serde(default)]
    resolution: Option<String>,
    /// Remove the path. Set for a modify/delete conflict that should stay
    /// deleted. Rejected together with a non-empty `resolution`.
    #[serde(default)]
    delete: bool,
}

struct LiveHunk {
    file: String,
    ours: String,
    theirs: String,
}

struct TextSpan {
    start: usize,
    end: usize,
    ours: Vec<u8>,
    theirs: Vec<u8>,
}

enum FilePlan {
    Text {
        rel: String,
        original: Vec<u8>,
        spans: Vec<TextSpan>,
        resolutions: Vec<String>,
    },
    Whole {
        rel: String,
        resolution: String,
        delete: bool,
        ours: String,
        theirs: String,
    },
}

struct Picked {
    resolution: String,
    delete: bool,
}

struct Hooks {
    global: Option<PathBuf>,
    files: HashMap<String, PathBuf>,
}

struct Baseline {
    ok: bool,
    failures: BTreeSet<String>,
}

struct CmdOut {
    status: i32,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

struct Session {
    repo: PathBuf,
    wt: PathBuf,
    tmp: tempfile::TempDir,
}

impl Drop for Session {
    fn drop(&mut self) {
        let path = self.wt.to_string_lossy().to_string();
        let _ = plain_git(&self.repo, &["worktree", "remove", "--force", "--", &path]);
    }
}

struct Ctx<'a> {
    repo: PathBuf,
    trunk: String,
    remote: String,
    trunk_sha: String,
    merge: bool,
    answers: Vec<AnswerEntry>,
    dump: Option<PathBuf>,
    check_cmd: Option<String>,
    timeout: Duration,
    push: bool,
    /// Set when a pushed commit cannot be copied onto the local trunk.
    /// Later branches would record that commit as landed when it is not.
    halt: bool,
    hooks: &'a Hooks,
    baseline: Option<Baseline>,
    scratch: PathBuf,
}

pub fn run_land() -> i32 {
    let cli = match parsed_cli() {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    match run(&cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("land: {err}");
            2
        }
    }
}

fn parsed_cli() -> Result<LandCli, i32> {
    let mut argv = vec!["kitline land".to_string()];
    match utf8_args(2) {
        Ok(rest) => argv.extend(rest),
        Err(err) => {
            eprintln!("land: {err}");
            return Err(1);
        }
    }
    match LandCli::try_parse_from(argv) {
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

fn run(cli: &LandCli) -> Result<i32, String> {
    if cli.json && cli.capnp {
        return Err("stdout cannot be both --json and --capnp; use --capnp-out".into());
    }
    if cli.check_timeout == 0 {
        return Err("check-timeout must be greater than 0".into());
    }
    if cli.remote.is_empty() || cli.remote.starts_with('-') {
        return Err("remote must be a non-empty name and must not start with '-'".into());
    }
    validate_trunk(&cli.trunk)?;
    let repo = fs::canonicalize(&cli.repo).map_err(|e| format!("repo: {e}"))?;
    let mut branches = selected_branches(cli)?;
    if cli.merge {
        branches = contained_first(&repo, branches);
    }
    let (trunk, trunk_sha, missing) = match &cli.into {
        Some(into) => {
            let (sha, missing) = side_branch(&repo, into, &cli.trunk)?;
            (into.clone(), sha, missing)
        }
        None => (cli.trunk.clone(), resolve_trunk(&repo, &cli.trunk)?, false),
    };
    let answers = match &cli.answers {
        Some(path) => load_answers(path)?,
        None => Vec::new(),
    };
    let session = Session::open(&repo, &trunk_sha)?;
    let hooks_tmp = tempfile::Builder::new()
        .prefix("kitline-land-hooks-")
        .tempdir()
        .map_err(|e| format!("hooks tempdir: {e}"))?;
    set_mode(hooks_tmp.path(), 0o700)?;
    let hooks = snapshot_hooks(
        hooks_tmp.path(),
        cli.hook.as_deref(),
        cli.hooks_dir.as_deref(),
    )?;
    let timeout = Duration::from_secs(cli.check_timeout);
    let baseline = capture_baseline(cli, &session.wt, timeout)?;
    if missing {
        make_side_branch(&repo, &trunk, &trunk_sha)?;
    }
    let mut ctx = Ctx {
        repo: repo.clone(),
        trunk: trunk.clone(),
        remote: cli.remote.clone(),
        trunk_sha: trunk_sha.clone(),
        merge: cli.merge,
        answers,
        dump: cli.dump_conflicts.clone(),
        check_cmd: cli.check_cmd.clone(),
        timeout,
        push: cli.push,
        halt: false,
        hooks: &hooks,
        baseline,
        scratch: session.tmp.path().to_path_buf(),
    };
    let mut rows = Vec::new();
    for (at, branch) in branches.iter().enumerate() {
        let row = land_one(&mut ctx, &session.wt, branch);
        let stop = ctx.halt || ((cli.stop_on_error || cli.merge) && !row.verdict.ok());
        if !row.verdict.ok() {
            eprintln!(
                "land: {}: {} {}",
                row.branch,
                row.verdict.label(),
                one_line(&row.detail)
            );
        }
        let unresolved = row.verdict == Verdict::Unresolved;
        rows.push(row);
        if stop {
            if cli.merge && unresolved && !ctx.halt {
                eprintln!("{}", how_to_go_on(&trunk, branch, branches.len() - at - 1));
            }
            break;
        }
    }
    let report = Report {
        repo: repo.display().to_string(),
        trunk,
        remote: cli.remote.clone(),
        trunk_before: trunk_sha,
        trunk_after: ctx.trunk_sha,
        rows,
    };
    let code = if report.rows.iter().all(|row| row.verdict.ok()) {
        0
    } else {
        1
    };
    emit(cli, &report)?;
    Ok(code)
}

fn how_to_go_on(target: &str, branch: &str, left: usize) -> String {
    let target = trunk_short(target);
    format!(
        "land: stopped at {branch}, {left} more to go. Give the resolution in --answers \
         (--dump-conflicts DIR writes the template), or merge {branch} into {target} by hand. \
         Then run the same command again: it skips what {target} contains."
    )
}

/// The branches in the given order, except that one whose head another one
/// contains goes before it. The other way round it would get no commit.
fn contained_first(repo: &Path, branches: Vec<String>) -> Vec<String> {
    let mut left: Vec<(String, Option<String>)> = branches
        .into_iter()
        .map(|name| {
            let sha = resolve_rev(repo, &name);
            (name, sha)
        })
        .collect();
    let mut out = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let next = left
            .iter()
            .position(|(_, sha)| {
                let Some(sha) = sha else { return true };
                !left.iter().any(|(_, other)| {
                    other
                        .as_ref()
                        .is_some_and(|other| crate::gitutil::strict_ancestor(repo, other, sha))
                })
            })
            .unwrap_or(0);
        out.push(left.remove(next).0);
    }
    out
}

/// The tip of `into`, or the tip of `trunk` and true when `into` does not exist.
fn side_branch(repo: &Path, into: &str, trunk: &str) -> Result<(String, bool), String> {
    validate_trunk(into).map_err(|e| format!("--into: {e}"))?;
    // `update-ref` would move the branch that a symbolic one points to.
    let link = plain_git(repo, &["symbolic-ref", "-q", "--", &trunk_ref(into)]);
    if link.status == 0 {
        let target = link.stdout.trim();
        return Err(format!("--into: {into} stands for {target}"));
    }
    if let Ok(sha) = resolve_trunk(repo, into) {
        return Ok((sha, false));
    }
    let start = resolve_trunk(repo, trunk).or_else(|err| {
        crate::gitutil::rev(repo, &format!("refs/remotes/{trunk}"))
            .filter(|sha| is_oid(sha))
            .ok_or(err)
    })?;
    Ok((start, true))
}

fn make_side_branch(repo: &Path, into: &str, start: &str) -> Result<(), String> {
    // An empty old value makes git refuse a branch that appeared meanwhile.
    let made = plain_git(repo, &["update-ref", &trunk_ref(into), start, ""]);
    if made.status != 0 {
        return Err(format!(
            "--into: {}",
            first_line(&made.stderr, &made.stdout)
        ));
    }
    Ok(())
}

fn selected_branches(cli: &LandCli) -> Result<Vec<String>, String> {
    if !cli.branch.is_empty() {
        return Ok(cli.branch.clone());
    }
    let Some(path) = &cli.plan else {
        return Err("pass --branch or --plan".into());
    };
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let branches = branches_from_plan(&text)?;
    if branches.is_empty() {
        return Err("plan has no land or rebase branches".into());
    }
    Ok(branches)
}

fn load_answers(path: &Path) -> Result<Vec<AnswerEntry>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let parsed: AnswersFile = toml::from_str(&text).map_err(|e| format!("answers: {e}"))?;
    for entry in &parsed.answer {
        if !entry.delete && entry.resolution.is_none() {
            return Err(format!(
                "answers: {}: resolution is required unless delete = true",
                entry.file
            ));
        }
    }
    Ok(parsed.answer)
}

impl Session {
    fn open(repo: &Path, trunk_sha: &str) -> Result<Self, String> {
        let tmp = tempfile::Builder::new()
            .prefix("kitline-land-")
            .tempdir()
            .map_err(|e| format!("tempdir: {e}"))?;
        set_mode(tmp.path(), 0o700)?;
        let wt = tmp.path().join("wt");
        let wt_text = path_str(&wt)?;
        let added = plain_git(
            repo,
            &["worktree", "add", "--detach", "--", &wt_text, trunk_sha],
        );
        if added.status != 0 {
            return Err(format!(
                "worktree add: {}",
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

fn snapshot_hooks(
    root: &Path,
    hook: Option<&Path>,
    hooks_dir: Option<&Path>,
) -> Result<Hooks, String> {
    let snap = root.join("hooks");
    let per = snap.join("per_branch");
    fs::create_dir_all(&per).map_err(|e| format!("hooks: {e}"))?;
    set_mode(&snap, 0o700)?;
    set_mode(&per, 0o700)?;
    let global = match hook {
        Some(path) => {
            let bytes = read_regular_file(path)?;
            let dest = snap.join("global.hook");
            write_exec(&dest, &bytes)?;
            Some(dest)
        }
        None => None,
    };
    let mut files = HashMap::new();
    if let Some(dir) = hooks_dir {
        let dir_meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(format!("refusing to snapshot hooks from {}", dir.display()));
        }
        let rd = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for ent in rd {
            let ent = ent.map_err(|e| format!("hooks-dir: {e}"))?;
            let path = ent.path();
            let meta =
                fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlink hook {}", path.display()));
            }
            if meta.is_dir() {
                continue;
            }
            if !meta.is_file() {
                return Err(format!("refusing non-regular hook {}", path.display()));
            }
            if meta.permissions().mode() & 0o111 == 0 {
                continue;
            }
            let name = ent.file_name();
            let Some(name) = name.to_str() else {
                return Err("hooks-dir file name is not utf-8".into());
            };
            let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let dest = per.join(name);
            write_exec(&dest, &bytes)?;
            files.insert(name.to_string(), dest);
        }
    }
    Ok(Hooks { global, files })
}

fn read_regular_file(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "refusing to snapshot non-regular hook {}",
            path.display()
        ));
    }
    fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn capture_baseline(
    cli: &LandCli,
    wt: &Path,
    timeout: Duration,
) -> Result<Option<Baseline>, String> {
    if cli.check_cmd.is_none() {
        return Ok(None);
    }
    if let Some(path) = &cli.baseline {
        return Ok(Some(baseline_file(path)?));
    }
    let cmd = cli.check_cmd.as_deref().unwrap_or("");
    let out = run_shell(wt, cmd, timeout, &[]);
    if out.timed_out {
        return Err(format!(
            "baseline check timed out after {}s",
            timeout.as_secs()
        ));
    }
    Ok(Some(Baseline {
        ok: out.status == 0,
        failures: failure_keys(&out.stdout, &out.stderr, out.status),
    }))
}

fn baseline_file(path: &Path) -> Result<Baseline, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut failures = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        failures.insert(trimmed.to_string());
    }
    let ok = failures.is_empty();
    Ok(Baseline { ok, failures })
}

fn land_one(ctx: &mut Ctx<'_>, wt: &Path, branch: &str) -> Row {
    if let Err(detail) = reset_worktree(wt, &ctx.trunk_sha) {
        return row(branch, Verdict::Unresolved, "", detail);
    }
    let Some(sha) = resolve_rev(&ctx.repo, branch) else {
        return row(
            branch,
            Verdict::Unresolved,
            "",
            format!("unknown revision {branch}"),
        );
    };
    if ctx.merge && crate::gitutil::is_ancestor(&ctx.repo, &sha, &ctx.trunk_sha) {
        let mut detail = format!("already on {}", trunk_short(&ctx.trunk));
        // A merge by hand is on the local branch only.
        if ctx.push && !on_remote(ctx, wt, &sha) {
            let tip = ctx.trunk_sha.clone();
            if let Some(stopped) = push_verified(ctx, wt, branch, &tip, &tip) {
                return stopped;
            }
            detail.push_str(", pushed now");
        }
        return row(branch, Verdict::NotUseful, "", detail);
    }
    if let Some(stopped) = stage_branch(ctx, wt, branch, &sha) {
        let _ = reset_worktree(wt, &ctx.trunk_sha);
        return stopped;
    }
    if let Some(stopped) = run_hooks(ctx, wt, branch, &sha) {
        let _ = reset_worktree(wt, &ctx.trunk_sha);
        return stopped;
    }
    let added = plain_git(wt, &["add", "-A"]);
    if added.status != 0 {
        let _ = reset_worktree(wt, &ctx.trunk_sha);
        return row(
            branch,
            Verdict::Unresolved,
            "",
            format!("git add: {}", first_line(&added.stderr, &added.stdout)),
        );
    }
    if !ctx.merge && staged_empty(wt) {
        let _ = reset_worktree(wt, &ctx.trunk_sha);
        return row(branch, Verdict::NotUseful, "", "empty diff");
    }
    if let Some(stopped) = run_check(ctx, wt, branch, &sha) {
        let _ = reset_worktree(wt, &ctx.trunk_sha);
        return stopped;
    }
    publish(ctx, wt, branch, &sha)
}

fn stage_branch(ctx: &Ctx<'_>, wt: &Path, branch: &str, sha: &str) -> Option<Row> {
    let merged = writing_git(
        wt,
        &[
            "-c",
            "rerere.enabled=false",
            "merge",
            if ctx.merge { "--no-ff" } else { "--squash" },
            "--no-commit",
            "--no-edit",
            "--end-of-options",
            sha,
        ],
    );
    let unmerged = unmerged_names(wt);
    if merged.status != 0 && unmerged.is_empty() {
        return Some(row(
            branch,
            Verdict::Unresolved,
            "",
            first_line(&merged.stderr, &merged.stdout),
        ));
    }
    match resolve_conflicts(ctx, wt, branch, &unmerged) {
        Ok(()) => {}
        Err(fail) => return Some(stop_unresolved(ctx, branch, fail.detail, &fail.lives)),
    }
    // A merge that changes no file still records the head as merged.
    if !ctx.merge && staged_empty(wt) {
        return Some(row(branch, Verdict::NotUseful, "", "empty diff"));
    }
    None
}

struct ConflictFail {
    detail: String,
    lives: Vec<LiveHunk>,
}

fn resolve_conflicts(
    ctx: &Ctx<'_>,
    wt: &Path,
    branch: &str,
    unmerged: &[String],
) -> Result<(), ConflictFail> {
    let conflicted: HashSet<&str> = unmerged.iter().map(String::as_str).collect();
    let mut problems = Vec::new();
    let mut lives = Vec::new();
    let mut stale = false;
    pinned_without_conflict(ctx, branch, &conflicted, &mut problems, &mut stale);
    let mut plans = Vec::new();
    for file in unmerged {
        match classify_file(wt, branch, file, &ctx.answers) {
            Ok(plan) => {
                lives.extend(plan_lives(file, &plan));
                plans.push(plan);
            }
            Err(item) => {
                if item.stale {
                    stale = true;
                }
                lives.extend(item.lives);
                problems.push(item.detail);
            }
        }
    }
    if !problems.is_empty() {
        return Err(ConflictFail {
            detail: join_problems(stale, &problems),
            lives,
        });
    }
    apply_plans(wt, &plans).map_err(|detail| ConflictFail { detail, lives })
}

struct ClassFail {
    detail: String,
    lives: Vec<LiveHunk>,
    stale: bool,
}

fn classify_file(
    wt: &Path,
    branch: &str,
    file: &str,
    answers: &[AnswerEntry],
) -> Result<FilePlan, ClassFail> {
    let path = match safe_worktree_path(wt, file) {
        Ok(path) => path,
        Err(detail) => {
            return Err(ClassFail {
                detail,
                lives: Vec::new(),
                stale: false,
            });
        }
    };
    let bytes = match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(ClassFail {
                detail: format!("refusing symlink path in worktree: {file}"),
                lives: Vec::new(),
                stale: false,
            });
        }
        Ok(_) => match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) => {
                return Err(ClassFail {
                    detail: format!("{file}: {err}"),
                    lives: Vec::new(),
                    stale: false,
                });
            }
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(ClassFail {
                detail: format!("{file}: {err}"),
                lives: Vec::new(),
                stale: false,
            });
        }
    };
    let spans = match conflict_spans(&bytes) {
        Ok(spans) => spans,
        Err(detail) => {
            return Err(ClassFail {
                detail: format!("{file}: {detail}"),
                lives: Vec::new(),
                stale: false,
            });
        }
    };
    if spans.is_empty() {
        return classify_binary(wt, branch, file, answers);
    }
    let lives = spans
        .iter()
        .map(|span| LiveHunk {
            file: file.to_string(),
            ours: sha256_hex(&span.ours),
            theirs: sha256_hex(&span.theirs),
        })
        .collect::<Vec<_>>();
    match match_lives(branch, file, answers, &lives) {
        Match::Ready(picked) => {
            if picked.iter().any(|item| item.delete) {
                return Err(ClassFail {
                    detail: format!(
                        "{file}: delete applies to a modify/delete conflict, not a text hunk"
                    ),
                    lives,
                    stale: false,
                });
            }
            Ok(FilePlan::Text {
                rel: file.to_string(),
                original: bytes,
                spans,
                resolutions: picked.into_iter().map(|item| item.resolution).collect(),
            })
        }
        Match::Failed { detail, stale } => Err(ClassFail {
            detail,
            lives,
            stale,
        }),
    }
}

fn classify_binary(
    wt: &Path,
    branch: &str,
    file: &str,
    answers: &[AnswerEntry],
) -> Result<FilePlan, ClassFail> {
    let (ours, theirs) = stage_bytes(wt, file);
    let live = LiveHunk {
        file: file.to_string(),
        ours: sha256_hex(&ours),
        theirs: sha256_hex(&theirs),
    };
    match match_lives(branch, file, answers, std::slice::from_ref(&live)) {
        Match::Ready(mut picked) => {
            let item = picked.pop().unwrap_or(Picked {
                resolution: String::new(),
                delete: false,
            });
            if item.delete && !item.resolution.is_empty() {
                return Err(ClassFail {
                    detail: format!("{file}: delete answer cannot include a resolution"),
                    lives: vec![live],
                    stale: false,
                });
            }
            Ok(FilePlan::Whole {
                rel: file.to_string(),
                resolution: item.resolution,
                delete: item.delete,
                ours: live.ours,
                theirs: live.theirs,
            })
        }
        Match::Failed { detail, stale } => Err(ClassFail {
            detail,
            lives: vec![live],
            stale,
        }),
    }
}

enum Match {
    Ready(Vec<Picked>),
    Failed { detail: String, stale: bool },
}

fn match_lives(branch: &str, file: &str, answers: &[AnswerEntry], lives: &[LiveHunk]) -> Match {
    let applicable = applicable_answers(answers, branch, file);
    if applicable.is_empty() {
        return Match::Failed {
            detail: missing_detail(file, lives),
            stale: false,
        };
    }
    let mut used = vec![false; applicable.len()];
    let mut resolutions = Vec::with_capacity(lives.len());
    let mut missed = 0usize;
    for live in lives {
        let found = applicable.iter().enumerate().find(|(idx, ans)| {
            !used[*idx]
                && norm_hash(&ans.ours_sha256) == live.ours
                && norm_hash(&ans.theirs_sha256) == live.theirs
        });
        if let Some((idx, ans)) = found {
            let resolution = ans.resolution.as_deref().unwrap_or("");
            if ans.delete && !resolution.is_empty() {
                return Match::Failed {
                    detail: format!("{file}: delete answer cannot include a resolution"),
                    stale: false,
                };
            }
            used[idx] = true;
            resolutions.push(Picked {
                resolution: resolution.to_string(),
                delete: ans.delete,
            });
        } else {
            missed += 1;
        }
    }
    let unused_pinned = applicable
        .iter()
        .enumerate()
        .any(|(idx, ans)| !used[idx] && answer_is_pinned(ans));
    let pinned_existed = applicable.iter().any(|ans| answer_is_pinned(ans));
    let unpinned_existed = applicable.iter().any(|ans| !answer_is_pinned(ans));
    let all_missed = !lives.is_empty() && missed == lives.len();
    let stale = unused_pinned || (pinned_existed && missed > 0) || (unpinned_existed && all_missed);
    if missed > 0 || unused_pinned {
        let detail = if stale {
            stale_detail(file, &applicable, lives)
        } else {
            missing_detail(file, lives)
        };
        return Match::Failed { detail, stale };
    }
    Match::Ready(resolutions)
}

fn applicable_answers<'a>(
    answers: &'a [AnswerEntry],
    branch: &str,
    file: &str,
) -> Vec<&'a AnswerEntry> {
    answers
        .iter()
        .filter(|ans| ans.file == file && answer_applies(ans, branch))
        .collect()
}

fn answer_applies(ans: &AnswerEntry, branch: &str) -> bool {
    match ans.branch.as_deref() {
        None | Some("") => true,
        Some(name) => names_match(name, branch),
    }
}

fn answer_is_pinned(ans: &AnswerEntry) -> bool {
    ans.branch.as_deref().is_some_and(|name| !name.is_empty())
}

fn pinned_without_conflict(
    ctx: &Ctx<'_>,
    branch: &str,
    conflicted: &HashSet<&str>,
    problems: &mut Vec<String>,
    stale: &mut bool,
) {
    let mut by_file: BTreeMap<&str, Vec<&AnswerEntry>> = BTreeMap::new();
    for ans in &ctx.answers {
        let Some(name) = ans.branch.as_deref() else {
            continue;
        };
        if name.is_empty() || !names_match(name, branch) {
            continue;
        }
        if conflicted.contains(ans.file.as_str()) {
            continue;
        }
        by_file.entry(ans.file.as_str()).or_default().push(ans);
    }
    for (file, group) in by_file {
        *stale = true;
        problems.push(stale_detail(file, &group, &[]));
    }
}

fn apply_plans(wt: &Path, plans: &[FilePlan]) -> Result<(), String> {
    for plan in plans {
        write_plan(wt, plan)?;
    }
    for plan in plans {
        if matches!(plan, FilePlan::Whole { delete: true, .. }) {
            // `git rm` staged the deletion. `git add -- path` fails once the
            // worktree file is gone, and a later `git add -A` keeps the removal.
            continue;
        }
        let rel = plan_rel(plan);
        let added = plain_git(wt, &["add", "--", rel]);
        if added.status != 0 {
            return Err(format!(
                "git add {rel}: {}",
                first_line(&added.stderr, &added.stdout)
            ));
        }
    }
    Ok(())
}

fn write_plan(wt: &Path, plan: &FilePlan) -> Result<(), String> {
    match plan {
        FilePlan::Text {
            rel,
            original,
            spans,
            resolutions,
        } => {
            if resolutions
                .iter()
                .any(|text| has_conflict_marker(text.as_bytes()))
            {
                return Err(format!("{rel}: conflict markers remain after splice"));
            }
            let bytes = splice_text(original, spans, resolutions);
            write_rel(wt, rel, &bytes)
        }
        FilePlan::Whole {
            rel,
            resolution,
            delete,
            ..
        } => {
            if *delete {
                if !resolution.is_empty() {
                    return Err(format!("{rel}: delete answer cannot include a resolution"));
                }
                let removed = plain_git(wt, &["--literal-pathspecs", "rm", "-f", "--", rel]);
                if removed.status != 0 {
                    return Err(format!(
                        "git rm {rel}: {}",
                        first_line(&removed.stderr, &removed.stdout)
                    ));
                }
                return Ok(());
            }
            if has_conflict_marker(resolution.as_bytes()) {
                return Err(format!("{rel}: conflict markers remain after splice"));
            }
            write_rel(wt, rel, resolution.as_bytes())
        }
    }
}

fn splice_text(original: &[u8], spans: &[TextSpan], resolutions: &[String]) -> Vec<u8> {
    let mut out = Vec::with_capacity(original.len());
    let mut cursor = 0usize;
    for (span, resolution) in spans.iter().zip(resolutions) {
        out.extend_from_slice(&original[cursor..span.start]);
        out.extend_from_slice(resolution.as_bytes());
        cursor = span.end;
    }
    out.extend_from_slice(&original[cursor..]);
    out
}

fn write_rel(wt: &Path, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let target = safe_worktree_path(wt, rel)?;
    ensure_parent_dirs(wt, &target)?;
    let mode = match fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("refusing symlink path in worktree: {rel}"));
        }
        Ok(meta) if meta.is_file() => Some(meta.permissions().mode() & 0o777),
        Ok(_) => {
            return Err(format!("refusing symlink path in worktree: {rel}"));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("{rel}: {err}")),
    };
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(wt);
    let mut tmp = tempfile::Builder::new()
        .prefix(".kitline-splice-")
        .rand_bytes(12)
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(parent)
        .map_err(|e| format!("{rel}: {e}"))?;
    if let Some(mode) = mode {
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| format!("{rel}: {e}"))?;
    }
    tmp.write_all(bytes).map_err(|e| format!("{rel}: {e}"))?;
    tmp.persist(&target)
        .map_err(|e| format!("{rel}: {}", e.error))?;
    Ok(())
}

fn safe_worktree_path(wt: &Path, rel: &str) -> Result<PathBuf, String> {
    if rel.is_empty() {
        return Err("refusing empty worktree path".into());
    }
    let mut out = wt.to_path_buf();
    let mut saw = false;
    for comp in Path::new(rel).components() {
        let Component::Normal(name) = comp else {
            return Err(format!("refusing unsafe path in worktree: {rel}"));
        };
        saw = true;
        out.push(name);
        match fs::symlink_metadata(&out) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("refusing symlink path in worktree: {rel}"));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("{rel}: {err}")),
        }
    }
    if !saw {
        return Err(format!("refusing empty worktree path: {rel}"));
    }
    Ok(out)
}

fn ensure_parent_dirs(wt: &Path, target: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| format!("refusing unsafe path in worktree: {}", target.display()))?;
    if parent == wt {
        return Ok(());
    }
    let rel = parent
        .strip_prefix(wt)
        .map_err(|_| format!("refusing unsafe path in worktree: {}", target.display()))?;
    let mut cur = wt.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(name) = comp else {
            return Err(format!(
                "refusing unsafe path in worktree: {}",
                target.display()
            ));
        };
        cur.push(name);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "refusing symlink path in worktree: {}",
                    cur.display()
                ));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "refusing non-directory parent in worktree: {}",
                    cur.display()
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|e| format!("{}: {e}", cur.display()))?;
                let created =
                    fs::symlink_metadata(&cur).map_err(|e| format!("{}: {e}", cur.display()))?;
                if created.file_type().is_symlink() || !created.is_dir() {
                    return Err(format!(
                        "refusing symlink path in worktree: {}",
                        cur.display()
                    ));
                }
            }
            Err(err) => return Err(format!("{}: {err}", cur.display())),
        }
    }
    Ok(())
}

fn plan_rel(plan: &FilePlan) -> &str {
    match plan {
        FilePlan::Text { rel, .. } | FilePlan::Whole { rel, .. } => rel,
    }
}

fn plan_lives(file: &str, plan: &FilePlan) -> Vec<LiveHunk> {
    match plan {
        FilePlan::Text { spans, .. } => spans
            .iter()
            .map(|span| LiveHunk {
                file: file.to_string(),
                ours: sha256_hex(&span.ours),
                theirs: sha256_hex(&span.theirs),
            })
            .collect(),
        FilePlan::Whole { ours, theirs, .. } => vec![LiveHunk {
            file: file.to_string(),
            ours: ours.clone(),
            theirs: theirs.clone(),
        }],
    }
}

fn stop_unresolved(ctx: &Ctx<'_>, branch: &str, detail: String, lives: &[LiveHunk]) -> Row {
    let Some(dir) = ctx.dump.as_ref().filter(|_| !lives.is_empty()) else {
        return row(branch, Verdict::Unresolved, "", detail);
    };
    match write_dump(dir, branch, lives) {
        Ok(()) => row(branch, Verdict::Unresolved, "", detail),
        Err(err) => row(
            branch,
            Verdict::Unresolved,
            "",
            format!("{detail}; dump: {err}"),
        ),
    }
}

fn write_dump(dir: &Path, branch: &str, lives: &[LiveHunk]) -> Result<(), String> {
    // Only the dump directory itself is refused when it is a symlink.
    // A symlink ancestor (`/tmp` -> `/private/tmp`) is followed by create_dir_all.
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(format!("refusing symlink dump directory {}", dir.display()));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Err(err) => return Err(format!("{}: {err}", dir.display())),
    }
    let mut body = String::new();
    for live in lives {
        body.push_str("[[answer]]\n");
        body.push_str(&format!("branch = {}\n", toml_string(branch)));
        body.push_str(&format!("file = {}\n", toml_string(&live.file)));
        body.push_str(&format!("ours_sha256 = {}\n", toml_string(&live.ours)));
        body.push_str(&format!("theirs_sha256 = {}\n", toml_string(&live.theirs)));
        body.push_str("resolution = \"\"\n\n");
    }
    let path = dir.join(dump_name(branch));
    atomic_write(&path, body.as_bytes())
}

fn dump_name(branch: &str) -> String {
    let short = short_ref(branch);
    let mut name = String::new();
    for ch in short.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            name.push(ch);
        } else {
            name.push('_');
        }
    }
    if name.is_empty() {
        name.push_str("branch");
    }
    let digest = sha256_hex(branch.as_bytes());
    let suffix = &digest[..8];
    format!("{name}-{suffix}.toml")
}

fn run_hooks(ctx: &Ctx<'_>, wt: &Path, branch: &str, sha: &str) -> Option<Row> {
    let mut hooks = Vec::new();
    if let Some(path) = &ctx.hooks.global {
        hooks.push(path.clone());
    }
    if let Some(path) = per_branch_hook(&ctx.hooks.files, branch) {
        hooks.push(path);
    }
    let env = hook_env(ctx, wt, branch, sha);
    for hook in hooks {
        let out = run_program(&hook, wt, ctx.timeout, &env);
        if out.timed_out || out.status != 0 {
            let code = if out.timed_out {
                format!("timed out after {}s", ctx.timeout.as_secs())
            } else {
                out.status.to_string()
            };
            return Some(row(
                branch,
                Verdict::Unresolved,
                "",
                format!("post-splice hook failed (exit {code})"),
            ));
        }
    }
    None
}

fn hook_env(ctx: &Ctx<'_>, wt: &Path, branch: &str, sha: &str) -> Vec<(String, String)> {
    vec![
        ("KITLINE_LAND_BRANCH".into(), branch.to_string()),
        ("KITLINE_LAND_SHA".into(), sha.to_string()),
        ("KITLINE_LAND_TRUNK".into(), ctx.trunk.clone()),
        ("KITLINE_LAND_WORKTREE".into(), wt.display().to_string()),
        ("KITLINE_LAND_REPO".into(), ctx.repo.display().to_string()),
    ]
}

fn per_branch_hook(files: &HashMap<String, PathBuf>, branch: &str) -> Option<PathBuf> {
    for name in hook_candidates(branch) {
        if let Some(path) = files.get(&name) {
            return Some(path.clone());
        }
    }
    None
}

fn hook_candidates(branch: &str) -> Vec<String> {
    let short = short_ref(branch).to_string();
    let base = short.rsplit('/').next().unwrap_or(&short).to_string();
    let underscored = short.replace('/', "__");
    let dashed = short.replace('/', "-");
    let mut names = vec![
        format!("{underscored}.sh"),
        underscored,
        format!("{dashed}.sh"),
        dashed,
        format!("{base}.sh"),
        base,
    ];
    if !short.contains('/') {
        names.push(short);
    }
    let mut seen = HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    names
}

fn run_check(ctx: &Ctx<'_>, wt: &Path, branch: &str, sha: &str) -> Option<Row> {
    let (Some(cmd), Some(base)) = (ctx.check_cmd.as_deref(), ctx.baseline.as_ref()) else {
        return None;
    };
    let env = hook_env(ctx, wt, branch, sha);
    let out = run_shell(wt, cmd, ctx.timeout, &env);
    if out.timed_out {
        return Some(row(
            branch,
            Verdict::TestFailed,
            "",
            format!("check timed out after {}s", ctx.timeout.as_secs()),
        ));
    }
    if out.status == 0 {
        return None;
    }
    judge_check(branch, base, &out)
}

fn judge_check(branch: &str, base: &Baseline, out: &CmdOut) -> Option<Row> {
    let keys = failure_keys(&out.stdout, &out.stderr, out.status);
    if base.ok {
        return Some(row(
            branch,
            Verdict::TestFailed,
            "",
            format!("check failed (exit {})", out.status),
        ));
    }
    let new: Vec<String> = keys.difference(&base.failures).cloned().collect();
    if !new.is_empty() {
        return Some(row(
            branch,
            Verdict::TestFailed,
            "",
            format!("new failures: {}", new.join(" ")),
        ));
    }
    if keys.is_empty() {
        return Some(row(
            branch,
            Verdict::TestFailed,
            "",
            "check failed closed: no failure keys",
        ));
    }
    None
}

fn publish(ctx: &mut Ctx<'_>, wt: &Path, branch: &str, branch_sha: &str) -> Row {
    if let Some(stopped) = dirty_trunk(ctx, branch) {
        let _ = reset_worktree(wt, &ctx.trunk_sha);
        return stopped;
    }
    let Some(before) = head_oid(wt) else {
        return row(branch, Verdict::CommitFailed, "", "rev-parse HEAD failed");
    };
    if let Some(stopped) = local_pre_commit(wt, branch, ctx.timeout) {
        let _ = reset_worktree(wt, &before);
        return stopped;
    }
    let message = if ctx.merge {
        format!("merge: {}\n", short_ref(branch))
    } else {
        commit_message(&ctx.repo, &ctx.trunk_sha, branch_sha, branch)
    };
    let msg_path = ctx.scratch.join("land-commit-msg");
    if let Err(err) = fs::write(&msg_path, &message) {
        return row(
            branch,
            Verdict::CommitFailed,
            "",
            format!("commit message: {err}"),
        );
    }
    let msg = path_str(&msg_path).unwrap_or_default();
    let committed = writing_git(wt, &["commit", "-F", &msg]);
    let after = head_oid(wt).unwrap_or_default();
    if committed.status != 0 || after.is_empty() || after == before {
        let _ = plain_git(wt, &["reset", "--hard", &before]);
        return row(
            branch,
            Verdict::CommitFailed,
            "",
            first_line(&committed.stderr, &committed.stdout),
        );
    }
    // A hook can commit or reset by itself and drop the second parent.
    if ctx.merge && !joins(wt, &before, branch_sha) {
        let _ = plain_git(wt, &["reset", "--hard", &before]);
        let detail = format!("{after} is not a merge of {branch_sha} into {before}");
        return row(branch, Verdict::CommitFailed, "", detail);
    }
    if ctx.push {
        if let Some(stopped) = push_verified(ctx, wt, branch, &before, &after) {
            return stopped;
        }
    }
    if let Err(detail) = advance_trunk(ctx, &before, &after) {
        if ctx.push {
            // The remote ref moved. The local trunk ref did not, so later
            // branches must not treat `after` as the trunk they stack on.
            ctx.halt = true;
            let _ = plain_git(wt, &["reset", "--hard", &before]);
            return row(
                branch,
                Verdict::CommitFailed,
                "",
                format!(
                    "remote advanced to {after} while local trunk stayed at {before}: {detail}"
                ),
            );
        }
        let _ = plain_git(wt, &["reset", "--hard", &before]);
        return row(branch, Verdict::CommitFailed, "", detail);
    }
    ctx.trunk_sha = after.clone();
    row(branch, Verdict::Landed, &after, "")
}

fn joins(wt: &Path, first: &str, second: &str) -> bool {
    let out = plain_git(wt, &["rev-list", "--parents", "--max-count=1", "HEAD"]);
    out.status == 0 && out.stdout.split_whitespace().skip(1).eq([first, second])
}

fn dirty_trunk(ctx: &Ctx<'_>, branch: &str) -> Option<Row> {
    if !checkout_is_trunk(&ctx.repo, &ctx.trunk) {
        return None;
    }
    let status = plain_git(&ctx.repo, &["status", "--porcelain"]);
    if status.status != 0 {
        return Some(row(
            branch,
            Verdict::CommitFailed,
            "",
            first_line(&status.stderr, &status.stdout),
        ));
    }
    if status.stdout.trim().is_empty() {
        return None;
    }
    Some(row(
        branch,
        Verdict::CommitFailed,
        "",
        "trunk checkout is dirty",
    ))
}

fn push_verified(ctx: &Ctx<'_>, wt: &Path, branch: &str, before: &str, after: &str) -> Option<Row> {
    let spec = format!("{after}:refs/heads/{}", trunk_short(&ctx.trunk));
    let pushed = writing_git(wt, &["push", "--", &ctx.remote, &spec]);
    if pushed.status != 0 {
        let _ = plain_git(wt, &["reset", "--hard", before]);
        return Some(row(
            branch,
            Verdict::PushFailed,
            "",
            first_line(&pushed.stderr, &pushed.stdout),
        ));
    }
    let want = after.to_ascii_lowercase();
    match remote_tip(&ctx.repo, &ctx.remote, &ctx.trunk) {
        Some(oid) if oid == want => None,
        Some(oid) => {
            let _ = plain_git(wt, &["reset", "--hard", before]);
            Some(row(
                branch,
                Verdict::PushFailed,
                "",
                format!("remote tip {oid} does not match {after}"),
            ))
        }
        None => {
            let _ = plain_git(wt, &["reset", "--hard", before]);
            Some(row(
                branch,
                Verdict::PushFailed,
                "",
                format!("remote refs/heads/{} is missing", trunk_short(&ctx.trunk)),
            ))
        }
    }
}

/// Whether the remote branch contains `sha`. Its tip is fetched when this clone
/// does not have it, because someone else can have pushed on top of `sha`.
fn on_remote(ctx: &Ctx<'_>, wt: &Path, sha: &str) -> bool {
    let Some(tip) = remote_tip(&ctx.repo, &ctx.remote, &ctx.trunk) else {
        return false;
    };
    let commit = format!("{tip}^{{commit}}");
    if plain_git(wt, &["cat-file", "-e", &commit]).status != 0 {
        let from = trunk_ref(&ctx.trunk);
        let args = ["fetch", "-q", "--no-tags", "--", &ctx.remote, &from];
        if writing_git(wt, &args).status != 0 {
            return false;
        }
    }
    plain_git(wt, &["merge-base", "--is-ancestor", sha, &tip]).status == 0
}

fn advance_trunk(ctx: &Ctx<'_>, before: &str, after: &str) -> Result<(), String> {
    let want = trunk_ref(&ctx.trunk);
    if checkout_is_trunk(&ctx.repo, &ctx.trunk) {
        let merged = writing_git(&ctx.repo, &["merge", "--ff-only", after]);
        if merged.status != 0 {
            return Err(first_line(&merged.stderr, &merged.stdout));
        }
        let now = head_oid(&ctx.repo).unwrap_or_default();
        if now != after {
            return Err(format!("trunk HEAD is {now}, not {after}"));
        }
        return Ok(());
    }
    let updated = plain_git(&ctx.repo, &["update-ref", &want, after, before]);
    if updated.status != 0 {
        return Err(first_line(&updated.stderr, &updated.stdout));
    }
    Ok(())
}

fn local_pre_commit(wt: &Path, branch: &str, timeout: Duration) -> Option<Row> {
    let hook = common_hook(wt, "pre-commit")?;
    if git_runs_hook(wt, &hook) {
        return None;
    }
    let out = run_program(&hook, wt, timeout, &[]);
    if out.timed_out || out.status != 0 {
        let code = if out.timed_out {
            "timed out".to_string()
        } else {
            out.status.to_string()
        };
        let detail = first_line(&out.stderr, &out.stdout);
        return Some(row(
            branch,
            Verdict::CommitFailed,
            "",
            format!("pre-commit failed (exit {code}) {detail}"),
        ));
    }
    None
}

fn common_hook(dir: &Path, name: &str) -> Option<PathBuf> {
    let out = plain_git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    if out.status != 0 {
        return None;
    }
    let path = PathBuf::from(out.stdout.trim()).join("hooks").join(name);
    if is_exec(&path) {
        Some(path)
    } else {
        None
    }
}

fn git_runs_hook(dir: &Path, hook: &Path) -> bool {
    let out = writing_git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-path", "hooks"],
    );
    if out.status != 0 {
        return false;
    }
    let Some(name) = hook.file_name() else {
        return false;
    };
    same_file(&PathBuf::from(out.stdout.trim()).join(name), hook)
}

fn commit_message(repo: &Path, trunk: &str, branch_sha: &str, branch: &str) -> String {
    let range = format!("{trunk}..{branch_sha}");
    let out = plain_git(repo, &["log", "--reverse", "--format=%B%x1e", &range]);
    let parts = commit_parts(&out.stdout);
    let mut message = if parts.is_empty() {
        format!("land {branch}\n")
    } else {
        join_messages(&parts)
    };
    append_missing_trailers(&mut message, &parts);
    message
}

fn commit_parts(text: &str) -> Vec<String> {
    text.split('\u{1e}')
        .map(|part| part.trim_matches(['\r', '\n']).to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn join_messages(parts: &[String]) -> String {
    let mut message = String::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 && !message.ends_with("\n\n") {
            if !message.ends_with('\n') {
                message.push('\n');
            }
            message.push('\n');
        }
        message.push_str(part);
        if !message.ends_with('\n') {
            message.push('\n');
        }
    }
    message
}

fn append_missing_trailers(message: &mut String, parts: &[String]) {
    let mut extra = Vec::new();
    for part in parts {
        push_lenient_ids(part, message, &mut extra);
        push_raw_trailers(part, message, &mut extra);
    }
    if extra.is_empty() {
        return;
    }
    if !message.ends_with('\n') {
        message.push('\n');
    }
    if !message.ends_with("\n\n") {
        message.push('\n');
    }
    for line in extra {
        message.push_str(&line);
        message.push('\n');
    }
}

fn push_lenient_ids(part: &str, message: &str, extra: &mut Vec<String>) {
    if !part.to_ascii_lowercase().contains("kitline-change:") {
        return;
    }
    let Ok(found) = kitline_core::read_lenient(part) else {
        return;
    };
    for id in found.ids {
        let line = format!("Kitline-Change: {id}");
        if !message.contains(&line) && !extra.contains(&line) {
            extra.push(line);
        }
    }
}

fn push_raw_trailers(part: &str, message: &str, extra: &mut Vec<String>) {
    for line in part.lines() {
        let trimmed = line.trim();
        if !trimmed.to_ascii_lowercase().starts_with("kitline-change:") {
            continue;
        }
        if message.lines().any(|have| have.trim() == trimmed) {
            continue;
        }
        if extra.iter().any(|have| have == trimmed) {
            continue;
        }
        extra.push(trimmed.to_string());
    }
}

fn conflict_spans(bytes: &[u8]) -> Result<Vec<TextSpan>, String> {
    let lines = split_lines(bytes);
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < lines.len() {
        let (start, end) = lines[idx];
        if conflict_marker_len(line_body(&bytes[start..end]), b'<').is_none() {
            idx += 1;
            continue;
        }
        let (span, next) = one_span(bytes, &lines, idx)?;
        out.push(span);
        idx = next;
    }
    Ok(out)
}

fn one_span(
    bytes: &[u8],
    lines: &[(usize, usize)],
    start_idx: usize,
) -> Result<(TextSpan, usize), String> {
    let (start, start_end) = lines[start_idx];
    let marker_len = conflict_marker_len(line_body(&bytes[start..start_end]), b'<').unwrap_or(7);
    let mut idx = start_idx + 1;
    let ours_from = idx;
    let mut base_at = None;
    let mut mid_at = None;
    let mut end_at = None;
    while idx < lines.len() {
        let body = line_body(&bytes[lines[idx].0..lines[idx].1]);
        if conflict_marker_len(body, b'<') == Some(marker_len) {
            return Err("nested conflict marker".into());
        } else if base_at.is_none()
            && mid_at.is_none()
            && conflict_marker_len(body, b'|') == Some(marker_len)
        {
            base_at = Some(idx);
        } else if mid_at.is_none() && is_mid_marker(body, marker_len) {
            mid_at = Some(idx);
        } else if mid_at.is_some() && conflict_marker_len(body, b'>') == Some(marker_len) {
            end_at = Some(idx);
            break;
        }
        idx += 1;
    }
    let (Some(mid_idx), Some(end_idx)) = (mid_at, end_at) else {
        return Err("unclosed conflict marker".into());
    };
    let ours_end = base_at.unwrap_or(mid_idx);
    Ok((
        TextSpan {
            start,
            end: lines[end_idx].1,
            ours: join_lines(bytes, lines, ours_from, ours_end),
            theirs: join_lines(bytes, lines, mid_idx + 1, end_idx),
        },
        end_idx + 1,
    ))
}

/// A conflict marker is exactly seven marker bytes, then a space or end of line.
/// `<<<<<<<<<<` is ordinary text: the byte after the seventh is another marker
/// byte, not a space. A seven-byte `=======` line is a separator only inside
/// an open conflict, so a Setext heading is not itself a conflict.
fn conflict_marker_len(body: &[u8], byte: u8) -> Option<usize> {
    let exact = body.len() >= 7 && body[..7].iter().all(|item| *item == byte);
    if exact && matches!(body.get(7), None | Some(b' ')) {
        Some(7)
    } else {
        None
    }
}

fn is_mid_marker(body: &[u8], len: usize) -> bool {
    body.len() == len && body.iter().all(|item| *item == b'=')
}

fn line_body(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    if end > 0 && line[end - 1] == b'\n' {
        end -= 1;
    }
    if end > 0 && line[end - 1] == b'\r' {
        end -= 1;
    }
    &line[..end]
}

fn split_lines(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (idx, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            out.push((start, idx + 1));
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        out.push((start, bytes.len()));
    }
    out
}

fn join_lines(bytes: &[u8], lines: &[(usize, usize)], from: usize, to: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for (start, end) in lines.iter().take(to).skip(from) {
        out.extend_from_slice(&bytes[*start..*end]);
    }
    out
}

fn has_conflict_marker(bytes: &[u8]) -> bool {
    split_lines(bytes).into_iter().any(|(start, end)| {
        let body = line_body(&bytes[start..end]);
        conflict_marker_len(body, b'<').is_some()
            || conflict_marker_len(body, b'|').is_some()
            || conflict_marker_len(body, b'>').is_some()
    })
}

fn unmerged_names(wt: &Path) -> Vec<String> {
    let args = [
        OsStr::new("diff"),
        OsStr::new("--name-only"),
        OsStr::new("--diff-filter=U"),
        OsStr::new("-z"),
    ];
    let raw = crate::gitutil::git_raw(wt, &args);
    nul_strings(&raw.stdout)
}

fn stage_bytes(wt: &Path, file: &str) -> (Vec<u8>, Vec<u8>) {
    let mut ours = None;
    let mut theirs = None;
    for (name, stage, oid) in unmerged_index(wt) {
        if name != file {
            continue;
        }
        let blob = cat_blob(wt, &oid);
        if stage == 2 {
            ours = Some(blob);
        } else if stage == 3 {
            theirs = Some(blob);
        }
    }
    (ours.unwrap_or_default(), theirs.unwrap_or_default())
}

fn unmerged_index(wt: &Path) -> Vec<(String, u8, String)> {
    let args = [OsStr::new("ls-files"), OsStr::new("-u"), OsStr::new("-z")];
    let raw = crate::gitutil::git_raw(wt, &args);
    parse_ls_files_u(&raw.stdout)
}

fn parse_ls_files_u(bytes: &[u8]) -> Vec<(String, u8, String)> {
    let mut out = Vec::new();
    for rec in bytes.split(|byte| *byte == 0) {
        if rec.is_empty() {
            continue;
        }
        let Some(tab) = rec.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let head = &rec[..tab];
        let Ok(name) = std::str::from_utf8(&rec[tab + 1..]) else {
            continue;
        };
        let Ok(head) = std::str::from_utf8(head) else {
            continue;
        };
        let mut parts = head.split(' ');
        let _mode = parts.next();
        let Some(oid) = parts.next() else { continue };
        let Some(stage) = parts.next().and_then(|text| text.parse::<u8>().ok()) else {
            continue;
        };
        out.push((name.to_string(), stage, oid.to_string()));
    }
    out
}

fn cat_blob(dir: &Path, oid: &str) -> Vec<u8> {
    let args = [OsStr::new("cat-file"), OsStr::new("blob"), OsStr::new(oid)];
    let raw = crate::gitutil::git_raw(dir, &args);
    if raw.status == 0 {
        raw.stdout
    } else {
        Vec::new()
    }
}

fn nul_strings(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|rec| !rec.is_empty())
        .filter_map(|rec| String::from_utf8(rec.to_vec()).ok())
        .collect()
}

fn failure_keys(stdout: &str, stderr: &str, exit: i32) -> BTreeSet<String> {
    let mut keys = extract_failure_keys(stdout, stderr);
    if exit != 0 && keys.is_empty() {
        keys = fallback_lines(stdout, stderr);
    }
    keys
}

fn extract_failure_keys(stdout: &str, stderr: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        if let Some(name) = rust_test_failed(trimmed) {
            keys.insert(format!("test:{name}"));
        } else if trimmed.starts_with("error[") || trimmed.starts_with("error:") {
            keys.insert(format!("err:{trimmed}"));
        } else if let Some(rest) = trimmed.strip_prefix("FAILED ") {
            let node = rest.split(" - ").next().unwrap_or(rest).trim();
            keys.insert(format!("pytest:{node}"));
        } else if trimmed.starts_with("FAIL:")
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("ERROR:")
        {
            keys.insert(format!("fail:{trimmed}"));
        }
    }
    keys
}

fn rust_test_failed(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("test ")?;
    let (name, tail) = rest.split_once(" ... ")?;
    if tail.trim() == "FAILED" && !name.trim().is_empty() {
        Some(name.trim())
    } else {
        None
    }
}

fn fallback_lines(stdout: &str, stderr: &str) -> BTreeSet<String> {
    let mut lines = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        lines.push(trimmed.chars().take(200).collect::<String>());
    }
    let mut keys = BTreeSet::new();
    for line in lines.iter().take(20) {
        keys.insert(format!("line:{line}"));
    }
    if lines.len() > 20 {
        let rest = lines[20..].join("\n");
        keys.insert(format!("line:more:{}", sha256_hex(rest.as_bytes())));
    }
    keys
}

fn branches_from_plan(text: &str) -> Result<Vec<String>, String> {
    let mut section = String::new();
    let mut order = Vec::new();
    let mut fallback = Vec::new();
    let mut header: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("* ") {
            section = title.trim().to_string();
            header.clear();
            continue;
        }
        if section == "ORDER" {
            if let Some(branch) = order_branch(line)? {
                push_unique(&mut order, branch);
            }
        } else if section == "REBASE" || section == "REST" {
            if let Some(branch) = table_branch(line, &mut header)? {
                push_unique(&mut fallback, branch);
            }
        }
    }
    if order.is_empty() {
        Ok(fallback)
    } else {
        Ok(order)
    }
}

fn order_branch(line: &str) -> Result<Option<String>, String> {
    let line = strip_bullet(line.trim());
    if line.is_empty() || line.starts_with('#') || line.starts_with('|') {
        return Ok(None);
    }
    let rest = numbered_rest(line).unwrap_or(line);
    let mut parts = rest.split(' ').filter(|part| !part.is_empty());
    let Some(verb) = parts.next() else {
        return Ok(None);
    };
    if verb != "land" && verb != "rebase" {
        return Ok(None);
    }
    let Some(branch) = parts.next() else {
        return Ok(None);
    };
    let branch = unescape_cell(branch)?;
    if branch.is_empty() {
        Ok(None)
    } else {
        Ok(Some(branch))
    }
}

fn strip_bullet(line: &str) -> &str {
    let line = line.strip_prefix("- ").unwrap_or(line);
    if let Some(rest) = line.strip_prefix("[ ] ") {
        rest
    } else if let Some(rest) = line.strip_prefix("[x] ") {
        rest
    } else if let Some(rest) = line.strip_prefix("[X] ") {
        rest
    } else {
        line
    }
}

fn numbered_rest(line: &str) -> Option<&str> {
    let (num, rest) = line.split_once(". ")?;
    if !num.is_empty() && num.bytes().all(|byte| byte.is_ascii_digit()) {
        Some(rest)
    } else {
        None
    }
}

fn table_branch(line: &str, header: &mut Vec<String>) -> Result<Option<String>, String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('|') {
        return Ok(None);
    }
    let cells = split_cells(trimmed)?;
    if cells.is_empty() || cells.iter().all(|cell| cell_is_rule(cell)) {
        return Ok(None);
    }
    if header.is_empty() {
        *header = cells;
        return Ok(None);
    }
    let idx = header.iter().position(|cell| cell == "branch").unwrap_or(0);
    let Some(cell) = cells.get(idx) else {
        return Ok(None);
    };
    if cell.is_empty() || cell == "branch" {
        Ok(None)
    } else {
        Ok(Some(cell.clone()))
    }
}

fn cell_is_rule(cell: &str) -> bool {
    !cell.is_empty()
        && cell
            .bytes()
            .all(|byte| byte == b'-' || byte == b':' || byte == b'+')
}

fn split_cells(line: &str) -> Result<Vec<String>, String> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'\\' && idx + 1 < bytes.len() {
            cur.push(b'\\');
            cur.push(bytes[idx + 1]);
            idx += 2;
            continue;
        }
        if bytes[idx] == b'|' {
            out.push(trim_cell(&cur)?);
            cur.clear();
            idx += 1;
            continue;
        }
        cur.push(bytes[idx]);
        idx += 1;
    }
    out.push(trim_cell(&cur)?);
    if out.first().is_some_and(String::is_empty) {
        out.remove(0);
    }
    if out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    Ok(out)
}

fn trim_cell(raw: &[u8]) -> Result<String, String> {
    let mut start = 0usize;
    let mut end = raw.len();
    while start < end && (raw[start] == b' ' || raw[start] == b'\t') {
        start += 1;
    }
    while end > start && (raw[end - 1] == b' ' || raw[end - 1] == b'\t') {
        end -= 1;
    }
    let text = std::str::from_utf8(&raw[start..end]).map_err(|_| "plan cell is not utf-8")?;
    unescape_cell(text)
}

fn unescape_cell(cell: &str) -> Result<String, String> {
    let bytes = cell.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] != b'\\' {
            out.push(bytes[idx]);
            idx += 1;
            continue;
        }
        if idx + 1 >= bytes.len() {
            return Err("truncated escape in plan cell".into());
        }
        idx += 1;
        match bytes[idx] {
            b'\\' => out.push(b'\\'),
            b'|' => out.push(b'|'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'0'..=b'7' => {
                if idx + 2 >= bytes.len() {
                    return Err("truncated octal escape in plan cell".into());
                }
                let digits = [bytes[idx], bytes[idx + 1], bytes[idx + 2]];
                if !digits
                    .iter()
                    .all(|byte| byte.is_ascii_digit() && *byte <= b'7')
                {
                    return Err("bad octal escape in plan cell".into());
                }
                let val = u16::from(digits[0] - b'0') * 64
                    + u16::from(digits[1] - b'0') * 8
                    + u16::from(digits[2] - b'0');
                if val > 255 {
                    return Err("octal escape out of range".into());
                }
                out.push(val as u8);
                idx += 2;
            }
            _ => return Err("unknown escape in plan cell".into()),
        }
        idx += 1;
    }
    String::from_utf8(out).map_err(|_| "plan cell is not utf-8".into())
}

fn push_unique(out: &mut Vec<String>, branch: String) {
    if !out.iter().any(|have| have == &branch) {
        out.push(branch);
    }
}

fn emit(cli: &LandCli, report: &Report) -> Result<(), String> {
    let text = render_text(report);
    let json = render_json(report);
    let bytes = encode_land_report(&wire_report(report));
    if let Some(path) = &cli.out {
        let body = if cli.json {
            json.as_bytes()
        } else {
            text.as_bytes()
        };
        atomic_write(path, body)?;
    }
    if let Some(path) = &cli.capnp_out {
        atomic_write(path, &bytes)?;
    }
    if cli.capnp {
        io::stdout()
            .lock()
            .write_all(&bytes)
            .map_err(|e| format!("stdout: {e}"))?;
        return Ok(());
    }
    if cli.json {
        print!("{json}");
        return Ok(());
    }
    print!("{text}");
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // `metadata` follows a symlink ancestor such as macOS `/tmp` -> `/private/tmp`.
    // The output path itself is checked with `symlink_metadata` below.
    match fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "output directory is not a directory {}",
                parent.display()
            ));
        }
        Err(err) => return Err(format!("{}: {err}", parent.display())),
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(format!("refusing symlink output {}", path.display()));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("{}: {err}", path.display())),
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".kitline-out-")
        .rand_bytes(12)
        .permissions(fs::Permissions::from_mode(0o600))
        .tempfile_in(parent)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    tmp.write_all(bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    tmp.persist(path)
        .map_err(|e| format!("{}: {}", path.display(), e.error))?;
    Ok(())
}

fn wire_report(report: &Report) -> WireLandReport {
    WireLandReport {
        repo: report.repo.clone(),
        trunk: report.trunk.clone(),
        remote: report.remote.clone(),
        trunk_before: report.trunk_before.clone(),
        trunk_after: report.trunk_after.clone(),
        rows: report
            .rows
            .iter()
            .map(|row| WireLandRow {
                branch: row.branch.clone(),
                verdict: row.verdict.wire(),
                commit_sha: row.commit_sha.clone(),
                detail: row.detail.clone(),
            })
            .collect(),
    }
}

fn render_text(report: &Report) -> String {
    let mut text = String::new();
    text.push_str(&format!("repo {}\n", report.repo));
    text.push_str(&format!("trunk {}\n", report.trunk));
    text.push_str(&format!("remote {}\n", report.remote));
    text.push_str(&format!("trunk_before {}\n", report.trunk_before));
    text.push_str(&format!("trunk_after {}\n", report.trunk_after));
    for row in &report.rows {
        text.push_str(&text_row(row));
    }
    text
}

fn text_row(row: &Row) -> String {
    let detail = one_line(&row.detail);
    match (row.commit_sha.is_empty(), detail.is_empty()) {
        (true, true) => format!("{} {}\n", row.verdict.label(), row.branch),
        (true, false) => format!("{} {} {}\n", row.verdict.label(), row.branch, detail),
        (false, true) => format!(
            "{} {} {}\n",
            row.verdict.label(),
            row.branch,
            row.commit_sha
        ),
        (false, false) => format!(
            "{} {} {} {}\n",
            row.verdict.label(),
            row.branch,
            row.commit_sha,
            detail
        ),
    }
}

fn render_json(report: &Report) -> String {
    let mut text = String::from("{");
    json_field(&mut text, "repo", &report.repo, true);
    json_field(&mut text, "trunk", &report.trunk, false);
    json_field(&mut text, "remote", &report.remote, false);
    json_field(&mut text, "trunk_before", &report.trunk_before, false);
    json_field(&mut text, "trunk_after", &report.trunk_after, false);
    text.push_str(",\"rows\":[");
    for (idx, row) in report.rows.iter().enumerate() {
        if idx > 0 {
            text.push(',');
        }
        text.push('{');
        json_field(&mut text, "branch", &row.branch, true);
        json_field(&mut text, "verdict", row.verdict.label(), false);
        json_field(&mut text, "commit_sha", &row.commit_sha, false);
        json_field(&mut text, "detail", &row.detail, false);
        text.push('}');
    }
    text.push_str("]}\n");
    text
}

fn json_field(out: &mut String, key: &str, value: &str, first: bool) {
    if !first {
        out.push(',');
    }
    out.push_str(&json_string(key));
    out.push(':');
    out.push_str(&json_string(value));
}

fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(ch))),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn toml_string(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(ch))),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn missing_detail(file: &str, lives: &[LiveHunk]) -> String {
    if lives.is_empty() {
        return format!("unresolved {file}");
    }
    let keys = lives
        .iter()
        .map(|live| format!("ours={} theirs={}", live.ours, live.theirs))
        .collect::<Vec<_>>()
        .join("; ");
    format!("unresolved {file} {keys}")
}

fn stale_detail(file: &str, answers: &[&AnswerEntry], lives: &[LiveHunk]) -> String {
    let expected = if answers.is_empty() {
        "[none]".to_string()
    } else {
        let keys = answers
            .iter()
            .map(|ans| {
                format!(
                    "ours={} theirs={}",
                    norm_hash(&ans.ours_sha256),
                    norm_hash(&ans.theirs_sha256)
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        format!("[{keys}]")
    };
    let live = if lives.is_empty() {
        "[none]".to_string()
    } else {
        let keys = lives
            .iter()
            .map(|live| format!("ours={} theirs={}", live.ours, live.theirs))
            .collect::<Vec<_>>()
            .join("; ");
        format!("[{keys}]")
    };
    format!(
        "STALE-ANSWER: file {file}: expected {} answer(s) {expected} but live conflicts are {live}",
        answers.len()
    )
}

fn join_problems(stale: bool, problems: &[String]) -> String {
    if problems.is_empty() {
        return "unresolved".into();
    }
    if stale {
        let mut text = String::new();
        for (idx, problem) in problems.iter().enumerate() {
            if idx > 0 {
                text.push_str("; ");
            }
            if idx == 0 && !problem.starts_with("STALE-ANSWER:") {
                text.push_str("STALE-ANSWER: ");
            }
            text.push_str(problem);
        }
        return text;
    }
    problems.join("; ")
}

fn reset_worktree(wt: &Path, sha: &str) -> Result<(), String> {
    let _ = writing_git(wt, &["merge", "--abort"]);
    let reset = plain_git(wt, &["reset", "--hard", sha]);
    if reset.status != 0 {
        return Err(format!(
            "reset: {}",
            first_line(&reset.stderr, &reset.stdout)
        ));
    }
    let cleaned = plain_git(wt, &["clean", "-fdx"]);
    if cleaned.status != 0 {
        return Err(format!(
            "clean: {}",
            first_line(&cleaned.stderr, &cleaned.stdout)
        ));
    }
    Ok(())
}

fn staged_empty(dir: &Path) -> bool {
    let diff = plain_git(dir, &["diff", "--cached", "--quiet"]);
    let status = plain_git(dir, &["status", "--porcelain"]);
    diff.status == 0 && status.status == 0 && status.stdout.is_empty()
}

fn checkout_is_trunk(repo: &Path, trunk: &str) -> bool {
    // A bare repository has no work tree. `git status` and `git merge`
    // cannot run there; the trunk ref is moved with `update-ref`.
    if repo_is_bare(repo) {
        return false;
    }
    let head = plain_git(repo, &["symbolic-ref", "--quiet", "HEAD"]);
    head.status == 0 && head.stdout.trim() == trunk_ref(trunk)
}

fn repo_is_bare(repo: &Path) -> bool {
    let out = plain_git(repo, &["rev-parse", "--is-bare-repository"]);
    out.status == 0 && out.stdout.trim() == "true"
}

fn resolve_trunk(repo: &Path, trunk: &str) -> Result<String, String> {
    let spec = trunk_ref(trunk);
    let out = plain_git(repo, &["show-ref", "--verify", "--hash", "--", &spec]);
    let sha = out.stdout.trim();
    if out.status == 0 && is_oid(sha) {
        return Ok(sha.to_string());
    }
    Err(format!("trunk {trunk} is not a local branch ({spec})"))
}

/// The commit that `spec` names. An annotated tag stands for its commit.
fn resolve_rev(repo: &Path, spec: &str) -> Option<String> {
    let commit = |name: &str| {
        crate::gitutil::rev(repo, &format!("{name}^{{commit}}")).filter(|sha| is_oid(sha))
    };
    commit(spec).or_else(|| {
        let full = format!("refs/heads/{spec}");
        (full != spec).then(|| commit(&full)).flatten()
    })
}

fn head_oid(dir: &Path) -> Option<String> {
    let out = plain_git(dir, &["rev-parse", "--verify", "HEAD"]);
    let sha = out.stdout.trim();
    if out.status == 0 && is_oid(sha) {
        Some(sha.to_string())
    } else {
        None
    }
}

fn remote_tip(repo: &Path, remote: &str, trunk: &str) -> Option<String> {
    let spec = trunk_ref(trunk);
    let out = writing_git(repo, &["ls-remote", "--", remote, &spec]);
    if out.status != 0 {
        return None;
    }
    for line in out.stdout.lines() {
        let mut parts = line.split_whitespace();
        let oid = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        if name == spec && is_oid(oid) {
            return Some(oid.to_ascii_lowercase());
        }
    }
    None
}

fn trunk_short(trunk: &str) -> &str {
    trunk.strip_prefix("refs/heads/").unwrap_or(trunk)
}

fn validate_trunk(trunk: &str) -> Result<(), String> {
    if trunk.is_empty() {
        return Err("trunk must be a branch name or refs/heads/<name>".into());
    }
    if trunk.starts_with('-') {
        return Err("trunk must not start with '-'".into());
    }
    let short = if let Some(rest) = trunk.strip_prefix("refs/") {
        let Some(name) = rest.strip_prefix("heads/") else {
            return Err(format!(
                "trunk must be a branch name or refs/heads/<name>, not {trunk}"
            ));
        };
        name
    } else {
        trunk
    };
    if short.is_empty() || short.starts_with('-') || short.ends_with('/') {
        return Err(format!("trunk branch name is invalid: {trunk}"));
    }
    for comp in Path::new(short).components() {
        match comp {
            Component::Normal(part) => {
                if part.to_string_lossy().starts_with('-') {
                    return Err(format!("trunk branch name is invalid: {trunk}"));
                }
            }
            _ => return Err(format!("trunk branch name is invalid: {trunk}")),
        }
    }
    Ok(())
}

fn trunk_ref(trunk: &str) -> String {
    format!("refs/heads/{}", trunk_short(trunk))
}

fn short_ref(name: &str) -> &str {
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

fn names_match(answer: &str, branch: &str) -> bool {
    short_ref(answer) == short_ref(branch)
}

fn is_oid(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn norm_hash(text: &str) -> String {
    text.trim().to_ascii_lowercase()
}

fn row(branch: &str, verdict: Verdict, sha: &str, detail: impl Into<String>) -> Row {
    Row {
        branch: branch.to_string(),
        verdict,
        commit_sha: sha.to_string(),
        detail: detail.into(),
    }
}

fn one_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

fn first_line(stderr: &str, stdout: &str) -> String {
    let raw = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let mut kept = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("memory:") {
            continue;
        }
        kept.push(trimmed);
        if kept.len() == 3 {
            break;
        }
    }
    let text = if kept.is_empty() {
        "git failed".to_string()
    } else {
        kept.join(" ")
    };
    if text.chars().count() > 500 {
        text.chars().take(500).collect()
    } else {
        text
    }
}

fn path_str(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| format!("{} is not utf-8", path.display()))
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn write_exec(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true).mode(0o700);
    let mut file = opts
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

fn is_exec(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn plain_git(dir: &Path, args: &[&str]) -> CmdOut {
    let out = crate::gitutil::git(dir, args);
    CmdOut {
        timed_out: out.stderr.contains("timed out"),
        status: out.status,
        stdout: out.stdout,
        stderr: out.stderr,
    }
}

fn writing_git(dir: &Path, args: &[&str]) -> CmdOut {
    writing_git_program(gitenv::git_program(), dir, args)
}

fn writing_git_program(program: impl AsRef<OsStr>, dir: &Path, args: &[&str]) -> CmdOut {
    let mut cmd = Command::new(program.as_ref());
    strip_repo_git_env(&mut cmd);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    for pin in [
        "color.ui=false",
        "core.quotePath=true",
        "core.pager=cat",
        "log.showSignature=false",
        "log.decorate=false",
        "diff.noprefix=false",
        "diff.mnemonicPrefix=false",
        "diff.relative=false",
    ] {
        cmd.arg("-c").arg(pin);
    }
    cmd.arg("--no-pager").args(args).current_dir(dir);
    run_command(&mut cmd, git_timeout(), "git")
}

fn strip_repo_git_env(cmd: &mut Command) {
    let mut drop_keys = Vec::new();
    for (key, _) in std::env::vars_os() {
        if redirects_repo(&key) {
            drop_keys.push(key);
        }
    }
    for (key, _) in cmd.get_envs() {
        if redirects_repo(key) {
            drop_keys.push(key.to_os_string());
        }
    }
    for key in drop_keys {
        cmd.env_remove(key);
    }
}

/// Repository-location and config-injection variables. Author identity and
/// transport settings such as `GIT_SSH_COMMAND` stay, because land commits
/// and pushes as the operator and still runs repository hooks.
fn redirects_repo(key: &OsStr) -> bool {
    let Some(name) = key.to_str() else {
        return false;
    };
    matches!(
        name,
        "GIT_DIR"
            | "GIT_WORK_TREE"
            | "GIT_INDEX_FILE"
            | "GIT_COMMON_DIR"
            | "GIT_OBJECT_DIRECTORY"
            | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
            | "GIT_NAMESPACE"
            | "GIT_CONFIG_PARAMETERS"
            | "GIT_CONFIG_COUNT"
            | "GIT_CONFIG_GLOBAL"
            | "GIT_CONFIG_SYSTEM"
            | "GIT_CONFIG_NOSYSTEM"
    ) || name.starts_with("GIT_CONFIG_KEY_")
        || name.starts_with("GIT_CONFIG_VALUE_")
}

fn strip_git_env(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
}

fn run_shell(dir: &Path, script: &str, timeout: Duration, env: &[(String, String)]) -> CmdOut {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(script).current_dir(dir);
    strip_git_env(&mut cmd);
    for (key, value) in env {
        cmd.env(key, value);
    }
    set_process_group(&mut cmd);
    run_grouped(&mut cmd, timeout, "check")
}

fn run_program(program: &Path, dir: &Path, timeout: Duration, env: &[(String, String)]) -> CmdOut {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir);
    strip_git_env(&mut cmd);
    for (key, value) in env {
        cmd.env(key, value);
    }
    set_process_group(&mut cmd);
    run_grouped(&mut cmd, timeout, "hook")
}

fn run_grouped(cmd: &mut Command, timeout: Duration, label: &str) -> CmdOut {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return CmdOut {
                status: 1,
                stdout: String::new(),
                stderr: err.to_string(),
                timed_out: false,
            };
        }
    };
    match wait_pgrp_output_with_timeout(child, None, timeout, label) {
        Ok(out) => CmdOut {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            timed_out: false,
        },
        Err(err) => {
            let text = err.to_string();
            let timed_out = text.contains("timed out");
            CmdOut {
                status: 1,
                stdout: String::new(),
                stderr: text,
                timed_out,
            }
        }
    }
}

fn run_command(cmd: &mut Command, timeout: Duration, label: &str) -> CmdOut {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return CmdOut {
                status: 1,
                stdout: String::new(),
                stderr: err.to_string(),
                timed_out: false,
            };
        }
    };
    match wait_output_with_timeout(child, None, timeout, label) {
        Ok(out) => CmdOut {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            timed_out: false,
        },
        Err(err) => {
            let timed_out =
                err.kind() == io::ErrorKind::TimedOut || err.to_string().contains("timed out");
            CmdOut {
                status: 1,
                stdout: String::new(),
                stderr: err.to_string(),
                timed_out,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        atomic_write, conflict_spans, has_conflict_marker, hook_candidates, strip_repo_git_env,
        unescape_cell, write_dump, writing_git_program, LiveHunk,
    };
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn scratch() -> std::path::PathBuf {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kitline-land-unit-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unescape_cell_rejects_octal_400() {
        let err = unescape_cell(r"\400").expect_err("octal 400 must not panic");
        assert!(err.contains("out of range"), "{err}");
    }

    #[test]
    fn hook_candidates_prefer_the_full_branch_name() {
        assert_eq!(
            hook_candidates("feature/foo"),
            vec![
                "feature__foo.sh".to_string(),
                "feature__foo".to_string(),
                "feature-foo.sh".to_string(),
                "feature-foo".to_string(),
                "foo.sh".to_string(),
                "foo".to_string(),
            ]
        );
        assert_eq!(
            hook_candidates("alpha"),
            vec!["alpha.sh".to_string(), "alpha".to_string()]
        );
    }

    #[test]
    fn headings_and_long_marker_runs_are_not_conflicts() {
        let heading = b"Title\n=======\n\nbody\n";
        assert!(!has_conflict_marker(heading));
        assert!(conflict_spans(heading).unwrap().is_empty());

        let long = b"<<<<<<<<<<\n========\n>>>>>>>>>\n";
        assert!(!has_conflict_marker(long));
        assert!(conflict_spans(long).unwrap().is_empty());
        assert!(!has_conflict_marker(b"<<<<<<<HEAD\n"));

        let real = b"<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n";
        assert!(has_conflict_marker(real));
        assert!(has_conflict_marker(b"||||||| base\n"));
        assert!(!has_conflict_marker(b"||||||||||\n"));
        let spans = conflict_spans(real).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].ours, b"left\n");
        assert_eq!(spans[0].theirs, b"right\n");

        let mixed = b"Title\n=======\n\n<<<<<<< ours\na\n=======\nb\n>>>>>>> theirs\n";
        let spans = conflict_spans(mixed).unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].ours, b"a\n");
        assert_eq!(spans[0].theirs, b"b\n");

        let underline =
            b"<<<<<<< ours\nTitle\n========\nstill ours\n=======\ntheirs\n>>>>>>> theirs\n";
        let spans = conflict_spans(underline).unwrap();
        assert_eq!(spans[0].ours, b"Title\n========\nstill ours\n");
        assert_eq!(spans[0].theirs, b"theirs\n");

        let nested_text = b"<<<<<<< ours\n<<<<<<<<<<\n=======\ntheirs\n>>>>>>> theirs\n";
        let spans = conflict_spans(nested_text).unwrap();
        assert_eq!(spans[0].ours, b"<<<<<<<<<<\n");
        assert_eq!(spans[0].theirs, b"theirs\n");
    }

    #[test]
    fn output_follows_a_symlinked_parent_and_refuses_the_final_symlink() {
        let root = scratch();
        let private = root.join("private");
        fs::create_dir(&private).unwrap();
        let linked = root.join("tmp");
        symlink(&private, &linked).unwrap();

        let out = linked.join("report.txt");
        atomic_write(&out, b"ok\n").unwrap();
        assert_eq!(fs::read(private.join("report.txt")).unwrap(), b"ok\n");

        let target = private.join("target.txt");
        fs::write(&target, b"keep").unwrap();
        let dest = linked.join("linked.txt");
        symlink(&target, &dest).unwrap();
        let err = atomic_write(&dest, b"nope").unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"keep");

        let dump = linked.join("dumps");
        write_dump(
            &dump,
            "feat",
            &[LiveHunk {
                file: "f.txt".to_string(),
                ours: "aa".to_string(),
                theirs: "bb".to_string(),
            }],
        )
        .unwrap();
        assert!(private.join("dumps").is_dir());
        assert!(fs::read_dir(private.join("dumps"))
            .unwrap()
            .next()
            .is_some());

        let real_dump = private.join("real-dump");
        fs::create_dir(&real_dump).unwrap();
        let dump_link = linked.join("dump-link");
        symlink(&real_dump, &dump_link).unwrap();
        let err = write_dump(
            &dump_link,
            "feat",
            &[LiveHunk {
                file: "f.txt".to_string(),
                ours: "aa".to_string(),
                theirs: "bb".to_string(),
            }],
        )
        .unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(fs::read_dir(&real_dump).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn writing_git_drops_namespace_and_injected_config() {
        let mut cmd = std::process::Command::new("git");
        cmd.env("GIT_NAMESPACE", "evil");
        cmd.env("GIT_CONFIG_COUNT", "1");
        cmd.env("GIT_CONFIG_KEY_0", "core.hooksPath");
        cmd.env("GIT_CONFIG_VALUE_0", "/tmp/hooks");
        cmd.env("GIT_CONFIG_GLOBAL", "/tmp/evil-global");
        cmd.env("GIT_CONFIG_SYSTEM", "/tmp/evil-system");
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.env("GIT_AUTHOR_NAME", "Kept");
        cmd.env("GIT_SSH_COMMAND", "ssh");
        strip_repo_git_env(&mut cmd);
        let env: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|text| text.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(env.contains(&("GIT_NAMESPACE".into(), None)));
        assert!(env.contains(&("GIT_CONFIG_COUNT".into(), None)));
        assert!(env.contains(&("GIT_CONFIG_KEY_0".into(), None)));
        assert!(env.contains(&("GIT_CONFIG_VALUE_0".into(), None)));
        assert!(env.contains(&("GIT_CONFIG_GLOBAL".into(), None)));
        assert!(env.contains(&("GIT_CONFIG_SYSTEM".into(), None)));
        assert!(env.contains(&("GIT_CONFIG_NOSYSTEM".into(), None)));
        assert!(env.contains(&("GIT_AUTHOR_NAME".into(), Some("Kept".into()))));
        assert!(env.contains(&("GIT_SSH_COMMAND".into(), Some("ssh".into()))));
    }

    #[test]
    fn writing_git_disables_terminal_prompts() {
        let dir = scratch();
        let fake = dir.join("git");
        fs::write(
            &fake,
            "#!/bin/sh\nprintf '%s\\n' \"$GIT_TERMINAL_PROMPT\"\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let out = writing_git_program(&fake, &dir, &["status"]);
        assert_eq!(out.status, 0, "{} {}", out.stdout, out.stderr);
        assert_eq!(out.stdout.trim(), "0");
        let _ = fs::remove_dir_all(&dir);
    }
}
