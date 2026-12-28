//! Whether work that reached the trunk is still in force there.
//!
//! A branch stays landed when later trunk commits touch the same lines. It is
//! no longer landed once a trunk commit takes the work back. A patch id cannot
//! tell the two apart, so this compares diffs and reads revert messages.

use crate::gitutil;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::Mutex;

/// Past this many paths a trunk walk reads every file, so the argument list
/// stays short.
const MAX_PATHS: usize = 512;

/// Starts each commit of a patch log. A diff line never starts with it.
const COMMIT_MARK: u8 = 0x01;

/// Lines `start..start + len` on each side. A side without lines names the line
/// before the gap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Hunk {
    old: (u64, u64),
    new: (u64, u64),
}

/// Diff of one file. `body` has no line numbers, blob ids and paths.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FileDiff {
    body: Vec<u8>,
    hunks: Vec<Hunk>,
}

/// Keyed by the `diff --git` line.
type FileDiffs = BTreeMap<Vec<u8>, FileDiff>;

/// A trunk commit whose message says that it takes another commit back.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Revert {
    by: String,
    /// Full or abbreviated commit id.
    of: String,
    /// For a reverted merge, the parent whose side stays.
    kept_side: Option<String>,
}

/// What the trunk's messages take back, and the commits already judged.
#[derive(Default)]
pub struct Reverts {
    by_id: Vec<Revert>,
    /// Quoted subject -> reverting commits. A forge that squashes a revert
    /// keeps the subject and drops the commit id.
    by_subject: HashMap<String, Vec<String>>,
    /// Commits per subject, for reverts only.
    revert_subjects: HashMap<String, usize>,
    in_force: Mutex<HashMap<String, bool>>,
    undone: Mutex<HashMap<String, bool>>,
}

fn known(cache: &Mutex<HashMap<String, bool>>, sha: &str) -> Option<bool> {
    let cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.get(sha).copied()
}

fn remember(cache: &Mutex<HashMap<String, bool>>, sha: &str, verdict: bool) {
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    cache.insert(sha.to_string(), verdict);
}

impl Reverts {
    /// Record the reverts that one trunk commit names.
    pub fn note(&mut self, sha: &str, subject: &str, message: &str) {
        let words: Vec<&str> = message.split_whitespace().collect();
        for (at, window) in words.windows(4).enumerate() {
            if window[..3] != ["This", "reverts", "commit"] {
                continue;
            }
            let Some(of) = hex_id(window[3]) else {
                continue;
            };
            let rest = &words[at + 4..];
            let sentence = rest
                .iter()
                .position(|word| *word == "This")
                .map_or(rest, |end| &rest[..end]);
            let kept_side = sentence
                .windows(4)
                .find(|w| w[..3] == ["changes", "made", "to"])
                .and_then(|w| hex_id(w[3]));
            self.by_id.push(Revert {
                by: sha.to_string(),
                of,
                kept_side,
            });
        }
        if let Some(quoted) = subject
            .strip_prefix("Revert \"")
            .and_then(|rest| rest.rfind('"').map(|end| &rest[..end]))
            .filter(|quoted| !quoted.is_empty())
        {
            self.by_subject
                .entry(quoted.to_string())
                .or_default()
                .push(sha.to_string());
            *self.revert_subjects.entry(subject.to_string()).or_default() += 1;
        }
    }

    /// Whether trunk commit `sha` is still in force. A later commit that may
    /// take it back counts, unless that commit is surely undone itself.
    pub fn in_force(&self, repo: &Path, trunk: &str, sha: &str) -> Result<bool, String> {
        if let Some(known) = known(&self.in_force, sha) {
            return Ok(known);
        }
        let holds = match parent(repo, sha)? {
            Some(from) => !self.taken_back_after(repo, trunk, &from, sha)?,
            None => {
                let from = empty_tree(repo)?;
                !self.taken_back(repo, trunk, (&from, sha), &[sha.to_string()])?
            }
        };
        remember(&self.in_force, sha, holds);
        Ok(holds)
    }

    /// Whether a trunk commit after `to` takes back what `from..to` brought.
    pub fn taken_back_after(
        &self,
        repo: &Path,
        trunk: &str,
        from: &str,
        to: &str,
    ) -> Result<bool, String> {
        let range = format!("{from}..{to}");
        let commits = text(repo, &["rev-list", "--end-of-options", &range])?;
        let commits: Vec<String> = commits.lines().map(str::to_string).collect();
        self.taken_back(repo, trunk, (from, to), &commits)
    }

