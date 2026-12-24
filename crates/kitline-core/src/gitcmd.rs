use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Environment variable configuring the git subprocess timeout in seconds.
pub const GIT_TIMEOUT_ENV: &str = "KITLINE_GIT_TIMEOUT_SECS";
/// Default timeout for a single git subprocess or pipeline.
pub const DEFAULT_GIT_TIMEOUT_SECS: u64 = 120;
const MAX_GIT_TIMEOUT_SECS: u64 = 24 * 60 * 60;
const WAIT_BACKOFF_MS: &[u64] = &[1, 2, 4, 8, 20];

#[derive(Debug)]
pub struct TimedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug)]
pub struct PipelineOutput {
    pub left: TimedOutput,
    pub right: TimedOutput,
    pub stdin_err: Option<std::io::Error>,
}

pub fn git_timeout() -> Duration {
    match std::env::var(GIT_TIMEOUT_ENV) {
        Ok(val) => match val.trim().parse::<u64>() {
            Ok(secs) if secs > 0 => Duration::from_secs(secs),
            _ => Duration::from_secs(DEFAULT_GIT_TIMEOUT_SECS),
        },
        Err(_) => Duration::from_secs(DEFAULT_GIT_TIMEOUT_SECS),
    }
}

fn spawn_drain<'scope, 'env, R: Read + Send + 'static>(
    scope: &'scope std::thread::Scope<'scope, 'env>,
    pipe: Option<R>,
) -> Option<std::thread::ScopedJoinHandle<'scope, std::io::Result<Vec<u8>>>> {
    pipe.map(|mut p| {
        scope.spawn(move || {
            let mut buf = Vec::new();
            p.read_to_end(&mut buf)?;
            Ok(buf)
        })
    })
}

fn join_drain(
    handle: Option<std::thread::ScopedJoinHandle<'_, std::io::Result<Vec<u8>>>>,
) -> std::io::Result<Vec<u8>> {
    match handle {
        Some(h) => h
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("pipe reader thread panicked"))),
        None => Ok(Vec::new()),
    }
}

fn join_feeder(
    handle: Option<std::thread::ScopedJoinHandle<'_, std::io::Result<()>>>,
) -> Option<std::io::Error> {
    match handle {
        Some(h) => match h.join() {
            Ok(Ok(())) => None,
            Ok(Err(err)) => Some(err),
            Err(_) => Some(std::io::Error::other("stdin writer thread panicked")),
        },
        None => None,
    }
}

/// Put a child process into its own process group on Unix so a timeout
/// can terminate the entire spawned tree (shells + grandchildren).
pub fn set_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        CommandExt::process_group(cmd, 0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    const SIGKILL: i32 = 9;
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return;
    };
    if pid <= 0 {
        return;
    }
    // SAFETY: `pid` is this child's id and fits in `i32`. The negative
    // value selects the process group from `set_process_group`.
    unsafe {
        kill(-pid, SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

fn deadline_after(timeout: Duration) -> Instant {
    Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(MAX_GIT_TIMEOUT_SECS))
}

fn poll_child_until(
    child: &mut Child,
    timeout: Duration,
    label: &str,
    kill_pgrp: bool,
    drained: impl Fn() -> bool,
) -> std::io::Result<ExitStatus> {
    let deadline = deadline_after(timeout);
    let mut step = 0usize;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if !kill_pgrp || drained() => return Ok(status),
            Ok(_) => {}
            Err(err) => {
                if kill_pgrp {
                    kill_process_group(child.id());
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            if kill_pgrp {
                kill_process_group(child.id());
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "git subprocess timed out after {}s ({label})",
                    timeout.as_secs()
                ),
            ));
        }
        let wait = Duration::from_millis(WAIT_BACKOFF_MS[step.min(WAIT_BACKOFF_MS.len() - 1)]);
        step = step.saturating_add(1);
        let remaining = deadline.saturating_duration_since(now);
        std::thread::sleep(wait.min(remaining));
    }
}

