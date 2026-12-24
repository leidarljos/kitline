use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use deedar::{is_write_once_addr, Body, Client, CreateRequest, DeedId, Kind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::change::{encode_hex, ObjectId, RevId};
use crate::error::{Error, Result};
use crate::gitcmd::{cat_file_batch, git, git_stdin, git_text, shared_repo, DiffRepo, TempDir};
use crate::rev::{feed_step, resolve, revision, tree_step_patch_id, Revision};
use crate::trailer::read_commit;

const FILES: [&str; 5] = [
    "MSG.txt",
    "SHA256SUMS",
    "kit.bundle",
    "manifest.toml",
    "series.mbox",
];

/// Default deedar store directory (`$XDG_DATA_HOME/deedar/store` or
/// `$HOME/.local/share/deedar/store`), matching `deedar::default_store()`.
#[must_use]
pub fn default_deedar_store() -> Option<PathBuf> {
    deedar::default_store()
}

/// A kit directory and the set deed that records its members.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Made {
    pub deed_id: DeedId,
    pub revision: Revision,
    pub tip: ObjectId,
}

/// Check the exact range and all change IDs without producing a kit or a deed.
pub fn kit_preflight(repo: &Path, range: &str) -> Result<(Revision, ObjectId)> {
    let (base_spec, tip_spec) = split_range(range)?;
    let repo = abs(repo)?;
    let base = resolve(&repo, base_spec)?;
    let tip = resolve(&repo, tip_spec)?;
    if base == tip {
        return Err(Error::Kit("empty series".into()));
    }
    let revision = revision(&repo, base.as_str(), tip.as_str())?;
    require_change_ids(&repo, base.as_str(), tip.as_str())?;
    Ok((revision, tip))
}

/// Write `base..tip` into `out_dir` without opening a deedar store.
///
/// Files in `out_dir`: `manifest.toml`, `series.mbox`, `kit.bundle`,
/// `MSG.txt`, and `SHA256SUMS`. Every commit in the series must carry
/// `Kitline-Change`.
pub fn kit_pack(repo: &Path, range: &str, out_dir: &Path) -> Result<Made> {
    let (revision, tip) = kit_preflight(repo, range)?;
    let base = &revision.base;
    let repo = abs(repo)?;
    let deed_id = DeedId::parse(&format!("deed-set-kit-{}-{}", revision.rev, base.as_str()))
        .map_err(|e| Error::Deed(e.to_string()))?;

    std::fs::create_dir_all(out_dir).map_err(|e| Error::Kit(e.to_string()))?;
    let out_dir = abs(out_dir)?;
    let bundle = out_dir.join("kit.bundle");
    write_bundle(&repo, base, &tip, &bundle)?;
    let mbox = format_series(&repo, base.as_str(), tip.as_str())?;
    write_bytes(&out_dir.join("series.mbox"), &mbox)?;
    let manifest = Manifest {
        version: 1,
        base: base.as_str().to_string(),
        tip: tip.as_str().to_string(),
        rev: revision.rev.to_string(),
        deed: deed_id.to_string(),
    };
    let manifest_text = toml::to_string(&manifest).map_err(|e| Error::Kit(e.to_string()))?;
    let manifest_text = if manifest_text.ends_with('\n') {
        manifest_text
    } else {
        format!("{manifest_text}\n")
    };
    write_bytes(&out_dir.join("manifest.toml"), manifest_text.as_bytes())?;
    let msg = format!(
        "Kitline kit\nbase {}\ntip {}\nrev {}\n",
        base.as_str(),
        tip.as_str(),
        revision.rev
    );
    write_bytes(&out_dir.join("MSG.txt"), msg.as_bytes())?;
    write_sums(&out_dir)?;
    Ok(Made {
        deed_id,
        revision,
        tip,
    })
}

fn store_set_deed(
    out_dir: &Path,
    store: &Path,
    deed_id: &DeedId,
    revision: &Revision,
    supersedes: Option<&DeedId>,
) -> Result<()> {
    let out_dir = abs(out_dir)?;
    let mut members = Vec::new();
    for name in FILES {
        members.push(abs(&out_dir.join(name))?);
    }
    std::fs::create_dir_all(store).map_err(|e| Error::Kit(e.to_string()))?;
    let store = abs(store)?;
    let url = format!("file://{}", store.display());
    let mut client = Client::open(&url).map_err(|e| Error::Deed(e.to_string()))?;
    let (deed, _) = client
        .create(CreateRequest {
            id: Some(deed_id.clone()),
            name: format!("kit {}", revision.rev),
            sources: Vec::new(),
            agent_id: "kitline".into(),
            activity_id: None,
            // Grant::Path is stored on the deed and compared field for field.
            // The output directory is not the kit identity (rev + base), so
            // a second directory must not freeze an equal series.
            grants: Vec::new(),
            body: Body::Set {
                title: format!("kit {}", revision.rev),
                members,
            },
            supersedes: supersedes.cloned(),
        })
        .map_err(|e| Error::Deed(e.to_string()))?;
    if &deed.id != deed_id {
        return Err(Error::Kit(format!(
            "store minted {} instead of {deed_id}",
            deed.id
        )));
    }
    Ok(())
}

/// `base..tip` written as a deedar set deed.
///
/// Files in `out_dir`: `manifest.toml`, `series.mbox`, `kit.bundle`,
/// `MSG.txt`, and `SHA256SUMS`. `supersedes` is the previous kit deed.
pub fn kit_make(
    repo: &Path,
    range: &str,
    out_dir: &Path,
    store: &Path,
    supersedes: Option<&DeedId>,
) -> Result<Made> {
    let made = kit_pack(repo, range, out_dir)?;
    store_set_deed(out_dir, store, &made.deed_id, &made.revision, supersedes)?;
    Ok(made)
}

