//! Stamp a message with `Kitline-Change`, or read one back from a commit.

use clap::Parser;
use kitline_core::wire::{
    encode_stamp_result, encode_track_result, WireStampResult, WireTrackResult, WireTrackSource,
};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

fn stable_patch_id(repo: &Path, sha: &str) -> Result<Option<String>, String> {
    let diff = crate::gitutil::git_raw(
        repo,
        &[
            OsStr::new("diff-tree"),
            OsStr::new("-p"),
            OsStr::new("--root"),
            OsStr::new("--binary"),
            OsStr::new("--no-textconv"),
            OsStr::new("--no-ext-diff"),
            OsStr::new("--no-color"),
            OsStr::new("--end-of-options"),
            OsStr::new(sha),
        ],
    );
    if diff.status != 0 {
        return Err(String::from_utf8_lossy(&diff.stderr).trim().to_string());
    }
    if diff.stdout.is_empty() {
        return Ok(None);
    }
    let mut cmd = Command::new("git");
    kitline_core::gitenv::configure(&mut cmd);
    cmd.arg("--no-pager")
        .args(["patch-id", "--stable"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("patch-id: {e}"))?;
    {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "patch-id: stdin unavailable".to_string())?;
        stdin
            .write_all(&diff.stdout)
            .map_err(|e| format!("patch-id: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("patch-id: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let Some(hex) = text.split_whitespace().next() else {
        return Ok(None);
    };
    if hex.len() == 40 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(Some(hex.to_ascii_lowercase()))
    } else {
        Ok(None)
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