fn kill_and_reap(child: &mut Child, status: &mut Option<ExitStatus>) {
    // A pipe may still have a writer in the group after its leader exits.
    kill_process_group(child.id());
    if status.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn poll_pair_until(
    left: &mut Child,
    right: &mut Child,
    timeout: Duration,
    label: &str,
    drained: impl Fn() -> bool,
) -> std::io::Result<(ExitStatus, ExitStatus)> {
    let deadline = deadline_after(timeout);
    let mut step = 0usize;
    let mut left_status: Option<ExitStatus> = None;
    let mut right_status: Option<ExitStatus> = None;
    loop {
        if left_status.is_none() {
            match left.try_wait() {
                Ok(Some(s)) => left_status = Some(s),
                Ok(None) => {}
                Err(err) => {
                    kill_and_reap(right, &mut right_status);
                    kill_and_reap(left, &mut left_status);
                    return Err(err);
                }
            }
        }
        if right_status.is_none() {
            match right.try_wait() {
                Ok(Some(s)) => right_status = Some(s),
                Ok(None) => {}
                Err(err) => {
                    kill_and_reap(right, &mut right_status);
                    kill_and_reap(left, &mut left_status);
                    return Err(err);
                }
            }
        }
        if let (Some(ls), Some(rs)) = (left_status, right_status) {
            if drained() {
                return Ok((ls, rs));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            kill_and_reap(right, &mut right_status);
            kill_and_reap(left, &mut left_status);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "git pipeline timed out after {}s ({label})",
                    timeout.as_secs()
                ),
            ));
        }
        let wait = Duration::from_millis(WAIT_BACKOFF_MS[step.min(WAIT_BACKOFF_MS.len() - 1)]);
        step = step.saturating_add(1);
        let remaining = deadline.saturating_duration_since(now);
        std::thread::sleep(wait.min(remaining));
    }
}

fn finished<T>(thread: &Option<std::thread::ScopedJoinHandle<'_, T>>) -> bool {
    thread.as_ref().is_none_or(|handle| handle.is_finished())
}

fn wait_output_inner(
    mut child: Child,
    stdin: Option<&[u8]>,
    timeout: Duration,
    label: &str,
    kill_pgrp: bool,
) -> std::io::Result<TimedOutput> {
    let stdin_pipe = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let mut stdin_err: Option<std::io::Error> = None;
    let mut stdout_res: std::io::Result<Vec<u8>> = Ok(Vec::new());
    let mut stderr_res: std::io::Result<Vec<u8>> = Ok(Vec::new());

    let status_res = std::thread::scope(|scope| {
        let feeder = match (stdin, stdin_pipe) {
            (Some(bytes), Some(mut pipe)) => Some(scope.spawn(move || {
                let res = pipe.write_all(bytes);
                drop(pipe);
                res
            })),
            (_, pipe) => {
                drop(pipe);
                None
            }
        };
        let out_reader = spawn_drain(scope, stdout_pipe);
        let err_reader = spawn_drain(scope, stderr_pipe);

        let status = poll_child_until(&mut child, timeout, label, kill_pgrp, || {
            finished(&feeder) && finished(&out_reader) && finished(&err_reader)
        });

        stdin_err = join_feeder(feeder);
        stdout_res = join_drain(out_reader);
        stderr_res = join_drain(err_reader);
        status
    });

    let status = status_res?;
    let stdout = stdout_res?;
    let stderr = stderr_res?;
    if status.success() {
        if let Some(err) = stdin_err.filter(|e| e.kind() != std::io::ErrorKind::BrokenPipe) {
            return Err(err);
        }
    }
    Ok(TimedOutput {
        status,
        stdout,
        stderr,
    })
}

/// Wait for a spawned child with concurrent stdin feeding and stdout/stderr draining.
/// Kills and reaps the child if `timeout` elapses.
pub fn wait_output_with_timeout(
    child: Child,
    stdin: Option<&[u8]>,
    timeout: Duration,
    label: &str,
) -> std::io::Result<TimedOutput> {
    wait_output_inner(child, stdin, timeout, label, false)
}

/// Like [`wait_output_with_timeout`], but on timeout kills the child's
/// entire process group (`-pid`, `SIGKILL` on Unix) before draining pipes so
/// grandchildren inheriting stdout/stderr cannot hang the timeout.
/// Call ONLY on a `Child` spawned from a `Command` configured with
/// [`set_process_group`].
pub fn wait_pgrp_output_with_timeout(
    child: Child,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    label: &str,
) -> Result<TimedOutput> {
    wait_output_inner(child, stdin_bytes, timeout, label, true).map_err(|err| {
        let text = err.to_string();
        if err.kind() == std::io::ErrorKind::TimedOut {
            Error::Timeout(text)
        } else {
            Error::Git(text)
        }
    })
}