fn read_manifest(kit_dir: &Path) -> Result<(Manifest, DeedId)> {
    check_sums(kit_dir)?;
    let manifest: Manifest = {
        let text = std::fs::read_to_string(kit_dir.join("manifest.toml"))
            .map_err(|e| Error::Kit(e.to_string()))?;
        toml::from_str(&text).map_err(|e| Error::Kit(e.to_string()))?
    };
    if manifest.version != 1 {
        return Err(Error::Kit(format!("manifest version {}", manifest.version)));
    }
    let deed_id = DeedId::parse(&manifest.deed).map_err(|e| Error::Deed(e.to_string()))?;
    let expected_deed = format!("deed-set-kit-{}-{}", manifest.rev, manifest.base);
    if deed_id.as_str() != expected_deed {
        return Err(Error::Kit(format!(
            "manifest deed {} does not match {expected_deed}",
            deed_id
        )));
    }
    Ok((manifest, deed_id))
}

fn verify_git_kit(repo: &Path, kit_dir: &Path, manifest: &Manifest) -> Result<Revision> {
    let mbox = std::fs::read(kit_dir.join("series.mbox")).map_err(|e| Error::Kit(e.to_string()))?;
    let bundle = kit_dir.join("kit.bundle");
    let tmp = TempDir::new()?;
    let clone = tmp.path().join("repo");
    // Share objects and skip the caller checkout. That tree can be large
    // and unrelated to the series. `git am` adds a worktree at the base.
    git(
        None,
        &[
            "clone",
            "--quiet",
            "--shared",
            "--no-checkout",
            repo.to_str()
                .ok_or_else(|| Error::Kit("repo path is not utf-8".into()))?,
            clone
                .to_str()
                .ok_or_else(|| Error::Kit("clone path is not utf-8".into()))?,
        ],
    )?;
    let bundle_arg = bundle
        .to_str()
        .ok_or_else(|| Error::Kit("bundle path is not utf-8".into()))?;
    git(Some(&clone), &["bundle", "verify", bundle_arg])?;
    git(
        Some(&clone),
        &[
            "fetch",
            "--quiet",
            bundle_arg,
            "refs/heads/kit-tip:refs/kitline/tip",
        ],
    )?;
    let fetched = resolve(&clone, "refs/kitline/tip")?;
    if fetched.as_str() != manifest.tip {
        return Err(Error::Kit(format!(
            "bundle tip {} does not match manifest {}",
            fetched.as_str(),
            manifest.tip
        )));
    }
    require_change_ids(&clone, &manifest.base, "refs/kitline/tip")?;
    let regenerated = format_series(&clone, &manifest.base, "refs/kitline/tip")?;
    if regenerated != mbox {
        return Err(Error::Kit(
            "series.mbox does not regenerate from the bundle".into(),
        ));
    }
    let checked = applied_matches(
        &clone,
        &kit_dir.join("series.mbox"),
        &manifest.base,
        "refs/kitline/tip",
    )?;
    if checked.rev.to_string() != manifest.rev {
        return Err(Error::Kit(format!(
            "bundle rev {} does not match manifest {}",
            checked.rev, manifest.rev
        )));
    }
    if checked.base.as_str() != manifest.base {
        return Err(Error::Kit("bundle base does not match the manifest".into()));
    }
    let _ = RevId::parse(&manifest.rev)?;
    Ok(checked)
}

/// Choose whether to use the receiving store when verifying a kit.
#[derive(Clone, Copy, Debug)]
pub enum KitStore<'a> {
    Skip,
    Verify(&'a Path),
    Freeze {
        store: &'a Path,
        supersedes: Option<&'a DeedId>,
    },
}

/// Verify the series and optionally require both full object IDs from an
/// independent source. Check the pins before invoking Git or opening a store.
pub fn kit_verify_with(
    repo: &Path,
    kit_dir: &Path,
    expected: Option<&str>,
    mode: KitStore<'_>,
) -> Result<Made> {
    let repo = abs(repo)?;
    let kit_dir = abs(kit_dir)?;
    let (manifest, deed_id) = read_manifest(&kit_dir)?;
    let base = ObjectId::parse(&manifest.base)?;
    let tip = ObjectId::parse(&manifest.tip)?;
    if base.as_str() != manifest.base || tip.as_str() != manifest.tip {
        return Err(Error::Kit("manifest requires canonical object IDs".into()));
    }
    if let Some(range) = expected {
        let (want_base, want_tip) = split_range(range)?;
        if ObjectId::parse(want_base)? != base || ObjectId::parse(want_tip)? != tip {
            return Err(Error::Kit(format!(
                "expected {range}, received {}..{}",
                base.as_str(),
                tip.as_str()
            )));
        }
    }
    if let KitStore::Verify(store) = mode {
        verify_deed_members(&kit_dir, &abs(store)?, &deed_id)?;
    }
    let revision = verify_git_kit(&repo, &kit_dir, &manifest)?;
    if let KitStore::Freeze { store, supersedes } = mode {
        store_set_deed(&kit_dir, store, &deed_id, &revision, supersedes)?;
        let (stored, _) = read_manifest(&kit_dir)?;
        if stored != manifest {
            return Err(Error::Kit("kit manifest changed during freeze".into()));
        }
        verify_deed_members(&kit_dir, &abs(store)?, &deed_id)?;
    }
    Ok(Made {
        deed_id,
        revision,
        tip,
    })
}

/// Check `SHA256SUMS`, the bundle, `series.mbox` regeneration, `git am`,
/// and the revision against `repo`, without opening a deedar store.
pub fn kit_check(repo: &Path, kit_dir: &Path) -> Result<Made> {
    kit_verify_with(repo, kit_dir, None, KitStore::Skip)
}

