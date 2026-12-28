//! Triage phases 1, 2 and 6, plus a landing order.
//!
//! Phase 1 inventories every head. Phase 2 grades what is already
//! upstream with patch-id, cherry and merge-base. A rewritten trunk is
//! the same test again: a non-merge commit ahead of the merge base counts
//! when its `Kitline-Change` is already on the trunk, or when its subject
//! has at least six words and that exact line is on the trunk. Phase 6
//! records freshness. The plan lists KEEP, DROP, REBASE, the remaining
//! heads, and an unrelated head as UNSORTED. Heads that still need a
//! decision are grouped into stacks: a head whose tip contains another
//! head is stacked on it. ORDER lists parents first, which is the land
//! sequence. Heads with no ancestry parent on the same merge base whose
//! leading commits are the same or copies (patch-id, or subject when the
//! content drifted) form one stack too: RUNS names the reference head whose copy
//! lands first, each copy's own tail, and each drifted position.
//! Rows use full ref names. Git commands take the commit sha.
//! Each graded row is appended to `<out>.partial` as soon as that head is
//! graded, and the file is removed when the final plan is written.
//! `--resume` reuses a row from that file when the branch tip, trunk sha,
//! trunk ref, check command, and keep globs still match.
//! `triage verify` re-reads each ref and re-runs each DROP check.
//! It rejects an ORDER that lists a parent after its child, and re-derives
//! each run in RUNS.
//! Each cited sha has to peel to a commit, the recorded tip has to
//! match that ref, and ahead, behind, and the snapshot have to match
//! the repo. The snapshot covers the heads selected by `#+include`
//! and `#+exclude`. Empty lists select every head.

use crate::gitutil;
use crate::landed::{self, Reverts};
use clap::Parser;
use kitline_core::{ChangeId, LenientTrailers};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Patch ids by commit (against first parent; `None` for a root or empty diff)
/// plus the trunk ranges already primed in bulk so each commit is diffed once.
#[derive(Default)]
struct PatchCache {
    ids: HashMap<String, Option<String>>,
    /// Merge bases whose `base..trunk` range is fully loaded in `ids`.
    primed: Vec<String>,
    /// Fast exact-hit set of merge bases already covered by `primed`.
    primed_set: HashSet<String>,
    /// Cached upstream patch-id sets keyed by the single merge base of `base..trunk`.
    upstream_by_base: HashMap<String, HashSet<String>>,
    /// Oldest trunk commit (`rev-list --reverse`) per patch-id, keyed by that same base.
    squash_by_base: HashMap<String, HashMap<String, String>>,
    /// Lazily populated set of all non-merge trunk patch ids (used only for
    /// branches with no merge base against trunk).
    all_trunk_patch_ids: Option<HashSet<String>>,
    /// `git diff from to | patch-id --stable`, keyed by `from` NUL `to`.
    ranges: HashMap<String, Option<String>>,
}

impl PatchCache {
    fn new() -> Self {
        Self::default()
    }

    fn contains(&self, commit: &str) -> bool {
        self.ids.contains_key(commit)
    }

    fn get(&self, commit: &str) -> Option<&Option<String>> {
        self.ids.get(commit)
    }

    fn insert(&mut self, commit: String, id: Option<String>) {
        self.ids.insert(commit, id);
    }
}

/// Thread-safe wrapper around [`PatchCache`] for bounded parallel head classification.
/// Mutexes are never held across git subprocesses; `trunk_lock` serializes trunk range
/// priming so workers do not redundantly diff the same `base..trunk` slice.
struct PatchStore {
    inner: Mutex<PatchCache>,
    trunk_lock: Mutex<()>,
}

impl PatchStore {
    fn new() -> Self {
        Self::from_cache(PatchCache::new())
    }

    fn from_cache(cache: PatchCache) -> Self {
        Self {
            inner: Mutex::new(cache),
            trunk_lock: Mutex::new(()),
        }
    }

    fn into_inner(self) -> PatchCache {
        self.inner.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, commit: &str) -> Option<Option<String>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(commit)
            .cloned()
    }

    fn insert(&self, commit: String, id: Option<String>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(commit, id);
    }

    fn bulk_patches(&self, repo: &Path, range: &str) -> Result<(), String> {
        let commits = rev_list(repo, &[], range)?;
        self.bulk_patches_for_commits(repo, &commits)
    }

    fn bulk_patches_for_commits(&self, repo: &Path, commits: &[String]) -> Result<(), String> {
        let missing: Vec<String> = {
            let cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            commits
                .iter()
                .filter(|commit| !cache.contains(commit.as_str()))
                .cloned()
                .collect()
        };
        if missing.is_empty() {
            return Ok(());
        }
        let mut found = load_patch_ids_parallel(repo, &missing)?;
        let mut cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for commit in missing {
            let id = found.remove(&commit);
            cache.insert(commit, id);
        }
        Ok(())
    }

    fn range_patch(&self, repo: &Path, from: &str, to: &str) -> Result<Option<String>, String> {
        let key = range_key(from, to);
        if let Some(hit) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ranges
            .get(&key)
            .cloned()
        {
            return Ok(hit);
        }
        let id = patch_id(repo, from, to)?;
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ranges
            .insert(key, id.clone());
        Ok(id)
    }

    fn upstream_patch_ids(
        &self,
        repo: &Path,
        trunk: &str,
        branch: &str,
        bases: &[String],
    ) -> Result<HashSet<String>, String> {
        if bases.len() == 1 {
            let base = &bases[0];
            if let Some(cached) = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .upstream_by_base
                .get(base)
                .cloned()
            {
                return Ok(cached);
            }
            self.prime_trunk(repo, base, trunk)?;
            let ids = self.patch_ids_of(repo, &format!("{base}..{trunk}"), false)?;
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .upstream_by_base
                .insert(base.to_string(), ids.clone());
            return Ok(ids);
        }
        self.patch_ids_of(repo, &format!("{branch}..{trunk}"), true)
    }

    fn patch_ids_of(
        &self,
        repo: &Path,
        range: &str,
        load_missing: bool,
    ) -> Result<HashSet<String>, String> {
        let commits = rev_list(repo, &["--no-merges"], range)?;
        if load_missing {
            self.bulk_patches_for_commits(repo, &commits)?;
        }
        let cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(commits
            .iter()
            .filter_map(|commit| cache.get(commit).cloned().flatten())
            .collect())
    }

    fn squash_cached(
        &self,
        repo: &Path,
        base: &str,
        trunk: &str,
        want: &str,
    ) -> Result<Option<(String, String)>, String> {
        if let Some(hit) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .squash_by_base
            .get(base)
            .map(|map| map.get(want).cloned())
        {
            return Ok(hit.map(|commit| (want.to_string(), commit)));
        }
        self.prime_trunk(repo, base, trunk)?;
        let listed = rev_list(repo, &["--reverse"], &format!("{base}..{trunk}"))?;
        let mut map = HashMap::new();
        for commit in listed {
            if let Some(pid) = self.commit_patch(repo, &commit)? {
                map.entry(pid).or_insert(commit);
            }
        }
        let hit = map.get(want).cloned();
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .squash_by_base
            .entry(base.to_string())
            .or_insert(map);
        Ok(hit.map(|commit| (want.to_string(), commit)))
    }

    /// Ensure every commit in `base..trunk` is loaded in the cache.
    fn prime_trunk(&self, repo: &Path, base: &str, trunk: &str) -> Result<(), String> {
        if self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .primed_set
            .contains(base)
        {
            return Ok(());
        }
        let _guard = self.trunk_lock.lock().unwrap_or_else(|e| e.into_inner());
        let primed_snapshot: Vec<String> = {
            let cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if cache.primed_set.contains(base) {
                return Ok(());
            }
            cache.primed.clone()
        };
        if primed_snapshot
            .iter()
            .any(|done| gitutil::is_ancestor(repo, done, base))
        {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .primed_set
                .insert(base.to_string());
            return Ok(());
        }
        if let Some(pos) = primed_snapshot
            .iter()
            .position(|done| gitutil::is_ancestor(repo, base, done))
        {
            let older_top = primed_snapshot[pos].clone();
            self.bulk_patches(repo, &format!("{base}..{older_top}"))?;
            let mut cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            cache.primed[pos] = base.to_string();
            cache.primed_set.insert(base.to_string());
            return Ok(());
        }
        self.bulk_patches(repo, &format!("{base}..{trunk}"))?;
        let mut cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        cache.primed.push(base.to_string());
        cache.primed_set.insert(base.to_string());
        Ok(())
    }

    fn prime_all_trunk(&self, repo: &Path, trunk: &str) -> Result<HashSet<String>, String> {
        if let Some(ids) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .all_trunk_patch_ids
            .as_ref()
            .cloned()
        {
            return Ok(ids);
        }
        let _guard = self.trunk_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ids) = self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .all_trunk_patch_ids
            .as_ref()
            .cloned()
        {
            return Ok(ids);
        }
        self.bulk_patches(repo, trunk)?;
        let commits = rev_list(repo, &["--no-merges"], trunk)?;
        let mut cache = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ids: HashSet<String> = commits
            .iter()
            .filter_map(|commit| cache.get(commit).cloned().flatten())
            .collect();
        cache.all_trunk_patch_ids = Some(ids.clone());
        Ok(ids)
    }

    fn commit_patch(&self, repo: &Path, commit: &str) -> Result<Option<String>, String> {
        if let Some(id) = self.get(commit) {
            return Ok(id);
        }
        let id = compute_commit_patch(repo, commit)?;
        self.insert(commit.to_string(), id.clone());
        Ok(id)
    }
}

const COLS: &[&str] = &[
    "branch",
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
    "builds",
    "conflicts",
    "dropped",
    "reason",
];

/// Columns of `<out>.partial`. Every `Row` field is here so a resumed row
/// round-trips with nothing filled back in from git.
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

#[derive(Parser)]
#[command(name = "kitline", about = "Grade heads that are already upstream")]
struct TriageCli {
    /// Trunk head to grade against.
    #[arg(long, default_value = "main")]
    trunk: String,
    /// Remote used when the trunk is not a local head.
    #[arg(long, default_value = "origin")]
    remote: String,
    /// Org plan to write.
    #[arg(long, default_value = "plan.org")]
    out: PathBuf,
    /// Heads matching a glob stay in KEEP.
    #[arg(long = "keep")]
    keep: Vec<String>,
    /// When set, only heads matching one of these globs are inventoried.
    /// A pattern starting with `refs/` matches the full ref (`refs/heads/*`,
    /// `refs/remotes/origin/*`). Any other pattern matches the short name.
    #[arg(long = "include")]
    include: Vec<String>,
    /// Heads matching a glob are left out of the plan. The trunk stays.
    /// A pattern starting with `refs/` matches the full ref (`refs/heads/*`,
    /// `refs/remotes/origin/*`). Any other pattern matches the short name.
    #[arg(long = "exclude")]
    exclude: Vec<String>,
    /// Also drop a head whose tip another head contains. Off by default, so a
    /// stack keeps its parent as a landing step; on for pruning a pile of
    /// copies. Two heads at one tip lose the later name in one ref class
    /// (local, then the primary remote, then any other remote). Another
    /// remote never drops a local head or the primary remote.
    #[arg(long = "drop-held")]
    drop_held: bool,
    /// Emit the TriagePlan as a Cap'n Proto message on stdout (still writes --out).
    #[arg(long)]
    capnp: bool,
    /// Write the TriagePlan as a Cap'n Proto message to this path.
    #[arg(long)]
    capnp_out: Option<PathBuf>,
    /// Maximum comma-separated entries written to `conflicts`, `dropped`, and
    /// `patch-equal` cherry cells (0 = unlimited). Excess entries collapse to `,+N more`.
    #[arg(long = "max-list", default_value_t = 20)]
    max_list: usize,
    /// Parallel worker threads for independent `git merge-tree` probes (1 = serial).
    #[arg(long = "jobs", default_value_t = default_jobs())]
    jobs: usize,
    /// Reuse `<out>.partial` when its trunk sha, trunk ref, check command, and keep globs match.
    #[arg(long)]
    resume: bool,
    /// Shell command run in a private checkout of a clean merge tree.
    #[arg(long = "check-cmd")]
    check_cmd: Option<String>,
    /// Per-branch timeout for `--check-cmd`, in seconds.
    #[arg(
        long = "check-timeout",
        default_value_t = 300,
        env = "KITLINE_CHECK_TIMEOUT_SECS"
    )]
    check_timeout: u64,
    /// Local path or URL. Local repos are read in place without mutating objects or refs; remote URLs are cloned bare.
    repo: PathBuf,
}

fn default_jobs() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4)
}

/// Parallel `git log -p | git patch-id` workers. Small sets stay on one git
/// so tests do not pay for process startup. The cap matches a 12-thread host;
/// past that, pack reads stop scaling.
fn patch_jobs(commits: usize) -> usize {
    if commits < 48 {
        return 1;
    }
    let n = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    n.clamp(1, 12).min(commits)
}

#[derive(Parser)]
#[command(
    name = "kitline triage check",
    about = "Fail if any non-KEEP head exists or any required literal --keep head is missing"
)]
struct CheckCli {
    /// Trunk head to grade against.
    #[arg(long, default_value = "main")]
    trunk: String,
    /// Remote used when the trunk is not a local head.
    #[arg(long, default_value = "origin")]
    remote: String,
    /// Heads matching a glob stay in KEEP; literal names without glob wildcards must exist.
    #[arg(long = "keep")]
    keep: Vec<String>,
    /// When set, only heads matching one of these globs are inventoried.
    /// A pattern starting with `refs/` matches the full ref (`refs/heads/*`,
    /// `refs/remotes/origin/*`). Any other pattern matches the short name.
    #[arg(long = "include")]
    include: Vec<String>,
    /// Heads matching a glob are left out of the check. The trunk stays.
    /// A pattern starting with `refs/` matches the full ref (`refs/heads/*`,
    /// `refs/remotes/origin/*`). Any other pattern matches the short name.
    #[arg(long = "exclude")]
    exclude: Vec<String>,
    /// Also drop a head whose tip another eligible head contains. A secondary
    /// remote never drops a local head or the primary remote.
    #[arg(long = "drop-held")]
    drop_held: bool,
    /// Local path or URL.
    repo: PathBuf,
}

#[derive(Parser)]
#[command(
    name = "kitline triage prune",
    about = "Verify a triage plan, record DROP heads in a manifest or thin bundle, and prune them atomically"
)]
struct PruneCli {
    /// Delete DROP heads on this remote via `git push --atomic --force-with-lease` instead of local refs.
    #[arg(long)]
    remote: Option<String>,
    /// Path to write the backup git bundle (defaults to `<plan>.prune-backup.bundle` when applying).
    #[arg(long)]
    bundle: Option<PathBuf>,
    /// Path to write the backup TSV manifest (defaults to `<plan>.prune-backup.tsv` when applying).
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Actually execute the atomic SHA-leased deletion (without --apply, dry-run only).
    #[arg(long)]
    apply: bool,
    /// Batch size for a remote `git push --atomic`. `0` sends every deletion in one push.
    #[arg(long, default_value_t = 50)]
    chunk: usize,
    /// With no `--remote`, prune only `refs/heads/*` and leave `refs/remotes/*` in place.
    #[arg(long)]
    local_only: bool,
    /// With no `--remote`, skip a branch checked out in the primary or a linked worktree
    /// (a warning on stderr) instead of refusing the prune.
    #[arg(long)]
    skip_checked_out: bool,
    /// Write a self-contained bundle of every dropped head (the pre-0.4.0 layout).
    #[arg(long, conflicts_with = "no_bundle")]
    full_bundle: bool,
    /// Write the manifest only. Never write a bundle, even when a head is not on the trunk.
    #[arg(long, conflicts_with = "full_bundle")]
    no_bundle: bool,
    /// Directory for managed backups when `--bundle` and `--manifest` are omitted.
    #[arg(long, env = "KITLINE_BACKUP_DIR")]
    backup_dir: Option<PathBuf>,
    /// Delete managed backups older than this many days after a successful `--apply`.
    #[arg(long, env = "KITLINE_BACKUP_MAX_AGE_DAYS", default_value_t = 14)]
    keep_backups_days: u64,
    /// Delete oldest managed backups until the directory is within this many megabytes.
    #[arg(long, env = "KITLINE_BACKUP_MAX_MB", default_value_t = 100)]
    max_backup_mb: u64,
    /// Keep at most this many managed backups (newest first) after `--apply`.
    #[arg(long, env = "KITLINE_BACKUP_MAX_COUNT", default_value_t = 20)]
    keep_backups_count: usize,
    /// Skip the retention sweep after a successful `--apply`.
    #[arg(long)]
    no_auto_prune_backups: bool,
    /// Org plan written by `kitline triage`.
    plan: PathBuf,
}

#[derive(Parser)]
#[command(
    name = "kitline triage backups",
    about = "List or delete managed prune backups and stale kitline scratch directories"
)]
struct BackupsCli {
    /// Managed backup directory. Defaults to `$KITLINE_BACKUP_DIR`, then
    /// `$XDG_DATA_HOME/kitline/backups`, then `$HOME/.local/share/kitline/backups`.
    #[arg(long, env = "KITLINE_BACKUP_DIR")]
    dir: Option<PathBuf>,
    /// Select backups past the age, count, or size cap. Without `--apply`, print the plan only.
    #[arg(long)]
    prune: bool,
    /// Delete the backups (and scratch directories) selected by `--prune`.
    #[arg(long)]
    apply: bool,
    /// Delete backups older than this many days.
    #[arg(long, env = "KITLINE_BACKUP_MAX_AGE_DAYS", default_value_t = 14)]
    max_age: u64,
    /// Delete oldest backups until the kept set is within this many megabytes.
    #[arg(long, env = "KITLINE_BACKUP_MAX_MB", default_value_t = 100)]
    max_mb: u64,
    /// Keep at most this many backups, newest first.
    #[arg(long, env = "KITLINE_BACKUP_MAX_COUNT", default_value_t = 20)]
    keep: usize,
    /// With `--prune`, select every backup. Scratch directories with no live pid are included.
    #[arg(long)]
    all: bool,
    /// Also list or prune `kitline-triage-*` and `kitline-merge-*` directories in the temp dir.
    #[arg(long)]
    include_scratch: bool,
}

struct Out {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

struct Scratch {
    dir: tempfile::TempDir,
    cleanup: Option<(PathBuf, PathBuf)>,
    /// `merge-<slot>/objects` directories under `dir`. They stay until this
    /// scratch drops so `read-tree` can still see parallel `merge-tree` trees.
    merge_slots: Vec<PathBuf>,
}

impl Scratch {
    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn track_objects(&mut self, repo: &Path, objects: &Path) {
        self.cleanup = Some((repo.to_path_buf(), objects.to_path_buf()));
    }

    fn retain_merge_slots(&mut self, dirs: Vec<PathBuf>) {
        self.merge_slots = dirs;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some((repo, objects)) = &self.cleanup {
            crate::store::drop_scratch_merges(repo, objects);
        }
    }
}

#[derive(Clone)]
struct Head {
    name: Vec<u8>,
    sha: String,
}

struct Ctx<'a> {
    repo: &'a Path,
    scratch_objects: Option<&'a Path>,
    /// Object dirs from parallel `merge-tree` workers. Listed in `run_check`
    /// alternates; owned by the run scratch until triage returns.
    merge_slots: &'a [PathBuf],
    trunk_ref: &'a [u8],
    trunk_sha: &'a str,
    trunk_tree: &'a str,
    marks: &'a TrunkMarks,
    max_list: usize,
    merges: &'a HashMap<String, Merge>,
    /// `merge.<name>.driver` keys cleared on read-only `merge-tree` probes.
    merge_drivers: &'a [String],
    /// `None` records an empty `builds` cell and does not run a check.
    check_cmd: Option<&'a str>,
    check_timeout: Duration,
}

/// Change ids, subjects, and tree OIDs reachable from the trunk, each with the
/// trunk commits that have it, and what the trunk took back. Built once per run.
struct TrunkMarks {
    ids: HashMap<ChangeId, Vec<String>>,
    subjects: HashMap<String, Vec<String>>,
    /// Tree OID -> commit SHA on trunk (first seen in trunk log order).
    trees: HashMap<String, String>,
    reverts: Reverts,
    warned: Mutex<HashSet<(String, String)>>,
    /// Memoized lenient trailer parses by commit message so stacked branches do not
    /// re-invoke `git interpret-trailers` for shared commits.
    parsed: Mutex<HashMap<String, LenientTrailers>>,
    /// Memoized upstream verdict per non-merge commit SHA so overlapping branches
    /// do not re-log and re-parse shared history.
    verdicts: Mutex<HashMap<String, Upstream>>,
}

impl TrunkMarks {
    fn warn_invalid(&self, sha: &str, bad: &str) {
        if self
            .warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((sha.to_string(), bad.to_string()))
        {
            eprintln!("triage: warning: ignoring invalid Kitline-Change '{bad}' on {sha}");
        }
    }

    fn trailers_for(&self, message: &str) -> Result<LenientTrailers, String> {
        if !message.to_ascii_lowercase().contains("kitline-change:") {
            return Ok(LenientTrailers::default());
        }
        if let Some(cached) = self
            .parsed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(message)
            .cloned()
        {
            return Ok(cached);
        }
        let found = message_changes(message)?;
        self.parsed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(message.to_string(), found.clone());
        Ok(found)
    }
}

struct Cherry {
    upstream: bool,
    sha: String,
}

#[derive(Clone)]
struct Merge {
    clean: bool,
    tree: String,
    conflicts: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bucket {
    Keep,
    Drop,
    Rebase,
    Rest,
    Unsorted,
}

impl Bucket {
    fn title(self) -> &'static str {
        match self {
            Self::Keep => "KEEP",
            Self::Drop => "DROP",
            Self::Rebase => "REBASE",
            Self::Rest => "REST",
            Self::Unsorted => "UNSORTED",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Drop => "drop",
            Self::Rebase => "rebase",
            Self::Rest => "rest",
            Self::Unsorted => "unsorted",
        }
    }
}

#[derive(Clone)]
struct Row {
    branch: Vec<u8>,
    sha: String,
    base: String,
    ahead: u64,
    behind: u64,
    author_old: String,
    author_new: String,
    author_new_epoch: i64,
    grade: String,
    bucket: Bucket,
    check: String,
    evidence: String,
    applies: String,
    builds: String,
    conflicts: String,
    dropped: String,
    reason: String,
}

struct DropRow {
    branch: Vec<u8>,
    sha: String,
    grade: String,
    check: String,
}

pub fn run() -> i32 {
    let args = match utf8_args(1) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("triage: {err}");
            return 1;
        }
    };
    let rest: &[String] = if args.first().map(String::as_str) == Some("triage") {
        &args[1..]
    } else {
        &args
    };
    match rest.first().map(String::as_str) {
        Some("verify") => {
            if rest.len() != 2 {
                eprintln!("usage: kitline triage verify <plan.org>");
                return 2;
            }
            return finish(verify(Path::new(&rest[1])));
        }
        Some("check") => {
            let mut argv = vec!["kitline triage check".to_string()];
            argv.extend(rest[1..].iter().cloned());
            let cli = CheckCli::parse_from(argv);
            return finish(check_policy(&cli));
        }
        Some("prune") => {
            let mut argv = vec!["kitline triage prune".to_string()];
            argv.extend(rest[1..].iter().cloned());
            let cli = PruneCli::parse_from(argv);
            return finish(prune_drops(&cli));
        }
        Some("backups") => {
            let mut argv = vec!["kitline triage backups".to_string()];
            argv.extend(rest[1..].iter().cloned());
            let cli = BackupsCli::parse_from(argv);
            return finish(triage_backups(&cli));
        }
        _ => {}
    }
    let mut argv = vec!["kitline".to_string()];
    argv.extend(rest.iter().cloned());
    let cli = TriageCli::parse_from(argv);
    // Best-effort. A scratch sweep must not fail the triage the operator asked for.
    sweep_stale_scratch(false);
    finish(plan(&cli))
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

fn finish(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("triage: {err}");
            1
        }
    }
}

fn plan(cli: &TriageCli) -> Result<(), String> {
    if cli.check_timeout == 0 {
        return Err("check-timeout must be greater than 0".into());
    }
    if let Some(cmd) = &cli.check_cmd {
        if cmd.contains(['\n', '\r']) {
            return Err("check command contains a newline".into());
        }
    }
    let repo = locate(&cli.repo)?;
    let mut scratch = scratch_dir()?;
    let (work_repo, scratch_objects) = if repo.exists() {
        require_full_history(&repo)?;
        let objs = prepare_scratch_objects(&repo, scratch.path())?;
        scratch.track_objects(&repo, &objs);
        (repo.clone(), Some(objs))
    } else {
        let bare = scratch.path().join("bare.git");
        clone_bare(&repo, &bare)?;
        require_full_history(&bare)?;
        (bare, None)
    };
    let trunk_ref = trunk_ref(&work_repo, &cli.trunk, &cli.remote)?;
    let trunk_sha = trunk_tip(&work_repo, &cli.trunk, &cli.remote)?;
    if let Some(warning) = stale_trunk(&work_repo, &trunk_ref, &trunk_sha, &cli.trunk, &cli.remote)
    {
        eprintln!("triage: {warning}");
    }
    let trunk_tree = git_ok(
        &work_repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{trunk_sha}^{{tree}}"),
        ],
    )?;
    let heads = selected_heads(&work_repo, &trunk_ref, &cli.include, &cli.exclude)?;
    if !heads.iter().any(|h| h.name == trunk_ref) {
        return Err(format!("trunk {} is not a head", cli.trunk));
    }
    let snap = snapshot(&heads);
    let marks = trunk_marks(&work_repo, &trunk_sha)?;
    let merge_drivers = configured_merge_drivers(&work_repo)?;
    let trunk_name = std::str::from_utf8(&trunk_ref)
        .map_err(|_| "trunk ref is not utf-8".to_string())?
        .to_string();
    let (meta, resumed) = load_resumed(cli, &trunk_sha, &trunk_name)?;
    let pending = pending_heads(&heads, &resumed);
    // Patch-id of every reachable commit is independent of merge-tree. Run
    // them together; the patch pass is the longer of the two on a large repo.
    // Heads already restored from `<out>.partial` skip both passes.
    let (patches, merges, merge_slots) = prime_pending(
        &work_repo,
        scratch_objects.as_deref(),
        &trunk_sha,
        &pending,
        cli.jobs,
        &merge_drivers,
    )?;
    scratch.retain_merge_slots(merge_slots);
    let ctx = Ctx {
        repo: &work_repo,
        scratch_objects: scratch_objects.as_deref(),
        merge_slots: &scratch.merge_slots,
        trunk_ref: &trunk_ref,
        trunk_sha: &trunk_sha,
        trunk_tree: &trunk_tree,
        marks: &marks,
        max_list: cli.max_list,
        merges: &merges,
        merge_drivers: &merge_drivers,
        check_cmd: cli.check_cmd.as_deref(),
        check_timeout: Duration::from_secs(cli.check_timeout),
    };
    let seeds = seed_partial(&heads, &resumed);
    let partial = Mutex::new(PartialPlan::create(&cli.out, &meta, &seeds)?);
    let mut rows = classify_heads(&ctx, &heads, &cli.keep, &patches, &resumed, Some(&partial))?;
    drop_contained(
        &work_repo,
        &heads,
        &trunk_ref,
        &cli.remote,
        cli.drop_held,
        &mut rows,
    )?;
    let mut patches = patches.into_inner();
    let land = land_plan(&work_repo, &rows, &mut patches)?;
    let mut text = render(
        &repo,
        &cli.trunk,
        &cli.remote,
        &trunk_sha,
        &cli.include,
        &cli.exclude,
        &snap,
        &rows,
        cli.check_cmd.as_deref(),
    )?;
    text.push_str(&land.text);
    write_text(&cli.out, &text)?;
    partial
        .into_inner()
        .unwrap_or_else(|err| err.into_inner())
        .finish()?;
    if cli.capnp || cli.capnp_out.is_some() {
        let wire = wire_triage_plan(
            &repo,
            &cli.trunk,
            &cli.remote,
            &trunk_sha,
            &cli.include,
            &cli.exclude,
            &snap,
            &rows,
            &land,
        )?;
        let bytes = kitline_core::wire::encode_triage_plan(&wire);
        if let Some(out_path) = &cli.capnp_out {
            write_atomic(out_path, &bytes).map_err(|e| e.to_string())?;
        }
        if cli.capnp {
            std::io::stdout()
                .lock()
                .write_all(&bytes)
                .map_err(|e| format!("stdout: {e}"))?;
            return Ok(());
        }
    }
    for bucket in [
        Bucket::Keep,
        Bucket::Drop,
        Bucket::Rebase,
        Bucket::Rest,
        Bucket::Unsorted,
    ] {
        let n = rows.iter().filter(|r| r.bucket == bucket).count();
        println!("{} {n}", bucket.key());
    }
    println!("stacks {}", land.stacks);
    println!("order {}", land.order);
    if land.runs > 0 {
        println!("runs {}", land.runs);
    }
    for line in &land.lines {
        println!("{line}");
    }
    println!("wrote {}", cli.out.display());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn wire_triage_plan(
    repo: &Path,
    trunk: &str,
    remote: &str,
    trunk_sha: &str,
    include: &[String],
    exclude: &[String],
    snap: &str,
    rows: &[Row],
    land: &Land,
) -> Result<kitline_core::wire::WireTriagePlan, String> {
    use kitline_core::wire::{WireTriageBucket, WireTriagePlan, WireTriageRow};
    let repo_str = repo
        .to_str()
        .ok_or_else(|| "repo path is not utf-8".to_string())?;
    Ok(WireTriagePlan {
        repo: repo_str.to_string(),
        trunk: trunk.to_string(),
        remote: remote.to_string(),
        trunk_sha: trunk_sha.to_string(),
        include: include.to_vec(),
        exclude: exclude.to_vec(),
        snapshot: snap.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        rows: rows
            .iter()
            .map(|r| WireTriageRow {
                branch: r.branch.clone(),
                sha: r.sha.clone(),
                base: r.base.clone(),
                ahead: r.ahead,
                behind: r.behind,
                author_old: r.author_old.clone(),
                author_new: r.author_new.clone(),
                author_new_epoch: r.author_new_epoch,
                grade: r.grade.clone(),
                bucket: match r.bucket {
                    Bucket::Keep => WireTriageBucket::Keep,
                    Bucket::Drop => WireTriageBucket::Drop,
                    Bucket::Rebase => WireTriageBucket::Rebase,
                    Bucket::Rest => WireTriageBucket::Rest,
                    Bucket::Unsorted => WireTriageBucket::Unsorted,
                },
                check: r.check.clone(),
                evidence: r.evidence.clone(),
                applies: r.applies.clone(),
                builds: r.builds.clone(),
                conflicts: r.conflicts.clone(),
                dropped: r.dropped.clone(),
                reason: r.reason.clone(),
            })
            .collect(),
        stacks: land.stacks as u64,
        order_count: land.order as u64,
        runs_count: land.runs as u64,
        order_lines: land.lines.clone(),
    })
}

