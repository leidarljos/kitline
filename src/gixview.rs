//! In-process reads of a repository through gitoxide, for the queries that
//! need no merge: names, objects, the commit graph with trees, range lists,
//! file listings and ref lookups. A repository opens with isolated options
//! (no global or system config, no environment overrides), as kitline's git
//! processes run. Every function returns None when gix cannot answer; the
//! store then asks git, so a gix gap costs a process, never an answer.
use gix::bstr::ByteSlice;
use std::path::Path;

pub struct View {
    repo: gix::Repository,
}

pub fn open(dir: &Path) -> Option<View> {
    let repo = gix::open_opts(dir, gix::open::Options::isolated()).ok()?;
    Some(View { repo })
}

pub struct GraphRows {
    /// (commit, parents, tree) for every commit reachable from a ref or HEAD
    pub rows: Vec<(String, Vec<String>, String)>,
}

impl View {
    fn local(&self) -> &gix::Repository {
        &self.repo
    }

    /// The object name `name` resolves to, as `git rev-parse --verify` gives it.
    pub fn resolve(&self, name: &str) -> Option<String> {
        let repo = self.local();
        let id = repo.rev_parse_single(name).ok()?;
        Some(id.detach().to_string())
    }

    /// Type and bytes of the object `name` names.
    pub fn contents(&self, name: &str) -> Option<(String, Vec<u8>)> {
        let repo = self.local();
        let id = repo.rev_parse_single(name).ok()?;
        let obj = id.object().ok()?;
        Some((obj.kind.to_string(), obj.data.clone()))
    }

    fn tips(repo: &gix::Repository) -> Option<Vec<gix::ObjectId>> {
        let mut tips = Vec::new();
        let platform = repo.references().ok()?;
        for r in platform.all().ok()? {
            let mut r = r.ok()?;
            // --all is refs/ and HEAD; pseudo-refs such as FETCH_HEAD stay out
            if !r.name().as_bstr().starts_with(b"refs/") {
                continue;
            }
            if let Ok(id) = r.peel_to_id() {
                if let Ok(obj) = id.object() {
                    if let Ok(c) = obj.peel_to_commit() {
                        tips.push(c.id);
                    }
                }
            }
        }
        if let Ok(head) = repo.head_id() {
            tips.push(head.detach());
        }
        tips.sort();
        tips.dedup();
        Some(tips)
    }

    /// Every commit reachable from a ref or HEAD with its parents and tree,
    /// the set `git rev-list --parents --all --format=%T` lists.
    pub fn graph(&self) -> Option<GraphRows> {
        let repo = self.local();
        let tips = Self::tips(repo)?;
        let mut rows = Vec::new();
        if tips.is_empty() {
            return Some(GraphRows { rows });
        }
        // A shallow boundary commit has no parents for git; its recorded
        // parents are not in the repository.
        let shallow: std::collections::HashSet<gix::ObjectId> = match repo.shallow_commits().ok()? {
            Some(list) => list.iter().copied().collect(),
            None => Default::default(),
        };
        // A walk does not revisit a commit it first met as a shallow
        // commit's parent, even when a ref reaches it in full; such commits
        // are walked again from where they were left, until none is left.
        let mut seen: std::collections::HashSet<gix::ObjectId> = Default::default();
        let mut start = tips;
        while !start.is_empty() {
            let mut referenced: Vec<gix::ObjectId> = Vec::new();
            for info in repo.rev_walk(start).all().ok()? {
                let info = info.ok()?;
                if !seen.insert(info.id) {
                    continue;
                }
                let commit = info.object().ok()?;
                let tree = commit.tree_id().ok()?.detach().to_string();
                let parents: Vec<gix::ObjectId> = if shallow.contains(&info.id) {
                    Vec::new()
                } else {
                    info.parent_ids().map(|p| p.detach()).collect()
                };
                referenced.extend(parents.iter().copied());
                let parents = parents.iter().map(|p| p.to_string()).collect();
                rows.push((info.id.to_string(), parents, tree));
            }
            referenced.sort();
            referenced.dedup();
            start = referenced
                .into_iter()
                .filter(|id| !seen.contains(id) && repo.find_object(*id).is_ok())
                .collect();
        }
        Some(GraphRows { rows })
    }

    /// Commits reachable from `tip` and not from `base`, newest commit first.
    pub fn range(&self, base: &str, tip: &str) -> Option<Vec<String>> {
        use gix::revision::walk::Sorting;
        use gix::traverse::commit::simple::CommitTimeOrder;
        let repo = self.local();
        let t = repo
            .rev_parse_single(tip)
            .ok()?
            .object()
            .ok()?
            .peel_to_commit()
            .ok()?
            .id;
        let mut walk = repo
            .rev_walk([t])
            .sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst));
        if !base.is_empty() {
            let b = repo
                .rev_parse_single(base)
                .ok()?
                .object()
                .ok()?
                .peel_to_commit()
                .ok()?
                .id;
            walk = walk.with_hidden([b]);
        }
        let mut out = Vec::new();
        for info in walk.all().ok()? {
            out.push(info.ok()?.id.to_string());
        }
        Some(out)
    }

    /// Paths of every entry under the tree of `rev`, depth first in tree
    /// order, as `git ls-tree -r --name-only` prints them.
    pub fn list_files(&self, rev: &str) -> Option<Vec<String>> {
        let repo = self.local();
        let tree = repo
            .rev_parse_single(rev)
            .ok()?
            .object()
            .ok()?
            .peel_to_tree()
            .ok()?;
        let mut out = Vec::new();
        walk_tree(repo, tree, "", &mut out)?;
        Some(out)
    }

    pub fn has_ref(&self, full: &str) -> Option<bool> {
        let repo = self.local();
        match repo.try_find_reference(full) {
            Ok(r) => Some(r.is_some()),
            Err(_) => None,
        }
    }
}

fn walk_tree(
    repo: &gix::Repository,
    tree: gix::Tree<'_>,
    prefix: &str,
    out: &mut Vec<String>,
) -> Option<()> {
    let decoded = tree.decode().ok()?;
    for entry in &decoded.entries {
        let name = entry.filename.to_str().ok()?;
        // git quotes these (core.quotePath); let git print them
        if name
            .bytes()
            .any(|b| !(0x20..0x7f).contains(&b) || b == b'"' || b == b'\\')
        {
            return None;
        }
        let path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if entry.mode.is_tree() {
            let sub = repo.find_object(entry.oid).ok()?.try_into_tree().ok()?;
            walk_tree(repo, sub, &path, out)?;
        } else {
            out.push(path);
        }
    }
    Some(())
}