/// Verify `kit_dir` against `repo` and freeze its files into `store`.
pub fn kit_freeze(
    repo: &Path,
    kit_dir: &Path,
    store: &Path,
    supersedes: Option<&DeedId>,
) -> Result<Made> {
    kit_verify_with(repo, kit_dir, None, KitStore::Freeze { store, supersedes })
}

fn verify_deed_members(kit_dir: &Path, store: &Path, deed_id: &DeedId) -> Result<()> {
    let url = format!("file://{}", store.display());
    let mut client = Client::open(&url).map_err(|e| Error::Deed(e.to_string()))?;
    let deed = client
        .get(deed_id)
        .map_err(|e| Error::Deed(e.to_string()))?;
    if deed.kind != Kind::Set {
        return Err(Error::Kit(format!("deed {} is not a set", deed.id)));
    }
    let Body::Set { members, .. } = &deed.body else {
        return Err(Error::Kit("deed body is not a set".into()));
    };
    let mut from_deed = BTreeSet::new();
    for member in members {
        let Some(hex) = member
            .to_str()
            .filter(|text| is_write_once_addr(text))
            .and_then(|text| text.strip_prefix("sha256:"))
        else {
            return Err(Error::Kit(format!(
                "member {} is not a content address",
                member.display()
            )));
        };
        let stored = std::fs::read(store.join("bytes").join(hex))
            .map_err(|e| Error::Kit(format!("bytes/{hex}: {e}")))?;
        let got = sha256_hex(&stored);
        if got != hex {
            return Err(Error::Kit(format!("bytes/{hex} hashes to {got}")));
        }
        from_deed.insert(hex.to_string());
    }
    let mut from_files = BTreeSet::new();
    for name in FILES {
        from_files.insert(file_sha(&kit_dir.join(name))?);
    }
    if from_files != from_deed {
        return Err(Error::Kit("deed members do not match the kit files".into()));
    }
    Ok(())
}

/// Check member addresses, the bundle, the mbox, and the rev, returning
/// the verified deed id, revision, and tip.
/// `git am` of `series.mbox` onto the prerequisite must reproduce the
/// bundle tip's tree and rev.
pub fn kit_verify_made(repo: &Path, kit_dir: &Path, store: &Path) -> Result<Made> {
    kit_verify_with(repo, kit_dir, None, KitStore::Verify(store))
}

/// Check member addresses, the bundle, the mbox, and the rev.
/// `git am` of `series.mbox` onto the prerequisite must reproduce the
/// bundle tip's tree and rev.
pub fn kit_verify(repo: &Path, kit_dir: &Path, store: &Path) -> Result<Revision> {
    kit_verify_made(repo, kit_dir, store).map(|made| made.revision)
}

fn write_bundle(repo: &Path, base: &ObjectId, tip: &ObjectId, dest: &Path) -> Result<()> {
    let shared = shared_repo(repo)?;
    git(
        Some(shared.path()),
        &["update-ref", "refs/heads/kit-tip", tip.as_str()],
    )?;
    refuse_symlink(dest)?;
    let tmp = private_bundle_dir(scratch_parent(dest))?;
    let bundle_in_tmp = tmp.path().join("kit.bundle");
    let tmp_arg = bundle_in_tmp
        .to_str()
        .ok_or_else(|| Error::Kit("bundle path is not utf-8".into()))?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&bundle_in_tmp)
        .map_err(|e| Error::Kit(format!("{}: {e}", bundle_in_tmp.display())))?;
    let exclude = format!("^{}", base.as_str());
    git(
        Some(shared.path()),
        &["bundle", "create", tmp_arg, "refs/heads/kit-tip", &exclude],
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bundle_in_tmp, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| Error::Kit(format!("{}: {e}", bundle_in_tmp.display())))?;
    }
    std::fs::rename(&bundle_in_tmp, dest)
        .map_err(|e| Error::Kit(format!("{}: {e}", dest.display())))?;
    Ok(())
}

fn format_series(repo: &Path, base: &str, tip: &str) -> Result<Vec<u8>> {
    if base.starts_with('-') || tip.starts_with('-') {
        return Err(Error::Kit("revision must not be an option".into()));
    }
    // Resolve on the source. A shared object repository has the commits by
    // id, including a ref that is not under `refs/heads`, and it does not
    // copy `format.*` or the checkout's attributes.
    let base_id = resolve(repo, base)?;
    let tip_id = resolve(repo, tip)?;
    let diff = DiffRepo::open(repo, tip_id.as_str())?;
    let range = format!("{}..{}", base_id.as_str(), tip_id.as_str());
    diff.run(&[
        "-c",
        "format.numbered=auto",
        "-c",
        "format.signOff=false",
        "-c",
        "format.signature=",
        "-c",
        "format.coverLetter=false",
        "-c",
        "format.useAutoBase=false",
        "-c",
        "format.subjectPrefix=PATCH",
        "-c",
        "diff.noprefix=false",
        "-c",
        "diff.mnemonicPrefix=false",
        "-c",
        "diff.renames=true",
        "-c",
        "format.headers=",
        "-c",
        "core.abbrev=40",
        "-c",
        "i18n.logOutputEncoding=utf-8",
        "-c",
        "core.quotePath=true",
        "format-patch",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--stdout",
        "--no-signature",
        "--end-of-options",
        &range,
    ])
}