fn verify(path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("bad plan: {e}"))?;
    let plan = parse_plan(&text)?;
    // Older plans omit `builds`. Verify does not re-run `--check-cmd`.
    let _recorded_builds = plan
        .rows
        .iter()
        .filter(|row| !row.builds.is_empty())
        .count();
    let mut scratch = scratch_dir()?;
    let (work_repo, scratch_objects) = if plan.repo.exists() {
        require_full_history(&plan.repo)?;
        let objs = prepare_scratch_objects(&plan.repo, scratch.path())?;
        scratch.track_objects(&plan.repo, &objs);
        (plan.repo.clone(), Some(objs))
    } else {
        let bare = scratch.path().join("bare.git");
        clone_bare(&plan.repo, &bare)?;
        require_full_history(&bare)?;
        (bare, None)
    };
    let trunk_ref = trunk_ref(&work_repo, &plan.trunk, &plan.remote)?;
    let trunk_sha = trunk_tip(&work_repo, &plan.trunk, &plan.remote)?;
    let trunk_tree = git_ok(
        &work_repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{trunk_sha}^{{tree}}"),
        ],
    )?;
    let marks = trunk_marks(&work_repo, &trunk_sha)?;
    let empty_merges = HashMap::new();
    let merge_drivers = configured_merge_drivers(&work_repo)?;
    let ctx = Ctx {
        repo: &work_repo,
        scratch_objects: scratch_objects.as_deref(),
        merge_slots: &[],
        trunk_ref: &trunk_ref,
        trunk_sha: &trunk_sha,
        trunk_tree: &trunk_tree,
        marks: &marks,
        max_list: 0,
        merges: &empty_merges,
        merge_drivers: &merge_drivers,
        check_cmd: None,
        check_timeout: Duration::from_secs(300),
    };
    let mut failed = Vec::new();
    let patches = PatchStore::new();
    let heads = selected_heads(&work_repo, &trunk_ref, &plan.include, &plan.exclude)?;
    for row in &plan.drops {
        if row.grade != row.check || row.check.is_empty() {
            failed.push(format!("drop does not hold: {}", escape_cell(&row.branch)));
            continue;
        }
        let full = head_ref(&row.branch);
        let Some(live) = live_tip(&work_repo, &full)? else {
            failed.push(format!("drop does not hold: {}", escape_cell(&row.branch)));
            continue;
        };
        // Grade uses the live tip. The sha cell has to name that tip too.
        let holds = if row.check == "contained" {
            contained_by(&work_repo, &heads, &trunk_ref, &plan.remote, &full, &live)?.is_some()
        } else {
            check_holds(&ctx, &live, &row.check, &patches)?
        };
        if !holds {
            failed.push(format!("drop does not hold: {}", escape_cell(&row.branch)));
        }
    }
    let mut patches = patches.into_inner();
    order_holds(&work_repo, &text, &mut failed)?;
    runs_hold(&work_repo, &trunk_sha, &text, &mut patches, &mut failed)?;
    repo_holds(&work_repo, &trunk_ref, &trunk_sha, &plan, &mut failed)?;
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("\n"))
    }
}

fn is_literal_keep(pattern: &str) -> bool {
    !pattern.contains(['*', '?', '['])
}

fn check_policy(cli: &CheckCli) -> Result<(), String> {
    let repo = locate(&cli.repo)?;
    let mut scratch = scratch_dir()?;
    let (work_repo, scratch_objects) = if repo.exists() {
        require_full_history(&repo)?;
        let objs = prepare_scratch_objects(&repo, scratch.path())?;
        scratch.track_objects(&repo, &objs);
        (repo.clone(), Some(objs))
    } else {
        let bare = scratch.path().join("bare.git");
        clone_bare(&repo, &bare)?;
        require_full_history(&bare)?;
        (bare, None)
    };
    let trunk_ref = trunk_ref(&work_repo, &cli.trunk, &cli.remote)?;
    let trunk_sha = trunk_tip(&work_repo, &cli.trunk, &cli.remote)?;
    let trunk_tree = commit_tree(&work_repo, &trunk_sha)?;
    let heads = selected_heads(&work_repo, &trunk_ref, &cli.include, &cli.exclude)?;
    if !heads.iter().any(|h| h.name == trunk_ref) {
        return Err(format!("trunk {} is not a head", cli.trunk));
    }
    let marks = trunk_marks(&work_repo, &trunk_sha)?;
    let merge_drivers = configured_merge_drivers(&work_repo)?;
    let (merges, merge_slots) = precompute_merges(
        &work_repo,
        scratch_objects.as_deref(),
        &trunk_sha,
        &heads,
        default_jobs(),
        &merge_drivers,
    )?;
    scratch.retain_merge_slots(merge_slots);
    let ctx = Ctx {
        repo: &work_repo,
        scratch_objects: scratch_objects.as_deref(),
        merge_slots: &scratch.merge_slots,
        trunk_ref: &trunk_ref,
        trunk_sha: &trunk_sha,
        trunk_tree: &trunk_tree,
        marks: &marks,
        max_list: 0,
        merges: &merges,
        merge_drivers: &merge_drivers,
        check_cmd: None,
        check_timeout: Duration::from_secs(300),
    };
    let patches = PatchStore::new();
    let mut rows = classify_heads(&ctx, &heads, &cli.keep, &patches, &HashMap::new(), None)?;
    drop_contained(
        &work_repo,
        &heads,
        &trunk_ref,
        &cli.remote,
        cli.drop_held,
        &mut rows,
    )?;

    let mut violations = Vec::new();
    for pat in &cli.keep {
        if is_literal_keep(pat) && !heads.iter().any(|h| short_of(&h.name) == pat.as_bytes()) {
            violations.push(format!("missing required keep head: {pat}"));
        }
    }
    let mut kept_names = Vec::new();
    for row in &rows {
        if row.bucket == Bucket::Keep {
            kept_names.push(escape_cell(short_of(&row.branch)));
        } else {
            violations.push(format!(
                "non-kept head [{}]: {} ({}: {})",
                row.bucket.title(),
                escape_cell(&row.branch),
                row.grade,
                row.reason
            ));
        }
    }
    kept_names.sort();
    if violations.is_empty() {
        println!(
            "ok: {} kept ({}), 0 non-kept",
            kept_names.len(),
            kept_names.join(", ")
        );
        Ok(())
    } else {
        Err(violations.join("\n"))
    }
}

fn default_backup_paths(plan_path: &Path) -> (PathBuf, PathBuf) {
    let stem = plan_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("plan");
    let parent = plan_path.parent().unwrap_or_else(|| Path::new("."));
    let bundle = parent.join(format!("{stem}.prune-backup.bundle"));
    let manifest = parent.join(format!("{stem}.prune-backup.tsv"));
    (bundle, manifest)
}

fn remote_branch_for_delete(full_ref: &[u8], remote: &str) -> Result<String, String> {
    let text = std::str::from_utf8(full_ref)
        .map_err(|_| format!("ref is not utf-8: {}", escape_cell(full_ref)))?;
    let remote_prefix = format!("refs/remotes/{remote}/");
    if let Some(short) = text.strip_prefix(&remote_prefix) {
        return Ok(short.to_string());
    }
    if let Some(short) = text.strip_prefix("refs/heads/") {
        return Ok(short.to_string());
    }
    Err(format!(
        "ref {text} does not belong to remote '{remote}' or refs/heads/"
    ))
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(hex(&Sha256::digest(&bytes)))
}

struct PrunePick<'a> {
    row: &'a DropRow,
    full: Vec<u8>,
    short: String,
}

fn ref_text(full: &[u8]) -> String {
    match std::str::from_utf8(full) {
        Ok(text) => text.to_string(),
        Err(_) => escape_cell(full),
    }
}

fn chunk_width(chunk: usize, count: usize) -> usize {
    if chunk == 0 {
        count
    } else {
        chunk
    }
}

fn record_worktree(
    map: &mut HashMap<Vec<u8>, String>,
    path: &mut String,
    branch: &mut Option<Vec<u8>>,
) {
    if let Some(name) = branch.take() {
        if !path.is_empty() {
            map.entry(name).or_insert(path.clone());
        }
    }
    path.clear();
}

/// `git worktree list --porcelain` maps a checked-out `refs/heads/...` to its worktree path.
fn checked_out_branches(repo: &Path) -> Result<HashMap<Vec<u8>, String>, String> {
    let out = git_bytes(repo, &["worktree", "list", "--porcelain"])?;
    if out.status != 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("worktree list failed: {}", err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut map = HashMap::new();
    let mut path = String::new();
    let mut branch: Option<Vec<u8>> = None;
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            record_worktree(&mut map, &mut path, &mut branch);
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            record_worktree(&mut map, &mut path, &mut branch);
            path = rest.to_string();
        } else if let Some(rest) = line.strip_prefix("branch ") {
            branch = Some(rest.as_bytes().to_vec());
        }
    }
    record_worktree(&mut map, &mut path, &mut branch);
    Ok(map)
}

fn remote_picks<'a>(drops: &'a [DropRow], remote: &str) -> Result<Vec<PrunePick<'a>>, String> {
    let remote_prefix = format!("refs/remotes/{remote}/");
    let prefixed = drops
        .iter()
        .any(|drop| head_ref(&drop.branch).starts_with(remote_prefix.as_bytes()));
    let prefix = if prefixed {
        remote_prefix
    } else {
        "refs/heads/".to_string()
    };
    let mut seen = HashSet::new();
    let mut picks = Vec::new();
    for drop in drops {
        let full = head_ref(&drop.branch);
        if !full.starts_with(prefix.as_bytes()) {
            continue;
        }
        let short = remote_branch_for_delete(&full, remote)?;
        if !seen.insert(short.clone()) {
            continue;
        }
        picks.push(PrunePick {
            row: drop,
            full,
            short,
        });
    }
    Ok(picks)
}

fn local_picks<'a>(
    plan: &'a Parsed,
    local_only: bool,
    skip_checked_out: bool,
) -> Result<Vec<PrunePick<'a>>, String> {
    let checked = checked_out_branches(&plan.repo)?;
    let mut picks = Vec::new();
    for drop in &plan.drops {
        let full = head_ref(&drop.branch);
        if local_only && !full.starts_with(b"refs/heads/") {
            continue;
        }
        if full.starts_with(b"refs/heads/") {
            if let Some(worktree) = checked.get(&full) {
                if !skip_checked_out {
                    return Err(format!(
                        "cannot prune checked-out branch {} (worktree {})",
                        ref_text(&full),
                        worktree
                    ));
                }
                eprintln!(
                    "prune: skipping checked-out branch {} (worktree {})",
                    ref_text(&full),
                    worktree
                );
                continue;
            }
        }
        picks.push(PrunePick {
            row: drop,
            full,
            short: String::new(),
        });
    }
    Ok(picks)
}

fn prune_picks<'a>(cli: &PruneCli, plan: &'a Parsed) -> Result<Vec<PrunePick<'a>>, String> {
    if let Some(remote) = &cli.remote {
        remote_picks(&plan.drops, remote)
    } else {
        local_picks(plan, cli.local_only, cli.skip_checked_out)
    }
}

fn print_prune_dry_run(
    plan: &Parsed,
    cli: &PruneCli,
    picks: &[PrunePick<'_>],
    bundle_path: &Path,
    manifest_path: &Path,
    planned: &PlannedBackup,
) {
    println!(
        "dry-run: {} DROP heads verified (pass --apply to create backup and delete)",
        picks.len()
    );
    println!("{}", mode_line(planned.mode, bundle_path, &plan.trunk_sha));
    println!("backup manifest: {}", manifest_path.display());
    for pick in picks {
        println!(
            "  DROP {} {} ({}: {})",
            escape_cell(&pick.row.branch),
            pick.row.sha,
            pick.row.grade,
            pick.row.check
        );
    }
    if let Some(remote) = &cli.remote {
        let width = chunk_width(cli.chunk, picks.len());
        for batch in picks.chunks(width) {
            let mut preview = vec![
                "git".to_string(),
                "-C".to_string(),
                plan.repo.display().to_string(),
                "-c".to_string(),
                format!("remote.{remote}.mirror=false"),
                "push".to_string(),
                "--atomic".to_string(),
                remote.clone(),
            ];
            for pick in batch {
                preview.push(format!(
                    "--force-with-lease=refs/heads/{}:{}",
                    pick.short, pick.row.sha
                ));
                preview.push(format!(":refs/heads/{}", pick.short));
            }
            println!("command: {}", preview.join(" "));
        }
    } else {
        println!(
            "command: git -C {} update-ref --stdin -z (atomic SHA-leased delete of {} refs)",
            plan.repo.display(),
            picks.len()
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BundleChoice {
    Auto,
    Full,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BackupMode {
    ManifestOnly,
    Thin,
    Full,
}

struct PlannedBackup {
    mode: BackupMode,
    /// Revisions passed to `git bundle create`, including a `^<trunk>` exclusion
    /// when the mode is thin. Empty for a manifest-only backup.
    revs: Vec<String>,
}

fn bundle_choice(cli: &PruneCli) -> BundleChoice {
    if cli.full_bundle {
        BundleChoice::Full
    } else if cli.no_bundle {
        BundleChoice::None
    } else {
        BundleChoice::Auto
    }
}

fn default_backup_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("kitline").join("backups");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".local/share/kitline/backups");
        }
    }
    PathBuf::from(".local/share/kitline/backups")
}

fn configured_backup_dir(override_dir: Option<&Path>) -> PathBuf {
    match override_dir {
        Some(dir) => dir.to_path_buf(),
        None => default_backup_dir(),
    }
}

fn sanitize_slug(raw: &str) -> String {
    let mut slug = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
            slug.push(c);
        } else {
            slug.push('_');
        }
    }
    if slug.len() > 80 {
        slug.truncate(80);
    }
    if slug.is_empty() || slug == "." || slug == ".." {
        "repo".to_string()
    } else {
        slug
    }
}

fn repo_slug(repo: &Path) -> String {
    let name = repo.file_name().and_then(|s| s.to_str()).unwrap_or("repo");
    sanitize_slug(name)
}

fn utc_stamp() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let (y, m, d, hh, mm, ss) = utc_ymdhms(dur.as_secs());
    format!(
        "{y:04}{m:02}{d:02}T{hh:02}{mm:02}{ss:02}{:03}Z",
        dur.subsec_millis()
    )
}

fn utc_ymdhms(secs: u64) -> (i64, u32, u32, u64, u64, u64) {
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let hh = tod / 3600;
    let mm = (tod % 3600) / 60;
    let ss = tod % 60;
    (y, m, d, hh, mm, ss)
}

/// Howard Hinnant's `civil_from_days`. `days` is days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year, month as u32, d as u32)
}

fn managed_backup_paths(
    root: &Path,
    repo: &Path,
    plan_path: &Path,
) -> Result<(PathBuf, PathBuf), String> {
    let dir = root.join(repo_slug(repo));
    let stem = plan_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("plan");
    let stem = sanitize_slug(stem);
    let stamp = utc_stamp();
    for n in 0..1000 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let base = format!("{stamp}-{stem}{suffix}.prune-backup");
        let manifest = dir.join(format!("{base}.tsv"));
        let bundle = dir.join(format!("{base}.bundle"));
        if !manifest.exists() && !bundle.exists() {
            return Ok((bundle, manifest));
        }
    }
    Err("backup path collision".into())
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    Ok(())
}

fn pick_ref_name(pick: &PrunePick<'_>) -> Result<String, String> {
    std::str::from_utf8(&pick.full)
        .map(str::to_string)
        .map_err(|_| format!("DROP ref is not utf-8: {}", escape_cell(&pick.full)))
}

fn commits_outside(repo: &Path, refs: &[String], trunk: &str) -> Result<u64, String> {
    if refs.is_empty() {
        return Ok(0);
    }
    let mut owned = Vec::with_capacity(refs.len() + 3);
    owned.push("rev-list".to_string());
    owned.push("--count".to_string());
    owned.extend(refs.iter().cloned());
    owned.push(format!("^{trunk}"));
    let args: Vec<&str> = owned.iter().map(String::as_str).collect();
    let out = git_bytes(repo, &args)?;
    if out.status != 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("rev-list count failed: {}", err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .parse::<u64>()
        .map_err(|e| format!("rev-list count: {e}"))
}

fn plan_backup(
    repo: &Path,
    trunk_sha: &str,
    picks: &[PrunePick<'_>],
    choice: BundleChoice,
) -> Result<PlannedBackup, String> {
    let mut all_refs = Vec::with_capacity(picks.len());
    for pick in picks {
        all_refs.push(pick_ref_name(pick)?);
    }
    if choice == BundleChoice::None {
        return Ok(PlannedBackup {
            mode: BackupMode::ManifestOnly,
            revs: Vec::new(),
        });
    }
    if choice == BundleChoice::Full {
        return Ok(PlannedBackup {
            mode: BackupMode::Full,
            revs: all_refs,
        });
    }
    if trunk_sha.is_empty() {
        return Err("plan is missing trunk_sha; pass --full-bundle or --no-bundle".into());
    }
    let mut outside = Vec::new();
    for (pick, name) in picks.iter().zip(all_refs.iter()) {
        if !gitutil::is_ancestor(repo, &pick.row.sha, trunk_sha) {
            outside.push(name.clone());
        }
    }
    if outside.is_empty() {
        return Ok(PlannedBackup {
            mode: BackupMode::ManifestOnly,
            revs: Vec::new(),
        });
    }
    let count = commits_outside(repo, &outside, trunk_sha)?;
    if count == 0 {
        return Ok(PlannedBackup {
            mode: BackupMode::ManifestOnly,
            revs: Vec::new(),
        });
    }
    let mut revs = outside;
    revs.push(format!("^{trunk_sha}"));
    Ok(PlannedBackup {
        mode: BackupMode::Thin,
        revs,
    })
}

fn bundle_create(repo: &Path, dest: &Path, revs: &[String]) -> Result<(), String> {
    // git runs in the repository, so a relative path would land there.
    let dest = &std::path::absolute(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    ensure_parent(dest)?;
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("backup.bundle");
    let tmp = dest.with_file_name(format!(".{file_name}.partial"));
    let _ = fs::remove_file(&tmp);
    let tmp_str = tmp
        .to_str()
        .ok_or_else(|| "bundle path is not utf-8".to_string())?;
    let mut owned = vec![
        "bundle".to_string(),
        "create".to_string(),
        tmp_str.to_string(),
    ];
    owned.extend(revs.iter().cloned());
    let args: Vec<&str> = owned.iter().map(String::as_str).collect();
    let created = git_bytes(repo, &args)?;
    if created.status != 0 {
        let _ = fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&created.stderr);
        return Err(format!("backup bundle create failed: {}", err.trim()));
    }
    let verified = git_bytes(repo, &["bundle", "verify", tmp_str])?;
    if verified.status != 0 {
        let _ = fs::remove_file(&tmp);
        let err = String::from_utf8_lossy(&verified.stderr);
        return Err(format!("backup bundle verify failed: {}", err.trim()));
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("backup bundle rename: {err}"));
    }
    Ok(())
}

fn manifest_table(picks: &[PrunePick<'_>]) -> String {
    let mut table = String::from("ref\tsha\tgrade\tcheck\n");
    for pick in picks {
        table.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            escape_cell(&pick.row.branch),
            pick.row.sha,
            pick.row.grade,
            pick.row.check
        ));
    }
    table
}

fn write_prune_backup(
    repo: &Path,
    trunk_sha: &str,
    picks: &[PrunePick<'_>],
    bundle_path: &Path,
    manifest_path: &Path,
    planned: &PlannedBackup,
) -> Result<(), String> {
    ensure_parent(manifest_path)?;
    let mut manifest = String::new();
    if planned.mode == BackupMode::ManifestOnly {
        manifest.push_str("# bundle: none\n");
        manifest.push_str("# bundle_mode: manifest-only\n");
        manifest.push_str(&format!("# trunk_sha: {trunk_sha}\n"));
    } else {
        bundle_create(repo, bundle_path, &planned.revs).map_err(|err| {
            if planned.mode == BackupMode::Full {
                format!("{err}\n{FULL_BUNDLE_HINT}")
            } else {
                err
            }
        })?;
        let bundle_sha = sha256_file(bundle_path)?;
        let bundle_bytes = fs::metadata(bundle_path)
            .map_err(|e| format!("stat {}: {e}", bundle_path.display()))?
            .len();
        manifest.push_str(&format!("# bundle: {}\n", bundle_path.display()));
        if planned.mode == BackupMode::Thin {
            manifest.push_str("# bundle_mode: thin\n");
            manifest.push_str(&format!("# bundle_base: {trunk_sha}\n"));
        } else {
            manifest.push_str("# bundle_mode: full\n");
        }
        manifest.push_str(&format!("# bundle_sha256: {bundle_sha}\n"));
        manifest.push_str(&format!("# bundle_bytes: {bundle_bytes}\n"));
        manifest.push_str(&format!("# trunk_sha: {trunk_sha}\n"));
    }
    manifest.push_str(&manifest_table(picks));
    if let Err(err) = write_text(manifest_path, &manifest) {
        if planned.mode != BackupMode::ManifestOnly {
            let _ = fs::remove_file(bundle_path);
        }
        return Err(err);
    }
    Ok(())
}

const FULL_BUNDLE_HINT: &str = "nothing was deleted. A git guard may refuse a bundle of the whole \
repository. Leave out --full-bundle to back up only the commits that are not on the trunk, or pass \
--no-bundle to write the manifest alone.";

fn backup_label(mode: BackupMode, bundle_path: &Path) -> String {
    if mode == BackupMode::ManifestOnly {
        "none".to_string()
    } else {
        bundle_path.display().to_string()
    }
}

fn mode_line(mode: BackupMode, bundle_path: &Path, trunk_sha: &str) -> String {
    match mode {
        BackupMode::ManifestOnly => "backup bundle: none (manifest-only)".to_string(),
        BackupMode::Thin => format!(
            "backup bundle: {} (thin {trunk_sha})",
            bundle_path.display()
        ),
        BackupMode::Full => format!("backup bundle: {} (full)", bundle_path.display()),
    }
}

fn push_delete_chunk(repo: &Path, remote: &str, picks: &[PrunePick<'_>]) -> Result<(), String> {
    let mut args = vec![
        "-c".to_string(),
        format!("remote.{remote}.mirror=false"),
        "push".to_string(),
        "--atomic".to_string(),
        remote.to_string(),
    ];
    for pick in picks {
        args.push(format!(
            "--force-with-lease=refs/heads/{}:{}",
            pick.short, pick.row.sha
        ));
        args.push(format!(":refs/heads/{}", pick.short));
    }
    let str_args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git_bytes(repo, &str_args)?;
    if out.status != 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("atomic remote prune failed: {}", err.trim()));
    }
    Ok(())
}

fn delete_local_refs(repo: &Path, picks: &[PrunePick<'_>]) -> Result<(), String> {
    let mut txn = Vec::new();
    txn.extend_from_slice(b"start\0");
    for pick in picks {
        txn.extend_from_slice(b"delete ");
        txn.extend_from_slice(&pick.full);
        txn.push(0);
        txn.extend_from_slice(pick.row.sha.as_bytes());
        txn.push(0);
    }
    txn.extend_from_slice(b"prepare\0commit\0");
    let mut cmd = kitline_core::gitenv::command();
    cmd.arg("--no-pager")
        .arg("-C")
        .arg(repo)
        .args(["update-ref", "--stdin", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn git update-ref: {e}"))?;
    let out = kitline_core::wait_output_with_timeout(
        child,
        Some(&txn),
        kitline_core::git_timeout(),
        "update-ref",
    )
    .map_err(|e| format!("wait git update-ref: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("atomic local prune failed: {}", err.trim()));
    }
    Ok(())
}

fn prune_drops(cli: &PruneCli) -> Result<(), String> {
    // Gate 1: Refuse to prune unless the plan verifies against the live repo.
    verify(&cli.plan)?;
    let text = fs::read_to_string(&cli.plan).map_err(|e| format!("bad plan: {e}"))?;
    let plan = parse_plan(&text)?;
    if plan.drops.is_empty() {
        println!("nothing to prune (0 DROP heads)");
        return Ok(());
    }
    if !plan.repo.exists() {
        return Err(format!(
            "cannot prune non-local repo path '{}' directly; clone a local mirror first",
            plan.repo.display()
        ));
    }
    // Select, and refuse a checked-out local branch, before any bundle or ref update.
    let picks = prune_picks(cli, &plan)?;
    if picks.is_empty() {
        println!("nothing to prune (0 matching DROP heads)");
        return Ok(());
    }
    for pick in &picks {
        if pick.row.sha.is_empty() || !is_hex_oid(&pick.row.sha) {
            return Err(format!(
                "DROP row {} has invalid sha '{}'",
                ref_text(&pick.full),
                pick.row.sha
            ));
        }
    }
    let explicit = cli.bundle.is_some() || cli.manifest.is_some();
    let backup_root = configured_backup_dir(cli.backup_dir.as_deref());
    let (bundle_path, manifest_path) = if explicit {
        let (default_bundle, default_manifest) = default_backup_paths(&cli.plan);
        (
            cli.bundle.clone().unwrap_or(default_bundle),
            cli.manifest.clone().unwrap_or(default_manifest),
        )
    } else {
        managed_backup_paths(&backup_root, &plan.repo, &cli.plan)?
    };
    let planned = plan_backup(&plan.repo, &plan.trunk_sha, &picks, bundle_choice(cli))?;

    if !cli.apply {
        print_prune_dry_run(&plan, cli, &picks, &bundle_path, &manifest_path, &planned);
        return Ok(());
    }

    // Backup covers only the rows this prune will delete.
    write_prune_backup(
        &plan.repo,
        &plan.trunk_sha,
        &picks,
        &bundle_path,
        &manifest_path,
        &planned,
    )?;
    if let Some(remote) = &cli.remote {
        let width = chunk_width(cli.chunk, picks.len());
        for batch in picks.chunks(width) {
            push_delete_chunk(&plan.repo, remote, batch)?;
        }
    } else {
        delete_local_refs(&plan.repo, &picks)?;
    }

    sweep_managed_backups(cli, explicit, &manifest_path, &bundle_path, &backup_root);

    println!(
        "pruned {} DROP heads (backup: {}, manifest: {})",
        picks.len(),
        backup_label(planned.mode, &bundle_path),
        manifest_path.display()
    );
    Ok(())
}

struct RetentionPolicy {
    max_age_days: u64,
    max_mb: u64,
    keep: usize,
    all: bool,
}

struct BackupItem {
    label: String,
    paths: Vec<PathBuf>,
    bytes: u64,
    mtime: SystemTime,
}

struct RetentionOutcome {
    kept: usize,
    removed: usize,
    freed: u64,
}

impl RetentionOutcome {
    fn line(&self, verb: &str) -> String {
        format!(
            "backups: kept {}, {verb} {}, freed {} bytes",
            self.kept, self.removed, self.freed
        )
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn abs_norm(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        normalize_path(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        normalize_path(&cwd.join(path))
    }
}

fn path_within(path: &Path, root: &Path) -> bool {
    let path = abs_norm(path);
    let root = abs_norm(root);
    path == root || path.starts_with(&root)
}

fn paths_match(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn retention_scan_root(explicit: bool, manifest: &Path, backup_root: &Path) -> Option<PathBuf> {
    if !explicit {
        return Some(backup_root.to_path_buf());
    }
    let parent = manifest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    path_within(parent, backup_root).then(|| parent.to_path_buf())
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                out.push(entry.path());
            }
        }
    }
}

fn file_bytes(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

fn file_mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(UNIX_EPOCH)
}

struct BackupParts {
    bundle: Option<PathBuf>,
    tsv: Option<PathBuf>,
}

fn backup_key(path: &Path) -> Option<(PathBuf, bool)> {
    let name = path.file_name()?.to_str()?;
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if let Some(stem) = name.strip_suffix(".prune-backup.tsv") {
        return Some((parent.join(format!("{stem}.prune-backup")), false));
    }
    if let Some(stem) = name.strip_suffix(".prune-backup.bundle") {
        return Some((parent.join(format!("{stem}.prune-backup")), true));
    }
    if let Some(stem) = name.strip_suffix(".bundle") {
        return Some((parent.join(stem), true));
    }
    if let Some(stem) = name.strip_suffix(".tsv") {
        return Some((parent.join(stem), false));
    }
    None
}

fn scan_backups(root: &Path) -> Vec<BackupItem> {
    if !root.exists() {
        return Vec::new();
    }
    let mut files = Vec::new();
    walk_files(root, &mut files);
    let mut grouped: std::collections::BTreeMap<PathBuf, BackupParts> =
        std::collections::BTreeMap::new();
    for path in files {
        let Some((key, is_bundle)) = backup_key(&path) else {
            continue;
        };
        let entry = grouped.entry(key).or_insert(BackupParts {
            bundle: None,
            tsv: None,
        });
        if is_bundle {
            entry.bundle = Some(path);
        } else {
            entry.tsv = Some(path);
        }
    }
    let mut items = Vec::new();
    for (key, parts) in grouped {
        let prune_named = key
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".prune-backup"));
        let paired = parts.bundle.is_some() && parts.tsv.is_some();
        if !paired && !prune_named {
            continue;
        }
        if parts.bundle.is_none() && parts.tsv.is_none() {
            continue;
        }
        let mut paths = Vec::new();
        if let Some(bundle) = parts.bundle {
            paths.push(bundle);
        }
        if let Some(tsv) = parts.tsv {
            paths.push(tsv);
        }
        let bytes = paths.iter().map(|path| file_bytes(path)).sum();
        let mtime = paths
            .iter()
            .map(|path| file_mtime(path))
            .max()
            .unwrap_or(UNIX_EPOCH);
        items.push(BackupItem {
            label: key.display().to_string(),
            paths,
            bytes,
            mtime,
        });
    }
    items
}

fn item_protected(item: &BackupItem, protect: &[PathBuf]) -> bool {
    item.paths
        .iter()
        .any(|path| protect.iter().any(|kept| paths_match(path, kept)))
}

fn select_removals(
    items: &[BackupItem],
    policy: &RetentionPolicy,
    protect: &[PathBuf],
) -> Vec<usize> {
    if policy.all {
        return items
            .iter()
            .enumerate()
            .filter(|(_, item)| !item_protected(item, protect))
            .map(|(index, _)| index)
            .collect();
    }
    let max_age = Duration::from_secs(policy.max_age_days.saturating_mul(86_400));
    let now = SystemTime::now();
    let mut newest_first: Vec<usize> = (0..items.len()).collect();
    newest_first.sort_by(|&left, &right| {
        items[right]
            .mtime
            .cmp(&items[left].mtime)
            .then_with(|| items[left].label.cmp(&items[right].label))
    });
    let mut remove = Vec::new();
    let mut survivors = Vec::new();
    for index in newest_first {
        if item_protected(&items[index], protect) {
            survivors.push(index);
            continue;
        }
        let age = now.duration_since(items[index].mtime).unwrap_or_default();
        if age > max_age {
            remove.push(index);
        } else {
            survivors.push(index);
        }
    }
    let mut kept_n = 0usize;
    let mut counted = Vec::new();
    for index in survivors {
        if item_protected(&items[index], protect) {
            counted.push(index);
            kept_n += 1;
            continue;
        }
        if kept_n >= policy.keep {
            remove.push(index);
            continue;
        }
        counted.push(index);
        kept_n += 1;
    }
    trim_to_budget(
        items,
        counted,
        policy.max_mb.saturating_mul(1024 * 1024),
        protect,
        &mut remove,
    );
    remove
}

fn trim_to_budget(
    items: &[BackupItem],
    mut counted: Vec<usize>,
    limit: u64,
    protect: &[PathBuf],
    remove: &mut Vec<usize>,
) {
    let mut total: u64 = counted.iter().map(|&index| items[index].bytes).sum();
    if total <= limit {
        return;
    }
    counted.sort_by(|&left, &right| {
        items[left]
            .mtime
            .cmp(&items[right].mtime)
            .then_with(|| items[left].label.cmp(&items[right].label))
    });
    for index in counted {
        if total <= limit {
            break;
        }
        if item_protected(&items[index], protect) {
            continue;
        }
        total = total.saturating_sub(items[index].bytes);
        remove.push(index);
    }
}

fn remove_empty_subdirs(start: &Path, preserve: &Path) {
    fn walk(dir: &Path, preserve: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() || !kind.is_dir() {
                continue;
            }
            walk(&entry.path(), preserve);
        }
        if dir == preserve {
            return;
        }
        let Ok(mut left) = fs::read_dir(dir) else {
            return;
        };
        if left.next().is_none() {
            let _ = fs::remove_dir(dir);
        }
    }
    if start.exists() {
        walk(start, preserve);
    }
}

fn sweep_managed_backups(
    cli: &PruneCli,
    explicit: bool,
    manifest_path: &Path,
    bundle_path: &Path,
    backup_root: &Path,
) {
    if cli.no_auto_prune_backups {
        return;
    }
    let Some(scan) = retention_scan_root(explicit, manifest_path, backup_root) else {
        return;
    };
    let policy = RetentionPolicy {
        max_age_days: cli.keep_backups_days,
        max_mb: cli.max_backup_mb,
        keep: cli.keep_backups_count,
        all: false,
    };
    let protected = vec![manifest_path.to_path_buf(), bundle_path.to_path_buf()];
    match retain_backups(&scan, backup_root, &policy, &protected, true) {
        Ok(outcome) => println!("{}", outcome.line("removed")),
        Err(err) => eprintln!("triage: backup retention: {err}"),
    }
}

fn retain_backups(
    scan_root: &Path,
    preserve_root: &Path,
    policy: &RetentionPolicy,
    protect: &[PathBuf],
    delete: bool,
) -> Result<RetentionOutcome, String> {
    let items = scan_backups(scan_root);
    let doomed = select_removals(&items, policy, protect);
    let mut freed = 0u64;
    for index in &doomed {
        freed = freed.saturating_add(items[*index].bytes);
    }
    if delete {
        for index in &doomed {
            for path in &items[*index].paths {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(format!("remove {}: {err}", path.display()));
                    }
                }
            }
        }
        remove_empty_subdirs(scan_root, preserve_root);
    }
    Ok(RetentionOutcome {
        kept: items.len().saturating_sub(doomed.len()),
        removed: doomed.len(),
        freed,
    })
}

