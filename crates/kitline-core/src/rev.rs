use std::collections::HashMap;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::change::{ObjectId, RevId};
use crate::error::{Error, Result};
use crate::gitcmd::{cat_file_batch, git_stdin, git_text, DiffRepo};

/// A revision is the series content and the base it sits on.
/// The base is not an input to [`RevId`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Revision {
    pub rev: RevId,
    pub base: ObjectId,
}

/// Same series content on the same base.
pub fn identical(a: &Revision, b: &Revision) -> bool {
    a.rev == b.rev && a.base == b.base
}

/// Same series content on a different base.
pub fn patch_equal(a: &Revision, b: &Revision) -> bool {
    a.rev == b.rev && a.base != b.base
}

/// Hint only. Equal trees do not mean the revisions match.
pub fn tree_equal(a: &ObjectId, b: &ObjectId) -> bool {
    a == b
}

/// `RevId` of `base..tip`. `base` is recorded and not hashed.
///
/// The patch id uses the tracked attributes of `tip`. Another branch's
/// checkout, an untracked `.gitattributes`, `info/attributes`, and user or
/// system diff attributes are not part of the id. A clean range keeps the
/// id it had without those files.
pub fn revision(repo: &Path, base: &str, tip: &str) -> Result<Revision> {
    let base_id = resolve(repo, base)?;
    let tip_id = resolve(repo, tip)?;
    let rev = rev_of(repo, base_id.as_str(), tip_id.as_str())?;
    Ok(Revision { rev, base: base_id })
}

pub(crate) fn resolve(repo: &Path, spec: &str) -> Result<ObjectId> {
    let spec = format!("{spec}^{{commit}}");
    let text = git_text(Some(repo), &["rev-parse", "--verify", &spec])?;
    ObjectId::parse(&text)
}

fn rev_of(repo: &Path, base: &str, tip: &str) -> Result<RevId> {
    let range = format!("{base}..{tip}");
    let listed = git_text(Some(repo), &["rev-list", "--reverse", &range])?;
    let mut hasher = Sha256::new();
    hasher.update(b"kitline-revid-v1\n");
    if !listed.is_empty() {
        let shas: Vec<String> = listed.split_whitespace().map(str::to_string).collect();
        // One shared object repository for the whole range. Its attributes
        // are the tip's, including for earlier commits in the series.
        let diff = DiffRepo::open(repo, tip)?;

        // Batch-read `base` plus every series commit in one `git cat-file --batch`
        // call instead of running `rev-list`, `rev-parse`, and `cat-file` per commit.
        let mut specs = Vec::with_capacity(shas.len() + 1);
        specs.push(base.to_string());
        specs.extend(shas.iter().cloned());
        let fetched = cat_file_batch(diff.path(), &specs)?;

        let mut trees: HashMap<String, String> = HashMap::with_capacity(specs.len());
        if let Some(Some((kind, raw))) = fetched.first() {
            if kind == "commit" {
                if let Some((tree, _)) = parse_commit_tree_and_parents(raw) {
                    trees.insert(base.to_string(), tree);
                }
            }
        }

        struct CommitMeta {
            sha: String,
            raw: Vec<u8>,
            tree: String,
            parents: Vec<String>,
        }

        let mut commits = Vec::with_capacity(shas.len());
        let mut missing_parents: Vec<String> = Vec::new();
        for (sha, entry) in shas.into_iter().zip(fetched.into_iter().skip(1)) {
            let Some((kind, raw)) = entry else {
                return Err(Error::Git(format!("commit {sha} missing")));
            };
            if kind != "commit" {
                return Err(Error::Git(format!("{sha} is {kind}, not commit")));
            }
            let (tree, parents) = parse_commit_tree_and_parents(&raw)
                .ok_or_else(|| Error::Git(format!("commit {sha} has no tree header")))?;
            trees.insert(sha.clone(), tree.clone());
            if parents.len() == 1 && !trees.contains_key(&parents[0]) {
                missing_parents.push(parents[0].clone());
            }
            commits.push(CommitMeta {
                sha,
                raw,
                tree,
                parents,
            });
        }

        missing_parents.sort();
        missing_parents.dedup();
        if !missing_parents.is_empty() {
            let extra = cat_file_batch(diff.path(), &missing_parents)?;
            for (parent_sha, entry) in missing_parents.into_iter().zip(extra) {
                if let Some((kind, raw)) = entry {
                    if kind == "commit" {
                        if let Some((tree, _)) = parse_commit_tree_and_parents(&raw) {
                            trees.insert(parent_sha, tree);
                        }
                    }
                }
            }
        }

        let mut empty_tree: Option<String> = None;
        for c in commits {
            if c.parents.len() > 1 {
                return Err(Error::Merge(c.sha));
            }
            let prior = if let Some(parent) = c.parents.first() {
                match trees.get(parent) {
                    Some(tree) => tree.clone(),
                    None => git_text(
                        Some(diff.path()),
                        &["rev-parse", "--verify", &format!("{parent}^{{tree}}")],
                    )?,
                }
            } else {
                if empty_tree.is_none() {
                    let raw = git_stdin(
                        Some(diff.path()),
                        &["hash-object", "-t", "tree", "--stdin"],
                        Some(b""),
                    )?;
                    empty_tree = Some(String::from_utf8_lossy(&raw).trim().to_string());
                }
                empty_tree.clone().unwrap()
            };
            if c.tree == prior {
                return Err(Error::Empty(c.sha));
            }
            let patch = patch_id(&diff, &c.sha)?;
            let (headers, message) = split_once(&c.raw, b"\n\n")
                .ok_or_else(|| Error::Git(format!("commit {} has no message separator", c.sha)))?;
            let author = author_ident(headers)?;
            hasher.update(patch);
            feed_bytes(&mut hasher, message)?;
            feed_bytes(&mut hasher, &author)?;
        }
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    Ok(RevId::from_bytes(bytes))
}

fn parse_commit_tree_and_parents(raw: &[u8]) -> Option<(String, Vec<String>)> {
    let (headers, _) = split_once(raw, b"\n\n").unwrap_or((raw, b""));
    let mut tree: Option<String> = None;
    let mut parents = Vec::new();
    for line in headers.split(|b| *b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"tree ") {
            tree = Some(String::from_utf8_lossy(rest).trim().to_string());
        } else if let Some(rest) = line.strip_prefix(b"parent ") {
            parents.push(String::from_utf8_lossy(rest).trim().to_string());
        }
    }
    Some((tree?, parents))
}