/// Replay `series.mbox` with `git mailsplit`, `git mailinfo`, and
/// `git apply --index` onto `base` and require the same tree and rev as `tip`,
/// without creating commits or overriding hook/signing configuration.
/// A `---` line in a message makes `mailinfo` drop the bytes after it (just as
/// `git am` does), so the rev no longer matches.
fn applied_matches(repo: &Path, mbox: &Path, base: &str, tip: &str) -> Result<Revision> {
    let scratch = TempDir::new()?;
    let wt = scratch.path().join("wt");
    let split_dir = scratch.path().join("split");
    std::fs::create_dir_all(&split_dir).map_err(|e| Error::Kit(e.to_string()))?;
    let wt_arg = wt
        .to_str()
        .ok_or_else(|| Error::Kit("worktree path is not utf-8".into()))?;
    let split_arg = format!(
        "-o{}",
        split_dir
            .to_str()
            .ok_or_else(|| Error::Kit("split path is not utf-8".into()))?
    );
    git(
        Some(repo),
        &["worktree", "add", "--detach", "--quiet", wt_arg, base],
    )?;

    let result = (|| -> Result<(RevId, String)> {
        let mbox_arg = mbox
            .to_str()
            .ok_or_else(|| Error::Kit("mbox path is not utf-8".into()))?;
        git(None, &["mailsplit", &split_arg, "--", mbox_arg])?;
        let mut pieces: Vec<std::path::PathBuf> = std::fs::read_dir(&split_dir)
            .map_err(|e| Error::Kit(e.to_string()))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| Error::Kit(e.to_string()))?
            .into_iter()
            .map(|e| e.path())
            .collect();
        pieces.sort();
        if pieces.is_empty() {
            return Err(Error::Kit("series.mbox contains no patches".into()));
        }

        let tip_id = resolve(repo, tip)?;
        let diff_ctx = DiffRepo::open(repo, tip_id.as_str())?;
        let mut prev_tree = git_text(Some(&wt), &["rev-parse", "--verify", "HEAD^{tree}"])?;
        let mut hasher = Sha256::new();
        hasher.update(b"kitline-revid-v1\n");

        for (idx, piece) in pieces.iter().enumerate() {
            let msg_path = scratch.path().join(format!("msg-{idx}"));
            let patch_path = scratch.path().join(format!("patch-{idx}"));
            let msg_arg = msg_path
                .to_str()
                .ok_or_else(|| Error::Kit("msg path is not utf-8".into()))?;
            let patch_arg = patch_path
                .to_str()
                .ok_or_else(|| Error::Kit("patch path is not utf-8".into()))?;
            let raw_mail = std::fs::read(piece).map_err(|e| Error::Kit(e.to_string()))?;
            let info = git_stdin(None, &["mailinfo", msg_arg, patch_arg], Some(&raw_mail))?;
            let (author, subject) = parse_mailinfo(&info)?;
            let body = std::fs::read(&msg_path).map_err(|e| Error::Kit(e.to_string()))?;
            let mut full_msg = Vec::new();
            full_msg.extend_from_slice(&subject);
            if !body.is_empty() {
                full_msg.extend_from_slice(b"\n\n");
                full_msg.extend_from_slice(&body);
            }
            if !full_msg.ends_with(b"\n") {
                full_msg.push(b'\n');
            }

            git(Some(&wt), &["apply", "--index", "--binary", patch_arg])?;
            let next_tree = git_text(Some(&wt), &["write-tree"])?;
            let patch = tree_step_patch_id(&diff_ctx, &prev_tree, &next_tree)?;
            feed_step(&mut hasher, patch, &full_msg, &author)?;
            prev_tree = next_tree;
        }

        let digest = hasher.finalize();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Ok((RevId::from_bytes(bytes), prev_tree))
    })();

    let _ = git(Some(repo), &["worktree", "remove", "--force", wt_arg]);
    let (applied_rev, applied_tree) = result?;
    let bundled = revision(repo, base, tip)?;
    let tree_spec = format!("{tip}^{{tree}}");
    let bundled_tree = git_text(Some(repo), &["rev-parse", "--verify", &tree_spec])?;
    if applied_rev != bundled.rev {
        return Err(Error::Kit("git am rev does not match the bundle".into()));
    }
    if applied_tree != bundled_tree {
        return Err(Error::Kit("git am tree does not match the bundle".into()));
    }
    Ok(bundled)
}

fn parse_mailinfo(info: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut name: Option<&[u8]> = None;
    let mut email: Option<&[u8]> = None;
    let mut subject: Option<&[u8]> = None;
    for line in info.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(v) = line.strip_prefix(b"Author: ") {
            name = Some(v);
        } else if let Some(v) = line.strip_prefix(b"Email: ") {
            email = Some(v);
        } else if let Some(v) = line.strip_prefix(b"Subject: ") {
            subject = Some(v);
        }
    }
    let name = name.ok_or_else(|| Error::Kit("mailinfo produced no Author".into()))?;
    let email = email.ok_or_else(|| Error::Kit("mailinfo produced no Email".into()))?;
    let subject = subject.unwrap_or_default().to_vec();
    let mut author = Vec::with_capacity(name.len() + email.len() + 3);
    author.extend_from_slice(name);
    author.extend_from_slice(b" <");
    author.extend_from_slice(email);
    author.push(b'>');
    Ok((author, subject))
}

fn write_sums(dir: &Path) -> Result<()> {
    let mut text = String::new();
    for name in ["MSG.txt", "kit.bundle", "manifest.toml", "series.mbox"] {
        let hex = file_sha(&dir.join(name))?;
        text.push_str(&hex);
        text.push_str("  ");
        text.push_str(name);
        text.push('\n');
    }
    write_bytes(&dir.join("SHA256SUMS"), text.as_bytes())
}