enum ScratchClass {
    Live { pid: u32 },
    Dead { pid: u32 },
    Legacy,
}

struct ScratchHit {
    path: PathBuf,
    class: ScratchClass,
    bytes: u64,
    remove: bool,
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if Path::new("/proc").is_dir() {
        return Path::new(&format!("/proc/{pid}")).exists();
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn read_pid_file(path: &Path) -> Option<u32> {
    let text = fs::read_to_string(path).ok()?;
    let pid = text.trim();
    if pid.is_empty() {
        return None;
    }
    pid.parse().ok()
}

fn scratch_prefix(name: &str) -> bool {
    if name.starts_with("kitline-triage-test-") {
        return false;
    }
    name.starts_with("kitline-triage-") || name.starts_with("kitline-merge-")
}

fn older_than(path: &Path, age: Duration) -> bool {
    let modified = file_mtime(path);
    SystemTime::now()
        .duration_since(modified)
        .unwrap_or_default()
        > age
}

fn dir_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                total = total.saturating_add(file_bytes(&entry.path()));
            }
        }
    }
    total
}

fn scratch_hits(all: bool) -> Vec<ScratchHit> {
    let temp = std::env::temp_dir();
    let Ok(entries) = fs::read_dir(&temp) else {
        return Vec::new();
    };
    let legacy_age = Duration::from_secs(2 * 60 * 60);
    let mut hits = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !scratch_prefix(name) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() || !kind.is_dir() {
            continue;
        }
        let path = entry.path();
        let (class, remove) = classify_scratch(&path, all, legacy_age);
        hits.push(ScratchHit {
            bytes: dir_bytes(&path),
            path,
            class,
            remove,
        });
    }
    hits.sort_by(|left, right| left.path.cmp(&right.path));
    hits
}

fn classify_scratch(path: &Path, all: bool, legacy_age: Duration) -> (ScratchClass, bool) {
    let pid_path = path.join("kitline.pid");
    let class = if pid_path.is_file() {
        match read_pid_file(&pid_path) {
            Some(pid) if pid_alive(pid) => ScratchClass::Live { pid },
            Some(pid) => ScratchClass::Dead { pid },
            None => ScratchClass::Legacy,
        }
    } else {
        ScratchClass::Legacy
    };
    let remove = match class {
        ScratchClass::Live { .. } => false,
        ScratchClass::Dead { .. } => true,
        ScratchClass::Legacy => all || older_than(path, legacy_age),
    };
    (class, remove)
}

fn sweep_stale_scratch(all: bool) {
    for hit in scratch_hits(all) {
        if !hit.remove {
            continue;
        }
        let _ = fs::remove_dir_all(&hit.path);
    }
}

fn scratch_class_line(hit: &ScratchHit) -> String {
    let state = match hit.class {
        ScratchClass::Live { pid } => format!("live pid {pid}"),
        ScratchClass::Dead { pid } => format!("dead pid {pid}"),
        ScratchClass::Legacy => "legacy".to_string(),
    };
    format!("scratch: {state} {}", hit.path.display())
}

fn delete_scratch(hits: &[ScratchHit]) -> Result<(usize, u64), String> {
    let mut removed = 0usize;
    let mut freed = 0u64;
    for hit in hits {
        if !hit.remove {
            continue;
        }
        match fs::remove_dir_all(&hit.path) {
            Ok(()) => {
                removed += 1;
                freed = freed.saturating_add(hit.bytes);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("remove {}: {err}", hit.path.display())),
        }
    }
    Ok((removed, freed))
}

fn count_line(noun: &str, count: usize) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn triage_backups(cli: &BackupsCli) -> Result<(), String> {
    if cli.apply && !cli.prune {
        return Err("--apply requires --prune".into());
    }
    let dir = configured_backup_dir(cli.dir.as_deref());
    let policy = RetentionPolicy {
        max_age_days: cli.max_age,
        max_mb: cli.max_mb,
        keep: cli.keep,
        all: cli.all && cli.prune,
    };
    let items = scan_backups(&dir);
    let total: u64 = items.iter().map(|item| item.bytes).sum();
    if !cli.prune {
        println!(
            "backups: {} items, {total} bytes in {}",
            items.len(),
            dir.display()
        );
        for item in &items {
            println!("  {}  {}", item.bytes, item.paths[0].display());
        }
        if cli.include_scratch {
            for hit in scratch_hits(false) {
                println!("{}", scratch_class_line(&hit));
            }
        }
        return Ok(());
    }
    let outcome = retain_backups(&dir, &dir, &policy, &[], cli.apply)?;
    let verb = if cli.apply { "removed" } else { "would remove" };
    println!("{}", outcome.line(verb));
    if cli.include_scratch {
        let hits = scratch_hits(cli.all);
        let selected: Vec<&ScratchHit> = hits.iter().filter(|hit| hit.remove).collect();
        let scratch_bytes: u64 = selected.iter().map(|hit| hit.bytes).sum();
        if cli.apply {
            let (removed, freed) = delete_scratch(&hits)?;
            println!(
                "scratch: removed {}, freed {freed} bytes",
                count_line("dir", removed)
            );
        } else {
            println!(
                "scratch: would remove {}, freeing {scratch_bytes} bytes",
                count_line("dir", selected.len())
            );
            for hit in selected {
                println!("  {}", hit.path.display());
            }
        }
    }
    Ok(())
}

/// Drop a head that another selected head already holds, so a pile of
/// branches loses the names that add nothing. Two heads at one tip lose the
/// later name within one ref class (`same tip as`): a local head, then the
/// primary remote, then any other remote. A secondary remote never drops a
/// local head or a primary-remote head. With `strict` (`--drop-held`), a head
/// whose tip another eligible head contains drops too (`contained in`);
/// without it a stack keeps its parent. The trunk does not count as a holder:
/// a head the trunk holds is already `ancestor`. Kept and dropped rows are left.
fn drop_contained(
    repo: &Path,
    heads: &[Head],
    trunk_ref: &[u8],
    primary_remote: &str,
    strict: bool,
    rows: &mut [Row],
) -> Result<(), String> {
    let trunk_short = short_of(trunk_ref).to_vec();
    for row in rows.iter_mut() {
        if matches!(row.bucket, Bucket::Keep | Bucket::Drop) {
            continue;
        }
        // The trunk under another remote, or as a local head, is the trunk.
        if short_of(&row.branch) == trunk_short.as_slice() {
            continue;
        }
        let Some(other) = contained_by(
            repo,
            heads,
            trunk_ref,
            primary_remote,
            &row.branch,
            &row.sha,
        )?
        else {
            continue;
        };
        if other.sha != row.sha && !strict {
            continue;
        }
        let kind = if other.sha == row.sha {
            "same tip as"
        } else {
            "contained in"
        };
        row.grade = "contained".to_string();
        row.bucket = Bucket::Drop;
        row.check = "contained".to_string();
        row.evidence = format!(
            "{kind} {} {}",
            escape_cell(holder_label(&other.name)),
            other.sha
        );
        row.reason = "held by another head".to_string();
    }
    Ok(())
}

/// Local heads outrank `--remote`. Every other remote ranks last, so `fork`
/// cannot beat `origin` just because its name sorts first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RefClass {
    Local,
    Primary,
    Secondary,
}

fn ref_class(name: &[u8], primary_remote: &str) -> RefClass {
    if name.starts_with(b"refs/heads/") {
        return RefClass::Local;
    }
    let Some(rest) = name.strip_prefix(b"refs/remotes/") else {
        return RefClass::Secondary;
    };
    let remote = primary_remote.as_bytes();
    if !remote.is_empty()
        && rest.len() > remote.len()
        && rest.starts_with(remote)
        && rest[remote.len()] == b'/'
    {
        RefClass::Primary
    } else {
        RefClass::Secondary
    }
}

/// `keeper` wins a same-tip tie against `other`.
fn same_tip_beats(keeper: &[u8], other: &[u8], primary_remote: &str) -> bool {
    let keeper_class = ref_class(keeper, primary_remote);
    let other_class = ref_class(other, primary_remote);
    keeper_class < other_class || (keeper_class == other_class && keeper < other)
}

/// A secondary remote must not drop a local head or the primary remote.
fn holder_may_drop(holder: &[u8], name: &[u8], primary_remote: &str) -> bool {
    ref_class(holder, primary_remote) != RefClass::Secondary
        || ref_class(name, primary_remote) == RefClass::Secondary
}

/// `refs/remotes/<remote>/<branch>` is cited as `<remote>/<branch>`. A local
/// head keeps the short branch name (`twin-a`, `child`).
fn holder_label(name: &[u8]) -> &[u8] {
    if let Some(rest) = name.strip_prefix(b"refs/remotes/") {
        if rest.contains(&b'/') {
            return rest;
        }
    }
    short_of(name)
}

/// The selected head that holds `sha`, other than `name` and the trunk: an
/// eligible head whose tip strictly contains it first, else the best same-tip
/// head. Same-tip order is ref class, then name. One `for-each-ref --contains`
/// per call.
fn contained_by<'h>(
    repo: &Path,
    heads: &'h [Head],
    trunk_ref: &[u8],
    primary_remote: &str,
    name: &[u8],
    sha: &str,
) -> Result<Option<&'h Head>, String> {
    let listed = git_ok(
        repo,
        &[
            "for-each-ref",
            "--contains",
            sha,
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let holders: HashSet<&[u8]> = listed.lines().map(str::as_bytes).collect();
    let mut same: Option<&Head> = None;
    for other in heads {
        if other.name == name || other.name == trunk_ref || !holders.contains(other.name.as_slice())
        {
            continue;
        }
        if !holder_may_drop(&other.name, name, primary_remote) {
            continue;
        }
        if other.sha != sha {
            return Ok(Some(other));
        }
        let beats_current = same
            .map(|cur| same_tip_beats(&other.name, &cur.name, primary_remote))
            .unwrap_or(true);
        if beats_current && same_tip_beats(&other.name, name, primary_remote) {
            same = Some(other);
        }
    }
    Ok(same)
}

fn commit_tree(repo: &Path, sha: &str) -> Result<String, String> {
    git_ok(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{sha}^{{tree}}"),
        ],
    )
}

fn worker_count(tasks: usize) -> usize {
    let avail = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    avail.min(8).min(tasks.max(1))
}

fn is_kept(head: &Head, trunk_ref: &[u8], keep: &[String]) -> bool {
    let short = short_of(&head.name);
    head.name == trunk_ref || keep.iter().any(|pat| glob_match(pat, short))
}

type ResumedRows = HashMap<(Vec<u8>, String), Row>;

fn classify_heads(
    ctx: &Ctx<'_>,
    heads: &[Head],
    keep: &[String],
    patches: &PatchStore,
    resumed: &ResumedRows,
    partial: Option<&Mutex<PartialPlan>>,
) -> Result<Vec<Row>, String> {
    let dupes = duplicate_tips(heads);
    // One worker grades each distinct tip. A resumed `(branch, sha)` is copied
    // through. Every finished row is appended before the worker takes the next head.
    let (mut slots, unique_indices) = index_pending(heads, resumed, &dupes);
    if unique_indices.is_empty() {
        return slots_ok(slots);
    }
    let workers = worker_count(unique_indices.len());
    if workers <= 1 || unique_indices.len() <= 1 {
        grade_serial(
            ctx,
            heads,
            keep,
            patches,
            &dupes,
            &mut slots,
            &unique_indices,
            partial,
        )?;
        return slots_ok(slots);
    }
    grade_parallel(
        ctx,
        heads,
        keep,
        patches,
        &dupes,
        &mut slots,
        &unique_indices,
        workers,
        partial,
    )?;
    slots_ok(slots)
}

fn index_pending(
    heads: &[Head],
    resumed: &ResumedRows,
    dupes: &HashSet<String>,
) -> (Vec<Option<Row>>, Vec<usize>) {
    let mut slots = Vec::with_capacity(heads.len());
    let mut unique_indices = Vec::new();
    let mut dupe_rep = HashSet::new();
    for (idx, head) in heads.iter().enumerate() {
        if let Some(row) = resumed.get(&resume_key(&head.name, &head.sha)) {
            slots.push(Some(row.clone()));
            continue;
        }
        slots.push(None);
        let fresh = !dupes.contains(&head.sha) || dupe_rep.insert(head.sha.as_str());
        if fresh {
            unique_indices.push(idx);
        }
    }
    (slots, unique_indices)
}

