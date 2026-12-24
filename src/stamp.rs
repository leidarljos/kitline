//! Stamp a message with `Kitline-Change`, or read one back from a commit.

use clap::Parser;
use kitline_core::wire::{
    encode_stamp_result, encode_track_result, WireStampResult, WireTrackResult, WireTrackSource,
};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[derive(Parser)]
#[command(
    name = "kitline stamp",
    about = "Print a message carrying Kitline-Change"
)]
struct StampCli {
    /// Message text. Otherwise the message is read from -F or stdin.
    #[arg(short, long)]
    message: Option<String>,
    /// Read the message from a file.
    #[arg(short = 'F', long)]
    file: Option<PathBuf>,
    /// Reuse an explicit ChangeId instead of minting a new one (or set KITLINE_CHANGE_ID).
    #[arg(long, conflicts_with = "from")]
    change_id: Option<String>,
    /// Carry the Kitline-Change from an existing commit (e.g. HEAD or ORIG_HEAD).
    #[arg(long, conflicts_with = "change_id")]
    from: Option<String>,
    /// Repository used with --from. Defaults to the current directory.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Emit the stamped result as a Cap'n Proto StampResult message on stdout.
    #[arg(long)]
    capnp: bool,
}

#[derive(Parser)]
#[command(name = "kitline track", about = "Print the Kitline-Change on a commit")]
struct TrackCli {
    /// Commit to read. Defaults to HEAD.
    rev: Option<String>,
    /// Repository. Defaults to the current directory.
    #[arg(long)]
    repo: Option<PathBuf>,
    /// Fail with exit 1 if the commit carries no Kitline-Change header or trailer.
    #[arg(long)]
    strict: bool,
    /// Emit the tracked identity as a Cap'n Proto TrackResult message on stdout.
    #[arg(long)]
    capnp: bool,
}

pub fn run_stamp() -> i32 {
    let mut argv = vec!["kitline stamp".to_string()];
    match utf8_args(2) {
        Ok(rest) => argv.extend(rest),
        Err(err) => {
            eprintln!("stamp: {err}");
            return 1;
        }
    }
    let cli = StampCli::parse_from(argv);
    match stamped(&cli) {
        Ok(res) => {
            if cli.capnp {
                let bytes = encode_stamp_result(&res);
                if let Err(err) = io::stdout().lock().write_all(&bytes) {
                    eprintln!("stamp: stdout: {err}");
                    return 1;
                }
            } else {
                print!("{}", res.message);
            }
            0
        }
        Err(err) => {
            eprintln!("stamp: {err}");
            if err.contains("pass one") {
                2
            } else {
                1
            }
        }
    }
}

pub fn run_track() -> i32 {
    let mut argv = vec!["kitline track".to_string()];
    match utf8_args(2) {
        Ok(rest) => argv.extend(rest),
        Err(err) => {
            eprintln!("track: {err}");
            return 1;
        }
    }
    let cli = TrackCli::parse_from(argv);
    let repo = cli.repo.unwrap_or_else(|| PathBuf::from("."));
    let rev = cli.rev.unwrap_or_else(|| "HEAD".to_string());
    let commit_sha = match crate::gitutil::rev(&repo, &format!("{rev}^{{commit}}")) {
        Some(sha) => sha,
        None => {
            let out = crate::gitutil::git(&repo, &["cat-file", "commit", "--end-of-options", &rev]);
            eprintln!("track: {}", out.stderr.trim());
            return 1;
        }
    };
    let out = crate::gitutil::git(
        &repo,
        &["cat-file", "commit", "--end-of-options", &commit_sha],
    );
    if out.status != 0 {
        eprintln!("track: {}", out.stderr.trim());
        return 1;
    }
    match kitline_core::read_commit(&out.stdout) {
        Ok(Some(id)) => {
            let res = WireTrackResult {
                rev,
                commit_sha,
                id: id.to_string(),
                source: WireTrackSource::ChangeId,
                found: true,
            };
            emit_track(&res, cli.capnp)
        }
        Ok(None) => {
            if cli.strict {
                eprintln!("track: no Kitline-Change");
                return 1;
            }
            fallback_patch_id(&repo, rev, commit_sha, cli.capnp)
        }
        Err(kitline_core::Error::Trailer(reason)) if !cli.strict => {
            eprintln!("track: warning: ignoring invalid Kitline-Change on {commit_sha}: {reason}");
            fallback_patch_id(&repo, rev, commit_sha, cli.capnp)
        }
        Err(err) => {
            eprintln!("track: {err}");
            1
        }
    }
}