fn check_sums(dir: &Path) -> Result<()> {
    for name in FILES {
        let meta = std::fs::symlink_metadata(dir.join(name))
            .map_err(|e| Error::Kit(format!("{name}: {e}")))?;
        if !meta.is_file() {
            return Err(Error::Kit(format!("{name} must be a regular file")));
        }
    }
    let text =
        std::fs::read_to_string(dir.join("SHA256SUMS")).map_err(|e| Error::Kit(e.to_string()))?;
    let mut remaining = BTreeSet::from(FILES);
    remaining.remove("SHA256SUMS");
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let Some((hex, name)) = line.split_once("  ") else {
            return Err(Error::Kit(format!("bad SHA256SUMS line: {line}")));
        };
        if name == "SHA256SUMS" {
            return Err(Error::Kit("SHA256SUMS lists itself".into()));
        }
        let path = kit_child(dir, name)?;
        if !remaining.remove(name) {
            return Err(Error::Kit(
                "SHA256SUMS has a duplicate or unknown member".into(),
            ));
        }
        let got = file_sha(&path)?;
        if got != hex {
            return Err(Error::Kit(format!("{name} checksum mismatch")));
        }
    }
    if let Some(missing) = remaining.first() {
        return Err(Error::Kit(format!("SHA256SUMS omits {missing}")));
    }
    Ok(())
}

/// A private file in `path`'s directory, synced, then renamed onto `path`.
/// A pre-existing symlink is refused. A hard link is replaced by name,
/// so the other link keeps its bytes. The scratch file is removed if
/// the write or the rename fails.
fn write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    refuse_symlink(path)?;
    let mut tmp = private_file(scratch_parent(path))?;
    std::io::Write::write_all(&mut tmp, bytes)
        .map_err(|e| Error::Kit(format!("{}: {e}", path.display())))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| Error::Kit(format!("{}: {e}", path.display())))?;
    tmp.persist(path)
        .map_err(|e| Error::Kit(format!("{}: {e}", path.display())))?;
    Ok(())
}

fn scratch_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn private_file(parent: &Path) -> Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".kitline-tmp-").rand_bytes(12);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    builder
        .tempfile_in(parent)
        .map_err(|e| Error::Kit(e.to_string()))
}

fn private_bundle_dir(parent: &Path) -> Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".kitline-bundle-").rand_bytes(12);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
        .tempdir_in(parent)
        .map_err(|e| Error::Kit(e.to_string()))
}

fn refuse_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(Error::Kit(format!("{} is a symlink", path.display())))
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::Kit(e.to_string())),
        _ => Ok(()),
    }
}

/// Names from SHA256SUMS stay inside `dir`. `/`, `..`, and absolute paths
/// are refused before any open.
fn kit_child(dir: &Path, name: &str) -> Result<PathBuf> {
    let path = Path::new(name);
    let inside = !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)));
    if !inside {
        return Err(Error::Kit(format!(
            "SHA256SUMS name is outside the kit: {name}"
        )));
    }
    Ok(dir.join(name))
}

fn file_sha(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|e| Error::Kit(format!("{}: {e}", path.display())))?;
    Ok(sha256_hex(&bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    encode_hex(&hasher.finalize())
}

/// A series commit with no ChangeId is refused. Never mint one here.
fn require_change_ids(repo: &Path, base: &str, tip: &str) -> Result<()> {
    let listed = git_text(
        Some(repo),
        &["rev-list", "--reverse", &format!("{base}..{tip}")],
    )?;
    if listed.is_empty() {
        return Ok(());
    }
    let shas: Vec<String> = listed.split_whitespace().map(str::to_string).collect();
    let entries = cat_file_batch(repo, &shas)?;
    let mut missing = Vec::new();
    for (sha, entry) in shas.iter().zip(entries) {
        let Some((kind, raw)) = entry else {
            return Err(Error::Git(format!("commit {sha} missing")));
        };
        if kind != "commit" {
            return Err(Error::Git(format!("{sha} is {kind}, not commit")));
        }
        let text =
            String::from_utf8(raw).map_err(|_| Error::Kit(format!("commit {sha} is not utf-8")))?;
        if read_commit(&text)?.is_some() {
            continue;
        }
        let subject = text
            .split_once("\n\n")
            .and_then(|(_, msg)| msg.lines().next())
            .unwrap_or("");
        let subject: String = subject
            .chars()
            .filter(|ch| !ch.is_control())
            .take(100)
            .collect();
        missing.push(format!("commit {sha} ({subject}) has no ChangeId"));
    }
    if !missing.is_empty() {
        missing.push("Use `kitline stamp` for new messages and `kitline track --strict REV` to check an existing commit.".into());
        return Err(Error::Kit(missing.join("\n")));
    }
    Ok(())
}

fn split_range(range: &str) -> Result<(&str, &str)> {
    if range.contains("...") {
        return Err(Error::Kit(format!(
            "three-dot range is not a series: {range}"
        )));
    }
    let Some((base, tip)) = range.split_once("..") else {
        return Err(Error::Kit(format!("range wants base..tip: {range}")));
    };
    if base.is_empty() || tip.is_empty() {
        return Err(Error::Kit(format!("range wants base..tip: {range}")));
    }
    Ok((base, tip))
}

fn abs(path: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(path).map_err(|e| Error::Kit(format!("{}: {e}", path.display())))
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Manifest {
    version: u32,
    base: String,
    tip: String,
    rev: String,
    deed: String,
}

/// One commit extracted from a kit's `series.mbox`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KitPatchEntry {
    pub index: usize,
    pub commit: String,
    pub subject: String,
    pub change_id: Option<String>,
    pub patch_id: String,
}

/// Relationship between a commit in kit A and kit B.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchStatus {
    Unchanged,
    RebasedIdentical,
    Modified,
    Added,
    Removed,
}