#[allow(clippy::too_many_arguments)]
fn grade_serial(
    ctx: &Ctx<'_>,
    heads: &[Head],
    keep: &[String],
    patches: &PatchStore,
    dupes: &HashSet<String>,
    slots: &mut [Option<Row>],
    unique_indices: &[usize],
    partial: Option<&Mutex<PartialPlan>>,
) -> Result<(), String> {
    for &idx in unique_indices {
        let batch = grade_slot(ctx, heads, keep, patches, dupes, slots, idx)?;
        record_rows(partial, &batch)?;
        for (i, row) in batch {
            slots[i] = Some(row);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn grade_parallel(
    ctx: &Ctx<'_>,
    heads: &[Head],
    keep: &[String],
    patches: &PatchStore,
    dupes: &HashSet<String>,
    slots: &mut [Option<Row>],
    unique_indices: &[usize],
    workers: usize,
    partial: Option<&Mutex<PartialPlan>>,
) -> Result<(), String> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let err_slot = Mutex::new(None::<String>);
    let produced = Mutex::new(Vec::<(usize, Row)>::new());
    let shared: &[Option<Row>] = slots;
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let failed = &failed;
            let err_slot = &err_slot;
            let produced = &produced;
            scope.spawn(|| {
                while !failed.load(std::sync::atomic::Ordering::Relaxed) {
                    let pos = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if pos >= unique_indices.len() {
                        break;
                    }
                    match grade_and_record(
                        ctx,
                        heads,
                        keep,
                        patches,
                        dupes,
                        shared,
                        unique_indices[pos],
                        partial,
                    ) {
                        Ok(batch) => produced
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .extend(batch),
                        Err(err) => {
                            failed.store(true, std::sync::atomic::Ordering::Relaxed);
                            keep_first_err(err_slot, err);
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(err) = err_slot
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .take()
    {
        return Err(err);
    }
    let done = {
        let mut guard = produced.lock().unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *guard)
    };
    for (idx, row) in done {
        slots[idx] = Some(row);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn grade_and_record(
    ctx: &Ctx<'_>,
    heads: &[Head],
    keep: &[String],
    patches: &PatchStore,
    dupes: &HashSet<String>,
    slots: &[Option<Row>],
    idx: usize,
    partial: Option<&Mutex<PartialPlan>>,
) -> Result<Vec<(usize, Row)>, String> {
    let batch = grade_slot(ctx, heads, keep, patches, dupes, slots, idx)?;
    record_rows(partial, &batch)?;
    Ok(batch)
}

fn slots_ok(slots: Vec<Option<Row>>) -> Result<Vec<Row>, String> {
    slots
        .into_iter()
        .map(|row| row.ok_or_else(|| "head classification aborted".to_string()))
        .collect()
}

fn keep_first_err(slot: &Mutex<Option<String>>, err: String) {
    let mut guard = slot.lock().unwrap_or_else(|poison| poison.into_inner());
    if guard.is_none() {
        *guard = Some(err);
    }
}

fn record_rows(partial: Option<&Mutex<PartialPlan>>, batch: &[(usize, Row)]) -> Result<(), String> {
    let Some(partial) = partial else {
        return Ok(());
    };
    let mut guard = partial.lock().unwrap_or_else(|err| err.into_inner());
    for (_, row) in batch {
        guard.push(row)?;
    }
    Ok(())
}

/// Grade `heads[idx]`. Duplicate tips are graded once; each uncached ref at
/// that sha is emitted here, before the caller stores the batch.
fn grade_slot(
    ctx: &Ctx<'_>,
    heads: &[Head],
    keep: &[String],
    patches: &PatchStore,
    dupes: &HashSet<String>,
    slots: &[Option<Row>],
    idx: usize,
) -> Result<Vec<(usize, Row)>, String> {
    let head = &heads[idx];
    if dupes.contains(&head.sha) {
        let any_open = heads.iter().enumerate().any(|(i, other)| {
            other.sha == head.sha && slots[i].is_none() && !is_kept(other, ctx.trunk_ref, keep)
        });
        let open = classify(ctx, head, !any_open, patches)?;
        let grade = ShaGrade::from_row(&open);
        let mut out = Vec::new();
        for (i, other) in heads.iter().enumerate() {
            if other.sha != head.sha || slots[i].is_some() {
                continue;
            }
            let kept = is_kept(other, ctx.trunk_ref, keep);
            out.push((i, grade.row_for(other, ctx, kept)));
        }
        return Ok(out);
    }
    let kept = is_kept(head, ctx.trunk_ref, keep);
    Ok(vec![(idx, classify(ctx, head, kept, patches)?)])
}

fn check_holds(
    ctx: &Ctx<'_>,
    sha: &str,
    check: &str,
    patches: &PatchStore,
) -> Result<bool, String> {
    match check {
        "ancestor" => return Ok(gitutil::is_ancestor(ctx.repo, sha, ctx.trunk_sha)),
        "tree-equal" => {
            let tree = commit_tree(ctx.repo, sha)?;
            let Some(trunk_commit) = ctx.marks.trees.get(&tree) else {
                return Ok(false);
            };
            return match merge_base(ctx.repo, ctx.trunk_sha, sha)? {
                Some(base) => Ok(!tree_taken_back(ctx, &base, trunk_commit)?),
                None => Ok(true),
            };
        }
        "rewritten-root" => {
            return match unrelated_rewritten_for(ctx, sha, patches)? {
                Rewritten::Drop(_) => Ok(true),
                _ => Ok(false),
            };
        }
        "change-id" | "subject" if !rewritten_holds(ctx, sha, check)? => return Ok(false),
        _ => {}
    }
    let merge = merge_outcome(
        ctx.repo,
        ctx.scratch_objects,
        ctx.trunk_sha,
        sha,
        ctx.merge_drivers,
    )?;
    let noop = merge.clean && merge.tree == ctx.trunk_tree;
    match check {
        "patch-equal" => {
            let cherries = cherry(ctx.repo, ctx.trunk_sha, sha, patches)?;
            let all = !cherries.is_empty() && cherries.iter().all(|c| c.upstream);
            Ok(all
                && (noop
                    || matches!(
                        patches_landed(ctx, sha, &cherries, patches)?,
                        Landing::InForce(_)
                    )))
        }
        "squash-equal" => {
            let Some(base) = merge_base(ctx.repo, ctx.trunk_sha, sha)? else {
                return Ok(false);
            };
            let Some((pid, commit)) = squash_hit(ctx.repo, &base, ctx.trunk_sha, sha, patches)?
            else {
                return Ok(false);
            };
            Ok(noop
                || matches!(
                    squash_landed(ctx, &base, sha, (&pid, &commit), patches)?,
                    Landing::InForce(_)
                ))
        }
        "change-id" | "subject" => {
            if noop {
                return Ok(true);
            }
            let Some(base) = merge_base(ctx.repo, ctx.trunk_sha, sha)? else {
                return Ok(false);
            };
            rewrite_in_force(ctx, &base, sha)
        }
        "no-op" => Ok(noop),
        _ => Ok(false),
    }
}

/// Fields of one tip that do not depend on the ref name. `open` is the grade
/// with `--keep` left off, so a second ref at the same sha does not recompute it.
struct ShaGrade {
    base: String,
    ahead: u64,
    behind: u64,
    author_old: String,
    author_new: String,
    author_new_epoch: i64,
    applies: String,
    builds: String,
    conflicts: String,
    grade: String,
    bucket: Bucket,
    check: String,
    evidence: String,
    dropped: String,
    reason: String,
}

impl ShaGrade {
    fn from_row(row: &Row) -> Self {
        Self {
            base: row.base.clone(),
            ahead: row.ahead,
            behind: row.behind,
            author_old: row.author_old.clone(),
            author_new: row.author_new.clone(),
            author_new_epoch: row.author_new_epoch,
            applies: row.applies.clone(),
            builds: row.builds.clone(),
            conflicts: row.conflicts.clone(),
            grade: row.grade.clone(),
            bucket: row.bucket,
            check: row.check.clone(),
            evidence: row.evidence.clone(),
            dropped: row.dropped.clone(),
            reason: row.reason.clone(),
        }
    }

    fn row_for(&self, head: &Head, ctx: &Ctx<'_>, kept: bool) -> Row {
        let (grade, bucket, check, evidence, dropped, reason) = if kept {
            let reason = if head.name == ctx.trunk_ref {
                "trunk"
            } else {
                "keep"
            };
            (
                "keep".to_string(),
                Bucket::Keep,
                String::new(),
                String::new(),
                String::new(),
                reason.to_string(),
            )
        } else {
            (
                self.grade.clone(),
                self.bucket,
                self.check.clone(),
                self.evidence.clone(),
                self.dropped.clone(),
                self.reason.clone(),
            )
        };
        Row {
            branch: head.name.clone(),
            sha: head.sha.clone(),
            base: self.base.clone(),
            ahead: self.ahead,
            behind: self.behind,
            author_old: self.author_old.clone(),
            author_new: self.author_new.clone(),
            author_new_epoch: self.author_new_epoch,
            grade,
            bucket,
            check,
            evidence,
            applies: self.applies.clone(),
            builds: if kept {
                String::new()
            } else {
                self.builds.clone()
            },
            conflicts: self.conflicts.clone(),
            dropped,
            reason,
        }
    }
}

fn duplicate_tips(heads: &[Head]) -> HashSet<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for head in heads {
        *counts.entry(head.sha.as_str()).or_default() += 1;
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(sha, _)| sha.to_string())
        .collect()
}

fn classify(ctx: &Ctx<'_>, head: &Head, kept: bool, patches: &PatchStore) -> Result<Row, String> {
    let short = short_of(&head.name);
    if !name_ok(short) {
        return Err(format!(
            "branch name {} cannot be stored in the plan",
            escape_cell(short)
        ));
    }
    let (ahead, behind) = gitutil::ahead_behind(ctx.repo, ctx.trunk_sha, &head.sha)
        .ok_or_else(|| format!("ahead/behind for {}", escape_cell(&head.name)))?;
    let (author_old, author_new, author_new_epoch) =
        author_range(ctx.repo, ctx.trunk_sha, &head.sha)?;
    let Some(base) = merge_base(ctx.repo, ctx.trunk_sha, &head.sha)? else {
        let decided = if kept {
            let reason = if head.name == ctx.trunk_ref {
                "trunk"
            } else {
                "keep"
            };
            plain("keep", Bucket::Keep, reason)
        } else {
            let head_tree = commit_tree(ctx.repo, &head.sha)?;
            if let Some(trunk_commit) = ctx.marks.trees.get(&head_tree) {
                drop_of(
                    "tree-equal",
                    format!("tree {head_tree} == {trunk_commit}"),
                    "tree equals trunk commit",
                )
            } else {
                match unrelated_rewritten_for(ctx, &head.sha, patches)? {
                    Rewritten::Drop(decision) => decision,
                    Rewritten::Partial(note) => with_note(
                        plain(
                            "unrelated-partial",
                            Bucket::Unsorted,
                            "unrelated history (partially on trunk)",
                        ),
                        Some(note),
                    ),
                    Rewritten::None => plain("unrelated", Bucket::Unsorted, "unrelated"),
                }
            }
        };
        return Ok(Row {
            branch: head.name.clone(),
            sha: head.sha.clone(),
            base: String::new(),
            ahead,
            behind,
            author_old,
            author_new,
            author_new_epoch,
            grade: decided.grade,
            bucket: decided.bucket,
            check: decided.check,
            evidence: decided.evidence,
            applies: "no".to_string(),
            builds: String::new(),
            conflicts: String::new(),
            dropped: decided.dropped,
            reason: decided.reason.to_string(),
        });
    };
    let merge = if ahead == 0 {
        Merge {
            clean: true,
            tree: ctx.trunk_tree.to_string(),
            conflicts: Vec::new(),
        }
    } else if let Some(cached) = ctx.merges.get(&head.sha) {
        cached.clone()
    } else {
        merge_outcome(
            ctx.repo,
            ctx.scratch_objects,
            ctx.trunk_sha,
            &head.sha,
            ctx.merge_drivers,
        )?
    };
    let applies = if merge.clean { "yes" } else { "no" };
    let conflicts = join_list(&merge.conflicts, ctx.max_list);
    let noop = merge.clean && merge.tree == ctx.trunk_tree;
    let decided = decide(ctx, head, kept, &base, &merge, noop, patches)?;
    let builds = grade_builds(ctx, head, decided.bucket, applies, &merge.tree)?;

    Ok(Row {
        branch: head.name.clone(),
        sha: head.sha.clone(),
        base,
        ahead,
        behind,
        author_old,
        author_new,
        author_new_epoch,
        grade: decided.grade,
        bucket: decided.bucket,
        check: decided.check,
        evidence: decided.evidence,
        applies: applies.to_string(),
        builds,
        conflicts,
        dropped: decided.dropped,
        reason: decided.reason.to_string(),
    })
}

fn grade_builds(
    ctx: &Ctx<'_>,
    head: &Head,
    bucket: Bucket,
    applies: &str,
    tree: &str,
) -> Result<String, String> {
    if ctx.check_cmd.is_none() || !matches!(bucket, Bucket::Rebase | Bucket::Rest) {
        return Ok(String::new());
    }
    if applies != "yes" {
        return Ok("skip".to_string());
    }
    if tree.is_empty() {
        return Err("check-cmd: merge tree is empty".into());
    }
    run_check(ctx, head, tree)
}

fn run_check(ctx: &Ctx<'_>, head: &Head, tree: &str) -> Result<String, String> {
    let cmd = ctx
        .check_cmd
        .ok_or_else(|| "check-cmd is not set".to_string())?;
    ensure_min_free(&std::env::temp_dir())?;
    let tmp = tempfile::Builder::new()
        .prefix("kitline-check-")
        .tempdir()
        .map_err(|e| format!("check-cmd: {e}"))?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("check-cmd: {e}"))?;
    let git_dir = tmp.path().join("repo.git");
    let wt = tmp.path().join("wt");
    fs::create_dir_all(git_dir.join("objects/info")).map_err(|e| format!("check-cmd: {e}"))?;
    fs::create_dir_all(git_dir.join("refs")).map_err(|e| format!("check-cmd: {e}"))?;
    fs::create_dir_all(&wt).map_err(|e| format!("check-cmd: {e}"))?;
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/kitline-check\n")
        .map_err(|e| format!("check-cmd: {e}"))?;
    let alternates = check_alternates(ctx)?;
    fs::write(git_dir.join("objects/info/alternates"), &alternates)
        .map_err(|e| format!("check-cmd: {e}"))?;
    checkout_check_tree(&git_dir, &wt, ctx, head, tree)?;
    git_in(&git_dir, &wt, &["checkout-index", "-a", "-f"])?;

    let mut child_cmd = Command::new("sh");
    child_cmd
        .args(["-c", cmd])
        .current_dir(&wt)
        .env("KITLINE_CHECK_BRANCH", OsStr::from_bytes(&head.name))
        .env("KITLINE_CHECK_SHA", &head.sha)
        .env("KITLINE_CHECK_TREE", tree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|name| name.starts_with("GIT_")) {
            child_cmd.env_remove(key);
        }
    }
    kitline_core::set_process_group(&mut child_cmd);
    let child = child_cmd.spawn().map_err(|e| format!("check-cmd: {e}"))?;
    match kitline_core::wait_pgrp_output_with_timeout(child, None, ctx.check_timeout, "check-cmd") {
        Ok(out) if out.status.success() => Ok("yes".to_string()),
        Ok(_) => Ok("no".to_string()),
        Err(err) if is_check_timeout(&err) => Ok("timeout".to_string()),
        Err(err) => Err(format!("check-cmd: {err}")),
    }
}

fn is_check_timeout(err: &kitline_core::Error) -> bool {
    if matches!(err, kitline_core::Error::Timeout(_)) {
        return true;
    }
    let text = err.to_string().to_ascii_lowercase();
    text.contains("timed out") || text.contains("timeout")
}

fn check_alternates(ctx: &Ctx<'_>) -> Result<Vec<u8>, String> {
    let mut alternates = Vec::new();
    if let Some(scratch) = ctx.scratch_objects {
        alternates.extend(alternate_line(scratch)?);
    }
    for slot in ctx.merge_slots {
        alternates.extend(alternate_line(slot)?);
    }
    alternates.extend(alternate_line(&objects_path(ctx.repo)?)?);
    Ok(alternates)
}

/// Check out `tree`. When that object is gone (a parallel slot dir was the
/// only copy, or a merge-driver hold was dropped), recompute the merge into
/// this private git dir and check that tree out instead.
fn checkout_check_tree(
    git_dir: &Path,
    wt: &Path,
    ctx: &Ctx<'_>,
    head: &Head,
    tree: &str,
) -> Result<(), String> {
    match git_in(git_dir, wt, &["read-tree", tree]) {
        Ok(()) => Ok(()),
        Err(missing) => {
            let oid = rewrite_merge_tree(git_dir, ctx.trunk_sha, &head.sha)
                .map_err(|err| format!("{missing}; {err}"))?;
            git_in(git_dir, wt, &["read-tree", &oid]).map_err(|err| format!("{missing}; {err}"))
        }
    }
}

fn rewrite_merge_tree(git_dir: &Path, trunk: &str, head: &str) -> Result<String, String> {
    let mut cmd = command();
    cmd.arg("--git-dir").arg(git_dir).args([
        "merge-tree",
        "--write-tree",
        "--end-of-options",
        trunk,
        head,
    ]);
    let out = spawn(cmd, None, "merge-tree")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let oid = text
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("");
    if out.status != 0 || !is_hex_oid(oid) {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("check-cmd merge-tree: {}", err.trim()));
    }
    Ok(oid.to_string())
}

fn alternate_line(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&b'\n') || bytes.contains(&b'\r') {
        return Err("objects path contains a newline".into());
    }
    let mut line = bytes.to_vec();
    line.push(b'\n');
    Ok(line)
}

fn git_in(git_dir: &Path, work_tree: &Path, args: &[&str]) -> Result<(), String> {
    let mut cmd = command();
    cmd.arg("--git-dir")
        .arg(git_dir)
        .arg("--work-tree")
        .arg(work_tree)
        .args(args);
    let label = args.first().copied().unwrap_or("git");
    let out = spawn(cmd, None, label)?;
    if out.status != 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("check-cmd {label}: {}", err.trim()));
    }
    Ok(())
}

struct Decision {
    grade: String,
    bucket: Bucket,
    check: String,
    evidence: String,
    dropped: String,
    reason: &'static str,
}

fn drop_of(grade: &str, evidence: String, reason: &'static str) -> Decision {
    Decision {
        grade: grade.to_string(),
        bucket: Bucket::Drop,
        check: grade.to_string(),
        evidence,
        dropped: String::new(),
        reason,
    }
}

fn plain(grade: &str, bucket: Bucket, reason: &'static str) -> Decision {
    Decision {
        grade: grade.to_string(),
        bucket,
        check: String::new(),
        evidence: String::new(),
        dropped: String::new(),
        reason,
    }
}

fn decide(
    ctx: &Ctx<'_>,
    head: &Head,
    kept: bool,
    base: &str,
    merge: &Merge,
    noop: bool,
    patches: &PatchStore,
) -> Result<Decision, String> {
    if kept {
        let reason = if head.name == ctx.trunk_ref {
            "trunk"
        } else {
            "keep"
        };
        return Ok(plain("keep", Bucket::Keep, reason));
    }
    if gitutil::is_ancestor(ctx.repo, &head.sha, ctx.trunk_sha) {
        return Ok(drop_of(
            "ancestor",
            format!("is-ancestor {} {}", head.sha, ctx.trunk_sha),
            "ancestor of trunk",
        ));
    }
    let cherries = cherry(ctx.repo, ctx.trunk_sha, &head.sha, patches)?;
    let all_up = !cherries.is_empty() && cherries.iter().all(|c| c.upstream);
    let some_up = cherries.iter().any(|c| c.upstream);
    let some_new = cherries.iter().any(|c| !c.upstream);
    if all_up && noop {
        return Ok(drop_of(
            "patch-equal",
            format!(
                "cherry {}; merge-tree {}",
                sha_list(&cherries, true, ctx.max_list),
                merge.tree
            ),
            "patch-equal and no-op",
        ));
    }
    if all_up {
        return Ok(match patches_landed(ctx, &head.sha, &cherries, patches)? {
            Landing::InForce(commits) => drop_of(
                "patch-equal",
                format!("landed {}", bound_list(&commits, ctx.max_list)),
                "patch-equal, changed on trunk later",
            ),
            Landing::TakenBack => plain("patch-equal", Bucket::Rest, "landed, then reverted"),
            Landing::Differs => plain("patch-equal", Bucket::Rest, "patch-equal without no-op"),
        });
    }
    if let Some((pid, commit)) = squash_hit(ctx.repo, base, ctx.trunk_sha, &head.sha, patches)? {
        if noop {
            return Ok(drop_of(
                "squash-equal",
                format!("patch-id {pid} {commit}; merge-tree {}", merge.tree),
                "squash-equal and no-op",
            ));
        }
        return Ok(
            match squash_landed(ctx, base, &head.sha, (&pid, &commit), patches)? {
                Landing::InForce(commits) => drop_of(
                    "squash-equal",
                    format!("landed {}", bound_list(&commits, ctx.max_list)),
                    "squash-equal, changed on trunk later",
                ),
                Landing::TakenBack => plain("squash-equal", Bucket::Rest, "landed, then reverted"),
                Landing::Differs => {
                    plain("squash-equal", Bucket::Rest, "squash-equal without no-op")
                }
            },
        );
    }
    let note = match rewritten_for(ctx, base, &head.sha)? {
        Rewritten::Drop(decision) => {
            if !noop && !rewrite_in_force(ctx, base, &head.sha)? {
                return Ok(Decision {
                    grade: decision.grade,
                    ..plain("", Bucket::Rest, "landed, then reverted")
                });
            }
            return Ok(decision);
        }
        Rewritten::Partial(text) => Some(text),
        Rewritten::None => None,
    };
    if !noop {
        let head_tree = commit_tree(ctx.repo, &head.sha)?;
        if let Some(trunk_commit) = ctx.marks.trees.get(&head_tree) {
            if tree_taken_back(ctx, base, trunk_commit)? {
                return Ok(plain("tree-equal", Bucket::Rest, "landed, then reverted"));
            }
            return Ok(drop_of(
                "tree-equal",
                format!("tree {head_tree} == {trunk_commit}"),
                "tree equals trunk commit",
            ));
        }
    }
    Ok(with_note(
        open_decision(noop, merge, some_up, some_new, &cherries, ctx.max_list),
        note,
    ))
}

/// What became of work whose patch id is on the trunk when merging the branch
/// again would still change something.
enum Landing {
    /// On the trunk line for line at the same places, and no later trunk
    /// commit takes it back.
    InForce(Vec<String>),
    TakenBack,
    /// The patch ids match, but the content does not.
    Differs,
}

/// Judge the trunk commits `landed` that have the patch id of `range`.
fn judge_landing(ctx: &Ctx<'_>, range: (&str, &str), landed: &[String]) -> Result<Landing, String> {
    let mut taken_back = false;
    for commit in landed {
        let parent = landed::before(ctx.repo, commit)?;
        if !landed::same_change(ctx.repo, range, (&parent, commit))? {
            continue;
        }
        if ctx
            .marks
            .reverts
            .in_force(ctx.repo, ctx.trunk_sha, commit)?
        {
            return Ok(Landing::InForce(vec![commit.clone()]));
        }
        taken_back = true;
    }
    Ok(if taken_back {
        Landing::TakenBack
    } else {
        Landing::Differs
    })
}

/// Trunk commits outside `branch` for each wanted patch id.
fn commits_with_patches(
    ctx: &Ctx<'_>,
    branch: &str,
    wanted: &HashSet<String>,
    patches: &PatchStore,
) -> Result<HashMap<String, Vec<String>>, String> {
    let range = format!("{branch}..{}", ctx.trunk_sha);
    let commits = rev_list(ctx.repo, &["--no-merges"], &range)?;
    patches.bulk_patches_for_commits(ctx.repo, &commits)?;
    let mut found: HashMap<String, Vec<String>> = HashMap::new();
    for commit in commits {
        if let Some(id) = patches
            .get(&commit)
            .flatten()
            .filter(|id| wanted.contains(id))
        {
            found.entry(id).or_default().push(commit);
        }
    }
    Ok(found)
}

/// Every commit of the branch landed on its own.
fn patches_landed(
    ctx: &Ctx<'_>,
    sha: &str,
    cherries: &[Cherry],
    patches: &PatchStore,
) -> Result<Landing, String> {
    if landed::merges_add_content(ctx.repo, ctx.trunk_sha, sha)? {
        return Ok(Landing::Differs);
    }
    let mut ids = Vec::with_capacity(cherries.len());
    for cherry in cherries {
        let Some(id) = patches.commit_patch(ctx.repo, &cherry.sha)? else {
            return Ok(Landing::Differs);
        };
        ids.push(id);
    }
    let on_trunk = commits_with_patches(ctx, sha, &ids.iter().cloned().collect(), patches)?;
    let mut commits = Vec::with_capacity(ids.len());
    for (cherry, id) in cherries.iter().zip(&ids) {
        let parent = landed::before(ctx.repo, &cherry.sha)?;
        let candidates = on_trunk.get(id).map_or(&[][..], Vec::as_slice);
        match judge_landing(ctx, (&parent, &cherry.sha), candidates)? {
            Landing::InForce(landed) => commits.extend(landed),
            other => return Ok(other),
        }
    }
    Ok(Landing::InForce(commits))
}

/// The branch landed as one commit. `hit` is a trunk commit with its patch id,
/// which may be a merge.
fn squash_landed(
    ctx: &Ctx<'_>,
    base: &str,
    sha: &str,
    (pid, hit): (&str, &str),
    patches: &PatchStore,
) -> Result<Landing, String> {
    let wanted = HashSet::from([pid.to_string()]);
    let mut on_trunk = commits_with_patches(ctx, sha, &wanted, patches)?;
    let mut candidates = on_trunk.remove(pid).unwrap_or_default();
    if !candidates.iter().any(|commit| commit == hit) {
        candidates.push(hit.to_string());
    }
    judge_landing(ctx, (base, sha), &candidates)
}

/// Whether the trunk took back the work that gave it the tree of the branch.
fn tree_taken_back(ctx: &Ctx<'_>, base: &str, trunk_commit: &str) -> Result<bool, String> {
    ctx.marks
        .reverts
        .taken_back_after(ctx.repo, ctx.trunk_sha, base, trunk_commit)
}

/// Whether each commit of a rewritten branch still has a trunk commit in force
/// with its change ids, or else with its subject. A subject does not tell which
/// of several trunk commits carried the work, so all of them must be in force.
fn rewrite_in_force(ctx: &Ctx<'_>, base: &str, sha: &str) -> Result<bool, String> {
    let shas = rev_list(ctx.repo, &["--no-merges"], &format!("{base}..{sha}"))?;
    for commit in log_commits(ctx.repo, &shas)? {
        let ids = ctx.marks.trailers_for(&commit.message)?.ids;
        let upstream = commit_upstream(&commit, ctx.marks)?;
        let landings: Vec<&Vec<String>> = match upstream {
            Upstream::Change => ids.iter().filter_map(|id| ctx.marks.ids.get(id)).collect(),
            Upstream::Subject => ctx
                .marks
                .subjects
                .get(&commit.subject)
                .into_iter()
                .collect(),
            Upstream::None => return Ok(false),
        };
        for on_trunk in landings {
            let by_id = matches!(upstream, Upstream::Change);
            let mut holds = false;
            for landed in on_trunk {
                holds = ctx
                    .marks
                    .reverts
                    .in_force(ctx.repo, ctx.trunk_sha, landed)?;
                if holds == by_id {
                    break;
                }
            }
            if !holds {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn open_decision(
    noop: bool,
    merge: &Merge,
    some_up: bool,
    some_new: bool,
    cherries: &[Cherry],
    max_list: usize,
) -> Decision {
    if noop {
        return drop_of(
            "no-op",
            format!("merge-tree {}", merge.tree),
            "merge-tree equals trunk",
        );
    }
    if some_up && some_new {
        return Decision {
            grade: "partial".to_string(),
            bucket: Bucket::Rebase,
            check: String::new(),
            evidence: String::new(),
            dropped: sha_list(cherries, true, max_list),
            reason: "partial upstream",
        };
    }
    if !merge.clean {
        return plain("open", Bucket::Rebase, "does not apply");
    }
    plain("open", Bucket::Rest, "applies")
}

fn with_note(mut decision: Decision, note: Option<String>) -> Decision {
    if let Some(text) = note {
        decision.evidence = text;
    }
    decision
}

fn bound_list(items: &[String], max_list: usize) -> String {
    if max_list == 0 || items.len() <= max_list {
        items.join(",")
    } else {
        let rest = items.len() - max_list;
        format!("{},+{rest} more", items[..max_list].join(","))
    }
}

fn is_more_summary(part: &str) -> bool {
    part.strip_prefix('+')
        .and_then(|s| s.strip_suffix(" more"))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn sha_list(cherries: &[Cherry], upstream: bool, max_list: usize) -> String {
    let shas: Vec<String> = cherries
        .iter()
        .filter(|c| c.upstream == upstream)
        .map(|c| c.sha.clone())
        .collect();
    bound_list(&shas, max_list)
}

fn join_list(items: &[String], max_list: usize) -> String {
    let mut items = items.to_vec();
    items.sort();
    items.dedup();
    bound_list(&items, max_list)
}

#[allow(clippy::too_many_arguments)]
fn render(
    repo: &Path,
    trunk: &str,
    remote: &str,
    trunk_sha: &str,
    include: &[String],
    exclude: &[String],
    snap: &str,
    rows: &[Row],
    check_cmd: Option<&str>,
) -> Result<String, String> {
    let repo = repo
        .to_str()
        .ok_or_else(|| "repo path is not utf-8".to_string())?;
    if repo.contains(['\n', '\r']) || trunk.contains(['\n', '\r']) || remote.contains(['\n', '\r'])
    {
        return Err("repo path, trunk, or remote contains a newline".into());
    }
    let mut buf = String::new();
    buf.push_str("#+title: kitline triage\n");
    buf.push_str(&format!("#+repo: {}\n", escape_cell(repo.as_bytes())));
    buf.push_str(&format!("#+trunk: {}\n", escape_cell(trunk.as_bytes())));
    buf.push_str(&format!("#+remote: {}\n", escape_cell(remote.as_bytes())));
    buf.push_str(&format!("#+trunk_sha: {trunk_sha}\n"));
    if let Some(cmd) = check_cmd {
        buf.push_str(&format!("#+check_cmd: {}\n", escape_cell(cmd.as_bytes())));
    }
    push_globs(&mut buf, "include", include);
    push_globs(&mut buf, "exclude", exclude);
    buf.push_str(&format!("#+snapshot: {snap}\n"));
    buf.push_str(&format!("#+version: {}\n", env!("CARGO_PKG_VERSION")));
    for bucket in [
        Bucket::Keep,
        Bucket::Drop,
        Bucket::Rebase,
        Bucket::Rest,
        Bucket::Unsorted,
    ] {
        let n = rows.iter().filter(|r| r.bucket == bucket).count();
        buf.push_str(&format!("#+{}: {n}\n", bucket.key()));
    }
    buf.push('\n');
    for bucket in [
        Bucket::Keep,
        Bucket::Drop,
        Bucket::Rebase,
        Bucket::Rest,
        Bucket::Unsorted,
    ] {
        emit_bucket(&mut buf, rows, bucket);
    }
    Ok(buf)
}

fn emit_bucket(buf: &mut String, rows: &[Row], bucket: Bucket) {
    let mut mine: Vec<&Row> = rows.iter().filter(|r| r.bucket == bucket).collect();
    mine.sort_by(|a, b| {
        b.author_new_epoch
            .cmp(&a.author_new_epoch)
            .then_with(|| a.branch.cmp(&b.branch))
    });
    buf.push_str(&format!("* {}\n", bucket.title()));
    buf.push_str(&header_row());
    buf.push('\n');
    buf.push_str(&separator(COLS.len()));
    buf.push('\n');
    for row in mine {
        buf.push_str(&data_row(row));
        buf.push('\n');
    }
    buf.push('\n');
}

fn header_row() -> String {
    header_of(COLS)
}

fn header_of(cols: &[&str]) -> String {
    let mut s = String::from("|");
    for col in cols {
        s.push(' ');
        s.push_str(col);
        s.push_str(" |");
    }
    s
}

fn join_cells(cells: &[String]) -> String {
    let mut s = String::from("|");
    for cell in cells {
        s.push(' ');
        s.push_str(cell);
        s.push_str(" |");
    }
    s
}

fn separator(n: usize) -> String {
    let mut s = String::from("|");
    for _ in 0..n {
        s.push_str("---|");
    }
    s
}

fn data_row(row: &Row) -> String {
    let ahead = row.ahead.to_string();
    let behind = row.behind.to_string();
    let cells = [
        escape_cell(&row.branch),
        escape_cell(row.sha.as_bytes()),
        escape_cell(row.base.as_bytes()),
        escape_cell(ahead.as_bytes()),
        escape_cell(behind.as_bytes()),
        escape_cell(row.author_old.as_bytes()),
        escape_cell(row.author_new.as_bytes()),
        escape_cell(row.grade.as_bytes()),
        escape_cell(row.check.as_bytes()),
        escape_cell(row.evidence.as_bytes()),
        escape_cell(row.applies.as_bytes()),
        escape_cell(row.builds.as_bytes()),
        escape_cell(row.conflicts.as_bytes()),
        escape_cell(row.dropped.as_bytes()),
        escape_cell(row.reason.as_bytes()),
    ];
    join_cells(&cells)
}

struct PlanRow {
    branch: Vec<u8>,
    sha: String,
    base: String,
    ahead: String,
    behind: String,
    dropped: String,
    /// Empty when the plan predates the `builds` column.
    builds: String,
}

struct Parsed {
    repo: PathBuf,
    trunk: String,
    remote: String,
    trunk_sha: String,
    snapshot: String,
    include: Vec<String>,
    exclude: Vec<String>,
    drops: Vec<DropRow>,
    rows: Vec<PlanRow>,
}

fn parse_plan(text: &str) -> Result<Parsed, String> {
    let mut repo = String::new();
    let mut trunk = String::new();
    let mut remote = String::from("origin");
    let mut trunk_sha = String::new();
    let mut snapshot = String::new();
    let mut include = Vec::new();
    let mut exclude = Vec::new();
    let mut section = String::new();
    let mut header: Vec<String> = Vec::new();
    let mut drops = Vec::new();
    let mut rows = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#+") {
            if let Some((key, value)) = rest.split_once(':') {
                // The separator after the keyword is one ASCII space.
                // Unicode whitespace in the value is part of the name.
                let value = value.strip_prefix(' ').unwrap_or(value);
                match key {
                    "repo" => repo = header_text(value)?,
                    "trunk" => trunk = header_text(value)?,
                    "remote" => remote = header_text(value)?,
                    "trunk_sha" => trunk_sha = header_text(value)?,
                    "snapshot" => snapshot = header_text(value)?,
                    "include" => include.push(header_text(value)?),
                    "exclude" => exclude.push(header_text(value)?),
                    _ => {}
                }
            }
            continue;
        }
        if let Some(title) = line.strip_prefix("* ") {
            section = title.trim().to_string();
            header.clear();
            continue;
        }
        if !line.starts_with('|') {
            continue;
        }
        let cells = cells(line);
        if cells.is_empty() || cells.iter().all(|c| !c.is_empty() && dash(c)) {
            continue;
        }
        if header.is_empty() {
            header = cells;
            continue;
        }
        let mut branch = Vec::new();
        let mut grade = String::new();
        let mut check = String::new();
        let mut sha = String::new();
        let mut base = String::new();
        let mut ahead = String::new();
        let mut behind = String::new();
        let mut dropped = String::new();
        let mut builds = String::new();
        for (i, cell) in cells.iter().enumerate() {
            let Some(name) = header.get(i) else {
                continue;
            };
            match name.as_str() {
                "branch" => branch = unescape_cell(cell)?,
                "grade" => grade = cell_string(cell)?,
                "check" => check = cell_string(cell)?,
                "sha" => sha = cell_string(cell)?,
                "base" => base = cell_string(cell)?,
                "ahead" => ahead = cell_string(cell)?,
                "behind" => behind = cell_string(cell)?,
                "dropped" => dropped = cell_string(cell)?,
                "builds" => builds = cell_string(cell)?,
                _ => {}
            }
        }
        if branch.is_empty() {
            if section == "DROP" {
                return Err("DROP row has no branch".into());
            }
            return Err("row has no branch".into());
        }
        if section == "DROP" {
            drops.push(DropRow {
                branch: branch.clone(),
                sha: sha.clone(),
                grade,
                check,
            });
        }
        rows.push(PlanRow {
            branch,
            sha,
            base,
            ahead,
            behind,
            dropped,
            builds,
        });
    }
    if repo.is_empty() || trunk.is_empty() {
        return Err("plan is missing repo or trunk".into());
    }
    Ok(Parsed {
        repo: PathBuf::from(repo),
        trunk,
        remote,
        trunk_sha,
        snapshot,
        include,
        exclude,
        drops,
        rows,
    })
}

fn push_globs(buf: &mut String, key: &str, globs: &[String]) {
    for pat in globs {
        buf.push_str(&format!("#+{key}: {}\n", escape_cell(pat.as_bytes())));
    }
}

fn plan_repo(field: &str, branch: &str, plan: &str, repo: &str) -> String {
    if branch.is_empty() {
        format!("{field}: plan {plan} repo {repo}")
    } else {
        format!("{field} {branch}: plan {plan} repo {repo}")
    }
}

fn same_count(plan: &str, repo: u64) -> bool {
    plan.parse::<u64>().ok() == Some(repo)
}

fn repo_holds(
    repo: &Path,
    trunk_ref: &[u8],
    trunk_sha: &str,
    plan: &Parsed,
    failed: &mut Vec<String>,
) -> Result<(), String> {
    let verified = commit_oids(repo, &cited_commits(plan))?;
    if plan.trunk_sha != trunk_sha {
        failed.push(plan_repo("trunk_sha", "", &plan.trunk_sha, trunk_sha));
    } else if !plan.trunk_sha.is_empty() && !verified.contains(&plan.trunk_sha) {
        failed.push(plan_repo("trunk_sha", "", &plan.trunk_sha, "unresolved"));
    }
    // The globs stored on `#+include` and `#+exclude`. Empty lists select every head.
    let heads = selected_heads(repo, trunk_ref, &plan.include, &plan.exclude)?;
    let live_snap = snapshot(&heads);
    if plan.snapshot != live_snap {
        failed.push(plan_repo("snapshot", "", &plan.snapshot, &live_snap));
    }
    for row in &plan.rows {
        let branch = escape_cell(&row.branch);
        let full = head_ref(&row.branch);
        if let Some(tip) = live_tip(repo, &full)? {
            if row.sha != tip {
                failed.push(plan_repo("sha", &branch, &row.sha, &tip));
            } else if !verified.contains(&row.sha) {
                failed.push(plan_repo("sha", &branch, &row.sha, "unresolved"));
            }
            match gitutil::ahead_behind(repo, trunk_sha, &tip) {
                Some((ahead, behind)) => {
                    if !same_count(&row.ahead, ahead) {
                        failed.push(plan_repo("ahead", &branch, &row.ahead, &ahead.to_string()));
                    }
                    if !same_count(&row.behind, behind) {
                        failed.push(plan_repo(
                            "behind",
                            &branch,
                            &row.behind,
                            &behind.to_string(),
                        ));
                    }
                }
                None => {
                    failed.push(plan_repo("ahead", &branch, &row.ahead, "unresolved"));
                    failed.push(plan_repo("behind", &branch, &row.behind, "unresolved"));
                }
            }
        } else {
            failed.push(plan_repo("sha", &branch, &row.sha, "unresolved"));
            failed.push(plan_repo("ahead", &branch, &row.ahead, "unresolved"));
            failed.push(plan_repo("behind", &branch, &row.behind, "unresolved"));
        }
        if !row.base.is_empty() && !verified.contains(&row.base) {
            failed.push(plan_repo("base", &branch, &row.base, "unresolved"));
        }
        check_dropped(&branch, &row.dropped, &verified, failed);
    }
    Ok(())
}

fn cited_commits(plan: &Parsed) -> Vec<String> {
    let mut shas = Vec::new();
    if !plan.trunk_sha.is_empty() {
        shas.push(plan.trunk_sha.clone());
    }
    for row in &plan.rows {
        if !row.sha.is_empty() {
            shas.push(row.sha.clone());
        }
        if !row.base.is_empty() {
            shas.push(row.base.clone());
        }
        let parts = dropped_parts(&row.dropped);
        let last = parts.len().saturating_sub(1);
        for (i, part) in parts.iter().enumerate() {
            if is_more_summary(part) && i == last {
                continue;
            }
            shas.push((*part).to_string());
        }
    }
    shas
}

fn dropped_parts(dropped: &str) -> Vec<&str> {
    dropped.split(',').filter(|part| !part.is_empty()).collect()
}

fn check_dropped(
    branch: &str,
    dropped: &str,
    verified: &HashSet<String>,
    failed: &mut Vec<String>,
) {
    let parts = dropped_parts(dropped);
    let last = parts.len().saturating_sub(1);
    for (i, part) in parts.iter().enumerate() {
        if is_more_summary(part) {
            if i != last {
                failed.push(plan_repo("dropped", branch, part, "unresolved"));
            }
            continue;
        }
        if !verified.contains(*part) {
            failed.push(plan_repo("dropped", branch, part, "unresolved"));
        }
    }
}

/// One `git cat-file --batch-check` for every cited commit. A line of
/// `commit <sha>` means `{sha}^{commit}` peeled to that commit.
fn commit_oids(repo: &Path, shas: &[String]) -> Result<HashSet<String>, String> {
    let mut unique: Vec<&str> = shas
        .iter()
        .map(String::as_str)
        .filter(|sha| is_hex_oid(sha))
        .collect();
    unique.sort_unstable();
    unique.dedup();
    if unique.is_empty() {
        return Ok(HashSet::new());
    }
    let mut body = String::new();
    for sha in &unique {
        body.push_str(sha);
        body.push_str("^{commit}\n");
    }
    let out = git_feed(
        repo,
        &["cat-file", "--batch-check=%(objecttype) %(objectname)"],
        &body,
    )?;
    if out.status != 0 {
        return Err(format!(
            "cat-file: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ok = HashSet::with_capacity(unique.len());
    for (sha, line) in unique.iter().zip(text.lines()) {
        if line.trim() == format!("commit {sha}") {
            ok.insert((*sha).to_string());
        }
    }
    Ok(ok)
}

fn parse_order(text: &str) -> Result<Vec<Vec<u8>>, String> {
    let mut section = String::new();
    let mut refs = Vec::new();
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("* ") {
            section = title.trim().to_string();
            continue;
        }
        if section != "ORDER" || line.is_empty() {
            continue;
        }
        let Some((_, rest)) = line.split_once(". ") else {
            continue;
        };
        // ASCII space only. U+00A0 is a legal byte in a ref name.
        let mut parts = rest.split(' ').filter(|part| !part.is_empty());
        let Some(_verb) = parts.next() else {
            continue;
        };
        let Some(branch) = parts.next() else {
            continue;
        };
        refs.push(unescape_cell(branch)?);
    }
    Ok(refs)
}

fn order_holds(repo: &Path, text: &str, failed: &mut Vec<String>) -> Result<(), String> {
    let order = parse_order(text)?;
    let mut tips = Vec::with_capacity(order.len());
    for branch in order {
        let full = head_ref(&branch);
        let Some(tip) = live_tip(repo, &full)? else {
            failed.push(format!("order does not hold: {}", escape_cell(&branch)));
            continue;
        };
        tips.push((branch, tip));
    }
    for i in 0..tips.len() {
        for j in (i + 1)..tips.len() {
            if gitutil::strict_ancestor(repo, &tips[j].1, &tips[i].1) {
                failed.push(format!(
                    "order puts {} after {}",
                    escape_cell(&tips[j].0),
                    escape_cell(&tips[i].0)
                ));
            }
        }
    }
    Ok(())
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
    match std::str::from_utf8(&raw[start..end]) {
        Ok(text) => text.to_string(),
        Err(_) => String::new(),
    }
}

fn cell_string(cell: &str) -> Result<String, String> {
    let raw = unescape_cell(cell)?;
    String::from_utf8(raw).map_err(|_| "plan cell is not utf-8".to_string())
}

fn header_text(value: &str) -> Result<String, String> {
    let raw = unescape_cell(value)?;
    String::from_utf8(raw).map_err(|_| "plan header is not utf-8".to_string())
}

fn unescape_cell(cell: &str) -> Result<Vec<u8>, String> {
    let b = cell.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            out.push(b[i]);
            i += 1;
            continue;
        }
        if i + 1 >= b.len() {
            return Err("truncated escape in plan cell".into());
        }
        i += 1;
        match b[i] {
            b'\\' => out.push(b'\\'),
            b'|' => out.push(b'|'),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'0'..=b'7' => {
                if i + 2 >= b.len() {
                    return Err("truncated octal escape in plan cell".into());
                }
                let digits = &b[i..i + 3];
                if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                    return Err("bad octal escape in plan cell".into());
                }
                let val = u16::from(digits[0] - b'0') * 64
                    + u16::from(digits[1] - b'0') * 8
                    + u16::from(digits[2] - b'0');
                if val > 255 {
                    return Err("octal escape out of range".into());
                }
                out.push(val as u8);
                i += 2;
            }
            _ => return Err("unknown escape in plan cell".into()),
        }
        i += 1;
    }
    Ok(out)
}

fn escape_cell(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    let end = raw.len().saturating_sub(1);
    let mut i = 0;
    while i < raw.len() {
        // Escape a leading or trailing space so cell padding can be trimmed.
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

fn dash(cell: &str) -> bool {
    cell.chars().all(|c| c == '-' || c == '+')
}

fn selected_heads(
    repo: &Path,
    trunk_ref: &[u8],
    include: &[String],
    exclude: &[String],
) -> Result<Vec<Head>, String> {
    let mut heads = list_heads(repo, "refs/heads", trunk_ref, include, exclude)?;
    heads.extend(list_heads(
        repo,
        "refs/remotes",
        trunk_ref,
        include,
        exclude,
    )?);
    heads.sort_by(|a, b| a.name.cmp(&b.name));
    heads.dedup_by(|a, b| a.name == b.name);
    Ok(heads)
}

fn list_heads(
    repo: &Path,
    prefix: &str,
    trunk_ref: &[u8],
    include: &[String],
    exclude: &[String],
) -> Result<Vec<Head>, String> {
    let args = [
        OsStr::new("for-each-ref"),
        OsStr::new("--format=%(objectname)%00%(refname)"),
        OsStr::new("--end-of-options"),
        OsStr::new(prefix),
    ];
    let out = gitutil::git_raw(repo, &args);
    if out.status != 0 {
        return Err(format!("for-each-ref: {}", stderr_text(&out.stderr)));
    }
    let mut stdout = out.stdout;
    while stdout.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
        stdout.pop();
    }
    let mut heads = Vec::new();
    if stdout.is_empty() {
        return Ok(heads);
    }
    let prefix_bytes = prefix.as_bytes();
    for line in stdout.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(nul) = line.iter().position(|b| *b == 0) else {
            return Err("head line is not a sha and a ref".into());
        };
        let (sha, name) = (&line[..nul], &line[nul + 1..]);
        if !name.starts_with(prefix_bytes) {
            continue;
        }
        if remote_head_symref(name) {
            continue;
        }
        if sha.len() != 40 || !sha.iter().all(u8::is_ascii_hexdigit) {
            return Err(format!("head {} is not a commit sha", escape_cell(name)));
        }
        if !wanted(name, trunk_ref, include, exclude) {
            continue;
        }
        let sha = std::str::from_utf8(sha)
            .map_err(|_| format!("head {} is not a commit sha", escape_cell(name)))?;
        heads.push(Head {
            name: name.to_vec(),
            sha: sha.to_string(),
        });
    }
    Ok(heads)
}

/// `refs/remotes/<remote>/HEAD` is the symref, not a branch named HEAD.
fn remote_head_symref(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(b"refs/remotes/") else {
        return false;
    };
    let Some(slash) = rest.iter().position(|b| *b == b'/') else {
        return false;
    };
    &rest[slash + 1..] == b"HEAD"
}

fn matches_pattern(pat: &str, full: &[u8], short: &[u8]) -> bool {
    if pat.starts_with("refs/") {
        glob_match(pat, full)
    } else {
        glob_match(pat, short)
    }
}

fn wanted(full: &[u8], trunk_ref: &[u8], include: &[String], exclude: &[String]) -> bool {
    if full == trunk_ref {
        return true;
    }
    let short = short_of(full);
    if !include.is_empty() && !include.iter().any(|pat| matches_pattern(pat, full, short)) {
        return false;
    }
    !exclude.iter().any(|pat| matches_pattern(pat, full, short))
}

fn name_ok(name: &[u8]) -> bool {
    !name.is_empty()
        && !name.contains(&b' ')
        && !name.contains(&b'\n')
        && !name.contains(&b'\r')
        && !name.contains(&b'\t')
        && !name.contains(&b':')
}

fn short_of(name: &[u8]) -> &[u8] {
    if let Some(rest) = name.strip_prefix(b"refs/heads/") {
        return rest;
    }
    if let Some(rest) = name.strip_prefix(b"refs/remotes/") {
        if let Some(slash) = rest.iter().position(|b| *b == b'/') {
            return &rest[slash + 1..];
        }
    }
    name
}

fn head_ref(name: &[u8]) -> Vec<u8> {
    if name.starts_with(b"refs/") {
        name.to_vec()
    } else {
        let mut full = Vec::with_capacity(b"refs/heads/".len() + name.len());
        full.extend_from_slice(b"refs/heads/");
        full.extend_from_slice(name);
        full
    }
}

fn snapshot(heads: &[Head]) -> String {
    let mut order: Vec<&Head> = heads.iter().collect();
    order.sort_by(|a, b| a.name.cmp(&b.name).then(a.sha.cmp(&b.sha)));
    let mut hasher = Sha256::new();
    for head in order {
        hasher.update(&head.name);
        hasher.update(b" ");
        hasher.update(head.sha.as_bytes());
        hasher.update(b"\n");
    }
    format!("sha256:{}", hex(&hasher.finalize()))
}

fn stderr_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches([' ', '\t', '\n', '\r'])
        .to_string()
}

fn git_ref(repo: &Path, args: &[&str], spec: &[u8]) -> gitutil::GitRaw {
    let spec = OsStr::from_bytes(spec);
    let mut all: Vec<&OsStr> = args.iter().copied().map(OsStr::new).collect();
    all.push(spec);
    gitutil::git_raw(repo, &all)
}

fn merge_base(repo: &Path, left: &str, right: &str) -> Result<Option<String>, String> {
    let out = gitutil::git(repo, &["merge-base", "--end-of-options", left, right]);
    if out.status == 0 {
        let sha = out.stdout.trim();
        if sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(Some(sha.to_string()));
        }
        return Err(format!("merge-base {left} {right}: {sha}"));
    }
    if out.status == 1 && out.stderr.trim().is_empty() {
        return Ok(None);
    }
    Err(format!("merge-base {left} {right}: {}", out.stderr.trim()))
}

fn merge_bases(repo: &Path, left: &str, right: &str) -> Result<Vec<String>, String> {
    let out = gitutil::git(
        repo,
        &["merge-base", "--all", "--end-of-options", left, right],
    );
    if out.status == 1 && out.stderr.trim().is_empty() {
        return Ok(Vec::new());
    }
    if out.status != 0 {
        return Err(format!(
            "merge-base --all {left} {right}: {}",
            out.stderr.trim()
        ));
    }
    let mut shas = Vec::new();
    for line in out.stdout.lines() {
        let sha = line.trim();
        if sha.is_empty() {
            continue;
        }
        if sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
            shas.push(sha.to_string());
        } else {
            return Err(format!("merge-base --all {left} {right}: {sha}"));
        }
    }
    shas.sort();
    shas.dedup();
    Ok(shas)
}