/// Wait for a two-child pipeline (`left | right`) with concurrent pipe draining and a shared timeout.
/// Call [`set_process_group`] on each command before spawning it. A timeout
/// then stops both process groups, including writers still holding pipes open.
pub fn wait_pipeline_with_timeout(
    mut left: Child,
    mut right: Child,
    left_stdin: Option<&[u8]>,
    timeout: Duration,
    label: &str,
) -> std::io::Result<PipelineOutput> {
    let left_in = left.stdin.take();
    let left_err_pipe = left.stderr.take();
    let right_out_pipe = right.stdout.take();
    let right_err_pipe = right.stderr.take();

    let mut stdin_err: Option<std::io::Error> = None;
    let mut left_err_res: std::io::Result<Vec<u8>> = Ok(Vec::new());
    let mut right_out_res: std::io::Result<Vec<u8>> = Ok(Vec::new());
    let mut right_err_res: std::io::Result<Vec<u8>> = Ok(Vec::new());

    let pair_res = std::thread::scope(|scope| {
        let feeder = match (left_stdin, left_in) {
            (Some(bytes), Some(mut pipe)) => Some(scope.spawn(move || {
                let res = pipe.write_all(bytes);
                drop(pipe);
                res
            })),
            (_, pipe) => {
                drop(pipe);
                None
            }
        };
        let l_err_reader = spawn_drain(scope, left_err_pipe);
        let r_out_reader = spawn_drain(scope, right_out_pipe);
        let r_err_reader = spawn_drain(scope, right_err_pipe);

        let pair = poll_pair_until(&mut left, &mut right, timeout, label, || {
            finished(&feeder)
                && finished(&l_err_reader)
                && finished(&r_out_reader)
                && finished(&r_err_reader)
        });

        stdin_err = join_feeder(feeder);
        left_err_res = join_drain(l_err_reader);
        right_out_res = join_drain(r_out_reader);
        right_err_res = join_drain(r_err_reader);
        pair
    });

    let (left_status, right_status) = pair_res?;
    Ok(PipelineOutput {
        left: TimedOutput {
            status: left_status,
            stdout: Vec::new(),
            stderr: left_err_res?,
        },
        right: TimedOutput {
            status: right_status,
            stdout: right_out_res?,
            stderr: right_err_res?,
        },
        stdin_err,
    })
}

pub fn git(repo: Option<&Path>, args: &[&str]) -> Result<Vec<u8>> {
    git_stdin(repo, args, None)
}

pub fn git_stdin(repo: Option<&Path>, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut cmd = crate::gitenv::command();
    cmd.arg("--no-pager");
    if let Some(repo) = repo {
        cmd.arg("-C").arg(repo);
    } else {
        // No repo was named. Stay off the cwd checkout so its trailer.*
        // config cannot run a command and replace the id.
        cmd.current_dir("/").env("GIT_CEILING_DIRECTORIES", "/");
    }
    cmd.args(args);
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    set_process_group(&mut cmd);
    let child = cmd.spawn().map_err(|e| Error::Git(e.to_string()))?;
    let label = args.first().copied().unwrap_or("git");
    let out = wait_pgrp_output_with_timeout(child, stdin, git_timeout(), label)?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(Error::Git(format!("{}: {}", args.join(" "), err.trim())));
    }
    Ok(out.stdout)
}