    /// Whether a commit after `to` that is not undone may take back one of
    /// `commits`, or the whole change of one file in `from..to`.
    fn taken_back(
        &self,
        repo: &Path,
        trunk: &str,
        (from, to): (&str, &str),
        commits: &[String],
    ) -> Result<bool, String> {
        let mut found = self.named(repo, commits)?;
        for sha in commits {
            found.extend(self.named_by_subject(repo, sha)?.1);
        }
        let renames = renames_after(repo, to, trunk)?;
        let inverse = file_diffs(&diff(repo, to, from, &[])?);
        let mut paths = BTreeSet::new();
        // What takes back the change of each file, under every name that the
        // file has later.
        let mut taking_back: HashMap<Vec<u8>, Vec<&[u8]>> = HashMap::new();
        for path in changed_paths(repo, from, to)? {
            let ours = inverse.get(&header(&path)).map(|file| file.body.as_slice());
            let mut names = BTreeSet::from([path]);
            for rename in &renames {
                if names.contains(&rename.from) {
                    names.insert(rename.to.clone());
                }
            }
            for name in &names {
                taking_back.entry(header(name)).or_default().extend(ours);
            }
            paths.extend(names);
        }
        for (by, diffs) in later_diffs(repo, to, trunk, &paths)? {
            // Without rename detection the old path of a renamed file looks
            // deleted.
            let moved: HashSet<Vec<u8>> = renames
                .iter()
                .filter(|rename| rename.by == by)
                .map(|rename| header(&rename.from))
                .collect();
            if diffs
                .iter()
                .filter(|(file, _)| !moved.contains(*file))
                .any(|(file, theirs)| {
                    taking_back
                        .get(file)
                        .is_some_and(|ours| ours.contains(&theirs.body.as_slice()))
                })
            {
                found.push(by);
            }
        }
        for by in descendants(repo, to, found) {
            if !self.undone(repo, trunk, &by)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a later commit in force surely takes back all of `sha`. A
    /// commit that restores another file, or the same lines at another place,
    /// is not enough: the work that `sha` took back would count as landed.
    fn undone(&self, repo: &Path, trunk: &str, sha: &str) -> Result<bool, String> {
        if let Some(known) = known(&self.undone, sha) {
            return Ok(known);
        }
        let mut found = self.named(repo, &[sha.to_string()])?;
        let (subject, by_subject) = self.named_by_subject(repo, sha)?;
        if self.revert_subjects.get(&subject) == Some(&1) {
            found.extend(by_subject);
        }
        let from = before(repo, sha)?;
        let paths = changed_paths(repo, &from, sha)?;
        let inverse = file_diffs(&diff(repo, sha, &from, &[])?);
        for (by, diffs) in later_diffs(repo, sha, trunk, &paths)? {
            let whole = !inverse.is_empty()
                && inverse.iter().all(|(file, ours)| {
                    diffs
                        .get(file)
                        .is_some_and(|theirs| theirs.body == ours.body)
                });
            if whole && same_places(repo, (sha, &inverse), (&before(repo, &by)?, &diffs), &paths)? {
                found.push(by);
            }
        }
        let mut undone = false;
        // Each step goes to a descendant, so the two judgements end.
        for by in descendants(repo, sha, found) {
            if self.in_force(repo, trunk, &by)? {
                undone = true;
                break;
            }
        }
        remember(&self.undone, sha, undone);
        Ok(undone)
    }

    /// Reverts whose message has the id of one of `commits`.
    fn named(&self, repo: &Path, commits: &[String]) -> Result<Vec<String>, String> {
        let takes_back = |revert: &Revert, sha: &String| match &revert.kept_side {
            None => sha.starts_with(&revert.of),
            Some(kept) => {
                gitutil::is_ancestor(repo, sha, &revert.of)
                    && !gitutil::is_ancestor(repo, sha, kept)
            }
        };
        Ok(self
            .by_id
            .iter()
            .filter(|revert| commits.iter().any(|sha| takes_back(revert, sha)))
            .map(|revert| revert.by.clone())
            .collect())
    }

    /// The subject of `sha`, and the reverts that quote it.
    fn named_by_subject(&self, repo: &Path, sha: &str) -> Result<(String, Vec<String>), String> {
        if self.by_subject.is_empty() {
            return Ok(Default::default());
        }
        let subject = text(repo, &["log", "-1", "--format=%s", "--end-of-options", sha])?;
        let by = self.by_subject.get(&subject).cloned().unwrap_or_default();
        Ok((subject, by))
    }
}

/// The commits of `found` that have `sha` in their history, each once.
fn descendants(repo: &Path, sha: &str, found: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    found
        .into_iter()
        .filter(|by| seen.insert(by.clone()))
        .filter(|by| by != sha && gitutil::is_ancestor(repo, sha, by))
        .collect()
}

fn parent(repo: &Path, sha: &str) -> Result<Option<String>, String> {
    let parent = format!("{sha}^");
    let out = run(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &parent,
        ],
        &[],
    )?;
    Ok((out.status == 0).then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

fn empty_tree(repo: &Path) -> Result<String, String> {
    text(repo, &["hash-object", "-t", "tree", "/dev/null"])
}

/// First parent of `sha`, or the empty tree for a root commit.
pub fn before(repo: &Path, sha: &str) -> Result<String, String> {
    match parent(repo, sha)? {
        Some(parent) => Ok(parent),
        None => empty_tree(repo),
    }
}

/// Whether `from..to` and `other_from..other_to` change the same lines at the
/// same places, white space included. A patch id leaves out both white space
/// and places.
pub fn same_change(
    repo: &Path,
    (from, to): (&str, &str),
    (other_from, other_to): (&str, &str),
) -> Result<bool, String> {
    let ours = file_diffs(&diff(repo, from, to, &[])?);
    let theirs = file_diffs(&diff(repo, other_from, other_to, &[])?);
    if ours.len() != theirs.len()
        || !ours.iter().all(|(file, diff)| {
            theirs
                .get(file)
                .is_some_and(|other| other.body == diff.body)
        })
    {
        return Ok(false);
    }
    let paths = changed_paths(repo, from, to)?;
    same_places(repo, (from, &ours), (other_from, &theirs), &paths)
}

/// Whether each hunk of `ours`, a diff of `from`, is where `theirs` has it in
/// `other_from`. The bodies are known to be equal.
fn same_places(
    repo: &Path,
    (from, ours): (&str, &FileDiffs),
    (other_from, theirs): (&str, &FileDiffs),
    paths: &BTreeSet<OsString>,
) -> Result<bool, String> {
    let between = file_diffs(&diff(repo, from, other_from, &limited(paths))?);
    Ok(ours.iter().all(|(file, diff)| {
        let between = between.get(file).map_or(&[][..], |b| b.hunks.as_slice());
        let theirs = theirs.get(file).map_or(&[][..], |t| t.hunks.as_slice());
        diff.hunks.len() == theirs.len()
            && diff
                .hunks
                .iter()
                .zip(theirs)
                .all(|(ours, theirs)| moved_to(ours.old, between, theirs.old.0))
    }))
}

/// First and last gap of a side, where gap `n` follows line `n`.
fn gaps((start, len): (u64, u64)) -> (u64, u64) {
    let first = if len == 0 {
        start
    } else {
        start.saturating_sub(1)
    };
    (first, first + len)
}

/// Whether the hunks `between` move the lines `ours` to line `to`.
fn moved_to(ours: (u64, u64), between: &[Hunk], to: u64) -> bool {
    let (first, last) = gaps(ours);
    let mut at = i128::from(ours.0);
    let mut beside = 0;
    for hunk in between {
        let (begin, end) = gaps(hunk.old);
        let grown = i128::from(hunk.new.1) - i128::from(hunk.old.1);
        if (begin, end) == (first, first) && first == last {
            // Two insertions at one place have no order.
            beside = grown;
        } else if end <= first {
            at += grown;
        } else if begin >= last {
            break;
        } else {
            return false;
        }
    }
    let to = i128::from(to);
    to == at || to == at + beside
}

/// Whether a merge in `trunk..branch` has content that neither parent has,
/// such as a resolved conflict. No commit of the branch shows that content.
/// A git without `--remerge-diff` counts as yes.
pub fn merges_add_content(repo: &Path, trunk: &str, branch: &str) -> Result<bool, String> {
    let range = format!("{trunk}..{branch}");
    let merges = text(
        repo,
        &[
            "rev-list",
            "--merges",
            "--count",
            "--end-of-options",
            &range,
        ],
    )?;
    if merges == "0" {
        return Ok(false);
    }
    let out = run(
        repo,
        &[
            "log",
            "--merges",
            "--remerge-diff",
            "--format=",
            "--end-of-options",
            &range,
        ],
        &[],
    )?;
    Ok(out.status != 0 || out.stdout.iter().any(|b| !b.is_ascii_whitespace()))
}

fn hex_id(word: &str) -> Option<String> {
    let id = word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    ((7..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| id.to_ascii_lowercase())
}

struct Raw {
    status: i32,
    stdout: Vec<u8>,
    stderr: String,
}

fn run(repo: &Path, args: &[&str], paths: &[OsString]) -> Result<Raw, String> {
    let mut cmd = kitline_core::gitenv::command();
    cmd.arg("--no-pager")
        .arg("--literal-pathspecs")
        .arg("-C")
        .arg(repo)
        .args(["-c", "core.quotePath=true"])
        .args(args);
    if !paths.is_empty() {
        cmd.arg("--").args(paths);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let label = args.first().copied().unwrap_or("git");
    let child = cmd.spawn().map_err(|e| format!("git: {e}"))?;
    let out =
        kitline_core::wait_output_with_timeout(child, None, kitline_core::git_timeout(), label)
            .map_err(|e| format!("git: {e}"))?;
    Ok(Raw {
        status: out.status.code().unwrap_or(1),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

fn bytes(repo: &Path, args: &[&str], paths: &[OsString]) -> Result<Vec<u8>, String> {
    let out = run(repo, args, paths)?;
    if out.status != 0 {
        return Err(format!("{}: {}", args.join(" "), out.stderr));
    }
    Ok(out.stdout)
}

fn text(repo: &Path, args: &[&str]) -> Result<String, String> {
    let out = bytes(repo, args, &[])?;
    Ok(String::from_utf8_lossy(&out).trim_end().to_string())
}

/// No context, so a change nearby does not hide an exact reversal.
const DIFF_FLAGS: [&str; 9] = [
    "-p",
    "-U0",
    "--diff-algorithm=myers",
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--binary",
    "--full-index",
];

fn diff(repo: &Path, from: &str, to: &str, paths: &[OsString]) -> Result<Vec<u8>, String> {
    let mut args = vec!["diff"];
    args.extend(DIFF_FLAGS);
    args.extend([
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--end-of-options",
        from,
        to,
    ]);
    bytes(repo, &args, paths)
}

fn changed_paths(repo: &Path, from: &str, to: &str) -> Result<BTreeSet<OsString>, String> {
    let listed = bytes(
        repo,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--end-of-options",
            from,
            to,
        ],
        &[],
    )?;
    Ok(listed
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| OsString::from_vec(path.to_vec()))
        .collect())
}

/// `paths` for a command line. An empty list means every path.
fn limited(paths: &BTreeSet<OsString>) -> Vec<OsString> {
    if paths.len() > MAX_PATHS {
        return Vec::new();
    }
    paths.iter().cloned().collect()
}

struct Rename {
    by: String,
    from: OsString,
    to: OsString,
}

/// The renames in `to..trunk`, oldest first.
fn renames_after(repo: &Path, to: &str, trunk: &str) -> Result<Vec<Rename>, String> {
    let range = format!("{to}..{trunk}");
    let log = bytes(
        repo,
        &[
            "log",
            "--reverse",
            "--topo-order",
            "--no-merges",
            "--format=%x01%H",
            "--find-renames",
            "--diff-filter=R",
            "--name-status",
            "-z",
            "--end-of-options",
            &range,
        ],
        &[],
    )?;
    let mut renames = Vec::new();
    let mut by = String::new();
    let mut fields = log.split(|b| *b == 0);
    while let Some(field) = fields.next() {
        let field = field.strip_prefix(b"\n").unwrap_or(field);
        if let Some(id) = field.strip_prefix(&[COMMIT_MARK]) {
            by = String::from_utf8_lossy(id).trim().to_string();
        } else if field.starts_with(b"R") {
            if let (Some(from), Some(to)) = (fields.next(), fields.next()) {
                renames.push(Rename {
                    by: by.clone(),
                    from: OsString::from_vec(from.to_vec()),
                    to: OsString::from_vec(to.to_vec()),
                });
            }
        }
    }
    Ok(renames)
}

/// Diffs of the commits in `to..trunk` that touch one of `paths`.
fn later_diffs(
    repo: &Path,
    to: &str,
    trunk: &str,
    paths: &BTreeSet<OsString>,
) -> Result<Vec<(String, FileDiffs)>, String> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let range = format!("{to}..{trunk}");
    let mut args = vec!["log", "--no-merges", "--format=%x01%H"];
    args.extend(DIFF_FLAGS);
    args.extend([
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--end-of-options",
        &range,
    ]);
    let log = bytes(repo, &args, &limited(paths))?;
    let mut rows: Vec<(String, Vec<u8>)> = Vec::new();
    for line in log.split_inclusive(|b| *b == b'\n') {
        if line.first() == Some(&COMMIT_MARK) {
            let id = String::from_utf8_lossy(&line[1..]).trim().to_string();
            rows.push((id, Vec::new()));
        } else if let Some((_, body)) = rows.last_mut() {
            body.extend_from_slice(line);
        }
    }
    Ok(rows
        .into_iter()
        .map(|(id, body)| (id, file_diffs(&body)))
        .collect())
}

/// The `diff --git` line of a path that keeps its name.
fn header(path: &OsStr) -> Vec<u8> {
    let old = quoted(b"a/", path.as_bytes());
    let new = quoted(b"b/", path.as_bytes());
    [b"diff --git ", old.as_slice(), b" ", &new, b"\n"].concat()
}

/// `path` as git prints it with `core.quotePath`: a name with a control
/// character, a quote, a backslash or a byte past ASCII is a C string.
fn quoted(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let plain = |b: &u8| matches!(b, b' '..=b'~') && !matches!(b, b'"' | b'\\');
    if path.iter().all(plain) {
        return [prefix, path].concat();
    }
    let mut out = [b"\"", prefix].concat();
    for byte in path {
        let letter = match byte {
            0x07 => b'a',
            0x08 => b'b',
            b'\t' => b't',
            b'\n' => b'n',
            0x0b => b'v',
            0x0c => b'f',
            b'\r' => b'r',
            b'"' | b'\\' => *byte,
            b' '..=b'~' => {
                out.push(*byte);
                continue;
            }
            _ => {
                out.extend(format!("\\{byte:03o}").bytes());
                continue;
            }
        };
        out.extend([b'\\', letter]);
    }
    out.push(b'"');
    out
}

fn file_diffs(diff: &[u8]) -> FileDiffs {
    let mut files = FileDiffs::new();
    let mut key: Option<Vec<u8>> = None;
    let mut in_header = false;
    for line in diff.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            key = Some(line.to_vec());
            in_header = true;
            files.entry(line.to_vec()).or_default();
            continue;
        }
        let Some(file) = key.as_ref().and_then(|key| files.get_mut(key)) else {
            continue;
        };
        if let Some(hunk) = hunk(line) {
            in_header = false;
            file.hunks.push(hunk);
            file.body.extend_from_slice(b"@@\n");
        } else if !(in_header
            && [&b"index "[..], b"--- ", b"+++ "]
                .iter()
                .any(|start| line.starts_with(start)))
        {
            file.body.extend_from_slice(line);
        }
    }
    files
}

/// Reads `@@ -4,2 +5 @@`. A side without a length has one line.
fn hunk(line: &[u8]) -> Option<Hunk> {
    let line = String::from_utf8_lossy(line.strip_prefix(b"@@ ")?).into_owned();
    let mut sides = line.split(' ');
    let mut side = |sign: char| {
        let text = sides.next()?.strip_prefix(sign)?;
        let (start, len) = text.split_once(',').unwrap_or((text, "1"));
        Some((start.parse().ok()?, len.parse().ok()?))
    };
    Some(Hunk {
        old: side('-')?,
        new: side('+')?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noted(subject: &str, message: &str) -> Reverts {
        let mut reverts = Reverts::default();
        reverts.note("c0", subject, message);
        reverts
    }

    #[test]
    fn reads_the_forms_git_writes() {
        let full = "a".repeat(40);
        let side = "b".repeat(40);
        let plain = noted(
            "x",
            &format!("Revert \"x\"\n\nThis reverts commit {full}.\n"),
        );
        assert_eq!(plain.by_id.len(), 1);
        assert_eq!(plain.by_id[0].of, full);
        assert_eq!(plain.by_id[0].kept_side, None);

        let merge = noted(
            "x",
            &format!("This reverts commit {full}, reversing\nchanges made to {side}.\n"),
        );
        assert_eq!(merge.by_id[0].kept_side.as_deref(), Some(side.as_str()));

        let short = noted("x", "This reverts commit 0123abc (add x, 2026-12-28).\n");
        assert_eq!(short.by_id[0].of, "0123abc");

        let two = noted(
            "x",
            &format!(
                "This reverts commit {side}.\nThis reverts commit {full}, reversing\nchanges made to {side}.\n"
            ),
        );
        assert_eq!(two.by_id.len(), 2);
        assert_eq!(two.by_id[0].kept_side, None);
    }

    #[test]
    fn prose_about_a_revert_is_not_one() {
        let prose = noted(
            "Revert the default",
            "This reverts commit messages to English.\n",
        );
        assert!(prose.by_id.is_empty());
        assert!(prose.by_subject.is_empty());
    }

    #[test]
    fn a_quoted_subject_may_have_a_number_after_it() {
        let reverts = noted("Revert \"Revert \"add x\" (#3)\" (#4)", "");
        assert!(reverts.by_subject.contains_key("Revert \"add x\" (#3)"));
    }

    #[test]
    fn the_body_has_no_line_numbers_blobs_and_paths() {
        let one =
            b"diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1 +1 @@ x\n-a\n+b\n";
        let two = b"diff --git a/g b/g\nindex 3..4 100644\n--- a/g\n+++ b/g\n@@ -9 +9 @@\n-a\n+b\n";
        let space =
            b"diff --git a/f b/f\nindex 3..4 100644\n--- a/f\n+++ b/f\n@@ -9 +9 @@\n-a\n+ b\n";
        let body = |diff: &[u8]| file_diffs(diff).into_values().next().unwrap().body;
        assert_eq!(body(one), body(two));
        assert_ne!(body(one), body(space));
    }

    #[test]
    fn a_header_is_quoted_as_git_does() {
        let line = |path: &[u8]| {
            let line = header(OsStr::from_bytes(path));
            String::from_utf8(line).unwrap()
        };
        assert_eq!(line(b"a b.txt"), "diff --git a/a b.txt b/a b.txt\n");
        assert_eq!(
            line("ö\".txt".as_bytes()),
            "diff --git \"a/\\303\\266\\\".txt\" \"b/\\303\\266\\\".txt\"\n"
        );
        assert_eq!(
            line(b"\\\x07\x08\t\n\x0b\x0c\r\x01\x7f"),
            "diff --git \"a/\\\\\\a\\b\\t\\n\\v\\f\\r\\001\\177\" \"b/\\\\\\a\\b\\t\\n\\v\\f\\r\\001\\177\"\n"
        );
    }

    #[test]
    fn a_line_that_looks_like_a_header_is_content() {
        let diff = b"diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -3 +2,0 @@\n--- a\n@@ -7,0 +7,2 @@\n+++ b\n+c\n";
        let file = file_diffs(diff).into_values().next().unwrap();
        assert_eq!(file.body, b"@@\n--- a\n@@\n+++ b\n+c\n");
        let old: Vec<_> = file.hunks.iter().map(|hunk| hunk.old).collect();
        assert_eq!(old, [(3, 1), (7, 0)]);
    }

    #[test]
    fn hunks_above_move_a_place() {
        let hunk = |old, new| Hunk { old, new };
        // Two lines more at the top, one line less after line 6.
        let between = [hunk((0, 0), (1, 2)), hunk((7, 1), (8, 0))];
        assert!(moved_to((5, 1), &between, 7));
        assert!(!moved_to((5, 1), &between, 5));
        assert!(moved_to((9, 1), &between, 10));
        assert!(moved_to((7, 0), &between, 8));
        assert!(!moved_to((7, 1), &between, 9), "the line itself is gone");
        // An insertion beside another one may be above or below it.
        let beside = [hunk((4, 0), (5, 3))];
        assert!(moved_to((4, 0), &beside, 4));
        assert!(moved_to((4, 0), &beside, 7));
        assert!(!moved_to((4, 0), &beside, 5));
        assert!(moved_to((5, 1), &beside, 8));
        assert!(!moved_to((4, 2), &beside, 4), "split by the insertion");
    }
}