fn author_range(repo: &Path, trunk: &str, branch: &str) -> Result<(String, String, i64), String> {
    let range = format!("{trunk}..{branch}");
    let text = git_ok(
        repo,
        &["log", "--format=%at %aI", "--end-of-options", &range],
    )?;
    let mut dates = parse_stamps(&text)?;
    if dates.is_empty() {
        let tip = git_ok(
            repo,
            &["log", "-1", "--format=%at %aI", "--end-of-options", branch],
        )?;
        dates = parse_stamps(&tip)?;
    }
    if dates.is_empty() {
        return Err(format!("author date for {branch}"));
    }
    dates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let old = &dates[0];
    let new = &dates[dates.len() - 1];
    Ok((old.1.clone(), new.1.clone(), new.0))
}

fn parse_stamps(text: &str) -> Result<Vec<(i64, String)>, String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((epoch, display)) = line.split_once(' ') else {
            return Err(format!("author date {line}"));
        };
        let epoch = epoch
            .parse::<i64>()
            .map_err(|_| format!("author date {line}"))?;
        out.push((epoch, canonical_stamp(display)));
    }
    Ok(out)
}

/// One RFC 3339 spelling for a stamp read from git.
///
/// `%aI` is strict ISO 8601. Git before 2.45 writes a zero offset as
/// `+00:00`; Git 2.45 and later write `Z`, which is the form ISO
/// 8601-1:2020 and the `time` crate's `Rfc3339` formatter use. Other
/// offsets stay `±HH:MM`.
fn canonical_stamp(display: &str) -> String {
    let head = display
        .strip_suffix("+00:00")
        .or_else(|| display.strip_suffix("-00:00"))
        .or_else(|| display.strip_suffix('Z'))
        .or_else(|| display.strip_suffix('z'));
    match head {
        Some(head) => format!("{head}Z"),
        None => display.to_string(),
    }
}

/// `git cherry trunk branch`, answered from bulk patch ids.
///
/// Each branch commit (merges left out, oldest first) is upstream when its
/// patch id equals that of a non-merge commit reachable from the trunk and not
/// from the branch. `git cherry` recomputes the trunk side for every branch;
/// here it is streamed once per trunk slice and shared across branches.
/// Without a merge base this falls back to `git cherry`.
fn cherry(
    repo: &Path,
    trunk: &str,
    branch: &str,
    patches: &PatchStore,
) -> Result<Vec<Cherry>, String> {
    let bases = merge_bases(repo, trunk, branch)?;
    if bases.is_empty() {
        return git_cherry(repo, trunk, branch);
    }
    let branch_commits = rev_list(
        repo,
        &["--reverse", "--no-merges"],
        &format!("{trunk}..{branch}"),
    )?;
    if branch_commits.is_empty() {
        return Ok(Vec::new());
    }
    let upstream_ids = patches.upstream_patch_ids(repo, trunk, branch, &bases)?;
    patches.bulk_patches_for_commits(repo, &branch_commits)?;
    let mut rows = Vec::with_capacity(branch_commits.len());
    for sha in branch_commits {
        let id = match patches.get(&sha) {
            Some(id) => id,
            None => patches.commit_patch(repo, &sha)?,
        };
        let upstream = id.is_some_and(|id| upstream_ids.contains(&id));
        rows.push(Cherry { upstream, sha });
    }
    Ok(rows)
}

fn rev_list(repo: &Path, flags: &[&str], range: &str) -> Result<Vec<String>, String> {
    let mut args = vec!["rev-list"];
    args.extend_from_slice(flags);
    args.extend_from_slice(&["--end-of-options", range]);
    let out = git_ok(repo, &args)?;
    Ok(out
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Stream patch ids for `missing` commits via one
/// `git log --stdin --no-walk=unsorted -p | git patch-id --stable` pipeline,
/// using the same diff flags as [`patch_id`] so hermetic and operator git
/// configurations produce identical patch ids while diffing each commit at most once.
#[cfg(test)]
fn bulk_patches(repo: &Path, range: &str, patches: &mut PatchCache) -> Result<(), String> {
    let commits = rev_list(repo, &[], range)?;
    bulk_patches_for_commits(repo, &commits, patches)
}

fn bulk_patches_for_commits(
    repo: &Path,
    commits: &[String],
    patches: &mut PatchCache,
) -> Result<(), String> {
    let missing: Vec<String> = commits
        .iter()
        .filter(|commit| !patches.contains(commit.as_str()))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut found = load_patch_ids_parallel(repo, &missing)?;
    for commit in missing {
        let id = found.remove(&commit);
        patches.insert(commit, id);
    }
    Ok(())
}

fn load_patch_ids_parallel(
    repo: &Path,
    missing: &[String],
) -> Result<HashMap<String, String>, String> {
    let jobs = patch_jobs(missing.len());
    if jobs == 1 {
        return load_patch_ids(repo, missing);
    }
    let mut found: HashMap<String, String> = HashMap::with_capacity(missing.len());
    let mut parts: Vec<Result<HashMap<String, String>, String>> = Vec::with_capacity(jobs);
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(jobs);
        let mut start = 0;
        for i in 0..jobs {
            let end = missing.len() * (i + 1) / jobs;
            let slice = &missing[start..end];
            start = end;
            if slice.is_empty() {
                continue;
            }
            handles.push(scope.spawn(move || load_patch_ids(repo, slice)));
        }
        for handle in handles {
            match handle.join() {
                Ok(result) => parts.push(result),
                Err(_) => parts.push(Err("patch-id worker panicked".into())),
            }
        }
    });
    for part in parts {
        found.extend(part?);
    }
    Ok(found)
}

fn load_patch_ids(repo: &Path, commits: &[String]) -> Result<HashMap<String, String>, String> {
    let label = match commits {
        [one] => one.clone(),
        _ => format!("{} commits", commits.len()),
    };
    let mut log_cmd = kitline_core::gitenv::command();
    log_cmd
        .arg("--no-pager")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "diff.algorithm=myers",
            "-c",
            "diff.context=3",
            "-c",
            "core.quotePath=true",
            "log",
            "--stdin",
            "--no-walk=unsorted",
            "--format=%H",
            "--diff-merges=first-parent",
            "-p",
            "-U3",
            "--diff-algorithm=myers",
            "--find-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--binary",
            "--full-index",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    kitline_core::set_process_group(&mut log_cmd);
    let mut log = log_cmd.spawn().map_err(|e| format!("git log: {e}"))?;
    let diff = log.stdout.take().ok_or("git log stdout was not piped")?;
    let mut ids_cmd = kitline_core::gitenv::command();
    ids_cmd
        .arg("--no-pager")
        .arg("-C")
        .arg(repo)
        .args(["patch-id", "--stable"])
        .stdin(Stdio::from(diff))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    kitline_core::set_process_group(&mut ids_cmd);
    let ids = match ids_cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            let _ = log.kill();
            let _ = log.wait();
            return Err(format!("git patch-id: {e}"));
        }
    };
    let mut input = Vec::with_capacity(commits.len() * 41);
    for commit in commits {
        input.extend_from_slice(commit.as_bytes());
        input.push(b'\n');
    }
    let piped = kitline_core::wait_pipeline_with_timeout(
        log,
        ids,
        Some(&input),
        kitline_core::git_timeout(),
        "log | patch-id",
    )
    .map_err(|e| format!("git log | patch-id: {e}"))?;
    if !piped.left.status.success() {
        return Err(format!(
            "log {label}: {}",
            String::from_utf8_lossy(&piped.left.stderr).trim()
        ));
    }
    if !piped.right.status.success() {
        return Err(format!(
            "patch-id {label}: {}",
            String::from_utf8_lossy(&piped.right.stderr).trim()
        ));
    }
    if let Some(err) = piped.stdin_err {
        return Err(format!("log {label}: stdin: {err}"));
    }
    let mut found: HashMap<String, String> = HashMap::new();
    for line in String::from_utf8_lossy(&piped.right.stdout).lines() {
        let mut parts = line.split_whitespace();
        let (Some(id), Some(commit)) = (parts.next(), parts.next()) else {
            continue;
        };
        if is_hex_oid(id) && is_hex_oid(commit) {
            found.insert(commit.to_string(), id.to_string());
        }
    }
    Ok(found)
}

/// Every non-root commit reachable from the trunk or a selected head.
///
/// Roots stay uncached so [`commit_patch`] still answers `None` for them.
fn prime_reachable(
    repo: &Path,
    trunk: &str,
    heads: &[Head],
    patches: &mut PatchCache,
) -> Result<(), String> {
    let mut args = Vec::with_capacity(heads.len() + 3);
    args.push("rev-list");
    args.push("--min-parents=1");
    args.push("--end-of-options");
    args.push(trunk);
    for head in heads {
        if head.sha != trunk {
            args.push(head.sha.as_str());
        }
    }
    let listed = git_ok(repo, &args)?;
    let commits: Vec<String> = listed
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    bulk_patches_for_commits(repo, &commits, patches)
}

fn range_key(from: &str, to: &str) -> String {
    format!("{from}\0{to}")
}

struct TipDiff {
    key: String,
    id: Option<String>,
}

/// `git diff base tip | patch-id` for every head that shares history with trunk.
/// Squash grading reads these back instead of diffing one tip at a time.
fn prime_tip_diffs(
    repo: &Path,
    trunk: &str,
    heads: &[Head],
    patches: &mut PatchCache,
) -> Result<(), String> {
    let mut pairs = Vec::new();
    for head in heads {
        if head.sha == trunk {
            continue;
        }
        let Some(base) = merge_base(repo, trunk, &head.sha)? else {
            continue;
        };
        let key = range_key(&base, &head.sha);
        if patches.ranges.contains_key(&key) {
            continue;
        }
        pairs.push((base, head.sha.clone()));
    }
    if pairs.is_empty() {
        return Ok(());
    }
    let jobs = patch_jobs(pairs.len());
    let mut loaded: Vec<TipDiff> = Vec::new();
    let mut failed: Option<String> = None;
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(jobs);
        let mut start = 0;
        for i in 0..jobs {
            let end = pairs.len() * (i + 1) / jobs;
            let slice = &pairs[start..end];
            start = end;
            if slice.is_empty() {
                continue;
            }
            handles.push(scope.spawn(move || {
                let mut out = Vec::with_capacity(slice.len());
                for (base, tip) in slice {
                    out.push(TipDiff {
                        key: range_key(base, tip),
                        id: patch_id(repo, base, tip)?,
                    });
                }
                Ok(out)
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(Ok(batch)) => loaded.extend(batch),
                Ok(Err(err)) => {
                    if failed.is_none() {
                        failed = Some(err);
                    }
                }
                Err(_) => {
                    if failed.is_none() {
                        failed = Some("patch-id worker panicked".into());
                    }
                }
            }
        }
    });
    if let Some(err) = failed {
        return Err(err);
    }
    for diff in loaded {
        patches.ranges.insert(diff.key, diff.id);
    }
    Ok(())
}

fn git_cherry(repo: &Path, trunk: &str, branch: &str) -> Result<Vec<Cherry>, String> {
    let out = gitutil::git(repo, &["cherry", "--end-of-options", trunk, branch]);
    if out.status != 0 {
        return Err(format!("cherry {branch}: {}", out.stderr.trim()));
    }
    let text = out.stdout;
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let mark = parts.next().unwrap_or("");
        let sha = parts.next().unwrap_or("");
        if sha.len() != 40 {
            return Err(format!("cherry line for {branch}: {line}"));
        }
        let upstream = match mark {
            "-" => true,
            "+" => false,
            _ => return Err(format!("cherry mark {mark} for {branch}")),
        };
        rows.push(Cherry {
            upstream,
            sha: sha.to_string(),
        });
    }
    Ok(rows)
}

fn squash_hit(
    repo: &Path,
    base: &str,
    trunk: &str,
    branch: &str,
    patches: &PatchStore,
) -> Result<Option<(String, String)>, String> {
    let Some(want) = patches.range_patch(repo, base, branch)? else {
        return Ok(None);
    };
    let bases = merge_bases(repo, trunk, branch)?;
    if bases.len() == 1 && bases[0] == base {
        return patches.squash_cached(repo, base, trunk, &want);
    }
    patches.prime_trunk(repo, base, trunk)?;
    let listed = rev_list(repo, &["--reverse"], &format!("{base}..{trunk}"))?;
    for commit in listed {
        if patches.commit_patch(repo, &commit)?.as_deref() == Some(want.as_str()) {
            return Ok(Some((want, commit)));
        }
    }
    Ok(None)
}

fn compute_commit_patch(repo: &Path, commit: &str) -> Result<Option<String>, String> {
    match git_ok(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit}^"),
        ],
    ) {
        Ok(parent) => patch_id(repo, &parent, commit),
        Err(_) => Ok(None),
    }
}

fn commit_patch(
    repo: &Path,
    commit: &str,
    patches: &mut PatchCache,
) -> Result<Option<String>, String> {
    if let Some(id) = patches.get(commit) {
        return Ok(id.clone());
    }
    let id = compute_commit_patch(repo, commit)?;
    patches.insert(commit.to_string(), id.clone());
    Ok(id)
}

fn patch_id(repo: &Path, from: &str, to: &str) -> Result<Option<String>, String> {
    let diff = git_bytes(
        repo,
        &[
            "-c",
            "diff.algorithm=myers",
            "-c",
            "diff.context=3",
            "-c",
            "core.quotePath=true",
            "diff",
            "-U3",
            "--diff-algorithm=myers",
            "--find-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--binary",
            "--full-index",
            "--end-of-options",
            from,
            to,
        ],
    )?;
    if diff.status != 0 {
        return Err(format!(
            "diff {from} {to}: {}",
            String::from_utf8_lossy(&diff.stderr).trim()
        ));
    }
    if diff.stdout.is_empty() {
        return Ok(None);
    }
    let id = git_stdin(&["patch-id", "--stable"], &diff.stdout)?;
    if id.status != 0 {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&id.stdout);
    let hex = text.split_whitespace().next().unwrap_or("");
    if hex.len() != 40 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Ok(None);
    }
    Ok(Some(hex.to_string()))
}

/// `merge.<name>.driver` keys visible to Git in this repo.
///
/// Status 1 means none are configured. Triage omits each key from the private
/// repository used for read-only `merge-tree`, so a speculative conflict probe
/// uses Git's built-in text merge instead of spawning an external driver.
fn configured_merge_drivers(repo: &Path) -> Result<Vec<String>, String> {
    let out = gitutil::git(
        repo,
        &[
            "config",
            "--name-only",
            "--get-regexp",
            r"^merge\..*\.driver$",
        ],
    );
    if out.status == 1 {
        return Ok(Vec::new());
    }
    if out.status != 0 {
        return Err(format!("config merge drivers: {}", out.stderr.trim()));
    }
    let mut keys = Vec::new();
    for line in out.stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Some(key) = merge_driver_key(line) else {
            return Err(format!("refusing merge driver key {}", line.trim()));
        };
        keys.push(key);
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

fn merge_driver_key(line: &str) -> Option<String> {
    let key = line.split_whitespace().next()?;
    let name = key.strip_prefix("merge.")?.strip_suffix(".driver")?;
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return None;
    }
    Some(key.to_string())
}

fn merge_outcome(
    repo: &Path,
    scratch_objects: Option<&Path>,
    trunk: &str,
    branch: &str,
    merge_drivers: &[String],
) -> Result<Merge, String> {
    let (clean, tree, conflicts) =
        gitutil::merge_tree_in(repo, scratch_objects, trunk, branch, merge_drivers);
    if clean && tree.len() != 40 {
        let detail = conflicts.join("; ");
        if detail.is_empty() {
            return Err(format!("merge-tree {branch}"));
        }
        return Err(format!("merge-tree {branch}: {detail}"));
    }
    Ok(Merge {
        clean,
        tree,
        conflicts,
    })
}

/// Trial-merge every tip that is not already on `trunk_sha`.
///
/// Tips that share a sha are merged once. Each worker writes loose objects
/// into its own directory under the run scratch (same alternates as the run
/// scratch). Those directories are returned so the caller can keep them until
/// `read-tree` has run. `store::merge` and `store::keep_merge` take the
/// process-wide repo mutex, so concurrent inserts do not race.
fn precompute_merges(
    repo: &Path,
    scratch_objects: Option<&Path>,
    trunk_sha: &str,
    heads: &[Head],
    jobs: usize,
    merge_drivers: &[String],
) -> Result<(HashMap<String, Merge>, Vec<PathBuf>), String> {
    let wanted = merge_candidates(repo, trunk_sha, heads)?;
    if wanted.is_empty() {
        return Ok((HashMap::new(), Vec::new()));
    }
    let jobs = jobs.max(1).min(wanted.len());
    if jobs == 1 {
        return Ok((
            merge_serial(repo, scratch_objects, trunk_sha, &wanted, merge_drivers)?,
            Vec::new(),
        ));
    }
    merge_parallel(
        repo,
        scratch_objects,
        trunk_sha,
        &wanted,
        jobs,
        merge_drivers,
    )
}

fn merge_candidates(repo: &Path, trunk_sha: &str, heads: &[Head]) -> Result<Vec<String>, String> {
    let mut seen = HashSet::new();
    let mut wanted = Vec::new();
    for head in heads {
        if head.sha == trunk_sha || !seen.insert(head.sha.clone()) {
            continue;
        }
        if gitutil::is_ancestor(repo, &head.sha, trunk_sha) {
            continue;
        }
        if merge_base(repo, trunk_sha, &head.sha)?.is_none() {
            continue;
        }
        wanted.push(head.sha.clone());
    }
    wanted.sort();
    Ok(wanted)
}

fn merge_serial(
    repo: &Path,
    scratch_objects: Option<&Path>,
    trunk_sha: &str,
    wanted: &[String],
    merge_drivers: &[String],
) -> Result<HashMap<String, Merge>, String> {
    let mut out = HashMap::with_capacity(wanted.len());
    for sha in wanted {
        out.insert(
            sha.clone(),
            merge_outcome(repo, scratch_objects, trunk_sha, sha, merge_drivers)?,
        );
    }
    Ok(out)
}

/// Directory that owns per-worker `merge-<slot>/objects` trees.
///
/// A local run's scratch objects live directly under the run temp dir, so
/// the slot dirs are siblings of that `objects` directory and disappear with
/// it. A bare clone has no scratch objects dir; its parent is that same temp
/// dir (`bare.git` sits inside it).
fn merge_slot_root(repo: &Path, scratch_objects: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(objects) = scratch_objects {
        return objects
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "scratch objects have no parent".to_string());
    }
    repo.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "repo has no parent for merge slots".to_string())
}

fn worker_object_dirs(
    repo: &Path,
    scratch_objects: Option<&Path>,
    jobs: usize,
) -> Result<Vec<PathBuf>, String> {
    let root = merge_slot_root(repo, scratch_objects)?;
    let mut dirs = Vec::with_capacity(jobs);
    for slot in 0..jobs {
        let slot_root = root.join(format!("merge-{slot}"));
        dirs.push(prepare_scratch_objects(repo, &slot_root)?);
    }
    Ok(dirs)
}

fn merge_parallel(
    repo: &Path,
    scratch_objects: Option<&Path>,
    trunk_sha: &str,
    wanted: &[String],
    jobs: usize,
    merge_drivers: &[String],
) -> Result<(HashMap<String, Merge>, Vec<PathBuf>), String> {
    // Keep every slot. The caller stores the paths on `Scratch`; the temp dir
    // removes them when triage returns. Deleting them here drops the only
    // copy of a synthesized merge tree before `read-tree` can see it.
    let slots = worker_object_dirs(repo, scratch_objects, jobs)?;
    let mut chunks: Vec<Vec<&str>> = vec![Vec::new(); jobs];
    for (i, sha) in wanted.iter().enumerate() {
        chunks[i % jobs].push(sha.as_str());
    }
    let mut paired: Vec<(String, Result<Merge, String>)> = Vec::with_capacity(wanted.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(jobs);
        for (slot, chunk) in chunks.into_iter().enumerate() {
            let objects = slots[slot].as_path();
            handles.push(scope.spawn(move || {
                let mut local = Vec::with_capacity(chunk.len());
                for sha in chunk {
                    local.push((
                        sha.to_string(),
                        merge_outcome(repo, Some(objects), trunk_sha, sha, merge_drivers),
                    ));
                }
                local
            }));
        }
        for handle in handles {
            match handle.join() {
                Ok(local) => paired.extend(local),
                Err(_) => paired.push((String::new(), Err("merge worker panicked".into()))),
            }
        }
    });
    paired.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = HashMap::with_capacity(paired.len());
    for (sha, got) in paired {
        out.insert(sha, got?);
    }
    Ok((out, slots))
}

/// Create a private scratch object directory backed by `repo`'s objects via
/// `info/alternates` so `git merge-tree --write-tree` never mutates `repo`.
fn prepare_scratch_objects(repo: &Path, scratch_root: &Path) -> Result<PathBuf, String> {
    let src_objects = objects_path(repo)?;
    let bytes = src_objects.as_os_str().as_bytes();
    if bytes.contains(&b'\n') || bytes.contains(&b'\r') {
        return Err("objects path contains a newline".into());
    }
    let dir = scratch_root.join("objects");
    let info = dir.join("info");
    fs::create_dir_all(&info).map_err(|e| format!("scratch objects: {e}"))?;
    let mut alt = bytes.to_vec();
    alt.push(b'\n');
    write_atomic(&info.join("alternates"), &alt).map_err(|e| format!("scratch alternates: {e}"))?;
    Ok(dir)
}

/// Read the current tip once so an absent ref and a failed lookup stay
/// distinct. Git can list a byte name even when a launcher requires UTF-8
/// arguments. Match the full name without a lossy conversion.
fn live_tip(repo: &Path, full: &[u8]) -> Result<Option<String>, String> {
    if std::str::from_utf8(full).is_err() {
        let prefix = if full.starts_with(b"refs/heads/") {
            "refs/heads/"
        } else {
            "refs/"
        };
        return Ok(list_heads(repo, prefix, b"", &[], &[])?
            .into_iter()
            .find(|head| head.name == full)
            .map(|head| head.sha));
    }
    let out = git_ref(
        repo,
        &["rev-parse", "--verify", "--quiet", "--end-of-options"],
        full,
    );
    if out.status == 1 {
        return Ok(None);
    }
    if out.status != 0 {
        return Err(format!("rev-parse: {}", stderr_text(&out.stderr)));
    }
    let sha = trim_ascii(&out.stdout);
    let sha = std::str::from_utf8(sha).map_err(|_| "rev-parse sha is not utf-8".to_string())?;
    if sha.len() != 40 || !sha.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("rev-parse sha".into());
    }
    Ok(Some(sha.to_string()))
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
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

fn locate(repo: &Path) -> Result<PathBuf, String> {
    if repo.exists() {
        fs::canonicalize(repo).map_err(|e| format!("repo: {e}"))
    } else {
        Ok(repo.to_path_buf())
    }
}