pub fn git_text(repo: Option<&Path>, args: &[&str]) -> Result<String> {
    let out = git(repo, args)?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

/// Object type name and raw payload returned by `git cat-file --batch`.
pub type BatchObject = (String, Vec<u8>);

/// Read many git objects in one `git cat-file --batch` subprocess.
/// Returns `Some((object_type, bytes))` for each existing object and `None`
/// for missing specs, in input order.
pub fn cat_file_batch(repo: &Path, specs: &[String]) -> Result<Vec<Option<BatchObject>>> {
    if specs.is_empty() {
        return Ok(Vec::new());
    }
    let mut input = Vec::with_capacity(specs.iter().map(|s| s.len() + 1).sum());
    for spec in specs {
        if spec.contains('\n') || spec.contains('\r') {
            return Err(Error::Git("cat-file spec contains newline".into()));
        }
        input.extend_from_slice(spec.as_bytes());
        input.push(b'\n');
    }
    let raw = git_stdin(Some(repo), &["cat-file", "--batch"], Some(&input))?;
    parse_batch(&raw, specs.len())
}

fn parse_batch(raw: &[u8], count: usize) -> Result<Vec<Option<BatchObject>>> {
    let mut out = Vec::with_capacity(count);
    let mut pos = 0usize;
    for _ in 0..count {
        let Some(rel_nl) = raw[pos..].iter().position(|&b| b == b'\n') else {
            return Err(Error::Git("truncated cat-file --batch header".into()));
        };
        let header = std::str::from_utf8(&raw[pos..pos + rel_nl])
            .map_err(|_| Error::Git("non-utf8 cat-file --batch header".into()))?;
        pos += rel_nl + 1;
        let parts: Vec<&str> = header.split(' ').collect();
        if parts.len() == 2 && parts[1] == "missing" {
            out.push(None);
            continue;
        }
        if parts.len() != 3 {
            return Err(Error::Git(format!(
                "unexpected cat-file --batch header: {header}"
            )));
        }
        let kind = parts[1].to_string();
        let size: usize = parts[2]
            .parse()
            .map_err(|_| Error::Git(format!("bad cat-file --batch size: {header}")))?;
        let Some(end) = pos.checked_add(size).and_then(|n| n.checked_add(1)) else {
            return Err(Error::Git(format!("bad cat-file --batch size: {header}")));
        };
        if end > raw.len() || raw[end - 1] != b'\n' {
            return Err(Error::Git("truncated cat-file --batch body".into()));
        }
        let body = raw[pos..end - 1].to_vec();
        pos = end;
        out.push(Some((kind, body)));
    }
    Ok(out)
}

pub struct TempDir {
    inner: tempfile::TempDir,
}

impl TempDir {
    pub fn new() -> Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("kitline-kit-").rand_bytes(12);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let inner = builder.tempdir().map_err(|e| Error::Git(e.to_string()))?;
        Ok(Self { inner })
    }

    pub fn path(&self) -> &Path {
        self.inner.path()
    }
}

/// Repository that shares `source`'s objects and checks nothing out.
///
/// The worktree is empty, `info/attributes` is absent, and config is not
/// copied. The object format is the source's, so a tip still loads when
/// `git init` would have picked a different default hash. Lookup follows
/// the source object directory, including its own alternates, so a bare
/// caller, a linked worktree, and a ref outside `refs/heads` still resolve.
pub struct SharedRepo {
    _tmp: TempDir,
    path: PathBuf,
}

impl SharedRepo {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

pub fn shared_repo(source: &Path) -> Result<SharedRepo> {
    let format = object_format(source)?;
    let tmp = TempDir::new()?;
    let path = tmp.path().join("repo");
    init_repository(&path, format)?;
    let objects = object_dir(source)?;
    if objects.as_bytes().contains(&b'\n') || objects.as_bytes().contains(&b'\r') {
        return Err(Error::Git("object path contains a newline".into()));
    }
    let alt = path.join(".git/objects/info/alternates");
    if let Some(parent) = alt.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::Git(e.to_string()))?;
    }
    let mut body = objects.into_bytes();
    body.push(b'\n');
    std::fs::write(&alt, body).map_err(|e| Error::Git(e.to_string()))?;
    Ok(SharedRepo { _tmp: tmp, path })
}

/// `sha1` or `sha256` for `repo`.
///
/// Missing `extensions.objectFormat` means SHA-1. Git that only stores
/// SHA-1 records the repository the same way.
fn object_format(repo: &Path) -> Result<&'static str> {
    let text = git_text(
        Some(repo),
        &[
            "config",
            "--default",
            "sha1",
            "--get",
            "extensions.objectFormat",
        ],
    )?;
    let text = text.to_ascii_lowercase();
    match text.as_str() {
        "sha1" => Ok("sha1"),
        "sha256" => Ok("sha256"),
        other => Err(Error::Git(format!("unsupported object format {other}"))),
    }
}