impl PatchStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::RebasedIdentical => "rebased-identical",
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Removed => "removed",
        }
    }
}

/// One matched or unmatched patch pair in a semantic inter-kit diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KitDiffItem {
    pub status: PatchStatus,
    pub change_id: Option<String>,
    pub commit_a: Option<String>,
    pub commit_b: Option<String>,
    pub patch_id_a: Option<String>,
    pub patch_id_b: Option<String>,
    pub subject_a: Option<String>,
    pub subject_b: Option<String>,
}

/// Series-level relationship between two kits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeriesRelation {
    Identical,
    RebasedIdentical,
    Diverged,
}

impl SeriesRelation {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Identical => "identical",
            Self::RebasedIdentical => "rebased-identical",
            Self::Diverged => "diverged",
        }
    }
}

/// Semantic diff comparing two Kitline kit directories by `Kitline-Change`
/// trailer and canonical `git patch-id --stable`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KitDiffReport {
    pub relation: SeriesRelation,
    pub base_a: String,
    pub base_b: String,
    pub tip_a: String,
    pub tip_b: String,
    pub rev_a: String,
    pub rev_b: String,
    pub items: Vec<KitDiffItem>,
}

impl KitDiffReport {
    /// Human-readable semantic diff summary.
    #[must_use]
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("series: {}\n", self.relation.as_str()));
        out.push_str(&format!("rev A:  {}\n", self.rev_a));
        out.push_str(&format!("rev B:  {}\n", self.rev_b));
        out.push_str(&format!("base A: {}\n", self.base_a));
        out.push_str(&format!("base B: {}\n", self.base_b));
        for item in &self.items {
            let cid = item.change_id.as_deref().unwrap_or("-");
            let sha_a = item
                .commit_a
                .as_deref()
                .map(|s| &s[..s.len().min(10)])
                .unwrap_or("----------");
            let sha_b = item
                .commit_b
                .as_deref()
                .map(|s| &s[..s.len().min(10)])
                .unwrap_or("----------");
            let subj = item
                .subject_b
                .as_deref()
                .or(item.subject_a.as_deref())
                .unwrap_or("");
            out.push_str(&format!(
                "  {:<18} {} -> {} [{}] {}\n",
                item.status.as_str(),
                sha_a,
                sha_b,
                cid,
                subj
            ));
        }
        out
    }

    /// Machine-readable RFC 8259 JSON rendering.
    #[must_use]
    pub fn render_json(&self) -> String {
        let mut s = String::from("{\n");
        s.push_str(&format!(
            "  \"relation\": {},\n",
            json_str(self.relation.as_str())
        ));
        s.push_str(&format!("  \"base_a\": {},\n", json_str(&self.base_a)));
        s.push_str(&format!("  \"base_b\": {},\n", json_str(&self.base_b)));
        s.push_str(&format!("  \"tip_a\": {},\n", json_str(&self.tip_a)));
        s.push_str(&format!("  \"tip_b\": {},\n", json_str(&self.tip_b)));
        s.push_str(&format!("  \"rev_a\": {},\n", json_str(&self.rev_a)));
        s.push_str(&format!("  \"rev_b\": {},\n", json_str(&self.rev_b)));
        s.push_str("  \"items\": [\n");
        for (i, item) in self.items.iter().enumerate() {
            let comma = if i + 1 < self.items.len() { "," } else { "" };
            s.push_str("    {\n");
            s.push_str(&format!(
                "      \"status\": {},\n",
                json_str(item.status.as_str())
            ));
            s.push_str(&format!(
                "      \"change_id\": {},\n",
                json_opt(item.change_id.as_deref())
            ));
            s.push_str(&format!(
                "      \"commit_a\": {},\n",
                json_opt(item.commit_a.as_deref())
            ));
            s.push_str(&format!(
                "      \"commit_b\": {},\n",
                json_opt(item.commit_b.as_deref())
            ));
            s.push_str(&format!(
                "      \"patch_id_a\": {},\n",
                json_opt(item.patch_id_a.as_deref())
            ));
            s.push_str(&format!(
                "      \"patch_id_b\": {},\n",
                json_opt(item.patch_id_b.as_deref())
            ));
            s.push_str(&format!(
                "      \"subject_a\": {},\n",
                json_opt(item.subject_a.as_deref())
            ));
            s.push_str(&format!(
                "      \"subject_b\": {}\n",
                json_opt(item.subject_b.as_deref())
            ));
            s.push_str(&format!("    }}{comma}\n"));
        }
        s.push_str("  ]\n}\n");
        s
    }
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_opt(opt: Option<&str>) -> String {
    match opt {
        Some(s) => json_str(s),
        None => "null".to_string(),
    }
}