fn clone_bare(src: &Path, dst: &Path) -> Result<(), String> {
    refuse_tight_disk(src, clone_temp(dst))?;
    let src = src
        .to_str()
        .ok_or_else(|| "repo path is not utf-8".to_string())?;
    let dst = dst
        .to_str()
        .ok_or_else(|| "store path is not utf-8".to_string())?;
    let out = gitutil::git(
        Path::new("."),
        &["clone", "--bare", "--no-local", "--", src, dst],
    );
    if out.status != 0 {
        return Err(format!("clone: {}", out.stderr.trim()));
    }
    copy_remotes(Path::new(src), Path::new(dst))
}

/// A bare clone drops `refs/remotes`. Copy them into the private store
/// when the source is an ordinary checkout.
fn copy_remotes(src: &Path, dst: &Path) -> Result<(), String> {
    let listed = gitutil::git(
        src,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    );
    if listed.status != 0 || listed.stdout.trim().is_empty() {
        return Ok(());
    }
    let src = src
        .to_str()
        .ok_or_else(|| "repo path is not utf-8".to_string())?;
    let out = gitutil::git(
        dst,
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            src,
            "+refs/remotes/*:refs/remotes/*",
        ],
    );
    if out.status != 0 {
        return Err(format!("fetch remotes: {}", out.stderr.trim()));
    }
    // git fetch exits 0 when it refuses a shallow-root update.
    let mut rejected = rejected_refs(&out.stderr);
    for name in rejected_refs(&out.stdout) {
        if !rejected.contains(&name) {
            rejected.push(name);
        }
    }
    if !rejected.is_empty() {
        return Err(format!(
            "fetch rejected {}; git fetch --unshallow",
            rejected.join(", ")
        ));
    }
    Ok(())
}

fn rejected_refs(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("warning: rejected ") else {
            continue;
        };
        let Some(name) = rest.split_whitespace().next() else {
            continue;
        };
        if !name.is_empty() && !refs.iter().any(|have| have == name) {
            refs.push(name.to_string());
        }
    }
    refs
}

fn require_full_history(repo: &Path) -> Result<(), String> {
    let out = gitutil::git(repo, &["rev-parse", "--is-shallow-repository"]);
    if out.status == 0 && out.stdout.trim() == "true" {
        return Err("shallow repository; git fetch --unshallow".into());
    }
    Ok(())
}

/// The refs `--trunk` may name, most specific first: a full ref, a local
/// branch, the branch on `remote`, and `<remote>/<branch>` as typed.
fn trunk_candidates(trunk: &str, remote: &str) -> Vec<String> {
    if trunk.starts_with("refs/") {
        return vec![trunk.to_string()];
    }
    let mut refs = vec![
        format!("refs/heads/{trunk}"),
        format!("refs/remotes/{remote}/{trunk}"),
    ];
    if let Some(branch) = trunk.strip_prefix(&format!("{remote}/")) {
        if !branch.is_empty() {
            refs.push(format!("refs/remotes/{remote}/{branch}"));
        }
    }
    refs.dedup();
    refs
}

fn trunk_not_found(trunk: &str, tried: &[String]) -> String {
    format!("trunk {trunk} is not a head (tried {})", tried.join(", "))
}

fn trunk_ref(repo: &Path, trunk: &str, remote: &str) -> Result<Vec<u8>, String> {
    let tried = trunk_candidates(trunk, remote);
    tried
        .iter()
        .find(|spec| verify_ref(repo, spec).is_some())
        .map(|spec| spec.clone().into_bytes())
        .ok_or_else(|| trunk_not_found(trunk, &tried))
}

/// A local trunk that the remote-tracking trunk has moved past. Ahead and
/// behind are then counted against a tip that is no longer the trunk, so a
/// branch already behind the remote reads as current.
fn stale_trunk(
    repo: &Path,
    trunk_ref: &[u8],
    trunk_sha: &str,
    trunk: &str,
    remote: &str,
) -> Option<String> {
    let local = format!("refs/heads/{trunk}");
    if trunk_ref != local.as_bytes() {
        return None;
    }
    let tracking = format!("refs/remotes/{remote}/{trunk}");
    let remote_sha = verify_ref(repo, &tracking)?;
    if remote_sha == trunk_sha {
        return None;
    }
    let (missing, _) = gitutil::ahead_behind(repo, trunk_sha, &remote_sha)?;
    (missing > 0).then(|| {
        format!(
            "local {trunk} is {missing} commits behind {remote}/{trunk}; ahead and behind count against the local tip (update {trunk} for a plan against the remote)"
        )
    })
}

fn trunk_tip(repo: &Path, trunk: &str, remote: &str) -> Result<String, String> {
    let tried = trunk_candidates(trunk, remote);
    tried
        .iter()
        .find_map(|spec| verify_ref(repo, spec))
        .ok_or_else(|| trunk_not_found(trunk, &tried))
}

fn verify_ref(repo: &Path, spec: &str) -> Option<String> {
    let out = gitutil::git(repo, &["rev-parse", "--verify", "--end-of-options", spec]);
    if out.status != 0 {
        return None;
    }
    let sha = out.stdout.trim();
    if sha.len() == 40 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(sha.to_string())
    } else {
        None
    }
}

fn scratch_dir() -> Result<Scratch, String> {
    ensure_min_free(&std::env::temp_dir())?;
    let dir = tempfile::Builder::new()
        .prefix("kitline-triage-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    fs::write(
        dir.path().join("kitline.pid"),
        format!("{}\n", std::process::id()),
    )
    .map_err(|e| format!("kitline.pid: {e}"))?;
    Ok(Scratch {
        dir,
        cleanup: None,
        merge_slots: Vec::new(),
    })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            fs::create_dir_all(parent)?;
            parent
        }
        _ => Path::new("."),
    };
    let mut tmp = tempfile::Builder::new()
        .prefix(".kitline-tmp-")
        .tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    let (file, tmp_path) = tmp.keep().map_err(|err| err.error)?;
    drop(file);
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Ok(parent_dir) = fs::File::open(dir) {
        let _ = parent_dir.sync_all();
    }
    Ok(())
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    write_atomic(path, text.as_bytes()).map_err(|e| e.to_string())
}

fn git_bytes(repo: &Path, args: &[&str]) -> Result<Out, String> {
    let mut cmd = command();
    cmd.arg("--no-pager").arg("-C").arg(repo).args(args);
    let label = args.first().copied().unwrap_or("git");
    spawn(cmd, None, label)
}

fn git_ok(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = gitutil::git(repo, args);
    if out.status != 0 {
        return Err(format!("{}: {}", args.join(" "), out.stderr.trim()));
    }
    Ok(out.stdout.trim().to_string())
}

fn git_stdin(args: &[&str], stdin: &[u8]) -> Result<Out, String> {
    let mut cmd = command();
    cmd.arg("--no-pager").args(args);
    let label = args.first().copied().unwrap_or("git");
    spawn(cmd, Some(stdin), label)
}

/// Run git with `-C repo` while a second thread feeds stdin, so a full stdout
/// pipe cannot deadlock the writer.
fn git_feed(repo: &Path, args: &[&str], stdin_text: &str) -> Result<Out, String> {
    let mut cmd = command();
    cmd.arg("--no-pager")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("git: {e}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "git stdin was not piped".to_string())?;
    let payload = stdin_text.to_string();
    let (waited, wrote) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let result = stdin.write_all(payload.as_bytes());
            drop(stdin);
            result
        });
        let waited = child.wait_with_output();
        (waited, writer.join())
    });
    let out = waited.map_err(|e| format!("git: {e}"))?;
    match wrote {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(format!("git stdin: {err}")),
        Err(_) => return Err("git stdin panicked".into()),
    }
    Ok(Out {
        status: out.status.code().unwrap_or(1),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

fn command() -> Command {
    let mut cmd = kitline_core::gitenv::command();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn spawn(mut cmd: Command, stdin: Option<&[u8]>, label: &str) -> Result<Out, String> {
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let child = cmd.spawn().map_err(|e| format!("git: {e}"))?;
    let out =
        kitline_core::wait_output_with_timeout(child, stdin, kitline_core::git_timeout(), label)
            .map_err(|e| format!("git: {e}"))?;
    Ok(Out {
        status: out.status.code().unwrap_or(1),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

fn glob_match(pat: &str, text: &[u8]) -> bool {
    glob_rec(pat.as_bytes(), text)
}

fn glob_rec(pat: &[u8], text: &[u8]) -> bool {
    let mut i = 0;
    let mut j = 0;
    let mut star_i: Option<usize> = None;
    let mut star_j = 0;
    while j < text.len() {
        if i < pat.len() && (pat[i] == b'?' || pat[i] == text[j]) {
            i += 1;
            j += 1;
        } else if i < pat.len() && pat[i] == b'*' {
            star_i = Some(i);
            star_j = j;
            i += 1;
        } else if let Some(saved) = star_i {
            i = saved + 1;
            star_j += 1;
            j = star_j;
        } else {
            return false;
        }
    }
    while i < pat.len() && pat[i] == b'*' {
        i += 1;
    }
    i == pat.len()
}

fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(H[(b >> 4) as usize] as char);
        out.push(H[(b & 0xf) as usize] as char);
    }
    out
}

struct Land {
    text: String,
    lines: Vec<String>,
    stacks: usize,
    order: usize,
    runs: usize,
}

fn land_candidate(row: &Row) -> bool {
    matches!(row.bucket, Bucket::Rest | Bucket::Rebase)
        && (row.grade == "open" || row.grade == "partial")
}

fn land_verb(row: &Row) -> &'static str {
    if row.grade == "open"
        && row.applies == "yes"
        && row.bucket == Bucket::Rest
        && (row.builds.is_empty() || row.builds == "yes")
    {
        "land"
    } else {
        "rebase"
    }
}

/// Parents first. Graphite's `gt log short` lists the tip first; this list
/// is that sequence reversed, the same direction as the parent-before-child
/// tree `git machete discover` prints.
///
/// Heads with no ancestry parent that start from the same merge base with
/// copies of the same commits are one stack too: the head that lands first
/// is the reference and every copy is stacked on it. RUNS names the run.
fn land_plan(repo: &Path, rows: &[Row], patches: &mut PatchCache) -> Result<Land, String> {
    let cands: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| land_candidate(row))
        .map(|(i, _)| i)
        .collect();
    if cands.is_empty() {
        return Ok(Land {
            text: "#+stacks: 0\n#+order: 0\n\n* STACKS\n\n* ORDER\n\n".into(),
            lines: Vec::new(),
            stacks: 0,
            order: 0,
            runs: 0,
        });
    }
    let mut shas: Vec<String> = cands.iter().map(|&i| rows[i].sha.clone()).collect();
    shas.sort();
    shas.dedup();
    let parents = parent_map(repo, &shas)?;
    let mut at: HashMap<String, Vec<usize>> = HashMap::new();
    for (local, &row_i) in cands.iter().enumerate() {
        at.entry(rows[row_i].sha.clone()).or_default().push(local);
    }
    let mut memo: HashMap<String, HashSet<usize>> = HashMap::new();
    let mut under = Vec::with_capacity(cands.len());
    for local in 0..cands.len() {
        let mut set = tips_under(&rows[cands[local]].sha, &parents, &at, &mut memo);
        set.remove(&local);
        under.push(set);
    }
    let mut imm = immediate(&under);
    // Land before rebase, then oldest. A parent stays ahead of its child
    // because the child is not ready until the parent has been listed.
    let keys: Vec<(u8, i64, Vec<u8>)> = cands
        .iter()
        .map(|&i| {
            let rank = if land_verb(&rows[i]) == "land" { 0 } else { 1 };
            (rank, rows[i].author_new_epoch, rows[i].branch.clone())
        })
        .collect();
    let runs = find_runs(repo, rows, &cands, &imm, &keys, patches)?;
    let mut notes = vec![String::new(); cands.len()];
    for run in &runs {
        let reference = escape_cell(&rows[cands[run.reference]].branch);
        for copy in &run.copies {
            // A copy had no ancestry parent, so the reference is its only one.
            imm[copy.local].push(run.reference);
            notes[copy.local] = format!(" shares {} with {reference}", copy.shares);
        }
    }
    for group in &mut imm {
        group.sort_by(|&a, &b| keys[a].cmp(&keys[b]).then(a.cmp(&b)));
        group.dedup();
    }
    let order = topo(&imm, &keys);
    let number = numbers(&order, cands.len());
    let lines = order
        .iter()
        .map(|&local| {
            step_text(
                number[local],
                &rows[cands[local]],
                &imm[local],
                rows,
                &cands,
                &notes[local],
            )
        })
        .collect::<Vec<_>>();
    let (tree, stacks) = stack_tree(rows, &cands, &imm, &order, &number, &notes);
    let mut text = String::new();
    text.push_str(&format!("#+stacks: {stacks}\n"));
    text.push_str(&format!("#+order: {}\n", lines.len()));
    if !runs.is_empty() {
        text.push_str(&format!("#+runs: {}\n", runs.len()));
    }
    text.push('\n');
    text.push_str("* STACKS\n\n");
    text.push_str(&tree);
    if !tree.ends_with('\n') {
        text.push('\n');
    }
    text.push('\n');
    text.push_str("* ORDER\n\n");
    for line in &lines {
        text.push_str(line);
        text.push('\n');
    }
    text.push('\n');
    if !runs.is_empty() {
        text.push_str(&runs_text(rows, &cands, &runs));
    }
    Ok(Land {
        text,
        order: lines.len(),
        stacks,
        lines,
        runs: runs.len(),
    })
}

fn step_text(
    n: usize,
    row: &Row,
    parents: &[usize],
    rows: &[Row],
    cands: &[usize],
    note: &str,
) -> String {
    let also = if parents.len() < 2 {
        String::new()
    } else {
        let rest = parents[1..]
            .iter()
            .map(|&p| escape_cell(&rows[cands[p]].branch))
            .collect::<Vec<_>>()
            .join(" ");
        format!(" also {rest}")
    };
    format!(
        "{n}. {} {}{also}{note}",
        land_verb(row),
        escape_cell(&row.branch)
    )
}

fn parent_map(repo: &Path, shas: &[String]) -> Result<HashMap<String, Vec<String>>, String> {
    let mut map = HashMap::new();
    for chunk in shas.chunks(400) {
        let mut args = vec!["rev-list", "--parents", "--end-of-options"];
        for sha in chunk {
            args.push(sha.as_str());
        }
        let text = git_ok(repo, &args)?;
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let Some(sha) = parts.next() else {
                continue;
            };
            if sha.len() != 40 {
                continue;
            }
            let ps = parts
                .filter(|p| p.len() == 40)
                .map(str::to_string)
                .collect();
            map.entry(sha.to_string()).or_insert(ps);
        }
    }
    Ok(map)
}

fn tips_under(
    start: &str,
    parents: &HashMap<String, Vec<String>>,
    at: &HashMap<String, Vec<usize>>,
    memo: &mut HashMap<String, HashSet<usize>>,
) -> HashSet<usize> {
    if let Some(got) = memo.get(start) {
        return got.clone();
    }
    let mut color: HashMap<String, u8> = HashMap::new();
    let mut stack = vec![start.to_string()];
    while let Some(sha) = stack.last().cloned() {
        if memo.contains_key(&sha) {
            stack.pop();
            continue;
        }
        if color.get(&sha).copied().unwrap_or(0) == 0 {
            color.insert(sha.clone(), 1);
            if let Some(ps) = parents.get(&sha) {
                for parent in ps {
                    if !memo.contains_key(parent) && color.get(parent).copied().unwrap_or(0) == 0 {
                        stack.push(parent.clone());
                    }
                }
            }
            continue;
        }
        let mut set = HashSet::new();
        if let Some(ps) = parents.get(&sha) {
            for parent in ps {
                if let Some(tips) = at.get(parent) {
                    set.extend(tips.iter().copied());
                }
                if let Some(below) = memo.get(parent) {
                    set.extend(below.iter().copied());
                }
            }
        }
        memo.insert(sha, set);
        stack.pop();
    }
    memo.get(start).cloned().unwrap_or_default()
}

fn immediate(under: &[HashSet<usize>]) -> Vec<Vec<usize>> {
    let mut imm = vec![Vec::new(); under.len()];
    for (i, below) in under.iter().enumerate() {
        for &j in below {
            let nested = below.iter().any(|&k| k != j && under[k].contains(&j));
            if !nested {
                imm[i].push(j);
            }
        }
    }
    imm
}

fn topo(imm: &[Vec<usize>], keys: &[(u8, i64, Vec<u8>)]) -> Vec<usize> {
    let n = imm.len();
    let mut indeg = vec![0usize; n];
    let mut children = vec![Vec::new(); n];
    for (child, ps) in imm.iter().enumerate() {
        indeg[child] = ps.len();
        for &parent in ps {
            children[parent].push(child);
        }
    }
    let key = |i: usize| (keys[i].0, keys[i].1, keys[i].2.clone(), i);
    let mut ready: BTreeSet<(u8, i64, Vec<u8>, usize)> = BTreeSet::new();
    #[allow(clippy::needless_range_loop)]
    for i in 0..n {
        if indeg[i] == 0 {
            ready.insert(key(i));
        }
    }
    let mut order = Vec::with_capacity(n);
    while let Some(item) = ready.pop_first() {
        let i = item.3;
        order.push(i);
        for &child in &children[i] {
            indeg[child] -= 1;
            if indeg[child] == 0 {
                ready.insert(key(child));
            }
        }
    }
    if order.len() != n {
        let mut left: Vec<usize> = (0..n).filter(|i| !order.contains(i)).collect();
        left.sort_by_key(|&i| key(i));
        order.extend(left);
    }
    order
}

fn numbers(order: &[usize], n: usize) -> Vec<usize> {
    let mut number = vec![0usize; n];
    for (i, &local) in order.iter().enumerate() {
        number[local] = i + 1;
    }
    number
}

fn stack_tree(
    rows: &[Row],
    cands: &[usize],
    imm: &[Vec<usize>],
    order: &[usize],
    number: &[usize],
    notes: &[String],
) -> (String, usize) {
    let n = cands.len();
    let mut children = vec![Vec::new(); n];
    for (child, ps) in imm.iter().enumerate() {
        if let Some(&first) = ps.first() {
            children[first].push(child);
        }
    }
    for kids in &mut children {
        kids.sort_by_key(|&child| number[child]);
        kids.dedup();
    }
    let mut buf = String::new();
    let mut printed = HashSet::new();
    let mut stacks = 0usize;
    let mut roots: Vec<usize> = (0..n).filter(|&i| imm[i].is_empty()).collect();
    roots.sort_by_key(|&i| number[i]);
    for root in roots {
        emit_stack(
            root,
            0,
            rows,
            cands,
            imm,
            &children,
            number,
            notes,
            &mut printed,
            &mut buf,
            &mut stacks,
        );
    }
    for &local in order {
        if !printed.contains(&local) {
            emit_stack(
                local,
                0,
                rows,
                cands,
                imm,
                &children,
                number,
                notes,
                &mut printed,
                &mut buf,
                &mut stacks,
            );
        }
    }
    (buf, stacks)
}

#[allow(clippy::too_many_arguments)]
fn emit_stack(
    local: usize,
    depth: usize,
    rows: &[Row],
    cands: &[usize],
    imm: &[Vec<usize>],
    children: &[Vec<usize>],
    number: &[usize],
    notes: &[String],
    printed: &mut HashSet<usize>,
    buf: &mut String,
    stacks: &mut usize,
) {
    if !printed.insert(local) {
        return;
    }
    if depth == 0 {
        *stacks += 1;
    }
    let text = step_text(
        number[local],
        &rows[cands[local]],
        &imm[local],
        rows,
        cands,
        &notes[local],
    );
    buf.push_str(&"  ".repeat(depth));
    buf.push_str("- ");
    buf.push_str(&text);
    buf.push('\n');
    for &child in &children[local] {
        emit_stack(
            child,
            depth + 1,
            rows,
            cands,
            imm,
            children,
            number,
            notes,
            printed,
            buf,
            stacks,
        );
    }
}

/// A first-parent commit ahead of a merge base.
struct Leading {
    sha: String,
    subject: String,
}

/// One position of a shared run where the copies differ in content but keep
/// the same subject. `pos` counts from 1 at the merge base.
#[derive(Debug, PartialEq, Eq)]
struct Drift {
    pos: usize,
    reference: String,
    copy: String,
    subject: String,
}

/// A head whose leading commits copy the reference's. `shares` counts the
/// commits of the run this head carries, `last` is its copy of the last
/// one, and `tail` counts its own commits after the run.
struct RunCopy {
    local: usize,
    shares: usize,
    last: String,
    tail: usize,
    drifted: Vec<Drift>,
}

/// Heads cut from rewritten copies of one run of commits on one merge base.
/// The reference is the head that lands first; `shares` is the longest run
/// any copy shares with it.
struct Run {
    reference: usize,
    base: String,
    shares: usize,
    last: String,
    tail: usize,
    copies: Vec<RunCopy>,
}

/// Group heads with no ancestry parent whose leading commits are copies of
/// each other. Only heads on the same merge base compare, in landing order,
/// and each head joins at most one run: the first reference it matches.
/// A head with an ancestry parent stays where ancestry put it.
fn find_runs(
    repo: &Path,
    rows: &[Row],
    cands: &[usize],
    imm: &[Vec<usize>],
    keys: &[(u8, i64, Vec<u8>)],
    patches: &mut PatchCache,
) -> Result<Vec<Run>, String> {
    let mut by_base: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (local, parents) in imm.iter().enumerate() {
        let row = &rows[cands[local]];
        if parents.is_empty() && !row.base.is_empty() {
            by_base.entry(row.base.as_str()).or_default().push(local);
        }
    }
    let mut runs = Vec::new();
    for (base, mut group) in by_base {
        if group.len() < 2 {
            continue;
        }
        group.sort_by(|&a, &b| keys[a].cmp(&keys[b]).then(a.cmp(&b)));
        let mut lead = Vec::with_capacity(group.len());
        for &local in &group {
            lead.push(leading(repo, base, &rows[cands[local]].sha)?);
        }
        let mut taken = vec![false; group.len()];
        for i in 0..group.len() {
            if taken[i] {
                continue;
            }
            let mut copies = Vec::new();
            for j in (i + 1)..group.len() {
                if taken[j] {
                    continue;
                }
                let Some((shares, drifted)) = shared_run(repo, &lead[i], &lead[j], patches)? else {
                    continue;
                };
                taken[j] = true;
                copies.push(RunCopy {
                    local: group[j],
                    shares,
                    last: lead[j][shares - 1].sha.clone(),
                    tail: lead[j].len() - shares,
                    drifted,
                });
            }
            let Some(shares) = copies.iter().map(|c| c.shares).max() else {
                continue;
            };
            taken[i] = true;
            runs.push(Run {
                reference: group[i],
                base: base.to_string(),
                shares,
                last: lead[i][shares - 1].sha.clone(),
                tail: lead[i].len() - shares,
                copies,
            });
        }
    }
    Ok(runs)
}

/// First-parent commits of `base..tip`, oldest first.
fn leading(repo: &Path, base: &str, tip: &str) -> Result<Vec<Leading>, String> {
    let range = format!("{base}..{tip}");
    let out = git_bytes(
        repo,
        &[
            "log",
            "--reverse",
            "--first-parent",
            "--format=%H %s",
            "--end-of-options",
            &range,
        ],
    )?;
    if out.status != 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("log {range}: {}", err.trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut commits = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let (sha, subject) = line.split_once(' ').unwrap_or((line, ""));
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("log {range}: {line}"));
        }
        commits.push(Leading {
            sha: sha.to_string(),
            subject: subject.to_string(),
        });
    }
    Ok(commits)
}

/// Length of the leading run two heads share, and where it drifted. A
/// position belongs to the run when both commits have the same patch-id, or
/// the same non-empty subject (drifted). The run stops at the first position
/// that is neither. The same commit is patch-equal to itself, so two heads
/// forked from a commit no head sits on share their common commits as a run;
/// ancestry alone does not stack them because neither tip holds the other.
/// A run with no patch-equal commit is a subject coincidence, not a run.
fn shared_run(
    repo: &Path,
    reference: &[Leading],
    copy: &[Leading],
    patches: &mut PatchCache,
) -> Result<Option<(usize, Vec<Drift>)>, String> {
    let mut shares = 0usize;
    let mut equal = 0usize;
    let mut drifted = Vec::new();
    for (a, b) in reference.iter().zip(copy) {
        let pa = commit_patch(repo, &a.sha, patches)?;
        let pb = commit_patch(repo, &b.sha, patches)?;
        if pa.is_some() && pa == pb {
            equal += 1;
        } else if !a.subject.is_empty() && a.subject == b.subject {
            drifted.push(Drift {
                pos: shares + 1,
                reference: a.sha.clone(),
                copy: b.sha.clone(),
                subject: a.subject.clone(),
            });
        } else {
            break;
        }
        shares += 1;
    }
    if equal == 0 {
        return Ok(None);
    }
    Ok(Some((shares, drifted)))
}

/// One run per top-level item: the reference with its copy of the run and
/// its own tail, then each copy, then each drifted position under its copy.
fn runs_text(rows: &[Row], cands: &[usize], runs: &[Run]) -> String {
    let mut text = String::from("* RUNS\n\n");
    for run in runs {
        text.push_str(&format!(
            "- run {} base {} shares {} last {} tail {}\n",
            escape_cell(&rows[cands[run.reference]].branch),
            run.base,
            run.shares,
            run.last,
            run.tail
        ));
        for copy in &run.copies {
            text.push_str(&format!(
                "  - copy {} shares {} last {} tail {}\n",
                escape_cell(&rows[cands[copy.local]].branch),
                copy.shares,
                copy.last,
                copy.tail
            ));
            for drift in &copy.drifted {
                text.push_str(&format!(
                    "    - drifted {} {} {} {}\n",
                    drift.pos,
                    drift.reference,
                    drift.copy,
                    escape_cell(drift.subject.as_bytes())
                ));
            }
        }
    }
    text.push('\n');
    text
}

/// A RUNS item as the plan states it.
struct RunClaim {
    reference: Vec<u8>,
    base: String,
    shares: String,
    last: String,
    tail: String,
    copies: Vec<CopyClaim>,
}

struct CopyClaim {
    branch: Vec<u8>,
    shares: String,
    last: String,
    tail: String,
    drifted: Vec<(String, String, String)>,
}

/// `key value` pairs after the leading words of a RUNS line.
fn run_fields(line: &str, lead: usize) -> HashMap<String, String> {
    let words: Vec<&str> = line.split(' ').filter(|w| !w.is_empty()).collect();
    let mut map = HashMap::new();
    let mut i = lead;
    while i + 1 < words.len() {
        map.insert(words[i].to_string(), words[i + 1].to_string());
        i += 2;
    }
    map
}

fn parse_runs(text: &str) -> Result<Vec<RunClaim>, String> {
    let mut section = String::new();
    let mut runs: Vec<RunClaim> = Vec::new();
    for line in text.lines() {
        if let Some(title) = line.strip_prefix("* ") {
            section = title.trim().to_string();
            continue;
        }
        if section != "RUNS" || line.is_empty() {
            continue;
        }
        let field =
            |map: &HashMap<String, String>, key: &str| map.get(key).cloned().unwrap_or_default();
        if let Some(rest) = line.strip_prefix("- run ") {
            let branch = rest.split(' ').next().unwrap_or("");
            let map = run_fields(rest, 1);
            runs.push(RunClaim {
                reference: unescape_cell(branch)?,
                base: field(&map, "base"),
                shares: field(&map, "shares"),
                last: field(&map, "last"),
                tail: field(&map, "tail"),
                copies: Vec::new(),
            });
        } else if let Some(rest) = line.strip_prefix("  - copy ") {
            let run = runs
                .last_mut()
                .ok_or_else(|| "RUNS copy has no run".to_string())?;
            let branch = rest.split(' ').next().unwrap_or("");
            let map = run_fields(rest, 1);
            run.copies.push(CopyClaim {
                branch: unescape_cell(branch)?,
                shares: field(&map, "shares"),
                last: field(&map, "last"),
                tail: field(&map, "tail"),
                drifted: Vec::new(),
            });
        } else if let Some(rest) = line.strip_prefix("    - drifted ") {
            let copy = runs
                .last_mut()
                .and_then(|run| run.copies.last_mut())
                .ok_or_else(|| "RUNS drifted line has no copy".to_string())?;
            // The subject is last and is only for the reader.
            let mut words = rest.splitn(4, ' ');
            let pos = words.next().unwrap_or("").to_string();
            let reference = words.next().unwrap_or("").to_string();
            let theirs = words.next().unwrap_or("").to_string();
            copy.drifted.push((pos, reference, theirs));
        } else {
            return Err(format!("RUNS line not understood: {line}"));
        }
    }
    Ok(runs)
}

/// Re-derive every run the plan states against the live heads: each head
/// still sits on the stated merge base, each copy still shares the stated
/// number of commits with the reference and drifts at the stated positions,
/// the last and tail cells match, and ORDER lists the reference first.
fn runs_hold(
    repo: &Path,
    trunk_sha: &str,
    text: &str,
    patches: &mut PatchCache,
    failed: &mut Vec<String>,
) -> Result<(), String> {
    let claims = parse_runs(text)?;
    if claims.is_empty() {
        return Ok(());
    }
    let order = parse_order(text)?;
    let place = |branch: &[u8]| order.iter().position(|b| b.as_slice() == branch);
    for claim in &claims {
        let name = escape_cell(&claim.reference);
        let Some(reference) = run_head(repo, trunk_sha, &claim.reference, &claim.base)? else {
            failed.push(format!("run does not hold: {name}"));
            continue;
        };
        let mut longest = 0usize;
        for copy in &claim.copies {
            let copy_name = escape_cell(&copy.branch);
            let Some(theirs) = run_head(repo, trunk_sha, &copy.branch, &claim.base)? else {
                failed.push(format!("run does not hold: {copy_name}"));
                continue;
            };
            let Some((shares, drifted)) = shared_run(repo, &reference, &theirs, patches)? else {
                failed.push(format!("run does not hold: {copy_name}"));
                continue;
            };
            longest = longest.max(shares);
            let got: Vec<(String, String, String)> = drifted
                .into_iter()
                .map(|d| (d.pos.to_string(), d.reference, d.copy))
                .collect();
            let holds = same_count(&copy.shares, shares as u64)
                && copy.last == theirs[shares - 1].sha
                && same_count(&copy.tail, (theirs.len() - shares) as u64)
                && copy.drifted == got;
            if !holds {
                failed.push(format!("run does not hold: {copy_name}"));
            }
            if let (Some(at_ref), Some(at_copy)) = (place(&claim.reference), place(&copy.branch)) {
                if at_copy < at_ref {
                    failed.push(format!("order puts {name} after {copy_name}"));
                }
            }
        }
        let holds = longest > 0
            && same_count(&claim.shares, longest as u64)
            && claim.last == reference[longest - 1].sha
            && same_count(&claim.tail, (reference.len() - longest) as u64);
        if !holds {
            failed.push(format!("run does not hold: {name}"));
        }
    }
    Ok(())
}

