//! Replay a range of commits onto a new base.

use clap::Parser;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::gitutil;
use kitline_core::gitenv::{self, Mode};

const AFTER_HELP: &str = "\
The replay runs no hook. With KITLINE_GIT_CONFIG=operator it leaves
core.hooksPath alone, for a git guard that refuses another one, and the hooks
in effect run. A hook that changes a Kitline-Change or an author stops the run.";

#[derive(Parser)]
#[command(
    name = "kitline restack",
    about = "Replay each commit of BASE..TIP onto a new base",
    after_help = AFTER_HELP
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
    changes: Vec<Change>,
    update: Option<(String, String)>,
}

struct Change {
    id: String,
    /// Writes the `Kitline-Change` line when only the `change-id` header has
    /// the id, because git drops that header in the replay.
    editor: Option<String>,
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
    hooks: PathBuf,
    committer: Option<Committer>,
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

const HOOKS_DIR: &str = "hooks";

struct Committer {
    name: String,
    email: String,
}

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
    let committer = read_operator_committer(&prepared.repo);
    let session = TempWt::open(&prepared.repo, &prepared.onto, committer)?;
    let outcome = replay_series(&prepared, &session)?;
    // `session` stays alive so its empty hooks directory still exists.
    finish(&prepared, &session, outcome)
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
            "--parents",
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
    let mut commits = Vec::new();
    for line in out.stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (sha, parents) = parse_rev_list_parents(line)?;
        if parents >= 2 {
            return Err(format!("restack: merge commit {sha}"));
        }
        if parents == 0 {
            return Err(format!("restack: root commit {sha}"));
        }
        commits.push(sha);
    }
    Ok(commits)
}

/// `git rev-list --parents` prints `sha parent...` with full object names.
fn parse_rev_list_parents(line: &str) -> Result<(String, usize), String> {
    let mut parts = line.split_whitespace();
    let Some(sha) = parts.next() else {
        return Err("restack: bad rev-list line".into());
    };
    if !is_object_hex(sha) {
        return Err(format!("restack: bad rev-list line: {line}"));
    }
    let mut parents = 0usize;
    for parent in parts {
        if !is_object_hex(parent) {
            return Err(format!("restack: bad rev-list line: {line}"));
        }
        parents += 1;
    }
    Ok((sha.to_string(), parents))
}