fn feed_bytes(hasher: &mut Sha256, bytes: &[u8]) -> Result<()> {
    let len =
        u32::try_from(bytes.len()).map_err(|_| Error::Git("commit field is too long".into()))?;
    hasher.update(len.to_be_bytes());
    hasher.update(bytes);
    Ok(())
}

pub(crate) fn tree_step_patch_id(
    repo: &DiffRepo,
    prev_tree: &str,
    next_tree: &str,
) -> Result<[u8; 20]> {
    if prev_tree == next_tree {
        return Err(Error::Empty(next_tree.to_string()));
    }
    let out = repo.pipe_patch_id(&[
        "-c",
        "core.abbrev=40",
        "-c",
        "core.quotePath=true",
        "diff-tree",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--patch",
        "--binary",
        "-r",
        "--full-index",
        prev_tree,
        next_tree,
    ])?;
    let text = String::from_utf8_lossy(&out);
    let hex = text
        .split_whitespace()
        .next()
        .ok_or_else(|| Error::Git(format!("patch-id returned nothing for {next_tree}")))?;
    decode_fixed(hex)
}

pub(crate) fn feed_step(
    hasher: &mut Sha256,
    patch: [u8; 20],
    message: &[u8],
    author: &[u8],
) -> Result<()> {
    hasher.update(patch);
    feed_bytes(hasher, message)?;
    feed_bytes(hasher, author)?;
    Ok(())
}

fn patch_id(repo: &DiffRepo, sha: &str) -> Result<[u8; 20]> {
    let out = repo.pipe_patch_id(&[
        "-c",
        "core.abbrev=40",
        "-c",
        "core.quotePath=true",
        "diff-tree",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--patch",
        "--binary",
        "--root",
        "-r",
        "--full-index",
        sha,
    ])?;
    let text = String::from_utf8_lossy(&out);
    let hex = text
        .split_whitespace()
        .next()
        .ok_or_else(|| Error::Git(format!("patch-id returned nothing for {sha}")))?;
    let bytes = decode_fixed(hex)?;
    Ok(bytes)
}

fn decode_fixed(hex: &str) -> Result<[u8; 20]> {
    if hex.len() != 40 {
        return Err(Error::Git(format!("patch-id {hex} is not 40 hex chars")));
    }
    let mut out = [0u8; 20];
    let raw = hex.as_bytes();
    for i in 0..20 {
        let hi = hex_val(raw[i * 2])?;
        let lo = hex_val(raw[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_val(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(Error::Git(format!("patch-id digit {}", b as char))),
    }
}

fn author_ident(headers: &[u8]) -> Result<Vec<u8>> {
    for line in headers.split(|b| *b == b'\n') {
        let Some(rest) = line.strip_prefix(b"author ") else {
            continue;
        };
        let mut parts = rest.rsplitn(3, |b| *b == b' ');
        let tz = parts.next().unwrap_or_default();
        let ts = parts.next().unwrap_or_default();
        let ident = parts.next().unwrap_or_default();
        if is_tz(tz) && is_unix(ts) && ident.last() == Some(&b'>') {
            return Ok(ident.to_vec());
        }
        return Err(Error::Git(format!(
            "author line is not an ident: {}",
            String::from_utf8_lossy(line)
        )));
    }
    Err(Error::Git("commit has no author".into()))
}

fn is_tz(tz: &[u8]) -> bool {
    tz.len() == 5 && (tz[0] == b'+' || tz[0] == b'-') && tz[1..].iter().all(u8::is_ascii_digit)
}

fn is_unix(ts: &[u8]) -> bool {
    !ts.is_empty() && ts.iter().all(u8::is_ascii_digit)
}

fn split_once<'a>(raw: &'a [u8], sep: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    raw.windows(sep.len())
        .position(|window| window == sep)
        .map(|i| (&raw[..i], &raw[i + sep.len()..]))
}