/// Extract ordered patch entries from a verified kit's `series.mbox` without
/// requiring access to a local git checkout.
pub fn parse_kit_patches(kit_dir: &Path) -> Result<Vec<KitPatchEntry>> {
    let mbox = kit_dir.join("series.mbox");
    let scratch = TempDir::new()?;
    let split_dir = scratch.path().join("split");
    std::fs::create_dir_all(&split_dir).map_err(|e| Error::Kit(e.to_string()))?;
    let split_arg = format!(
        "-o{}",
        split_dir
            .to_str()
            .ok_or_else(|| Error::Kit("split path is not utf-8".into()))?
    );
    let mbox_arg = mbox
        .to_str()
        .ok_or_else(|| Error::Kit("mbox path is not utf-8".into()))?;
    git(None, &["mailsplit", &split_arg, "--", mbox_arg])?;

    let mut pieces: Vec<PathBuf> = std::fs::read_dir(&split_dir)
        .map_err(|e| Error::Kit(e.to_string()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Kit(e.to_string()))?
        .into_iter()
        .map(|e| e.path())
        .collect();
    pieces.sort();

    let mut entries = Vec::with_capacity(pieces.len());
    for (idx, piece) in pieces.iter().enumerate() {
        let raw_mail = std::fs::read(piece).map_err(|e| Error::Kit(e.to_string()))?;
        let first_line = raw_mail
            .split(|b| *b == b'\n')
            .next()
            .map(|l| String::from_utf8_lossy(l).trim().to_string())
            .unwrap_or_default();
        let commit = first_line
            .strip_prefix("From ")
            .and_then(|rest| rest.split_whitespace().next())
            .unwrap_or("")
            .to_string();

        let msg_path = scratch.path().join(format!("msg-{idx}"));
        let patch_path = scratch.path().join(format!("patch-{idx}"));
        let msg_arg = msg_path
            .to_str()
            .ok_or_else(|| Error::Kit("msg path is not utf-8".into()))?;
        let patch_arg = patch_path
            .to_str()
            .ok_or_else(|| Error::Kit("patch path is not utf-8".into()))?;
        let info = git_stdin(None, &["mailinfo", msg_arg, patch_arg], Some(&raw_mail))?;
        let (_, subject_bytes) = parse_mailinfo(&info)?;
        let subject = String::from_utf8_lossy(&subject_bytes).trim().to_string();
        let body_bytes = std::fs::read(&msg_path).map_err(|e| Error::Kit(e.to_string()))?;
        let mut full_msg = subject.clone();
        if !body_bytes.is_empty() {
            full_msg.push_str("\n\n");
            full_msg.push_str(&String::from_utf8_lossy(&body_bytes));
        }
        let change_id = crate::trailer::read(&full_msg)?.map(|id| id.to_string());

        let patch_bytes = std::fs::read(&patch_path).map_err(|e| Error::Kit(e.to_string()))?;
        let pid_out = git_stdin(None, &["patch-id", "--stable"], Some(&patch_bytes))?;
        let pid_str = String::from_utf8_lossy(&pid_out);
        let patch_id = pid_str
            .split_whitespace()
            .next()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| sha256_hex(&patch_bytes));

        entries.push(KitPatchEntry {
            index: idx,
            commit,
            subject,
            change_id,
            patch_id,
        });
    }
    Ok(entries)
}

/// Semantically diff two Kitline kit directories, matching commits by
/// `Kitline-Change` trailer and canonical `git patch-id --stable`.
pub fn kit_diff(kit_a: &Path, kit_b: &Path) -> Result<KitDiffReport> {
    let dir_a = abs(kit_a)?;
    let dir_b = abs(kit_b)?;
    let (man_a, _) = read_manifest(&dir_a)?;
    let (man_b, _) = read_manifest(&dir_b)?;
    let patches_a = parse_kit_patches(&dir_a)?;
    let patches_b = parse_kit_patches(&dir_b)?;

    let relation = if man_a.rev == man_b.rev && man_a.base == man_b.base {
        SeriesRelation::Identical
    } else if man_a.rev == man_b.rev {
        SeriesRelation::RebasedIdentical
    } else {
        SeriesRelation::Diverged
    };

    let mut used_a = vec![false; patches_a.len()];
    let mut items = Vec::new();

    for pb in &patches_b {
        let matched_idx = pb
            .change_id
            .as_deref()
            .and_then(|cid| {
                patches_a
                    .iter()
                    .enumerate()
                    .position(|(i, pa)| !used_a[i] && pa.change_id.as_deref() == Some(cid))
            })
            .or_else(|| {
                patches_a
                    .iter()
                    .enumerate()
                    .position(|(i, pa)| !used_a[i] && pa.patch_id == pb.patch_id)
            });

        if let Some(i) = matched_idx {
            used_a[i] = true;
            let pa = &patches_a[i];
            let status = if pa.commit == pb.commit && pa.patch_id == pb.patch_id {
                PatchStatus::Unchanged
            } else if pa.patch_id == pb.patch_id {
                PatchStatus::RebasedIdentical
            } else {
                PatchStatus::Modified
            };
            items.push(KitDiffItem {
                status,
                change_id: pb.change_id.clone().or_else(|| pa.change_id.clone()),
                commit_a: Some(pa.commit.clone()),
                commit_b: Some(pb.commit.clone()),
                patch_id_a: Some(pa.patch_id.clone()),
                patch_id_b: Some(pb.patch_id.clone()),
                subject_a: Some(pa.subject.clone()),
                subject_b: Some(pb.subject.clone()),
            });
        } else {
            items.push(KitDiffItem {
                status: PatchStatus::Added,
                change_id: pb.change_id.clone(),
                commit_a: None,
                commit_b: Some(pb.commit.clone()),
                patch_id_a: None,
                patch_id_b: Some(pb.patch_id.clone()),
                subject_a: None,
                subject_b: Some(pb.subject.clone()),
            });
        }
    }

    for (i, pa) in patches_a.iter().enumerate() {
        if !used_a[i] {
            items.push(KitDiffItem {
                status: PatchStatus::Removed,
                change_id: pa.change_id.clone(),
                commit_a: Some(pa.commit.clone()),
                commit_b: None,
                patch_id_a: Some(pa.patch_id.clone()),
                patch_id_b: None,
                subject_a: Some(pa.subject.clone()),
                subject_b: None,
            });
        }
    }

    Ok(KitDiffReport {
        relation,
        base_a: man_a.base,
        base_b: man_b.base,
        tip_a: man_a.tip,
        tip_b: man_b.tip,
        rev_a: man_a.rev,
        rev_b: man_b.rev,
        items,
    })
}