fn is_object_hex(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn load_changes(
    repo: &Path,
    commits: &[String],
    allow_unstamped: bool,
) -> Result<Vec<Change>, String> {
    let batch =
        kitline_core::cat_file_batch(repo, commits).map_err(|err| format!("restack: {err}"))?;
    if batch.len() != commits.len() {
        return Err("restack: truncated commit batch".into());
    }
    let mut ids = Vec::with_capacity(commits.len());
    for (sha, object) in commits.iter().zip(batch) {
        let Some((kind, bytes)) = object else {
            return Err(format!("restack: {sha}: missing"));
        };
        if kind != "commit" {
            return Err(format!("restack: {sha}: {kind} is not a commit"));
        }
        let text = String::from_utf8_lossy(&bytes);
        match kitline_core::read_commit(&text) {
            Ok(Some(id)) => {
                let id = id.to_string();
                let editor =
                    line_editor(&text, &id).map_err(|err| format!("restack: {sha}: {err}"))?;
                ids.push(Change { id, editor });
            }
            Ok(None) if allow_unstamped => ids.push(Change {
                id: "-".to_string(),
                editor: None,
            }),
            Ok(None) => return Err(format!("restack: {sha} has no Kitline-Change")),
            Err(err) => return Err(format!("restack: {sha}: {err}")),
        }
    }
    Ok(ids)
}

fn line_editor(object: &str, id: &str) -> Result<Option<String>, String> {
    let Some((headers, message)) = object.split_once("\n\n") else {
        return Ok(None);
    };
    if !headers.lines().any(|line| line.starts_with("change-id ")) {
        return Ok(None);
    }
    if kitline_core::read(message)
        .map_err(|err| err.to_string())?
        .is_some()
    {
        return Ok(None);
    }
    let git = gitenv::git_program();
    let git = git.to_str().ok_or("the git program is not utf-8")?;
    // Without a final newline the new line would join the last paragraph.
    let end = if message.ends_with('\n') {
        ""
    } else {
        "echo >> \"$1\"; "
    };
    // Outside the repository, whose `trailer.*` settings can add other lines.
    Ok(Some(format!(
        "f() {{ {end}(unset GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR; cd / && \
         {} -c trailer.separators=: interpret-trailers --where end \
         --if-exists doNothing --if-missing add --trailer 'Kitline-Change: {id}') \
         < \"$1\" > \"$1.new\" && mv \"$1.new\" \"$1\"; }}; f",
        crate::emit::sh_quote(git)
    )))
}

fn replay_series(prep: &Prepared, session: &TempWt) -> Result<Outcome, String> {
    let mut rows = Vec::with_capacity(prep.commits.len());
    for (sha, change) in prep.commits.iter().zip(prep.changes.iter()) {
        match replay_one(session, sha, change) {
            Ok(new_sha) => {
                rows.push(Row {
                    change: change.id.clone(),
                    old: sha.clone(),
                    new_sha,
                    status: "replayed",
                });
            }
            Err(PickError::Conflict(paths)) => {
                rows.push(Row {
                    change: change.id.clone(),
                    old: sha.clone(),
                    new_sha: "-".to_string(),
                    status: "conflict",
                });
                classify_rows(&prep.repo, &mut rows)?;
                return Ok(Outcome::Conflict {
                    rows,
                    change: change.id.clone(),
                    old: sha.clone(),
                    paths,
                });
            }
            Err(PickError::Failed(detail)) => {
                classify_rows(&prep.repo, &mut rows)?;
                return Ok(Outcome::Failed {
                    rows,
                    message: format!("restack: replay {sha}: {detail}"),
                });
            }
        }
    }
    classify_rows(&prep.repo, &mut rows)?;
    let tip = rows
        .last()
        .map(|row| row.new_sha.clone())
        .ok_or_else(|| "restack: empty range".to_string())?;
    Ok(Outcome::Done { rows, tip })
}

fn replay_one(session: &TempWt, sha: &str, change: &Change) -> Result<String, PickError> {
    let mut args = Vec::new();
    let editor = change
        .editor
        .as_ref()
        .map(|editor| format!("core.editor={editor}"));
    if let Some(editor) = &editor {
        // With an editor git would add its own comments and strip `#` lines.
        for config in [editor, "commit.cleanup=verbatim", "commit.status=false"] {
            args.extend(["-c", config]);
        }
    }
    args.push("cherry-pick");
    if editor.is_some() {
        args.push("--edit");
    }
    args.extend([
        "--allow-empty",
        "--keep-redundant-commits",
        "--end-of-options",
        sha,
    ]);
    let out = git_replay(
        &session.wt,
        &session.hooks,
        session.committer.as_ref(),
        &args,
    );
    if out.status == 0 {
        let new = head_of(&session.wt).map_err(PickError::Failed)?;
        if !hooks_are_off() || change.editor.is_some() {
            check_kept(&session.repo, sha, &new, &change.id).map_err(PickError::Failed)?;
        }
        return Ok(new);
    }
    let paths = unmerged(&session.wt);
    if paths.is_empty() {
        Err(PickError::Failed(first_line(&out.stderr, &out.stdout)))
    } else {
        Err(PickError::Conflict(paths))
    }
}

/// A hook can rewrite the message, or the whole commit from `post-commit`.
fn check_kept(repo: &Path, old: &str, new: &str, change: &str) -> Result<(), String> {
    if change != "-" {
        let now = load_changes(repo, &[new.to_string()], true)?.remove(0).id;
        if now != change {
            let who = if hooks_are_off() {
                "the replay"
            } else {
                "a hook"
            };
            return Err(if now == "-" {
                format!("{who} removed Kitline-Change {change}")
            } else {
                format!("{who} changed Kitline-Change {change} to {now}")
            });
        }
    }
    let (was, now) = (author_of(repo, old)?, author_of(repo, new)?);
    if was != now {
        return Err(format!("a hook changed the author {was} to {now}"));
    }
    Ok(())
}

fn author_of(repo: &Path, sha: &str) -> Result<String, String> {
    let out = gitutil::git(
        repo,
        &[
            "log",
            "-1",
            "--encoding=UTF-8",
            "--date=raw",
            "--format=%an <%ae> %ad",
            "--end-of-options",
            sha,
        ],
    );
    if out.status != 0 {
        return Err(first_line(&out.stderr, &out.stdout));
    }
    Ok(out.stdout.trim_end_matches('\n').to_string())
}

fn classify_rows(repo: &Path, rows: &mut [Row]) -> Result<(), String> {
    let mut shas = Vec::new();
    for row in rows.iter() {
        if row.new_sha == "-" {
            continue;
        }
        shas.push(row.old.clone());
        shas.push(row.new_sha.clone());
    }
    if shas.is_empty() {
        return Ok(());
    }
    let patches = crate::stamp::stable_patch_ids(repo, &shas)?;
    for row in rows.iter_mut() {
        if row.new_sha == "-" {
            continue;
        }
        row.status = patch_status(&patches, &row.old, &row.new_sha);
    }
    Ok(())
}

fn patch_status(
    patches: &HashMap<String, crate::stamp::StablePatch>,
    old: &str,
    new: &str,
) -> &'static str {
    use crate::stamp::StablePatch;
    match (patches.get(old), patches.get(new)) {
        (Some(StablePatch::Id(left)), Some(StablePatch::Id(right))) if left == right => "unchanged",
        (Some(StablePatch::Empty), Some(StablePatch::Empty)) => "unchanged",
        (_, Some(StablePatch::Empty)) => "empty",
        _ => "replayed",
    }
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

fn finish(prep: &Prepared, session: &TempWt, outcome: Outcome) -> Result<i32, String> {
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
                move_ref(session, name, &tip, old)?;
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

fn move_ref(session: &TempWt, name: &str, new: &str, old: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with('-') {
        return Err(format!("restack: bad ref: {name}"));
    }
    let out = git_replay(
        &session.repo,
        &session.hooks,
        session.committer.as_ref(),
        &["update-ref", name, new, old],
    );
    if out.status == 0 {
        return Ok(());
    }
    if ref_moved(&session.repo, name, old) {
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
fn keep_identity(cmd: &mut Command) {
    for key in IDENTITY {
        if let Some(value) = std::env::var_os(key) {
            if !value.is_empty() {
                cmd.env(key, value);
            }
        }
    }
}

fn caller_set(key: &str) -> bool {
    std::env::var_os(key).is_some_and(|value| !value.is_empty())
}

fn identity_named(name: &str) -> Option<&'static str> {
    IDENTITY.iter().copied().find(|key| *key == name)
}

fn apply_operator_committer(cmd: &mut Command, who: Option<&Committer>) {
    let Some(who) = who else {
        return;
    };
    if let Some(key) = identity_named("GIT_COMMITTER_NAME") {
        if !caller_set(key) {
            cmd.env(key, &who.name);
        }
    }
    if let Some(key) = identity_named("GIT_COMMITTER_EMAIL") {
        if !caller_set(key) {
            cmd.env(key, &who.email);
        }
    }
}

/// The operator committer, read once with the repository's real git config.
///
/// `git var GIT_COMMITTER_IDENT` is one shot and follows git's own identity
/// rules, including the repository config. Inherited `GIT_*` values are
/// removed first so `GIT_DIR` cannot point the read elsewhere. The time on
/// that line is not reused.
fn read_operator_committer(repo: &Path) -> Option<Committer> {
    let mut cmd = Command::new(kitline_core::gitenv::git_program());
    strip_inherited_git(&mut cmd);
    cmd.current_dir(repo)
        .args(["var", "GIT_COMMITTER_IDENT"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().ok()?;
    let out = kitline_core::wait_output_with_timeout(
        child,
        None,
        kitline_core::git_timeout(),
        "identity",
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_committer_ident(&String::from_utf8(out.stdout).ok()?)
}

fn strip_inherited_git(cmd: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|name| name.starts_with("GIT_")) {
            cmd.env_remove(key);
        }
    }
}

/// Drop ends with `trim_matches` where the code point is `<= ' '`.
fn trim_ident_ends(text: &str) -> &str {
    text.trim_matches(|c: char| c <= ' ')
}

fn parse_committer_ident(raw: &str) -> Option<Committer> {
    let raw = trim_ident_ends(raw);
    let (body, zone) = raw.rsplit_once(' ')?;
    if !zone_offset(zone) {
        return None;
    }
    let (body, seconds) = body.rsplit_once(' ')?;
    if seconds.is_empty() || !seconds.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let open = body.rfind('<')?;
    if open == 0 || !body.ends_with('>') {
        return None;
    }
    let name = trim_ident_ends(&body[..open]);
    let email = &body[open + 1..body.len() - 1];
    if email.is_empty() || email_rejected(email) {
        return None;
    }
    Some(Committer {
        name: name.to_string(),
        email: email.to_string(),
    })
}

fn zone_offset(zone: &str) -> bool {
    let bytes = zone.as_bytes();
    bytes.len() == 5
        && (bytes[0] == b'+' || bytes[0] == b'-')
        && bytes[1..].iter().all(|byte| byte.is_ascii_digit())
}

/// `\n` and `>` are rejected because git strips those bytes before it prints
/// the ident line, so a printed line does not contain them.
/// A space, a tab, and `\r` are kept.
/// A `<` cannot appear here: the slice starts after the last `<`.
fn email_rejected(email: &str) -> bool {
    email.bytes().any(|byte| byte == b'\n' || byte == b'>')
}

/// In operator mode the hooks path stays as it is: a guard in front of git
/// cannot tell an empty directory from a caller that switches its hooks off.
fn hooks_are_off() -> bool {
    gitenv::mode() == Mode::Hermetic
}

/// Whether git takes the empty hooks directory. `git version` reads no
/// repository and runs no hook, so only a guard in front of git can refuse it.
fn guard_refuses(dir: &Path, hooks: &Path) -> bool {
    hooks_are_off()
        && git_replay(dir, hooks, None, &["version"]).status != 0
        && gitutil::git(dir, &["version"]).status == 0
}

/// Hermetic replay git calls share one empty hooks directory so no hook runs.
/// `move_ref` uses this helper, so the `--update-ref` move skips hooks too.
fn git_replay(
    dir: &Path,
    hooks: &Path,
    committer: Option<&Committer>,
    args: &[&str],
) -> gitutil::GitOut {
    let mut cmd = gitutil::git_cmd(dir);
    keep_identity(&mut cmd);
    apply_operator_committer(&mut cmd, committer);
    if hooks_are_off() {
        match hooks_config(hooks) {
            Ok(hook) => cmd.arg("-c").arg(hook),
            Err(err) => return git_failed(err),
        };
    }
    cmd.args(args);
    spawn_replay(cmd, replay_label(args))
}

fn hooks_config(hooks: &Path) -> Result<String, String> {
    Ok(format!("core.hooksPath={}", path_text(hooks)?))
}

fn replay_label<'a>(args: &'a [&'a str]) -> &'a str {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if *arg == "-c" {
            args.next();
        } else if !arg.starts_with('-') {
            return arg;
        }
    }
    "git"
}

fn git_failed(err: String) -> gitutil::GitOut {
    gitutil::GitOut {
        status: 1,
        stdout: String::new(),
        stderr: err,
    }
}

fn spawn_replay(mut cmd: Command, label: &str) -> gitutil::GitOut {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return git_failed(err.to_string()),
    };
    match kitline_core::wait_output_with_timeout(child, None, kitline_core::git_timeout(), label) {
        Ok(out) => gitutil::GitOut {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(err) => git_failed(err.to_string()),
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
    fn open(repo: &Path, onto: &str, committer: Option<Committer>) -> Result<Self, String> {
        let tmp = tempfile::Builder::new()
            .prefix("kitline-restack-")
            .tempdir()
            .map_err(|e| format!("restack: tempdir: {e}"))?;
        private_dir(tmp.path())?;
        let hooks = tmp.path().join(HOOKS_DIR);
        fs::create_dir(&hooks).map_err(|e| format!("restack: hooks: {e}"))?;
        let wt = tmp.path().join("wt");
        let spec = path_text(&wt)?;
        let added = git_replay(
            repo,
            &hooks,
            committer.as_ref(),
            &["worktree", "add", "--detach", "--", &spec, onto],
        );
        if added.status != 0 {
            cleanup_worktree(repo, &hooks, committer.as_ref(), &spec);
            let mut message = format!(
                "restack: worktree: {}",
                first_line(&added.stderr, &added.stdout)
            );
            if guard_refuses(repo, &hooks) {
                message.push_str(&format!(
                    "\nrestack: git refuses another core.hooksPath here. Set {}=operator to replay with the hooks that are in effect.",
                    gitenv::MODE_ENV
                ));
            }
            return Err(message);
        }
        Ok(Self {
            repo: repo.to_path_buf(),
            wt,
            hooks,
            committer,
            tmp,
        })
    }
}

impl Drop for TempWt {
    fn drop(&mut self) {
        retire(&self.repo, &self.wt, &self.hooks, self.committer.as_ref());
        // Keep the temporary directory alive until the worktree registration is gone.
        let _hold = &self.tmp;
    }
}

fn cleanup_worktree(repo: &Path, hooks: &Path, committer: Option<&Committer>, spec: &str) {
    let _ = git_replay(
        repo,
        hooks,
        committer,
        &["worktree", "remove", "--force", "--", spec],
    );
    let _ = git_replay(repo, hooks, committer, &["worktree", "prune"]);
}

fn retire(repo: &Path, wt: &Path, hooks: &Path, committer: Option<&Committer>) {
    if wt.exists() {
        abort_pick(wt, hooks, committer);
        if let Some(spec) = wt.to_str() {
            let removed = git_replay(
                repo,
                hooks,
                committer,
                &["worktree", "remove", "--force", "--", spec],
            );
            if removed.status != 0 {
                if let Some(parent) = wt.parent() {
                    let _ = fs::rename(wt, parent.join("left"));
                }
            }
        }
    }
    let _ = git_replay(repo, hooks, committer, &["worktree", "prune"]);
}

fn abort_pick(wt: &Path, hooks: &Path, committer: Option<&Committer>) {
    let head = git_replay(
        wt,
        hooks,
        committer,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            "CHERRY_PICK_HEAD",
        ],
    );
    if head.status == 0 {
        let _ = git_replay(wt, hooks, committer, &["cherry-pick", "--abort"]);
    }
}

#[cfg(test)]
mod rev_list_tests {
    use super::parse_rev_list_parents;

    #[test]
    fn parents_distinguish_roots_commits_and_merges() {
        let sha = "a".repeat(40);
        let parent = "b".repeat(40);
        let other = "c".repeat(40);
        assert_eq!(parse_rev_list_parents(&sha).unwrap(), (sha.clone(), 0));
        assert_eq!(
            parse_rev_list_parents(&format!("{sha} {parent}")).unwrap(),
            (sha.clone(), 1)
        );
        assert_eq!(
            parse_rev_list_parents(&format!("{sha} {parent} {other}")).unwrap(),
            (sha, 2)
        );
        assert!(parse_rev_list_parents("not-a-commit").is_err());
        assert!(parse_rev_list_parents(&format!("{} side", "d".repeat(40))).is_err());
    }
}

#[cfg(test)]
mod ident_tests {
    use super::parse_committer_ident;

    #[test]
    fn ident_line_keeps_spaced_name_and_email() {
        let parsed =
            parse_committer_ident("Global Operator <operator@example.invalid> 1797627300 -0600\n")
                .expect("ident");
        assert_eq!(parsed.name, "Global Operator");
        assert_eq!(parsed.email, "operator@example.invalid");
    }

    #[test]
    fn ident_line_rejects_incomplete_text() {
        assert!(parse_committer_ident("Global Operator 1797627300 -0600").is_none());
        assert!(parse_committer_ident("").is_none());
        assert!(parse_committer_ident("<ops@example.invalid> 1 +0000").is_none());
        assert!(parse_committer_ident("Op <> 1 +0000").is_none());
    }

    #[test]
    fn ident_line_keeps_space_in_email() {
        let parsed = parse_committer_ident("Op <a b@example.invalid> 1 +0000").expect("space");
        assert_eq!(parsed.name, "Op");
        assert_eq!(parsed.email, "a b@example.invalid");
    }

    #[test]
    fn ident_line_keeps_tab_in_email() {
        let parsed = parse_committer_ident("Op <a\tb@example.invalid> 1 +0000").expect("tab");
        assert_eq!(parsed.name, "Op");
        assert_eq!(parsed.email, "a\tb@example.invalid");
    }

    #[test]
    fn ident_line_rejects_gt_in_email() {
        assert!(parse_committer_ident("Name <a>b@example.invalid> 1 +0000").is_none());
    }

    #[test]
    fn ident_line_rejects_blank_name() {
        assert!(parse_committer_ident(" <ops@example.invalid> 1 +0000").is_none());
    }

    #[test]
    fn ident_line_rejects_break_in_email() {
        assert!(parse_committer_ident("Op <a\nb@example.invalid> 1 +0000").is_none());
    }

    #[test]
    fn ident_line_keeps_carriage_return_in_email() {
        let parsed = parse_committer_ident("Op <a\rb@example.invalid> 1 +0000").expect("cr");
        assert_eq!(parsed.name, "Op");
        assert_eq!(parsed.email, "a\rb@example.invalid");
    }

    #[test]
    fn ident_line_keeps_no_break_space_before_name() {
        let parsed = parse_committer_ident("\u{a0}Op <ops@example.invalid> 1 +0000").expect("lead");
        assert_eq!(parsed.name, "\u{a0}Op");
        assert_eq!(parsed.email, "ops@example.invalid");
    }

    #[test]
    fn ident_line_keeps_no_break_space_after_name() {
        let parsed =
            parse_committer_ident("Op\u{a0} <ops@example.invalid> 1 +0000").expect("trail");
        assert_eq!(parsed.name, "Op\u{a0}");
        assert_eq!(parsed.email, "ops@example.invalid");
    }

    #[test]
    fn ident_line_keeps_wide_space_on_name_ends() {
        let parsed = parse_committer_ident("\u{2003}Op\u{3000} <ops@example.invalid> 1 +0000")
            .expect("wide");
        assert_eq!(parsed.name, "\u{2003}Op\u{3000}");
        let separator =
            parse_committer_ident("\u{2028}Op <ops@example.invalid> 1 +0000").expect("sep");
        assert_eq!(separator.name, "\u{2028}Op");
    }

    #[test]
    fn ident_line_keeps_name_that_is_only_no_break_space() {
        let parsed = parse_committer_ident("\u{a0} <ops@example.invalid> 1 +0000").expect("only");
        assert_eq!(parsed.name, "\u{a0}");
        assert_eq!(parsed.email, "ops@example.invalid");
    }

    #[test]
    fn ident_line_trims_ascii_ends() {
        let spaced =
            parse_committer_ident("  Op  <ops@example.invalid> 1 +0000\r\n").expect("spaces");
        assert_eq!(spaced.name, "Op");
        assert_eq!(spaced.email, "ops@example.invalid");
        let tabbed = parse_committer_ident("\tOp\t <ops@example.invalid> 1 +0000").expect("tabs");
        assert_eq!(tabbed.name, "Op");
        assert_eq!(tabbed.email, "ops@example.invalid");
        let vertical =
            parse_committer_ident("\u{0b}Op\u{0b} <ops@example.invalid> 1 +0000").expect("vt");
        assert_eq!(vertical.name, "Op");
    }
}
