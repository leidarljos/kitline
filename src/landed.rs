//! Whether work that reached the trunk is still in force there.
//!
//! A branch stays landed when later trunk commits touch the same lines. It is
//! no longer landed once a trunk commit takes the work back. A patch id cannot
//! tell the two apart, so this compares diffs and reads revert messages.

use crate::gitutil;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::sync::Mutex;

/// Past this many paths a trunk walk reads every file, so the argument list
/// stays short.
const MAX_PATHS: usize = 512;

/// Starts each commit of a patch log. A diff line never starts with it.
const COMMIT_MARK: u8 = 0x01;

/// Diff of one file without line numbers and blob ids, keyed by its header.
type FileDiffs = BTreeMap<Vec<u8>, Vec<u8>>;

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
    judged: Mutex<HashMap<String, bool>>,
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
        }
    }

    /// Whether trunk commit `sha` is still in force: no later trunk commit
    /// that is itself in force takes it back.
    pub fn in_force(&self, repo: &Path, trunk: &str, sha: &str) -> Result<bool, String> {
        if let Some(known) = self
            .judged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sha)
        {
            return Ok(*known);
        }
        let mut holds = true;
        // Each reverting commit is a descendant of `sha`, so this ends.
        let from = before(repo, sha)?;
        for by in self.taken_back_by(repo, trunk, (&from, sha), &[sha.to_string()])? {
            if self.in_force(repo, trunk, &by)? {
                holds = false;
                break;
            }
        }
        self.judged
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sha.to_string(), holds);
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
        for by in self.taken_back_by(repo, trunk, (from, to), &commits)? {
            if self.in_force(repo, trunk, &by)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Trunk commits after `to` that take back one of `commits`, or the whole
    /// change of one file in `from..to`.
    fn taken_back_by(
        &self,
        repo: &Path,
        trunk: &str,
        (from, to): (&str, &str),
        commits: &[String],
    ) -> Result<Vec<String>, String> {
        let mut found: Vec<String> = Vec::new();
        for revert in &self.by_id {
            let named = commits.iter().any(|sha| match &revert.kept_side {
                None => sha.starts_with(&revert.of),
                Some(kept) => {
                    gitutil::is_ancestor(repo, sha, &revert.of)
                        && !gitutil::is_ancestor(repo, sha, kept)
                }
            });
            if named {
                found.push(revert.by.clone());
            }
        }
        if !self.by_subject.is_empty() {
            for sha in commits {
                let subject = text(repo, &["log", "-1", "--format=%s", "--end-of-options", sha])?;
                found.extend(self.by_subject.get(&subject).into_iter().flatten().cloned());
            }
        }
        found.retain(|by| by != to && gitutil::is_ancestor(repo, to, by));
        let inverse = file_diffs(&diff(repo, to, from)?);
        for (by, diffs) in later_diffs(repo, from, to, trunk)? {
            if diffs
                .iter()
                .any(|(file, body)| inverse.get(file) == Some(body))
            {
                found.push(by);
            }
        }
        let mut seen = HashSet::new();
        found.retain(|by| seen.insert(by.clone()));
        Ok(found)
    }
}

/// First parent of `sha`, or the empty tree for a root commit.
pub fn before(repo: &Path, sha: &str) -> Result<String, String> {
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
    if out.status == 0 {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    text(repo, &["hash-object", "-t", "tree", "/dev/null"])
}

/// Whether `from..to` and `other_from..other_to` change the same lines, white
/// space included. A patch id leaves white space out.
pub fn same_change(
    repo: &Path,
    (from, to): (&str, &str),
    (other_from, other_to): (&str, &str),
) -> Result<bool, String> {
    Ok(file_diffs(&diff(repo, from, to)?) == file_diffs(&diff(repo, other_from, other_to)?))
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

fn diff(repo: &Path, from: &str, to: &str) -> Result<Vec<u8>, String> {
    let mut args = vec!["diff"];
    args.extend(DIFF_FLAGS);
    args.extend([
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--end-of-options",
        from,
        to,
    ]);
    bytes(repo, &args, &[])
}

/// Diffs of the commits in `to..trunk` that touch a file `from..to` touched.
fn later_diffs(
    repo: &Path,
    from: &str,
    to: &str,
    trunk: &str,
) -> Result<Vec<(String, FileDiffs)>, String> {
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
    let mut paths: Vec<OsString> = listed
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| OsString::from_vec(path.to_vec()))
        .collect();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    if paths.len() > MAX_PATHS {
        paths.clear();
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
    let log = bytes(repo, &args, &paths)?;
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

fn file_diffs(diff: &[u8]) -> FileDiffs {
    let mut files = FileDiffs::new();
    let mut key: Option<Vec<u8>> = None;
    for line in diff.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b"diff --git ") {
            key = Some(line.to_vec());
            files.entry(line.to_vec()).or_default();
        } else if let Some(body) = key.as_ref().and_then(|key| files.get_mut(key)) {
            if line.starts_with(b"index ") {
                continue;
            }
            // Later work above the lines moves the numbers.
            body.extend_from_slice(if line.starts_with(b"@@ ") {
                b"@@\n"
            } else {
                line
            });
        }
    }
    files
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
    fn line_numbers_and_blobs_do_not_count() {
        let one =
            b"diff --git a/f b/f\nindex 1..2 100644\n--- a/f\n+++ b/f\n@@ -1 +1 @@ x\n-a\n+b\n";
        let two = b"diff --git a/f b/f\nindex 3..4 100644\n--- a/f\n+++ b/f\n@@ -9 +9 @@\n-a\n+b\n";
        assert_eq!(file_diffs(one), file_diffs(two));
        let space =
            b"diff --git a/f b/f\nindex 3..4 100644\n--- a/f\n+++ b/f\n@@ -9 +9 @@\n-a\n+ b\n";
        assert_ne!(file_diffs(one), file_diffs(space));
    }
}