fn fallback_patch_id(repo: &Path, rev: String, commit_sha: String, capnp: bool) -> i32 {
    match stable_patch_id(repo, &commit_sha) {
        Ok(Some(hex)) => {
            let res = WireTrackResult {
                rev,
                commit_sha,
                id: format!("patch-id:{hex}"),
                source: WireTrackSource::PatchId,
                found: true,
            };
            emit_track(&res, capnp)
        }
        Ok(None) => {
            eprintln!("track: warning: no Kitline-Change and no patch-id for {rev}");
            if capnp {
                let res = WireTrackResult {
                    rev,
                    commit_sha,
                    id: String::new(),
                    source: WireTrackSource::None,
                    found: false,
                };
                emit_track(&res, true)
            } else {
                0
            }
        }
        Err(err) => {
            eprintln!("track: {err}");
            1
        }
    }
}

fn emit_track(res: &WireTrackResult, as_capnp: bool) -> i32 {
    if as_capnp {
        let bytes = encode_track_result(res);
        if let Err(err) = io::stdout().lock().write_all(&bytes) {
            eprintln!("track: stdout: {err}");
            return 1;
        }
    } else if res.found {
        println!("{}", res.id);
    }
    0
}

/// Patch identity of one commit. `None` means the diff against its parent
/// (or the empty tree, for a root) is empty.
pub(crate) fn stable_patch_id(repo: &Path, sha: &str) -> Result<Option<String>, String> {
    let map = stable_patch_ids(repo, &[sha.to_string()])?;
    Ok(match map.get(sha) {
        Some(StablePatch::Id(id)) => Some(id.clone()),
        _ => None,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StablePatch {
    Empty,
    Id(String),
}

/// Patch ids for many commits in one `diff-tree | patch-id` pipeline.
///
/// The diff is pinned to a recursive unified diff of three context lines,
/// the myers algorithm, and no rename detection. Local `diff.context`,
/// `diff.algorithm`, and `diff.renames` then cannot change the id, and a
/// replay of a rename stays the same id when the surrounding tree changes
/// the rename score. A commit with an empty diff is [`StablePatch::Empty`].
pub(crate) fn stable_patch_ids(
    repo: &Path,
    shas: &[String],
) -> Result<HashMap<String, StablePatch>, String> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    for sha in shas {
        if sha.contains('\n') || sha.contains('\r') {
            return Err(format!("patch-id: bad commit {sha}"));
        }
    }
    let mut diff_cmd = kitline_core::gitenv::command();
    diff_cmd
        .arg("--no-pager")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "diff.algorithm=myers",
            "-c",
            "diff.context=3",
            "-c",
            "diff.renames=false",
            "-c",
            "core.quotePath=true",
            "diff-tree",
            "--stdin",
            "-r",
            "-p",
            "-U3",
            "--root",
            "--no-renames",
            "--diff-algorithm=myers",
            "--full-index",
            "--binary",
            "--no-textconv",
            "--no-ext-diff",
            "--no-color",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    kitline_core::set_process_group(&mut diff_cmd);
    let mut diff = diff_cmd.spawn().map_err(|e| format!("patch-id: {e}"))?;
    let pipe = diff
        .stdout
        .take()
        .ok_or("patch-id: diff stdout was not piped")?;
    let mut pid_cmd = kitline_core::gitenv::command();
    pid_cmd
        .arg("--no-pager")
        .args(["patch-id", "--stable"])
        .stdin(Stdio::from(pipe))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    kitline_core::set_process_group(&mut pid_cmd);
    let pid = match pid_cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = diff.kill();
            let _ = diff.wait();
            return Err(format!("patch-id: {err}"));
        }
    };
    let mut input = Vec::with_capacity(shas.len() * 41);
    for sha in shas {
        input.extend_from_slice(sha.as_bytes());
        input.push(b'\n');
    }
    let piped = kitline_core::wait_pipeline_with_timeout(
        diff,
        pid,
        Some(&input),
        kitline_core::git_timeout(),
        "diff-tree | patch-id",
    )
    .map_err(|e| format!("patch-id: {e}"))?;
    if !piped.left.status.success() {
        return Err(format!(
            "patch-id: {}",
            String::from_utf8_lossy(&piped.left.stderr).trim()
        ));
    }
    if !piped.right.status.success() {
        return Err(format!(
            "patch-id: {}",
            String::from_utf8_lossy(&piped.right.stderr).trim()
        ));
    }
    if let Some(err) = piped.stdin_err {
        return Err(format!("patch-id: stdin: {err}"));
    }
    let mut found: HashMap<String, StablePatch> = HashMap::new();
    for line in String::from_utf8_lossy(&piped.right.stdout).lines() {
        let mut parts = line.split_whitespace();
        let (Some(id), Some(commit)) = (parts.next(), parts.next()) else {
            continue;
        };
        if is_patch_hex(id) && is_object_hex(commit) {
            found.insert(commit.to_string(), StablePatch::Id(id.to_ascii_lowercase()));
        }
    }
    let mut out = HashMap::with_capacity(shas.len());
    for sha in shas {
        let patch = found.get(sha).cloned().unwrap_or(StablePatch::Empty);
        out.insert(sha.clone(), patch);
    }
    Ok(out)
}