/// Emit an in-toto Statement v1 + SLSA Provenance v1 JSON document attesting
/// all five verified files in `kit_dir` together with the kit's revision
/// identity and `Kitline-Change` inventory.
pub fn kit_provenance(kit_dir: &Path, builder_id: &str) -> Result<String> {
    let dir = abs(kit_dir)?;
    let (manifest, deed_id) = read_manifest(&dir)?;
    let patches = parse_kit_patches(&dir)?;

    let mut subjects = Vec::with_capacity(FILES.len());
    for name in FILES {
        let sha = file_sha(&dir.join(name))?;
        subjects.push((name, sha));
    }

    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"_type\": \"https://in-toto.io/Statement/v1\",\n");
    out.push_str("  \"subject\": [\n");
    for (i, (name, sha)) in subjects.iter().enumerate() {
        let comma = if i + 1 < subjects.len() { "," } else { "" };
        out.push_str(&format!(
            "    {{\"name\": {}, \"digest\": {{\"sha256\": {}}}}}{comma}\n",
            json_str(name),
            json_str(sha)
        ));
    }
    out.push_str("  ],\n");
    out.push_str("  \"predicateType\": \"https://slsa.dev/provenance/v1\",\n");
    out.push_str("  \"predicate\": {\n");
    out.push_str("    \"buildDefinition\": {\n");
    out.push_str("      \"buildType\": \"https://kitline.leidarljos.dev/git-kit/v1\",\n");
    out.push_str("      \"externalParameters\": {\n");
    out.push_str(&format!(
        "        \"base\": {},\n",
        json_str(&manifest.base)
    ));
    out.push_str(&format!("        \"tip\": {},\n", json_str(&manifest.tip)));
    out.push_str(&format!("        \"rev\": {},\n", json_str(&manifest.rev)));
    out.push_str(&format!(
        "        \"deed\": {},\n",
        json_str(deed_id.as_str())
    ));
    out.push_str("        \"commits\": [\n");
    for (i, p) in patches.iter().enumerate() {
        let comma = if i + 1 < patches.len() { "," } else { "" };
        out.push_str(&format!(
            "          {{\"commit\": {}, \"change_id\": {}, \"patch_id\": {}, \"subject\": {}}}{comma}\n",
            json_str(&p.commit),
            json_opt(p.change_id.as_deref()),
            json_str(&p.patch_id),
            json_str(&p.subject)
        ));
    }
    out.push_str("        ]\n");
    out.push_str("      },\n");
    out.push_str("      \"internalParameters\": {\"manifestVersion\": 1},\n");
    out.push_str("      \"resolvedDependencies\": [\n");
    out.push_str(&format!(
        "        {{\"uri\": \"git+commit:{}\", \"digest\": {{\"gitCommit\": {}}}}}\n",
        manifest.base,
        json_str(&manifest.base)
    ));
    out.push_str("      ]\n");
    out.push_str("    },\n");
    out.push_str("    \"runDetails\": {\n");
    out.push_str(&format!(
        "      \"builder\": {{\"id\": {}}}\n",
        json_str(builder_id)
    ));
    out.push_str("    }\n");
    out.push_str("  }\n");
    out.push_str("}\n");
    Ok(out)
}

#[cfg(test)]
mod private_temp_tests {
    use super::*;

    fn sample_members() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in FILES {
            write_bytes(&dir.path().join(name), name.as_bytes()).unwrap();
        }
        write_sums(dir.path()).unwrap();
        check_sums(dir.path()).unwrap();
        dir
    }

    #[test]
    fn sums_cover_each_member_once_even_when_the_count_is_right() {
        let dir = sample_members();
        let path = dir.path().join("SHA256SUMS");
        let original = std::fs::read_to_string(&path).unwrap();
        let first = original.lines().next().unwrap();
        write_bytes(&path, format!("{first}\n").repeat(4).as_bytes()).unwrap();
        assert!(check_sums(dir.path()).is_err());
        write_bytes(&dir.path().join("other"), b"MSG.txt").unwrap();
        write_bytes(&path, original.replace("  MSG.txt", "  other").as_bytes()).unwrap();
        assert!(check_sums(dir.path()).is_err());
        write_bytes(
            &path,
            original.replace("  MSG.txt", "  ./MSG.txt").as_bytes(),
        )
        .unwrap();
        assert!(check_sums(dir.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn every_member_including_the_sum_file_must_be_a_regular_file() {
        for name in FILES {
            let dir = sample_members();
            let path = dir.path().join(name);
            let other = dir.path().join("other");
            std::fs::rename(&path, &other).unwrap();
            std::os::unix::fs::symlink(&other, &path).unwrap();
            let err = check_sums(dir.path()).unwrap_err().to_string();
            assert!(err.contains(name) && err.contains("regular file"), "{err}");
        }
    }

    fn scratch_names(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|ent| ent.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| {
                name.starts_with(".kitline-") || (name.starts_with('.') && name.contains(".tmp"))
            })
            .collect()
    }

    #[test]
    fn write_bytes_is_private_and_leaves_no_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("MSG.txt");
        write_bytes(&dest, b"one\n").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"one\n");
        write_bytes(&dest, b"two\n").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"two\n");
        let names = scratch_names(dir.path());
        assert!(names.is_empty(), "{names:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn bundle_scratch_dir_is_mode_0700_and_drops() {
        let parent = tempfile::tempdir().unwrap();
        let path = {
            let tmp = private_bundle_dir(parent.path()).unwrap();
            let path = tmp.path().to_path_buf();
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(".kitline-bundle-"), "{name}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "{name}");
            }
            path
        };
        assert!(!path.exists());
        assert!(scratch_names(parent.path()).is_empty());
    }
}