/// The leading commits of a head that still sits on `base`, or `None`.
fn run_head(
    repo: &Path,
    trunk_sha: &str,
    branch: &[u8],
    base: &str,
) -> Result<Option<Vec<Leading>>, String> {
    let full = head_ref(branch);
    let Some(tip) = live_tip(repo, &full)? else {
        return Ok(None);
    };
    if merge_base(repo, trunk_sha, &tip)?.as_deref() != Some(base) {
        return Ok(None);
    }
    Ok(Some(leading(repo, base, &tip)?))
}

/// A subject shorter than this is too generic to treat as the same change.
const MIN_SUBJECT_WORDS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Upstream {
    Change,
    Subject,
    None,
}

enum Rewritten {
    Drop(Decision),
    Partial(String),
    None,
}

struct Logged {
    sha: String,
    tree: String,
    subject: String,
    message: String,
    broken: bool,
}

/// Grade an unrelated branch (no merge base with trunk) by testing whether
/// every non-merge commit reachable from `sha` is already represented on trunk
/// via `Kitline-Change`, long exact subject (>= 6 words), stable patch-id, or
/// identical tree OID (for rewritten roots / snapshots).
fn unrelated_rewritten_for(
    ctx: &Ctx<'_>,
    sha: &str,
    patches: &PatchStore,
) -> Result<Rewritten, String> {
    let logged = git_log(ctx.repo, true, sha)?;
    if logged.is_empty() {
        return Ok(Rewritten::None);
    }
    patches.bulk_patches(ctx.repo, sha)?;
    let trunk_pids = patches.prime_all_trunk(ctx.repo, ctx.trunk_sha)?;
    let mut matched = 0usize;
    for commit in &logged {
        if commit.broken {
            continue;
        }
        let by_mark = commit_upstream(commit, ctx.marks)? != Upstream::None;
        let by_tree = !commit.tree.is_empty() && ctx.marks.trees.contains_key(&commit.tree);
        let by_patch = patches
            .get(&commit.sha)
            .flatten()
            .is_some_and(|pid| trunk_pids.contains(&pid));
        if by_mark || by_tree || by_patch {
            matched += 1;
        }
    }
    let total = logged.len();
    if matched == 0 {
        return Ok(Rewritten::None);
    }
    if matched < total {
        return Ok(Rewritten::Partial(format!(
            "{matched} of {total} commits on trunk"
        )));
    }
    Ok(Rewritten::Drop(drop_of(
        "rewritten-root",
        format!("{matched}/{total} commits on trunk"),
        "rewritten root history on trunk",
    )))
}

fn rewritten_holds(ctx: &Ctx<'_>, sha: &str, check: &str) -> Result<bool, String> {
    let Some(base) = merge_base(ctx.repo, ctx.trunk_sha, sha)? else {
        return Ok(false);
    };
    match rewritten_for(ctx, &base, sha)? {
        Rewritten::Drop(decision) => Ok(decision.grade == check),
        _ => Ok(false),
    }
}

/// Change-id first, then a long subject. Merges omitted.
///
/// Verdicts are memoized per commit sha. Only shas missing from the memo are
/// read, in one `git log --stdin --no-walk=unsorted` batch.
fn rewritten_for(ctx: &Ctx<'_>, base: &str, sha: &str) -> Result<Rewritten, String> {
    let shas = rev_list(ctx.repo, &["--no-merges"], &format!("{base}..{sha}"))?;
    remember_verdicts(ctx, &shas)?;
    let verdicts = ctx.marks.verdicts.lock().unwrap_or_else(|e| e.into_inner());
    let mut by_change = 0usize;
    let mut by_subject = 0usize;
    for sha in &shas {
        match verdicts.get(sha).copied().unwrap_or(Upstream::None) {
            Upstream::Change => by_change += 1,
            Upstream::Subject => by_subject += 1,
            Upstream::None => {}
        }
    }
    Ok(verdict(by_change, by_subject, shas.len()))
}

fn remember_verdicts(ctx: &Ctx<'_>, shas: &[String]) -> Result<(), String> {
    let missing: Vec<String> = {
        let verdicts = ctx.marks.verdicts.lock().unwrap_or_else(|e| e.into_inner());
        shas.iter()
            .filter(|sha| !verdicts.contains_key(sha.as_str()))
            .cloned()
            .collect()
    };
    if missing.is_empty() {
        return Ok(());
    }
    let logged = log_commits(ctx.repo, &missing)?;
    let mut found = HashMap::with_capacity(logged.len());
    for commit in &logged {
        if commit.broken || commit.sha.is_empty() {
            continue;
        }
        found.insert(commit.sha.clone(), commit_upstream(commit, ctx.marks)?);
    }
    let mut verdicts = ctx.marks.verdicts.lock().unwrap_or_else(|e| e.into_inner());
    for sha in missing {
        let up = found.remove(&sha).unwrap_or(Upstream::None);
        verdicts.insert(sha, up);
    }
    Ok(())
}

fn log_commits(repo: &Path, shas: &[String]) -> Result<Vec<Logged>, String> {
    if shas.is_empty() {
        return Ok(Vec::new());
    }
    let mut body = String::new();
    for sha in shas {
        body.push_str(sha);
        body.push('\n');
    }
    let out = git_feed(
        repo,
        &[
            "log",
            "-z",
            "--stdin",
            "--no-walk=unsorted",
            "--format=%H%n%T%n%s%n%B",
            "--end-of-options",
        ],
        &body,
    )?;
    if out.status != 0 {
        return Err(format!(
            "log commits: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_log(&out.stdout)
}

fn verdict(by_change: usize, by_subject: usize, n: usize) -> Rewritten {
    let matched = by_change + by_subject;
    if n == 0 || matched == 0 {
        return Rewritten::None;
    }
    if matched < n {
        return Rewritten::Partial(format!("{matched} of {n} upstream by change-id/subject"));
    }
    if by_subject == 0 {
        return Rewritten::Drop(drop_of(
            "change-id",
            matched.to_string(),
            "change-id on trunk",
        ));
    }
    Rewritten::Drop(drop_of(
        "subject",
        matched.to_string(),
        "subject on trunk (rewritten)",
    ))
}

fn commit_upstream(commit: &Logged, marks: &TrunkMarks) -> Result<Upstream, String> {
    if commit.broken {
        return Ok(Upstream::None);
    }
    let found = marks.trailers_for(&commit.message)?;
    for bad in &found.invalid {
        marks.warn_invalid(&commit.sha, bad);
    }
    let on_id = found.invalid.is_empty()
        && !found.ids.is_empty()
        && found.ids.iter().all(|id| marks.ids.contains_key(id));
    let on_subject = marks.subjects.contains_key(&commit.subject);
    Ok(kind_of(on_id, &commit.subject, on_subject))
}

fn kind_of(change_on_trunk: bool, subject: &str, subject_on_trunk: bool) -> Upstream {
    if change_on_trunk {
        Upstream::Change
    } else if subject_on_trunk && subject_words(subject) >= MIN_SUBJECT_WORDS {
        Upstream::Subject
    } else {
        Upstream::None
    }
}

fn subject_words(subject: &str) -> usize {
    subject.split_whitespace().count()
}

fn message_changes(message: &str) -> Result<LenientTrailers, String> {
    kitline_core::read_lenient(message).map_err(|err| err.to_string())
}

fn trunk_marks(repo: &Path, trunk: &str) -> Result<TrunkMarks, String> {
    let logged = git_log(repo, false, trunk)?;
    let marks = TrunkMarks {
        ids: HashMap::new(),
        subjects: HashMap::new(),
        trees: HashMap::new(),
        reverts: Reverts::default(),
        warned: Mutex::new(HashSet::new()),
        parsed: Mutex::new(HashMap::new()),
        verdicts: Mutex::new(HashMap::new()),
    };
    let mut ids: HashMap<ChangeId, Vec<String>> = HashMap::new();
    let mut subjects: HashMap<String, Vec<String>> = HashMap::new();
    let mut trees = HashMap::new();
    let mut reverts = Reverts::default();
    for commit in logged {
        if commit.broken {
            continue;
        }
        if !commit.tree.is_empty() {
            trees
                .entry(commit.tree)
                .or_insert_with(|| commit.sha.clone());
        }
        reverts.note(&commit.sha, &commit.subject, &commit.message);
        if !commit.subject.is_empty() {
            subjects
                .entry(commit.subject)
                .or_default()
                .push(commit.sha.clone());
        }
        let found = marks.trailers_for(&commit.message)?;
        for bad in &found.invalid {
            marks.warn_invalid(&commit.sha, bad);
        }
        for id in found.ids {
            ids.entry(id).or_default().push(commit.sha.clone());
        }
    }
    Ok(TrunkMarks {
        ids,
        subjects,
        trees,
        reverts,
        warned: marks.warned,
        parsed: marks.parsed,
        verdicts: marks.verdicts,
    })
}

fn git_log(repo: &Path, no_merges: bool, range: &str) -> Result<Vec<Logged>, String> {
    let out = if no_merges {
        git_bytes(
            repo,
            &[
                "log",
                "-z",
                "--no-merges",
                "--format=%H%n%T%n%s%n%B",
                "--end-of-options",
                range,
            ],
        )?
    } else {
        git_bytes(
            repo,
            &[
                "log",
                "-z",
                "--format=%H%n%T%n%s%n%B",
                "--end-of-options",
                range,
            ],
        )?
    };
    if out.status != 0 {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("log {range}: {}", err.trim()));
    }
    parse_log(&out.stdout)
}

fn parse_log(bytes: &[u8]) -> Result<Vec<Logged>, String> {
    let mut out = Vec::new();
    for record in bytes.split(|b| *b == 0) {
        if record.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(record) else {
            out.push(Logged {
                sha: String::new(),
                tree: String::new(),
                subject: String::new(),
                message: String::new(),
                broken: true,
            });
            continue;
        };
        let Some((sha, rest)) = text.split_once('\n') else {
            return Err("commit log record has no tree".into());
        };
        if !is_hex_oid(sha) {
            return Err(format!("commit log sha {sha}"));
        }
        let Some((tree, rest)) = rest.split_once('\n') else {
            return Err(format!("commit log record for {sha} has no subject"));
        };
        if !is_hex_oid(tree) {
            return Err(format!("commit log tree {tree}"));
        }
        let Some((subject, message)) = rest.split_once('\n') else {
            return Err(format!("commit log record for {sha} has no message"));
        };
        out.push(Logged {
            sha: sha.to_string(),
            tree: tree.to_string(),
            subject: subject.to_string(),
            message: message.to_string(),
            broken: false,
        });
    }
    Ok(out)
}

#[derive(Clone)]
struct PartialMeta {
    trunk_sha: String,
    trunk_ref: String,
    check_cmd: String,
    keep: Vec<String>,
}

impl PartialMeta {
    fn new(trunk_sha: &str, trunk_ref: &str, check_cmd: &str, keep: &[String]) -> Self {
        let mut keep = keep.to_vec();
        keep.sort();
        Self {
            trunk_sha: trunk_sha.to_string(),
            trunk_ref: trunk_ref.to_string(),
            check_cmd: check_cmd.to_string(),
            keep,
        }
    }
}

enum PartialRead {
    Absent,
    Stale(String),
    Ready { rows: Vec<Row>, truncated: bool },
}

#[derive(Debug)]
struct PartialPlan {
    path: PathBuf,
    file: fs::File,
}

impl PartialPlan {
    /// Publish `<out>.partial` as a private `0o600` file.
    ///
    /// The header and `seeds` are written to a sibling temp file and renamed
    /// into place, so a crash cannot leave a truncated plan and a symlink at
    /// the destination is left untouched. The returned file is that same
    /// handle, positioned after the seeded rows, and later rows append to it.
    fn create(out: &Path, meta: &PartialMeta, seeds: &[&Row]) -> Result<Self, String> {
        let path = partial_path(out);
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                fs::create_dir_all(parent).map_err(|e| format!("partial plan: {e}"))?;
                parent.to_path_buf()
            }
            _ => PathBuf::from("."),
        };
        if fs::symlink_metadata(&path).is_ok_and(|info| info.file_type().is_symlink()) {
            return Err("partial plan: refusing to replace a symlink".into());
        }
        let mut tmp = tempfile::Builder::new()
            .prefix(".kitline-partial-")
            .rand_bytes(12)
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(&parent)
            .map_err(|e| format!("partial plan: {e}"))?;
        let header = render_partial_header(meta);
        tmp.write_all(header.as_bytes())
            .map_err(|e| format!("partial plan: {e}"))?;
        for row in seeds {
            write_partial_line(&mut tmp, row)?;
        }
        tmp.flush().map_err(|e| format!("partial plan: {e}"))?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("partial plan: {e}"))?;
        tmp.as_file()
            .sync_all()
            .map_err(|e| format!("partial plan: {e}"))?;
        let file = tmp
            .persist(&path)
            .map_err(|err| format!("partial plan: {}", err.error))?;
        if let Ok(dir) = fs::File::open(&parent) {
            let _ = dir.sync_all();
        }
        Ok(Self { path, file })
    }

    fn push(&mut self, row: &Row) -> Result<(), String> {
        write_partial_line(&mut self.file, row)?;
        self.file
            .flush()
            .map_err(|e| format!("partial plan: {e}"))?;
        self.file
            .sync_all()
            .map_err(|e| format!("partial plan: {e}"))?;
        Ok(())
    }

    fn finish(self) -> Result<(), String> {
        let PartialPlan { path, file } = self;
        drop(file);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(format!("partial plan: {err}")),
        }
    }
}

fn write_partial_line(file: &mut impl Write, row: &Row) -> Result<(), String> {
    let mut line = partial_row(row).into_bytes();
    line.push(b'\n');
    file.write_all(&line)
        .map_err(|e| format!("partial plan: {e}"))
}

fn partial_path(out: &Path) -> PathBuf {
    let mut name = out.as_os_str().to_os_string();
    name.push(".partial");
    PathBuf::from(name)
}

fn resume_key(branch: &[u8], sha: &str) -> (Vec<u8>, String) {
    (branch.to_vec(), sha.to_string())
}

fn resume_map(rows: Vec<Row>) -> ResumedRows {
    let mut map = HashMap::with_capacity(rows.len());
    for row in rows {
        map.insert(resume_key(&row.branch, &row.sha), row);
    }
    map
}

fn load_resumed(
    cli: &TriageCli,
    trunk_sha: &str,
    trunk_ref: &str,
) -> Result<(PartialMeta, ResumedRows), String> {
    let meta = PartialMeta::new(
        trunk_sha,
        trunk_ref,
        cli.check_cmd.as_deref().unwrap_or(""),
        &cli.keep,
    );
    if !cli.resume {
        return Ok((meta, HashMap::new()));
    }
    let resumed = match load_partial(&partial_path(&cli.out), &meta)? {
        PartialRead::Absent => HashMap::new(),
        PartialRead::Stale(why) => {
            eprintln!("triage: ignoring stale partial plan ({why})");
            HashMap::new()
        }
        PartialRead::Ready { rows, truncated } => noted_resume(rows, truncated),
    };
    Ok((meta, resumed))
}

fn noted_resume(rows: Vec<Row>, truncated: bool) -> ResumedRows {
    if truncated {
        eprintln!("triage: ignoring truncated trailing line in partial plan");
    }
    resume_map(rows)
}

fn pending_heads(heads: &[Head], resumed: &ResumedRows) -> Vec<Head> {
    heads
        .iter()
        .filter(|head| !resumed.contains_key(&resume_key(&head.name, &head.sha)))
        .cloned()
        .collect()
}

fn seed_partial<'a>(heads: &[Head], resumed: &'a ResumedRows) -> Vec<&'a Row> {
    let mut rows = Vec::new();
    for head in heads {
        if let Some(row) = resumed.get(&resume_key(&head.name, &head.sha)) {
            rows.push(row);
        }
    }
    rows
}

type PrimedPending = (PatchStore, HashMap<String, Merge>, Vec<PathBuf>);

fn prime_pending(
    work_repo: &Path,
    scratch_objects: Option<&Path>,
    trunk_sha: &str,
    pending: &[Head],
    jobs: usize,
    merge_drivers: &[String],
) -> Result<PrimedPending, String> {
    if pending.is_empty() {
        return Ok((
            PatchStore::from_cache(PatchCache::new()),
            HashMap::new(),
            Vec::new(),
        ));
    }
    let (patch_ready, merge_ready) = std::thread::scope(|scope| {
        let patch_job = scope.spawn(|| -> Result<PatchCache, String> {
            let mut patches = PatchCache::new();
            prime_reachable(work_repo, trunk_sha, pending, &mut patches)?;
            prime_tip_diffs(work_repo, trunk_sha, pending, &mut patches)?;
            Ok(patches)
        });
        let merge_job = scope.spawn(|| {
            precompute_merges(
                work_repo,
                scratch_objects,
                trunk_sha,
                pending,
                jobs,
                merge_drivers,
            )
        });
        let patches = match patch_job.join() {
            Ok(result) => result,
            Err(_) => Err("patch-id worker panicked".to_string()),
        };
        let merges = match merge_job.join() {
            Ok(result) => result,
            Err(_) => Err("merge worker panicked".to_string()),
        };
        (patches, merges)
    });
    let (merges, slots) = merge_ready?;
    Ok((PatchStore::from_cache(patch_ready?), merges, slots))
}

fn render_partial_header(meta: &PartialMeta) -> String {
    let mut buf = String::new();
    buf.push_str("#+partial_version: 1\n");
    buf.push_str(&format!(
        "#+trunk_sha: {}\n",
        escape_cell(meta.trunk_sha.as_bytes())
    ));
    buf.push_str(&format!(
        "#+trunk_ref: {}\n",
        escape_cell(meta.trunk_ref.as_bytes())
    ));
    buf.push_str(&format!(
        "#+check_cmd: {}\n",
        escape_cell(meta.check_cmd.as_bytes())
    ));
    for pat in &meta.keep {
        buf.push_str(&format!("#+keep: {}\n", escape_cell(pat.as_bytes())));
    }
    buf.push_str(&header_of(PARTIAL_COLS));
    buf.push('\n');
    buf.push_str(&separator(PARTIAL_COLS.len()));
    buf.push('\n');
    buf
}

fn partial_row(row: &Row) -> String {
    let ahead = row.ahead.to_string();
    let behind = row.behind.to_string();
    let epoch = row.author_new_epoch.to_string();
    let cells = [
        escape_cell(&row.branch),
        escape_cell(row.sha.as_bytes()),
        escape_cell(row.base.as_bytes()),
        escape_cell(ahead.as_bytes()),
        escape_cell(behind.as_bytes()),
        escape_cell(row.author_old.as_bytes()),
        escape_cell(row.author_new.as_bytes()),
        escape_cell(epoch.as_bytes()),
        escape_cell(row.grade.as_bytes()),
        escape_cell(row.bucket.key().as_bytes()),
        escape_cell(row.check.as_bytes()),
        escape_cell(row.evidence.as_bytes()),
        escape_cell(row.applies.as_bytes()),
        escape_cell(row.builds.as_bytes()),
        escape_cell(row.conflicts.as_bytes()),
        escape_cell(row.dropped.as_bytes()),
        escape_cell(row.reason.as_bytes()),
    ];
    join_cells(&cells)
}

fn load_partial(path: &Path, expect: &PartialMeta) -> Result<PartialRead, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err("partial plan: refusing to read a symlink".into());
        }
        Ok(meta) if !meta.is_file() => {
            return Err("partial plan: refusing to read a non-regular file".into());
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(PartialRead::Absent),
        Err(err) => return Err(format!("partial plan: {err}")),
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(PartialRead::Absent),
        Err(err) => return Err(format!("partial plan: {err}")),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(PartialRead::Stale("not utf-8".into()));
    };
    Ok(parse_partial(&text, expect))
}

struct PartialFields {
    version: Option<String>,
    trunk: Option<String>,
    trunk_ref: Option<String>,
    check: Option<String>,
    saw_check: bool,
    keep: Vec<String>,
}

fn note_partial_key(key: &str, text: String, fields: &mut PartialFields) {
    match key {
        "partial_version" => fields.version = Some(text),
        "trunk_sha" => fields.trunk = Some(text),
        "trunk_ref" => fields.trunk_ref = Some(text),
        "check_cmd" => {
            fields.saw_check = true;
            fields.check = Some(text);
        }
        "keep" => fields.keep.push(text),
        _ => {}
    }
}

fn stale_meta(fields: &mut PartialFields, expect: &PartialMeta) -> Option<String> {
    let version = fields.version.clone().unwrap_or_default();
    if version != "1" {
        return Some(format!("partial_version {version}"));
    }
    if fields.trunk.as_deref() != Some(expect.trunk_sha.as_str()) {
        return Some(format!(
            "trunk_sha {}",
            fields.trunk.clone().unwrap_or_default()
        ));
    }
    if fields.trunk_ref.as_deref() != Some(expect.trunk_ref.as_str()) {
        return Some(format!(
            "trunk_ref {}",
            fields.trunk_ref.clone().unwrap_or_default()
        ));
    }
    if !fields.saw_check || fields.check.as_deref() != Some(expect.check_cmd.as_str()) {
        return Some("check_cmd".to_string());
    }
    fields.keep.sort();
    if fields.keep != expect.keep {
        return Some("keep".to_string());
    }
    None
}

fn split_trailing(text: &str) -> (&str, bool) {
    if text.is_empty() || text.ends_with('\n') {
        (text, false)
    } else if let Some(i) = text.rfind('\n') {
        (&text[..=i], true)
    } else {
        ("", true)
    }
}

fn parse_partial(text: &str, expect: &PartialMeta) -> PartialRead {
    let (complete, mut truncated) = split_trailing(text);
    let mut fields = PartialFields {
        version: None,
        trunk: None,
        trunk_ref: None,
        check: None,
        saw_check: false,
        keep: Vec::new(),
    };
    let mut header: Vec<String> = Vec::new();
    let mut data: Vec<String> = Vec::new();
    for line in complete.lines() {
        if let Some(rest) = line.strip_prefix("#+") {
            if let Some((key, value)) = rest.split_once(':') {
                let value = value.strip_prefix(' ').unwrap_or(value);
                let text = match header_text(value) {
                    Ok(text) => text,
                    Err(err) => return PartialRead::Stale(err),
                };
                note_partial_key(key, text, &mut fields);
            }
            continue;
        }
        if !line.starts_with('|') {
            continue;
        }
        let got = cells(line);
        if got.is_empty() || got.iter().all(|cell| !cell.is_empty() && dash(cell)) {
            continue;
        }
        if header.is_empty() {
            header = got;
            continue;
        }
        data.push(line.to_string());
    }
    if let Some(why) = stale_meta(&mut fields, expect) {
        return PartialRead::Stale(why);
    }
    for &col in PARTIAL_COLS {
        if !header.iter().any(|name| name == col) {
            return PartialRead::Stale(format!("missing column {col}"));
        }
    }
    let mut rows = Vec::new();
    for (i, line) in data.iter().enumerate() {
        match row_from_partial(&header, &cells(line)) {
            Ok(row) => rows.push(row),
            Err(_) if i + 1 == data.len() => {
                truncated = true;
            }
            Err(err) => return PartialRead::Stale(err),
        }
    }
    PartialRead::Ready { rows, truncated }
}

fn row_from_partial(header: &[String], cells: &[String]) -> Result<Row, String> {
    let mut branch = Vec::new();
    let mut sha = String::new();
    let mut base = String::new();
    let mut ahead = String::new();
    let mut behind = String::new();
    let mut author_old = String::new();
    let mut author_new = String::new();
    let mut author_new_epoch = String::new();
    let mut grade = String::new();
    let mut bucket = String::new();
    let mut check = String::new();
    let mut evidence = String::new();
    let mut applies = String::new();
    let mut builds = String::new();
    let mut conflicts = String::new();
    let mut dropped = String::new();
    let mut reason = String::new();
    let mut have = HashSet::new();
    for (i, cell) in cells.iter().enumerate() {
        let Some(name) = header.get(i) else {
            continue;
        };
        have.insert(name.clone());
        match name.as_str() {
            "branch" => branch = unescape_cell(cell)?,
            "sha" => sha = cell_string(cell)?,
            "base" => base = cell_string(cell)?,
            "ahead" => ahead = cell_string(cell)?,
            "behind" => behind = cell_string(cell)?,
            "author_old" => author_old = cell_string(cell)?,
            "author_new" => author_new = cell_string(cell)?,
            "author_new_epoch" => author_new_epoch = cell_string(cell)?,
            "grade" => grade = cell_string(cell)?,
            "bucket" => bucket = cell_string(cell)?,
            "check" => check = cell_string(cell)?,
            "evidence" => evidence = cell_string(cell)?,
            "applies" => applies = cell_string(cell)?,
            "builds" => builds = cell_string(cell)?,
            "conflicts" => conflicts = cell_string(cell)?,
            "dropped" => dropped = cell_string(cell)?,
            "reason" => reason = cell_string(cell)?,
            _ => {}
        }
    }
    for &col in PARTIAL_COLS {
        if !have.contains(col) {
            return Err(format!("missing {col}"));
        }
    }
    if branch.is_empty() {
        return Err("row has no branch".into());
    }
    let ahead = must_u64("ahead", &ahead)?;
    let behind = must_u64("behind", &behind)?;
    let author_new_epoch = must_i64("author_new_epoch", &author_new_epoch)?;
    Ok(Row {
        branch,
        sha,
        base,
        ahead,
        behind,
        author_old,
        author_new,
        author_new_epoch,
        grade,
        bucket: parse_bucket(&bucket)?,
        check,
        evidence,
        applies,
        builds,
        conflicts,
        dropped,
        reason,
    })
}

fn must_u64(name: &str, text: &str) -> Result<u64, String> {
    match text.parse::<u64>() {
        Ok(n) => Ok(n),
        Err(_) => Err(format!("bad {name} {text}")),
    }
}

fn must_i64(name: &str, text: &str) -> Result<i64, String> {
    match text.parse::<i64>() {
        Ok(n) => Ok(n),
        Err(_) => Err(format!("bad {name} {text}")),
    }
}

fn parse_bucket(text: &str) -> Result<Bucket, String> {
    match text {
        "keep" => Ok(Bucket::Keep),
        "drop" => Ok(Bucket::Drop),
        "rebase" => Ok(Bucket::Rebase),
        "rest" => Ok(Bucket::Rest),
        "unsorted" => Ok(Bucket::Unsorted),
        other => Err(format!("unknown bucket {other}")),
    }
}

fn clone_temp(dst: &Path) -> &Path {
    match dst.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

const DEFAULT_MIN_FREE: u64 = 64 * 1024 * 1024;

/// `None` means the floor check is off (`KITLINE_MIN_FREE_BYTES=0`).
fn parse_min_free(raw: Option<&str>) -> Result<Option<u64>, String> {
    let Some(raw) = raw else {
        return Ok(Some(DEFAULT_MIN_FREE));
    };
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Some(DEFAULT_MIN_FREE));
    }
    let n: u64 = text
        .parse()
        .map_err(|_| format!("KITLINE_MIN_FREE_BYTES is not an integer: {raw}"))?;
    if n == 0 {
        Ok(None)
    } else {
        Ok(Some(n))
    }
}

fn min_free_floor() -> Result<Option<u64>, String> {
    match std::env::var("KITLINE_MIN_FREE_BYTES") {
        Ok(value) => parse_min_free(Some(&value)),
        Err(std::env::VarError::NotPresent) => parse_min_free(None),
        Err(std::env::VarError::NotUnicode(_)) => Err("KITLINE_MIN_FREE_BYTES is not utf-8".into()),
    }
}

fn ensure_free_floor(dir: &Path, floor: Option<u64>) -> Result<(), String> {
    let Some(floor) = floor.filter(|n| *n > 0) else {
        return Ok(());
    };
    let free = free_bytes(dir)?;
    if free >= floor {
        return Ok(());
    }
    Err(format!(
        "not enough free space in {}: {free} bytes free, need at least {floor} bytes (KITLINE_MIN_FREE_BYTES)",
        dir.display()
    ))
}

fn ensure_min_free(dir: &Path) -> Result<(), String> {
    ensure_free_floor(dir, min_free_floor()?)
}

/// The bare clone needs about as much room as the objects it copies.
/// Refuse when the temp filesystem has less than twice that. A remote URL
/// has no local object size, so only the free-space floor applies.
fn refuse_tight_disk(repo: &Path, temp: &Path) -> Result<(), String> {
    refuse_tight_disk_with(repo, temp, min_free_floor()?)
}

fn refuse_tight_disk_with(repo: &Path, temp: &Path, floor: Option<u64>) -> Result<(), String> {
    ensure_free_floor(temp, floor)?;
    let Some(objects) = repo_objects_bytes(repo)? else {
        return Ok(());
    };
    let free = free_bytes(temp)?;
    if clone_fits(free, objects) {
        return Ok(());
    }
    Err(space_message(temp, free, objects))
}

fn clone_fits(free: u64, objects: u64) -> bool {
    free >= objects.saturating_mul(2)
}

fn space_message(dir: &Path, free: u64, objects: u64) -> String {
    let need = objects.saturating_mul(2);
    format!(
        "not enough free space in {}: {free} bytes free, need {need} bytes (twice {objects} bytes of git objects)",
        dir.display()
    )
}

fn repo_objects_bytes(repo: &Path) -> Result<Option<u64>, String> {
    if !repo.exists() {
        return Ok(None);
    }
    if let Ok(bytes) = objects_dir_bytes(repo) {
        return Ok(Some(bytes));
    }
    count_objects_bytes(repo)
}

fn objects_dir_bytes(repo: &Path) -> Result<u64, String> {
    let path = objects_path(repo)?;
    if !path.is_dir() {
        return Err(format!(
            "objects path is not a directory: {}",
            path.display()
        ));
    }
    dir_file_bytes(&path)
}