fn is_patch_hex(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_object_hex(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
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

fn stamped(cli: &StampCli) -> Result<WireStampResult, String> {
    let message = match (&cli.message, &cli.file) {
        (Some(_), Some(_)) => return Err("pass one of -m and -F".into()),
        (Some(text), None) => text.clone(),
        (None, Some(path)) => {
            fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?
        }
        (None, None) => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("stdin: {e}"))?;
            buf
        }
    };

    if let Some(from_rev) = &cli.from {
        let repo = cli.repo.clone().unwrap_or_else(|| PathBuf::from("."));
        let out = crate::gitutil::git(&repo, &["cat-file", "commit", "--end-of-options", from_rev]);
        if out.status != 0 {
            return Err(out.stderr.trim().to_string());
        }
        let had_existing = kitline_core::read(&message)
            .map_err(|e| e.to_string())?
            .is_some();
        let carried = kitline_core::carry(&out.stdout, &message).map_err(|e| e.to_string())?;
        let id = kitline_core::read_commit(&out.stdout)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "commit being replaced has no Kitline-Change".to_string())?;
        return Ok(WireStampResult {
            id: id.to_string(),
            message: carried,
            added: !had_existing,
        });
    }

    let explicit_id = match &cli.change_id {
        Some(raw) => Some(raw.clone()),
        None => std::env::var("KITLINE_CHANGE_ID")
            .ok()
            .filter(|v| !v.trim().is_empty()),
    };

    if let Some(raw_id) = explicit_id {
        let want = kitline_core::ChangeId::parse(&raw_id).map_err(|e| e.to_string())?;
        if let Some(existing) = kitline_core::read(&message).map_err(|e| e.to_string())? {
            if existing != want {
                return Err(format!(
                    "change id mismatch: --change-id is {want}, message has {existing}"
                ));
            }
            return Ok(WireStampResult {
                id: existing.to_string(),
                message,
                added: false,
            });
        }
        let stamped = kitline_core::stamp(&message, &want).map_err(|e| e.to_string())?;
        return Ok(WireStampResult {
            id: stamped.id.to_string(),
            message: stamped.message,
            added: stamped.added,
        });
    }

    let id = kitline_core::mint();
    let stamped = kitline_core::stamp(&message, &id).map_err(|e| e.to_string())?;
    Ok(WireStampResult {
        id: stamped.id.to_string(),
        message: stamped.message,
        added: stamped.added,
    })
}
