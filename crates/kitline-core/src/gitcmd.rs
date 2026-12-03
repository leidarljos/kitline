use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, Result};

pub fn git(repo: Option<&Path>, args: &[&str]) -> Result<Vec<u8>> {
    git_stdin(repo, args, None)
}

pub fn git_stdin(repo: Option<&Path>, args: &[&str], stdin: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    // Inherited GIT_DIR beats a later -C, and GIT_CONFIG_COUNT can install
    // a trailer command. Drop every GIT_* variable, then set only the ones
    // this process means to set. The repo is named by -C or by the cwd.
    for (key, _) in std::env::vars_os() {
        let Some(name) = key.to_str() else {
            continue;
        };
        if name.starts_with("GIT_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        // GIT_CONFIG_NOSYSTEM keeps the system config out; a GIT_CONFIG_SYSTEM
        // path is refused by git wrappers that keep a hooks path there.
        .env("GIT_CONFIG_NOSYSTEM", "1")
        // /etc/gitattributes is not config. Keep it out of patch ids.
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .arg("--no-pager");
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
    let mut child = cmd.spawn().map_err(|e| Error::Git(e.to_string()))?;
    if let Some(bytes) = stdin {
        let mut pipe = child
            .stdin
            .take()
            .ok_or_else(|| Error::Git("stdin was not piped".into()))?;
        std::io::Write::write_all(&mut pipe, bytes).map_err(|e| Error::Git(e.to_string()))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| Error::Git(e.to_string()))?;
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

pub struct TempDir {
    inner: tempfile::TempDir,
}

impl TempDir {
    pub fn new() -> Result<Self> {
        let inner = tempfile::TempDir::new().map_err(|e| Error::Git(e.to_string()))?;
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