/// Create `path` with the source hash `format`.
///
/// `git init` otherwise uses the default hash. `read-tree` then rejects
/// a SHA-256 tip, so that hash is passed as `--object-format`. A SHA-1
/// repository uses a plain init when the result is already SHA-1, because
/// Git that only supports SHA-1 rejects `--object-format`. A plain
/// repository that is not SHA-1 is deleted first. Init does not change
/// the hash of a repository that already exists.
fn init_repository(path: &Path, format: &str) -> Result<()> {
    let dest = path
        .to_str()
        .ok_or_else(|| Error::Git("repo path is not utf-8".into()))?;
    if format == "sha1" {
        git(None, &["init", "--quiet", "-b", "main", dest])?;
        if object_format(path)? == "sha1" {
            return Ok(());
        }
        std::fs::remove_dir_all(path).map_err(|e| Error::Git(e.to_string()))?;
    }
    let flag = format!("--object-format={format}");
    git(None, &["init", "--quiet", &flag, "-b", "main", dest])?;
    let got = object_format(path)?;
    if got != format {
        return Err(Error::Git(format!(
            "scratch repository is {got}, source is {format}"
        )));
    }
    Ok(())
}

fn object_dir(repo: &Path) -> Result<String> {
    let out = git(
        Some(repo),
        &[
            "-c",
            "core.quotePath=false",
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    let text = String::from_utf8(out).map_err(|_| Error::Git("object path is not utf-8".into()))?;
    let text = text.trim_end_matches(['\n', '\r']);
    if text.is_empty() || !Path::new(text).is_absolute() {
        return Err(Error::Git(format!("object path is not absolute: {text}")));
    }
    Ok(text.to_string())
}

/// Diff and `format-patch` context for the tracked attributes of one tip.
///
/// `read-tree` loads that tip into the index. That is enough for `diff-tree`.
/// `format-patch` reads `.gitattributes` from the worktree, so only those
/// tracked files are checked out. User and system attribute files are not
/// consulted.
pub struct DiffRepo {
    shared: SharedRepo,
}

impl DiffRepo {
    pub fn open(source: &Path, tip: &str) -> Result<Self> {
        let shared = shared_repo(source)?;
        checkout_tip_attributes(shared.path(), tip)?;
        Ok(Self { shared })
    }

    pub fn path(&self) -> &Path {
        self.shared.path()
    }

    /// Run `args` so attribute lookup sees only the tip's tracked files.
    pub fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut full = Vec::with_capacity(args.len() + 2);
        full.push("-c");
        full.push("core.attributesFile=/dev/null");
        full.extend_from_slice(args);
        git(Some(self.path()), &full)
    }

    /// Pipe `args` (typically `diff-tree`) straight into `git patch-id --verbatim`
    /// without buffering the full patch bytes in memory.
    pub fn pipe_patch_id(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut diff_cmd = crate::gitenv::command();
        diff_cmd
            .arg("--no-pager")
            .arg("-C")
            .arg(self.path())
            .args(["-c", "core.attributesFile=/dev/null"])
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        set_process_group(&mut diff_cmd);
        let mut diff_child = diff_cmd.spawn().map_err(|e| Error::Git(e.to_string()))?;
        let diff_stdout = diff_child
            .stdout
            .take()
            .ok_or_else(|| Error::Git("diff stdout was not piped".into()))?;

        let mut pid_cmd = crate::gitenv::command();
        pid_cmd
            .arg("--no-pager")
            .current_dir("/")
            .env("GIT_CEILING_DIRECTORIES", "/")
            .args(["patch-id", "--verbatim"])
            .stdin(Stdio::from(diff_stdout))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        set_process_group(&mut pid_cmd);
        let pid_child = match pid_cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                kill_process_group(diff_child.id());
                let _ = diff_child.kill();
                let _ = diff_child.wait();
                return Err(Error::Git(e.to_string()));
            }
        };

        let label = format!("{} | patch-id", args.first().copied().unwrap_or("diff"));
        let piped = wait_pipeline_with_timeout(diff_child, pid_child, None, git_timeout(), &label)
            .map_err(|e| {
                let text = e.to_string();
                if e.kind() == std::io::ErrorKind::TimedOut {
                    Error::Timeout(text)
                } else {
                    Error::Git(text)
                }
            })?;
        if !piped.left.status.success() {
            let err = String::from_utf8_lossy(&piped.left.stderr);
            return Err(Error::Git(format!("{}: {}", args.join(" "), err.trim())));
        }
        if !piped.right.status.success() {
            let err = String::from_utf8_lossy(&piped.right.stderr);
            return Err(Error::Git(format!("patch-id --verbatim: {}", err.trim())));
        }
        Ok(piped.right.stdout)
    }
}

