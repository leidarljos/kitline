//! Release tags requested for the disposable report checkouts.

use super::{
    git_as_packed, git_object_output, sanitize_slug, scan_for_secrets, sh_quote, token_located,
    CmdErr, JsonValue, PinnedSibling, EXIT_USAGE,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct TagSpec {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sibling: Option<String>,
}

pub(super) struct Tag {
    name: String,
    sibling: Option<String>,
    object: String,
    commit: String,
    annotation: Option<Vec<u8>>,
}

pub(super) fn resolve(
    specs: &[TagSpec],
    repo: &Path,
    sha: &str,
    siblings: &[PinnedSibling],
) -> Result<Vec<Tag>, CmdErr> {
    let mut seen = BTreeSet::new();
    let mut tags = Vec::new();
    for spec in specs {
        let (source, tip, sibling) = match &spec.sibling {
            None => (repo, sha, None),
            Some(name) => {
                let slug = sanitize_slug(name);
                let mut matches = siblings.iter().filter(|s| sanitize_slug(&s.name) == slug);
                let Some(s) = matches.next().filter(|s| s.name == *name) else {
                    return Err(CmdErr::new(EXIT_USAGE, "tag needs its named --sibling"));
                };
                if slug.is_empty() || matches.next().is_some() {
                    return Err(CmdErr::new(EXIT_USAGE, "ambiguous tag sibling"));
                }
                (s.path.as_path(), s.sha.as_str(), Some(slug))
            }
        };
        if !seen.insert((sibling.clone(), &spec.name)) {
            return Err(CmdErr::new(
                EXIT_USAGE,
                "duplicate tag in the same checkout",
            ));
        }
        tags.push(resolve_one(source, tip, sibling, &spec.name)?);
    }
    Ok(tags)
}

fn resolve_one(repo: &Path, tip: &str, sibling: Option<String>, name: &str) -> Result<Tag, CmdErr> {
    let reference = format!("refs/tags/{name}");
    if name.starts_with('-')
        || name.starts_with("refs/")
        || name.contains('\0')
        || git_as_packed(repo, &["check-ref-format", &reference]).status != 0
    {
        return Err(CmdErr::new(EXIT_USAGE, "expected a short Git tag name"));
    }
    if let Some(hit) = scan_for_secrets(name, &[]) {
        return Err(token_located(&hit, "requested tag"));
    }

    // Resolve once. Every read below uses an object id even if the tag moves.
    let found = git_as_packed(repo, &["show-ref", "--verify", "--hash", &reference]);
    let object = found.stdout.trim();
    if found.status != 0 || !object_id(object) {
        return Err(CmdErr::new(EXIT_USAGE, format!("missing tag {name}")));
    }
    let peeled = git_as_packed(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{object}^{{commit}}"),
        ],
    );
    let commit = peeled.stdout.trim();
    if peeled.status != 0
        || !object_id(commit)
        || git_as_packed(repo, &["merge-base", "--is-ancestor", commit, tip]).status != 0
    {
        return Err(CmdErr::new(
            EXIT_USAGE,
            format!("tag {name} is outside the selected history"),
        ));
    }

    let annotation = if object == commit {
        None
    } else {
        // Keep the original bytes, including the signature. A tag of a tag
        // would require another object that the recipe did not request.
        let raw = git_object_output(repo, &["cat-file", "tag", object])
            .map_err(|e| CmdErr::new(EXIT_USAGE, format!("read tag {name}: {e}")))?;
        if !raw.status.success()
            || !raw
                .stdout
                .starts_with(format!("object {commit}\ntype commit\n").as_bytes())
        {
            return Err(CmdErr::new(
                EXIT_USAGE,
                "tag must point directly to a commit",
            ));
        }
        if let Some(hit) = scan_for_secrets(&String::from_utf8_lossy(&raw.stdout), &[]) {
            return Err(token_located(&hit, "tag annotation"));
        }
        Some(raw.stdout)
    };
    Ok(Tag {
        name: name.to_string(),
        sibling,
        object: object.to_string(),
        commit: commit.to_string(),
        annotation,
    })
}

fn object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Tag {
    fn file_name(&self) -> String {
        format!("tag-{}.txt", self.object)
    }

    pub(super) fn json(&self) -> JsonValue {
        let mut tag = BTreeMap::new();
        tag.insert("name".into(), JsonValue::Str(self.name.clone()));
        tag.insert("object".into(), JsonValue::Str(self.object.clone()));
        tag.insert("commit".into(), JsonValue::Str(self.commit.clone()));
        if let Some(name) = &self.sibling {
            tag.insert("sibling".into(), JsonValue::Str(name.clone()));
        }
        if self.annotation.is_some() {
            tag.insert("file".into(), JsonValue::Str(self.file_name()));
        }
        JsonValue::Object(tag)
    }
}

pub(super) fn write_annotations(out: &Path, tags: &[Tag]) -> Result<(), CmdErr> {
    let mut written = BTreeSet::new();
    for tag in tags {
        if let Some(raw) = &tag.annotation {
            if written.insert(&tag.object) {
                fs::File::create_new(out.join(tag.file_name()))
                    .and_then(|mut file| file.write_all(raw))
                    .map_err(|e| CmdErr::new(EXIT_USAGE, format!("write tag annotation: {e}")))?;
            }
        }
    }
    Ok(())
}

pub(super) fn emit(out: &mut String, tags: &[Tag]) {
    if tags.is_empty() {
        return;
    }
    out.push_str(
        r#"restore_tag() {
  git -C "$1" merge-base --is-ancestor "$4" HEAD || exit 2
  if [ "$3" != "$4" ]; then
    actual=$(git -C "$1" mktag < "$STAGE_DIR/tag-$3.txt") || exit 2
    if [ "$actual" != "$3" ]; then
      echo "tag object mismatch for $2" >&2
      exit 2
    fi
  fi
  git -C "$1" update-ref "refs/tags/$2" "$3" "" || exit 2
}
"#,
    );
    for tag in tags {
        let dir = match &tag.sibling {
            Some(name) => format!("sibling-{name}"),
            None => "repo".to_string(),
        };
        out.push_str(&format!(
            "restore_tag \"$WORK_DIR/{dir}\" {} {} {}\n",
            sh_quote(&tag.name),
            tag.object,
            tag.commit,
        ));
    }
}