fn objects_path(repo: &Path) -> Result<PathBuf, String> {
    let args = [
        OsStr::new("-c"),
        OsStr::new("core.quotePath=false"),
        OsStr::new("rev-parse"),
        OsStr::new("--path-format=absolute"),
        OsStr::new("--git-path"),
        OsStr::new("objects"),
    ];
    let out = gitutil::git_raw(repo, &args);
    if out.status != 0 {
        return Err(format!("objects path: {}", stderr_text(&out.stderr)));
    }
    let path = trim_ascii(&out.stdout);
    if path.is_empty() {
        return Err("objects path is empty".into());
    }
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

fn dir_file_bytes(root: &Path) -> Result<u64, String> {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|e| format!("objects size {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("objects size {}: {e}", dir.display()))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("objects size {}: {e}", path.display()))?;
            let kind = meta.file_type();
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

fn count_objects_bytes(repo: &Path) -> Result<Option<u64>, String> {
    let out = gitutil::git(repo, &["count-objects", "-vH"]);
    if out.status != 0 {
        return Ok(None);
    }
    parse_count_objects(&out.stdout)
        .map(Some)
        .ok_or_else(|| format!("count-objects: {}", out.stdout.trim()))
}

fn parse_count_objects(text: &str) -> Option<u64> {
    let mut loose = None;
    let mut packed = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("size-pack:") {
            packed = parse_human_bytes(rest.trim());
        } else if let Some(rest) = line.strip_prefix("size:") {
            loose = parse_human_bytes(rest.trim());
        }
    }
    Some(loose?.saturating_add(packed?))
}

fn parse_human_bytes(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let number = parts.next()?;
    let unit = parts.next().unwrap_or("bytes");
    if parts.next().is_some() {
        return None;
    }
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let factor = match unit {
        "bytes" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let bytes = value * factor;
    if !bytes.is_finite() || bytes > u64::MAX as f64 {
        return None;
    }
    Some(bytes.round() as u64)
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[allow(dead_code)]
fn parse_stat_free(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let avail: u64 = parts.next()?.parse().ok()?;
    let size: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(avail.saturating_mul(size))
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
fn free_bytes(path: &Path) -> Result<u64, String> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err("temp path contains a nul".into());
    }
    let mut c_path = Vec::with_capacity(bytes.len() + 1);
    c_path.extend_from_slice(bytes);
    c_path.push(0);
    let mut st = StatVfs {
        f_bsize: 0,
        f_frsize: 0,
        f_blocks: 0,
        f_bfree: 0,
        f_bavail: 0,
        f_files: 0,
        f_ffree: 0,
        f_favail: 0,
        f_fsid: 0,
        f_flag: 0,
        f_namemax: 0,
        f_type: 0,
        f_spare: [0; 5],
    };
    // glibc `struct statvfs` on 64-bit Linux. `f_bavail` * `f_frsize` is the
    // space a normal user can still allocate on this filesystem.
    // SAFETY: `c_path` is NUL-terminated with no interior NUL, and `st` is a
    // writable `StatVfs` of that layout.
    let rc = unsafe { statvfs(c_path.as_ptr().cast(), &mut st) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("free space in {}: {err}", path.display()));
    }
    match statvfs_free_bytes(st.f_bavail, st.f_frsize) {
        Some(bytes) => Ok(bytes),
        None => Err(format!("free space in {}: block size is 0", path.display())),
    }
}

/// `f_bavail` is unsigned in `struct statvfs`, but the kernel stores a signed
/// count. Past the root reserve, or over quota, that count is negative and
/// shows up as a huge unsigned value. Treat the high bit as "no space".
#[cfg_attr(
    not(all(target_os = "linux", target_pointer_width = "64")),
    allow(dead_code)
)]
fn statvfs_free_bytes(bavail: u64, frsize: u64) -> Option<u64> {
    if frsize == 0 {
        return None;
    }
    let signed = bavail as i64;
    if signed < 0 {
        return Some(0);
    }
    Some((signed as u64).saturating_mul(frsize))
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[repr(C)]
struct StatVfs {
    f_bsize: u64,
    f_frsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: u64,
    f_flag: u64,
    f_namemax: u64,
    f_type: u32,
    f_spare: [i32; 5],
}

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
extern "C" {
    fn statvfs(path: *const std::os::raw::c_char, buf: *mut StatVfs) -> i32;
}

/// Available bytes from one `df -k -P` report.
///
/// POSIX `-P` prints `Filesystem`, `1024-blocks`, `Used`, `Available`,
/// `Capacity`, and `Mounted on`. The filesystem name and the mount point may
/// contain spaces, and a long name may wrap onto the next line. A `%` inside
/// the filesystem name is not the capacity column: capacity is the first
/// `NN%` preceded by the block count, used count, and available count. A
/// negative available count is reported as zero bytes.
#[cfg_attr(
    all(target_os = "linux", target_pointer_width = "64"),
    allow(dead_code)
)]
fn parse_df_pk_free(text: &str) -> Option<u64> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let start = if available_df_bytes(lines[0]).is_some() {
        0
    } else {
        1
    };
    let mut joined = String::new();
    for line in &lines[start..] {
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(line);
        if let Some(bytes) = available_df_bytes(&joined) {
            return Some(bytes);
        }
    }
    None
}

#[cfg_attr(
    all(target_os = "linux", target_pointer_width = "64"),
    allow(dead_code)
)]
fn is_df_capacity(field: &str) -> bool {
    let Some(number) = field.strip_suffix('%') else {
        return false;
    };
    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg_attr(
    all(target_os = "linux", target_pointer_width = "64"),
    allow(dead_code)
)]
fn available_df_bytes(record: &str) -> Option<u64> {
    let fields: Vec<&str> = record.split_whitespace().collect();
    for cap in 3..fields.len() {
        if !is_df_capacity(fields[cap]) {
            continue;
        }
        if fields[cap - 3].parse::<u64>().is_err() || fields[cap - 2].parse::<u64>().is_err() {
            continue;
        }
        let Some(avail) = df_available_kib(fields[cap - 1]) else {
            continue;
        };
        return Some(avail.saturating_mul(1024));
    }
    None
}

/// Signed `Available` count in KiB. A negative count is zero; a non-negative
/// count becomes `u64`. A token that `i128` cannot parse falls back to `u64`.
#[cfg_attr(
    all(target_os = "linux", target_pointer_width = "64"),
    allow(dead_code)
)]
fn df_available_kib(field: &str) -> Option<u64> {
    if let Ok(value) = field.parse::<i128>() {
        if value < 0 {
            return Some(0);
        }
        return u64::try_from(value).ok();
    }
    field.parse().ok()
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
fn free_bytes(path: &Path) -> Result<u64, String> {
    let text = path
        .to_str()
        .ok_or_else(|| "temp path is not utf-8".to_string())?;
    if text.is_empty() || text.starts_with('-') || text.contains('\0') {
        return Err(format!("free space in {text}: path is not a df operand"));
    }
    let out = Command::new("df")
        .args(["-k", "-P", text])
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| format!("free space in {text}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("free space in {text}: {}", err.trim()));
    }
    let got = String::from_utf8_lossy(&out.stdout);
    parse_df_pk_free(&got).ok_or_else(|| format!("free space in {text}: {}", got.trim()))
}

#[cfg(test)]
mod order_tests {
    use super::*;

    fn keys(epochs: &[i64]) -> Vec<(u8, i64, Vec<u8>)> {
        epochs
            .iter()
            .enumerate()
            .map(|(i, epoch)| (0, *epoch, vec![b'a' + i as u8]))
            .collect()
    }

    #[test]
    fn chain_lands_base_first() {
        let under = vec![HashSet::new(), HashSet::from([0]), HashSet::from([0, 1])];
        let imm = immediate(&under);
        assert_eq!(imm[2], vec![1]);
        assert_eq!(topo(&imm, &keys(&[1, 2, 3])), vec![0, 1, 2]);
    }

    #[test]
    fn fork_orders_children_by_age() {
        let under = vec![HashSet::new(), HashSet::from([0]), HashSet::from([0])];
        let imm = immediate(&under);
        assert_eq!(topo(&imm, &keys(&[1, 3, 2])), vec![0, 2, 1]);
    }

    #[test]
    fn two_parents_both_precede_the_child() {
        let under = vec![HashSet::new(), HashSet::new(), HashSet::from([0, 1])];
        let imm = immediate(&under);
        assert_eq!(imm[2].len(), 2);
        let order = topo(&imm, &keys(&[2, 1, 3]));
        assert_eq!(order.last().copied(), Some(2));
        assert!(order.iter().position(|i| *i == 0).unwrap() < 2);
        assert!(order.iter().position(|i| *i == 1).unwrap() < 2);
    }
}

#[cfg(test)]
mod rule_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn negative_statvfs_available_blocks_are_zero() {
        assert_eq!(statvfs_free_bytes(u64::MAX, 4096), Some(0));
        assert_eq!(statvfs_free_bytes(1_u64 << 63, 4096), Some(0));
        assert_eq!(statvfs_free_bytes(4, 1024), Some(4096));
        assert_eq!(statvfs_free_bytes(4, 0), None);
    }

    #[test]
    fn bound_list_keeps_a_short_list_and_collapses_the_tail() {
        let items: Vec<String> = (0..4).map(|n| format!("c{n}")).collect();
        assert_eq!(bound_list(&items, 0), "c0,c1,c2,c3");
        assert_eq!(bound_list(&items, 4), "c0,c1,c2,c3");
        assert_eq!(bound_list(&items, 2), "c0,c1,+2 more");
        assert!(is_more_summary("+2 more"));
        assert!(is_more_summary("+10 more"));
        assert!(!is_more_summary("c0"));
        assert!(!is_more_summary("+ more"));
        assert!(!is_more_summary("+2 more extra"));
        assert!(!is_more_summary("2 more"));
    }

    static N: AtomicU64 = AtomicU64::new(0);

    fn empty_marks() -> TrunkMarks {
        TrunkMarks {
            ids: HashMap::new(),
            subjects: HashMap::new(),
            trees: HashMap::new(),
            reverts: Reverts::default(),
            warned: Mutex::new(HashSet::new()),
            parsed: Mutex::new(HashMap::new()),
            verdicts: Mutex::new(HashMap::new()),
        }
    }

    fn logged(subject: &str, message: &str) -> Logged {
        Logged {
            sha: "a".repeat(40),
            tree: "b".repeat(40),
            subject: subject.to_string(),
            message: message.to_string(),
            broken: false,
        }
    }

    fn sample_row(branch: &str) -> Row {
        Row {
            branch: branch.as_bytes().to_vec(),
            sha: "a".repeat(40),
            base: "b".repeat(40),
            ahead: 1,
            behind: 2,
            author_old: "2020-01-01T00:00:00Z".to_string(),
            author_new: "2020-01-02T00:00:00Z".to_string(),
            author_new_epoch: 1,
            grade: "open".to_string(),
            bucket: Bucket::Rest,
            check: String::new(),
            evidence: String::new(),
            applies: "yes".to_string(),
            builds: "yes".to_string(),
            conflicts: String::new(),
            dropped: String::new(),
            reason: "applies".to_string(),
        }
    }

    fn sample_meta() -> PartialMeta {
        PartialMeta::new(
            &"c".repeat(40),
            "refs/heads/main",
            "echo ok",
            &["grade/keep/*".to_string()],
        )
    }

    #[test]
    fn change_id_on_trunk_drops_the_branch() {
        let id = ChangeId::from_bytes([1u8; 16]);
        let message = format!("record the parser change on the trunk\n\nKitline-Change: {id}\n");
        let found = message_changes(&message).unwrap();
        assert_eq!(found.ids, vec![id]);
        assert!(found.invalid.is_empty());
        let mut marks = empty_marks();
        marks.ids.insert(id, vec!["c".repeat(40)]);
        let commit = logged("record the parser change on the trunk", &message);
        assert_eq!(commit_upstream(&commit, &marks).unwrap(), Upstream::Change);
        match verdict(2, 0, 2) {
            Rewritten::Drop(decision) => {
                assert_eq!(decision.grade, "change-id");
                assert_eq!(decision.check, "change-id");
                assert_eq!(decision.bucket, Bucket::Drop);
                assert_eq!(decision.reason, "change-id on trunk");
                assert_eq!(decision.evidence, "2");
            }
            _ => panic!("expected change-id drop"),
        }
    }

    #[test]
    fn invalid_and_squashed_change_ids_do_not_abort_and_do_not_overdrop() {
        let id_a = ChangeId::from_bytes([1u8; 16]);
        let id_b = ChangeId::from_bytes([2u8; 16]);
        let subject = "move the pair centre by half the hop";
        let legacy_msg = format!("{subject}\n\nKitline-Change: divacancy-centre-hop\n");
        let mut marks = empty_marks();
        let legacy_commit = logged(subject, &legacy_msg);
        assert_eq!(
            commit_upstream(&legacy_commit, &marks).unwrap(),
            Upstream::None
        );
        marks
            .subjects
            .insert(subject.to_string(), vec!["c".repeat(40)]);
        assert_eq!(
            commit_upstream(&legacy_commit, &marks).unwrap(),
            Upstream::Subject
        );

        let squash_msg = format!(
            "squash two changes together\n\nfirst\n\nKitline-Change: {id_a}\n\nsecond\n\nKitline-Change: {id_b}\n"
        );
        let squash_commit = logged("squash two changes together", &squash_msg);
        marks.ids.insert(id_a, vec!["c".repeat(40)]);
        // Only one of two ids is on trunk: must not drop.
        assert_eq!(
            commit_upstream(&squash_commit, &marks).unwrap(),
            Upstream::None
        );
        marks.ids.insert(id_b, vec!["c".repeat(40)]);
        // Both ids are on trunk: safe to drop.
        assert_eq!(
            commit_upstream(&squash_commit, &marks).unwrap(),
            Upstream::Change
        );
    }

    #[test]
    fn long_subject_on_trunk_drops_the_branch() {
        let subject = "adjust landing order after formatting pass";
        assert_eq!(subject_words(subject), 6);
        let mut marks = empty_marks();
        marks
            .subjects
            .insert(subject.to_string(), vec!["c".repeat(40)]);
        let commit = logged(subject, &format!("{subject}\n"));
        assert_eq!(commit_upstream(&commit, &marks).unwrap(), Upstream::Subject);
        let dotted = logged(
            "adjust landing order after formatting pass.",
            "adjust landing order after formatting pass.\n",
        );
        assert_eq!(commit_upstream(&dotted, &marks).unwrap(), Upstream::None);
        match verdict(0, 1, 1) {
            Rewritten::Drop(decision) => {
                assert_eq!(decision.grade, "subject");
                assert_eq!(decision.check, "subject");
                assert_eq!(decision.reason, "subject on trunk (rewritten)");
                assert_eq!(decision.evidence, "1");
                assert_eq!(decision.bucket, Bucket::Drop);
            }
            _ => panic!("expected subject drop"),
        }
    }

    #[test]
    fn short_subject_is_not_upstream() {
        assert!(subject_words("style: fmt") < MIN_SUBJECT_WORDS);
        assert_eq!(subject_words("one two three four five"), 5);
        assert_eq!(kind_of(false, "style: fmt", true), Upstream::None);
        assert_eq!(
            kind_of(false, "one two three four five", true),
            Upstream::None
        );
        assert_eq!(
            kind_of(false, "one two three four five six", true),
            Upstream::Subject
        );
        assert_eq!(
            kind_of(false, "one two three four five six", false),
            Upstream::None
        );
        assert_eq!(
            kind_of(true, "one two three four five six", true),
            Upstream::Change
        );
        assert_eq!(
            message_changes("style: fmt\n").unwrap(),
            LenientTrailers::default()
        );
    }

    #[test]
    fn partial_upstream_records_the_count() {
        match verdict(1, 0, 2) {
            Rewritten::Partial(text) => {
                assert_eq!(text, "1 of 2 upstream by change-id/subject");
            }
            _ => panic!("expected a partial note"),
        }
        assert!(matches!(verdict(0, 0, 3), Rewritten::None));
        assert!(matches!(verdict(0, 0, 0), Rewritten::None));
        match verdict(1, 1, 2) {
            Rewritten::Drop(decision) => {
                assert_eq!(decision.reason, "subject on trunk (rewritten)");
                assert_eq!(decision.evidence, "2");
            }
            _ => panic!("expected a mixed drop"),
        }
    }

    #[test]
    fn preflight_message_names_the_temp_dir_and_free_space() {
        let dir = Path::new("/var/tmp/kitline-triage-example");
        let msg = space_message(dir, 4096, 10000);
        assert!(msg.contains("/var/tmp/kitline-triage-example"), "{msg}");
        assert!(msg.contains("4096"), "{msg}");
        assert!(msg.contains("20000"), "{msg}");
        assert!(!clone_fits(4096, 10000));
        assert!(!clone_fits(19999, 10000));
        assert!(clone_fits(20000, 10000));
        assert!(clone_fits(0, 0));
    }

    #[test]
    fn count_objects_adds_loose_and_pack() {
        let text = "count: 1\nsize: 0 bytes\nsize-pack: 1.50 KiB\n";
        assert_eq!(parse_count_objects(text), Some(1536));
    }

    #[test]
    fn parse_log_keeps_subject_and_message() {
        let sha = "a".repeat(40);
        let tree = "b".repeat(40);
        let raw = format!("{sha}\n{tree}\nsubj\nsubj\n\nbody\n\0");
        let got = parse_log(raw.as_bytes()).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].tree, tree);
        assert_eq!(got[0].subject, "subj");
        assert_eq!(got[0].message, "subj\n\nbody\n");
        assert!(!got[0].broken);
        let broken = parse_log(b"\xff\0").unwrap();
        assert!(broken[0].broken);
        assert_eq!(
            commit_upstream(&broken[0], &empty_marks()).unwrap(),
            Upstream::None
        );
    }

    #[test]
    fn dir_file_bytes_sums_files_and_skips_symlinks() {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kitline-bytes-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/a.txt"), b"abcd").unwrap();
        fs::write(dir.join("b.txt"), b"ef").unwrap();
        symlink("a.txt", dir.join("link")).unwrap();
        assert_eq!(dir_file_bytes(&dir).unwrap(), 6);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_rows_are_appended_then_removed() {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kitline-partial-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("plan.org");
        let meta = sample_meta();
        let mut partial = PartialPlan::create(&out, &meta, &[]).unwrap();
        let path = partial_path(&out);
        partial.push(&sample_row("refs/heads/one")).unwrap();
        partial.push(&sample_row("refs/heads/two")).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("refs/heads/one"), "{text}");
        assert!(text.contains("refs/heads/two"), "{text}");
        assert!(text.contains("#+partial_version: 1"), "{text}");
        assert!(text.contains("#+trunk_ref: refs/heads/main"), "{text}");
        partial.finish().unwrap();
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_plan_is_private_seeds_rows_and_refuses_a_symlink() {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kitline-partial-mode-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("plan.org");
        let meta = sample_meta();
        let seeded = sample_row("refs/heads/kept");
        let partial = PartialPlan::create(&out, &meta, &[&seeded]).unwrap();
        let path = partial_path(&out);
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("refs/heads/kept"), "{text}");
        assert!(text.contains("#+partial_version: 1"), "{text}");
        drop(partial);

        let victim = dir.join("victim");
        fs::write(&victim, b"keep-me").unwrap();
        let link_out = dir.join("link.org");
        symlink(&victim, partial_path(&link_out)).unwrap();
        let err = PartialPlan::create(&link_out, &meta, &[]).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(fs::read(&victim).unwrap(), b"keep-me");
        assert!(partial_path(&link_out)
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_roundtrip_keeps_every_field_and_drops_a_truncated_tail() {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kitline-round-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("plan.org");
        let meta = sample_meta();
        let path = partial_path(&out);
        let partial = Mutex::new(PartialPlan::create(&out, &meta, &[]).unwrap());
        std::thread::scope(|scope| {
            let partial = &partial;
            scope.spawn(|| {
                partial
                    .lock()
                    .unwrap()
                    .push(&sample_row("refs/heads/one"))
                    .unwrap();
            });
            scope.spawn(|| {
                partial
                    .lock()
                    .unwrap()
                    .push(&sample_row("refs/heads/two"))
                    .unwrap();
            });
        });
        drop(partial);
        let mut raw = fs::read(&path).unwrap();
        raw.extend_from_slice(b"| refs/heads/cut");
        fs::write(&path, &raw).unwrap();
        let loaded = load_partial(&path, &meta).unwrap();
        let PartialRead::Ready { rows, truncated } = loaded else {
            panic!("expected rows, got a stale or missing partial");
        };
        assert!(truncated);
        assert_eq!(rows.len(), 2);
        let mut names: Vec<_> = rows
            .iter()
            .map(|row| String::from_utf8(row.branch.clone()).unwrap())
            .collect();
        names.sort();
        assert_eq!(names, vec!["refs/heads/one", "refs/heads/two"]);
        for row in &rows {
            assert_eq!(row.sha, "a".repeat(40));
            assert_eq!(row.base, "b".repeat(40));
            assert_eq!(row.ahead, 1);
            assert_eq!(row.behind, 2);
            assert_eq!(row.author_new_epoch, 1);
            assert_eq!(row.grade, "open");
            assert_eq!(row.bucket, Bucket::Rest);
            assert_eq!(row.applies, "yes");
            assert_eq!(row.builds, "yes");
            assert_eq!(row.reason, "applies");
        }
        let mut stale = meta.clone();
        stale.trunk_sha = "d".repeat(40);
        match load_partial(&path, &stale).unwrap() {
            PartialRead::Stale(why) => assert!(why.contains("trunk_sha"), "{why}"),
            PartialRead::Absent => panic!("partial file disappeared"),
            PartialRead::Ready { .. } => panic!("trunk mismatch was accepted"),
        }
        let mut other_ref = meta.clone();
        other_ref.trunk_ref = "refs/heads/develop".to_string();
        match load_partial(&path, &other_ref).unwrap() {
            PartialRead::Stale(why) => assert!(why.contains("trunk_ref"), "{why}"),
            PartialRead::Absent => panic!("partial file disappeared"),
            PartialRead::Ready { .. } => panic!("trunk ref mismatch was accepted"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_partial_refuses_a_symlink() {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kitline-partial-link-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.partial");
        fs::write(&real, b"secret").unwrap();
        let path = dir.join("plan.org.partial");
        symlink(&real, &path).unwrap();
        let Err(err) = load_partial(&path, &sample_meta()) else {
            panic!("expected symlink rejection");
        };
        assert!(err.contains("refusing to read a symlink"), "{err}");
        assert_eq!(fs::read(&real).unwrap(), b"secret");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_partial_refuses_a_non_regular_file() {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kitline-partial-dir-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("plan.org.partial");
        fs::create_dir(&path).unwrap();
        let Err(err) = load_partial(&path, &sample_meta()) else {
            panic!("expected non-regular rejection");
        };
        assert!(err.contains("refusing to read a non-regular file"), "{err}");
        assert!(path.is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_plan_defaults_builds_when_the_column_is_absent() {
        let old = "\
#+repo: /tmp/repo
#+trunk: main
* REST
| branch | sha | applies |
|---|---|---|
| refs/heads/topic | abc | yes |
";
        let parsed = parse_plan(old).unwrap();
        assert_eq!(parsed.rows[0].builds, "");
        let new = "\
#+repo: /tmp/repo
#+trunk: main
* REST
| branch | sha | applies | builds |
|---|---|---|---|
| refs/heads/topic | abc | yes | no |
";
        let parsed = parse_plan(new).unwrap();
        assert_eq!(parsed.rows[0].builds, "no");
        assert_eq!(parsed.rows[0].sha, "abc");
    }

    #[test]
    fn land_verb_requires_a_passing_build_when_one_was_recorded() {
        let mut row = sample_row("refs/heads/topic");
        row.builds.clear();
        assert_eq!(land_verb(&row), "land");
        row.builds = "yes".to_string();
        assert_eq!(land_verb(&row), "land");
        row.builds = "no".to_string();
        assert_eq!(land_verb(&row), "rebase");
        row.builds = "timeout".to_string();
        assert_eq!(land_verb(&row), "rebase");
        row.builds = "skip".to_string();
        assert_eq!(land_verb(&row), "rebase");
        row.builds.clear();
        row.applies = "no".to_string();
        assert_eq!(land_verb(&row), "rebase");
    }

    #[test]
    fn min_free_floor_parses_and_a_tight_floor_refuses_a_remote_url() {
        assert_eq!(parse_min_free(None).unwrap(), Some(DEFAULT_MIN_FREE));
        assert_eq!(parse_min_free(Some("0")).unwrap(), None);
        assert_eq!(parse_min_free(Some(" 128 ")).unwrap(), Some(128));
        assert!(parse_min_free(Some("nope")).is_err());
        let temp = std::env::temp_dir();
        let missing = Path::new("https://example.invalid/repo.git");
        let err = refuse_tight_disk_with(missing, &temp, Some(u64::MAX)).unwrap_err();
        assert!(err.contains("KITLINE_MIN_FREE_BYTES"), "{err}");
        assert!(err.contains("not enough free space"), "{err}");
        assert!(refuse_tight_disk_with(missing, &temp, None).is_ok());
        assert!(ensure_free_floor(&temp, Some(1)).is_ok() || free_bytes(&temp).unwrap() == 0);
    }

    #[test]
    fn write_atomic_publishes_and_leaves_no_temp_files() {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("kitline-atomic-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let target = dir.join("nested/plan.org");
        write_text(&target, "first\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "first\n");
        write_text(&target, "second\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second\n");
        let entries: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("plan.org")]);
        assert!(worker_count(0) >= 1);
        assert_eq!(worker_count(1), 1);
        assert!(worker_count(100) <= 8);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    #[test]
    fn free_bytes_matches_stat() {
        assert_eq!(std::mem::size_of::<StatVfs>(), 112);
        assert_eq!(std::mem::offset_of!(StatVfs, f_frsize), 8);
        assert_eq!(std::mem::offset_of!(StatVfs, f_bavail), 32);
        let dir = std::env::temp_dir();
        let stat_free = || {
            let out = Command::new("stat")
                .args(["-f", "-c", "%a %S"])
                .arg(&dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            parse_stat_free(&text).unwrap_or_else(|| panic!("bad stat output: {text}"))
        };
        let mut steady = 0;
        for _ in 0..16 {
            let before = stat_free();
            let got = free_bytes(&dir).unwrap();
            let after = stat_free();
            if (before.min(after)..=before.max(after)).contains(&got) {
                return;
            }
            // Another test can write and delete a file between two equal readings,
            // so one mismatch proves nothing. A wrong field differs every time.
            if before == after {
                steady += 1;
                assert!(steady < 8, "got {got}, stat reported {before}");
            }
        }
        let expected = stat_free();
        let got = free_bytes(&dir).unwrap();
        assert!(
            got.abs_diff(expected) <= 64 * 1024 * 1024,
            "got {got}, stat reported {expected}"
        );
    }

    #[test]
    fn parse_df_pk_free_reads_gnu_and_bsd_rows() {
        let gnu = "\
Filesystem     1024-blocks      Used Available Capacity Mounted on
/dev/nvme0n1p2   975644672 123456789 800000000      14% /
";
        assert_eq!(parse_df_pk_free(gnu), Some(800_000_000 * 1024));

        let macos = "\
Filesystem 1024-blocks    Used Available Capacity  Mounted on
/dev/disk3s1s1 489620264 11234567  45000000    20%    /System/Volumes/Data
";
        assert_eq!(parse_df_pk_free(macos), Some(45_000_000 * 1024));

        let spaced = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
/dev/disk3s1s1 100 40 50 45% /Volumes/My Disk
";
        assert_eq!(parse_df_pk_free(spaced), Some(50 * 1024));

        let name_spaces = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
My Volume 1000 100 800 12% /mnt/data
";
        assert_eq!(parse_df_pk_free(name_spaces), Some(800 * 1024));

        let wrapped = "\
Filesystem     1024-blocks  Used Available Capacity Mounted on
/dev/mapper/vg-very-long-name
                 1024000  1000    900000      1% /mnt/data
";
        assert_eq!(parse_df_pk_free(wrapped), Some(900_000 * 1024));

        let wrapped_mount = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
/dev/disk3s1s1
   100 40 50 45% /Volumes/My Disk
";
        assert_eq!(parse_df_pk_free(wrapped_mount), Some(50 * 1024));

        // `df -k` without `-P` adds an iused percentage. Capacity is the first one.
        let macos_iused = "\
Filesystem   1024-blocks      Used Available Capacity iused    ifree %iused  Mounted on
/dev/disk3s1s1  489620264  23456789 450000000    5%  1234  5678    1%   /Volumes/My Disk
";
        assert_eq!(parse_df_pk_free(macos_iused), Some(450_000_000 * 1024));

        assert_eq!(
            parse_df_pk_free("Filesystem 1024-blocks Used Available Capacity Mounted on\n"),
            None
        );
        assert_eq!(parse_df_pk_free(""), None);
        assert_eq!(parse_df_pk_free("not a df report\n"), None);

        let negative = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
/dev/ada0p2 1000000 1020000 -20000 102% /tmp
";
        assert_eq!(parse_df_pk_free(negative), Some(0));
        assert_eq!(
            parse_df_pk_free("/dev/ada0p2 1000000 1020000 -20000 102% /tmp"),
            Some(0)
        );

        let percent_name = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
Disk 1 50% 2048 1024 512 67% /mnt/x
";
        assert_eq!(parse_df_pk_free(percent_name), Some(512 * 1024));
        assert_eq!(
            parse_df_pk_free("Disk 1 50% 2048 1024 512 67% /mnt/x"),
            Some(512 * 1024)
        );
        let percent_wrapped = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
Disk 1 50%
  2048 1024 512 67% /mnt/x
";
        assert_eq!(parse_df_pk_free(percent_wrapped), Some(512 * 1024));
    }
}

#[cfg(test)]
mod trunk_tests {
    use super::{trunk_candidates, trunk_not_found};

    #[test]
    fn trunk_accepts_a_branch_a_remote_branch_and_a_full_ref() {
        assert_eq!(
            trunk_candidates("develop", "origin"),
            vec!["refs/heads/develop", "refs/remotes/origin/develop"]
        );
        assert_eq!(
            trunk_candidates("origin/develop", "origin"),
            vec![
                "refs/heads/origin/develop",
                "refs/remotes/origin/origin/develop",
                "refs/remotes/origin/develop",
            ]
        );
        assert_eq!(
            trunk_candidates("refs/remotes/upstream/main", "origin"),
            vec!["refs/remotes/upstream/main"]
        );
        assert!(trunk_not_found("x", &["refs/heads/x".into()]).contains("tried refs/heads/x"));
    }
}

#[cfg(test)]
#[path = "triage_hash_tests.rs"]
mod hash_mode_tests;