/// Check out the tip's attribute files and nothing else.
///
/// `ls-files` prints the paths and `checkout-index` receives those exact
/// bytes. Ident, eol, encoding, and smudge filters would rewrite the files
/// or refuse to write them, so a temporary `info/attributes` turns those
/// rules off for this checkout only. It is removed before any diff.
fn checkout_tip_attributes(repo: &Path, tip: &str) -> Result<()> {
    git(Some(repo), &["read-tree", tip])?;
    let listed = git(
        Some(repo),
        &[
            "ls-files",
            "-z",
            "--",
            ".gitattributes",
            ":(glob)**/.gitattributes",
        ],
    )?;
    if listed.is_empty() {
        return Ok(());
    }
    let info = write_checkout_guard(repo)?;
    let checked = git_stdin(
        Some(repo),
        &[
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.autocrlf=false",
            "checkout-index",
            "-z",
            "--stdin",
        ],
        Some(&listed),
    );
    let removed = remove_checkout_guard(&info);
    checked?;
    removed
}

fn write_checkout_guard(repo: &Path) -> Result<PathBuf> {
    let info = repo.join(".git/info/attributes");
    if let Some(parent) = info.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::Git(e.to_string()))?;
    }
    if std::fs::symlink_metadata(&info).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(Error::Git("info/attributes is a symlink".into()));
    }
    std::fs::write(
        &info,
        "* -ident -filter -text -eol -working-tree-encoding\n",
    )
    .map_err(|e| Error::Git(e.to_string()))?;
    Ok(info)
}

fn remove_checkout_guard(info: &Path) -> Result<()> {
    match std::fs::remove_file(info) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Git(e.to_string())),
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn extreme_deadline_and_batch_sizes_are_checked() {
        assert!(deadline_after(Duration::MAX) > Instant::now());
        let header = format!("oid blob {}\n", usize::MAX);
        assert!(parse_batch(header.as_bytes(), 1).is_err());
        assert!(parse_batch(b"oid blob 1\nx?", 1).is_err());
        assert!(parse_batch(b"oid blob 1\nx\n", 1).is_ok());
    }

    #[test]
    fn pipeline_times_out_even_after_one_leader_exits() {
        let mut left = Command::new("true");
        let mut right = Command::new("sleep");
        right.arg("5");
        set_process_group(&mut left);
        set_process_group(&mut right);
        let left = left.spawn().unwrap();
        let right = right.spawn().unwrap();
        let timeout = Duration::from_millis(100);
        let err = wait_pipeline_with_timeout(left, right, None, timeout, "pipeline").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn wait_output_kills_hung_subprocess_on_timeout() {
        let child = Command::new("sleep")
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sleep");
        let err = wait_output_with_timeout(child, None, Duration::from_millis(50), "sleep")
            .expect_err("expected timeout");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(err.to_string().contains("timed out"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn wait_pgrp_kills_background_grandchild_on_timeout() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 30 & wait")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        set_process_group(&mut cmd);
        let child = cmd.spawn().expect("spawn sh");
        let started = Instant::now();
        let err =
            wait_pgrp_output_with_timeout(child, None, Duration::from_millis(300), "pgrp-test")
                .expect_err("expected timeout");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "pgrp timeout returned in {elapsed:?}"
        );
        match err {
            Error::Timeout(text) => assert!(text.contains("timed out"), "{text}"),
            other => panic!("expected timeout, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_temp_dir_is_mode_0700_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let path = {
            let dir = TempDir::new().unwrap();
            let path = dir.path().to_path_buf();
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("kitline-kit-"), "{name}");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{name}");
            path
        };
        assert!(!path.exists());
    }
}
