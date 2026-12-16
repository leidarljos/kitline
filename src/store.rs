//! One long-lived view of each repository a run reads, so that a workspace
//! of many nodes costs a handful of git processes instead of one per query:
//!
//! - objects and names through one `git cat-file --batch-command` per
//!   repository (`info` resolves a name, `contents` reads a blob or commit);
//! - the commit graph, read once with `git rev-list --parents --all`, with a
//!   generation number per commit, for ancestry and ahead/behind counts;
//! - trial merges through one `git merge-tree --stdin` per batch of pairs.
//!
//! Every answer is git's own: names resolve through git, the graph is git's
//! parent lists, merges are git's merge-ort. Whatever the store cannot answer
//! (a name outside the loaded graph, a reader that died, a batch git refused)
//! comes back as None, and the caller asks git with the one-off command.
use crate::gitutil::git_cmd;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::{LazyLock, Mutex};

pub type Merge = (bool, String, Vec<String>);

struct Reader {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

struct Graph {
    index: HashMap<String, u32>,
    parents: Vec<Vec<u32>>,
    gen: Vec<u32>,
    trees: Vec<String>,
}

#[derive(Default)]
struct Repo {
    reader: Option<Reader>,
    reader_failed: bool,
    graph: Option<Option<Graph>>,
    names: HashMap<String, Option<String>>,
    merges: HashMap<(Option<PathBuf>, String, String), Merge>,
    counts: HashMap<(String, String), (u64, u64)>,
    ranges: HashMap<String, Vec<String>>,
    tree_hits: HashMap<(String, String), bool>,
}

struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    fn new(bits: usize) -> Self {
        Self {
            words: vec![0u64; bits.div_ceil(64)],
        }
    }

    #[inline]
    fn get(&self, idx: usize) -> bool {
        (self.words[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    fn set(&mut self, idx: usize) {
        self.words[idx >> 6] |= 1u64 << (idx & 63);
    }

    /// Number of bits set in `self` and cleared in `other`.
    fn count_and_not(&self, other: &Self) -> u64 {
        self.words
            .iter()
            .zip(&other.words)
            .map(|(&a, &b)| u64::from((a & !b).count_ones()))
            .sum()
    }

    fn iter_ones(&self) -> impl Iterator<Item = usize> + '_ {
        self.words
            .iter()
            .enumerate()
            .flat_map(|(wi, &word)| BitWordIter {
                base: wi << 6,
                word,
            })
    }
}

struct BitWordIter {
    base: usize,
    word: u64,
}

impl Iterator for BitWordIter {
    type Item = usize;

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.word == 0 {
            return None;
        }
        let tz = self.word.trailing_zeros() as usize;
        self.word &= self.word - 1;
        Some(self.base + tz)
    }
}

static REPOS: LazyLock<Mutex<HashMap<PathBuf, Repo>>> = LazyLock::new(Default::default);

/// KITLINE_GIX=0 keeps every read on git processes.
static USE_GIX: LazyLock<bool> =
    LazyLock::new(|| std::env::var("KITLINE_GIX").as_deref() != Ok("0"));
/// KITLINE_GIX_CHECK=1 asks git as well for every gix answer, reports each
/// difference on stderr and keeps git's answer.
pub static GIX_CHECK: LazyLock<bool> =
    LazyLock::new(|| std::env::var("KITLINE_GIX_CHECK").as_deref() == Ok("1"));

thread_local! {
    // gix handles are not Send without gix's parallel feature; the planner
    // reads from one thread, so each thread keeps its own views.
    static VIEWS: std::cell::RefCell<HashMap<PathBuf, Option<crate::gixview::View>>> =
        std::cell::RefCell::new(HashMap::new());
}

/// Runs `f` on the gix view of `dir`, when gix is on and opens the repository.
pub fn with_view<T>(dir: &Path, f: impl FnOnce(&crate::gixview::View) -> Option<T>) -> Option<T> {
    if !*USE_GIX {
        return None;
    }
    VIEWS.with(|v| {
        let mut map = v.borrow_mut();
        let view = map
            .entry(dir.to_path_buf())
            .or_insert_with(|| crate::gixview::open(dir));
        view.as_ref().and_then(f)
    })
}

/// The gix answer, checked against git under KITLINE_GIX_CHECK, else git's.
pub fn checked<T: PartialEq + std::fmt::Debug>(
    what: &str,
    gix: Option<T>,
    git: impl FnOnce() -> T,
) -> T {
    match gix {
        Some(a) if *GIX_CHECK => {
            let b = git();
            if a != b {
                eprintln!("kitline gix check: {what}: gix {a:?} git {b:?}");
                return b;
            }
            a
        }
        Some(a) => a,
        None => git(),
    }
}

fn with_repo<T>(dir: &Path, f: impl FnOnce(&Path, &mut Repo) -> T) -> T {
    let mut map = REPOS.lock().unwrap_or_else(|e| e.into_inner());
    let repo = map.entry(dir.to_path_buf()).or_default();
    f(dir, repo)
}

fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Repo {
    fn reader(&mut self, dir: &Path) -> Option<&mut Reader> {
        if self.reader.is_none() && !self.reader_failed {
            let child = git_cmd(dir)
                .args(["cat-file", "--batch-command"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            match child {
                Ok(mut child) => match (child.stdin.take(), child.stdout.take()) {
                    (Some(stdin), Some(stdout)) => {
                        self.reader = Some(Reader {
                            _child: child,
                            stdin,
                            stdout: BufReader::new(stdout),
                        })
                    }
                    _ => self.reader_failed = true,
                },
                Err(_) => self.reader_failed = true,
            }
        }
        self.reader.as_mut()
    }

    // Outer None: the reader is gone. Inner None: git does not know the name.
    // Some((oid, type, body)): body only for "contents".
    fn ask(
        &mut self,
        dir: &Path,
        cmd: &str,
        name: &str,
    ) -> Option<Option<(String, String, Vec<u8>)>> {
        if name.is_empty() || name.contains('\n') {
            return Some(None);
        }
        let reader = self.reader(dir)?;
        let got = (|| -> Option<Option<(String, String, Vec<u8>)>> {
            writeln!(reader.stdin, "{cmd} {name}").ok()?;
            reader.stdin.flush().ok()?;
            let mut line = String::new();
            if reader.stdout.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.strip_suffix('\n').unwrap_or(&line);
            let mut it = line.splitn(3, ' ');
            let (a, b, c) = (it.next(), it.next(), it.next());
            if let (Some(oid), Some(kind), Some(size)) = (a, b, c) {
                if is_oid(oid) {
                    if let Ok(size) = size.parse::<usize>() {
                        let mut body = Vec::new();
                        if cmd == "contents" {
                            body.resize(size + 1, 0);
                            reader.stdout.read_exact(&mut body).ok()?;
                            body.pop();
                        }
                        return Some(Some((oid.to_string(), kind.to_string(), body)));
                    }
                }
            }
            if line.ends_with(" missing") || line.ends_with(" ambiguous") {
                return Some(None);
            }
            None
        })();
        if got.is_none() {
            self.reader = None;
            self.reader_failed = true;
        }
        got
    }

    fn resolve(&mut self, dir: &Path, name: &str) -> Option<Option<String>> {
        if let Some(hit) = self.names.get(name) {
            return Some(hit.clone());
        }
        let via_gix = with_view(dir, |v| v.resolve(name));
        let got = match via_gix {
            Some(oid) if !*GIX_CHECK => Some(oid),
            other => {
                let git = self.ask(dir, "info", name)?.map(|(oid, _, _)| oid);
                if let Some(a) = &other {
                    if Some(a) != git.as_ref() {
                        eprintln!("kitline gix check: resolve {name}: gix {a} git {git:?}");
                    }
                }
                git
            }
        };
        self.names.insert(name.to_string(), got.clone());
        Some(got)
    }

    fn graph(&mut self, dir: &Path) -> Option<&Graph> {
        if self.graph.is_none() {
            let rows = with_view(dir, |v| v.graph());
            let g = match rows {
                Some(rows) => {
                    let g = graph_from_rows(rows.rows);
                    if *GIX_CHECK {
                        check_graph(&g, load_graph(dir).as_ref());
                    }
                    Some(g)
                }
                None => load_graph(dir),
            };
            self.graph = Some(g);
        }
        self.graph.as_ref().and_then(|g| g.as_ref())
    }

    // Graph index of a name, or None when the name is not a commit the
    // loaded graph holds.
    fn node(&mut self, dir: &Path, name: &str) -> Option<u32> {
        let oid = if is_oid(name) {
            name.to_string()
        } else {
            self.resolve(dir, name)??
        };
        self.graph(dir)?.index.get(&oid).copied()
    }
}

fn load_graph(dir: &Path) -> Option<Graph> {
    let child = git_cmd(dir)
        .args(["rev-list", "--parents", "--all", "--format=%T"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let out = kitline_core::wait_output_with_timeout(
        child,
        None,
        kitline_core::git_timeout(),
        "rev-list",
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut index: HashMap<String, u32> = HashMap::new();
    let mut parents: Vec<Vec<u32>> = Vec::new();
    let id = |s: &str, index: &mut HashMap<String, u32>, parents: &mut Vec<Vec<u32>>| -> u32 {
        if let Some(&i) = index.get(s) {
            return i;
        }
        let i = parents.len() as u32;
        index.insert(s.to_string(), i);
        parents.push(Vec::new());
        i
    };
    // "commit <oid> <parent>..." then the tree on its own line
    let mut trees: Vec<String> = Vec::new();
    let mut last: Option<u32> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("commit ") {
            let mut it = rest.split_whitespace();
            let Some(c) = it.next() else { continue };
            let ci = id(c, &mut index, &mut parents);
            let ps: Vec<u32> = it.map(|p| id(p, &mut index, &mut parents)).collect();
            parents[ci as usize] = ps;
            last = Some(ci);
        } else if let Some(ci) = last.take() {
            if trees.len() < parents.len() {
                trees.resize(parents.len(), String::new());
            }
            trees[ci as usize] = line.trim().to_string();
        }
    }
    trees.resize(parents.len(), String::new());
    let gen = generations(&parents);
    Some(Graph {
        index,
        parents,
        gen,
        trees,
    })
}

fn ancestors(g: &Graph, from: u32) -> BitSet {
    let mut seen = BitSet::new(g.parents.len());
    let mut stack = vec![from];
    seen.set(from as usize);
    while let Some(c) = stack.pop() {
        for &p in &g.parents[c as usize] {
            if !seen.get(p as usize) {
                seen.set(p as usize);
                stack.push(p);
            }
        }
    }
    seen
}

fn shares_ancestor(g: &Graph, anc_a: &BitSet, b: u32) -> bool {
    if anc_a.get(b as usize) {
        return true;
    }
    let mut seen = BitSet::new(g.parents.len());
    let mut stack = vec![b];
    seen.set(b as usize);
    while let Some(c) = stack.pop() {
        for &p in &g.parents[c as usize] {
            if anc_a.get(p as usize) {
                return true;
            }
            if !seen.get(p as usize) {
                seen.set(p as usize);
                stack.push(p);
            }
        }
    }
    false
}

/// The full object name of `name`, as `git rev-parse --verify` gives it.
pub fn rev(dir: &Path, name: &str) -> Option<Option<String>> {
    // rev-parse --verify accepts a full object name without looking it up
    if is_oid(name) {
        return Some(Some(name.to_ascii_lowercase()));
    }
    with_repo(dir, |d, r| r.resolve(d, name))
}

/// Type and bytes of the object `name` (a blob as `rev:path`, a commit).
pub fn contents(dir: &Path, name: &str) -> Option<Option<(String, Vec<u8>)>> {
    let gix = with_view(dir, |v| v.contents(name));
    if let Some(got) = &gix {
        if !*GIX_CHECK {
            return Some(Some(got.clone()));
        }
    }
    let git = with_repo(dir, |d, r| {
        Some(
            r.ask(d, "contents", name)?
                .map(|(_, kind, body)| (kind, body)),
        )
    });
    if let (Some(a), Some(b)) = (&gix, &git) {
        if Some(a) != b.as_ref() {
            eprintln!("kitline gix check: contents {name} differ");
        }
    }
    git
}

/// Whether `older` is an ancestor of `newer` or the same commit, as
/// `git merge-base --is-ancestor` answers.
pub fn is_ancestor(dir: &Path, older: &str, newer: &str) -> Option<bool> {
    with_repo(dir, |d, r| {
        let a = r.node(d, older)?;
        let b = r.node(d, newer)?;
        let g = r.graph(d)?;
        if a == b {
            return Some(true);
        }
        let ga = g.gen[a as usize];
        if ga >= g.gen[b as usize] {
            return Some(false);
        }
        let mut seen = BitSet::new(g.parents.len());
        let mut stack = vec![b];
        seen.set(b as usize);
        while let Some(c) = stack.pop() {
            for &p in &g.parents[c as usize] {
                if p == a {
                    return Some(true);
                }
                if !seen.get(p as usize) && g.gen[p as usize] > ga {
                    seen.set(p as usize);
                    stack.push(p);
                }
            }
        }
        Some(false)
    })
}

/// Commits on `head` not on `target` and on `target` not on `head`, as
/// `git rev-list --left-right --count target...head` gives them (ahead, behind).
pub fn ahead_behind(dir: &Path, target: &str, head: &str) -> Option<(u64, u64)> {
    with_repo(dir, |d, r| {
        let key = (target.to_string(), head.to_string());
        if let Some(&hit) = r.counts.get(&key) {
            return Some(hit);
        }
        let t = r.node(d, target)?;
        let h = r.node(d, head)?;
        let g = r.graph(d)?;
        let (at, ah) = (ancestors(g, t), ancestors(g, h));
        let ahead = ah.count_and_not(&at);
        let behind = at.count_and_not(&ah);
        r.counts.insert(key, (ahead, behind));
        Some((ahead, behind))
    })
}

/// A merge the store already holds for a specific scratch object directory (or main objects).
pub fn merge_in(
    dir: &Path,
    scratch_objects: Option<&Path>,
    left: &str,
    right: &str,
) -> Option<Merge> {
    let scratch = scratch_objects.map(Path::to_path_buf);
    with_repo(dir, |_, r| {
        r.merges
            .get(&(scratch, left.to_string(), right.to_string()))
            .cloned()
    })
}

pub fn keep_merge_in(
    dir: &Path,
    scratch_objects: Option<&Path>,
    left: &str,
    right: &str,
    m: &Merge,
) {
    let scratch = scratch_objects.map(Path::to_path_buf);
    with_repo(dir, |_, r| {
        r.merges
            .insert((scratch, left.to_string(), right.to_string()), m.clone());
    })
}

/// Drop cached merges associated with a temporary scratch object directory.
pub fn drop_scratch_merges(dir: &Path, scratch_objects: &Path) {
    with_repo(dir, |_, r| {
        r.merges
            .retain(|(s, _, _), _| s.as_deref() != Some(scratch_objects));
    })
}

/// Runs every pair not yet held through one `git merge-tree --stdin`. If git
/// refuses the batch, nothing is kept and each pair runs on its own later.
pub fn prefetch_merges(dir: &Path, pairs: &[(String, String)]) {
    prefetch_merges_in(dir, None, pairs);
}

/// Runs every pair not yet held through one `git merge-tree --stdin`, writing
/// merge trees into `scratch_objects` when provided so the source repo is untouched.
pub fn prefetch_merges_in(dir: &Path, scratch_objects: Option<&Path>, pairs: &[(String, String)]) {
    let scratch = scratch_objects.map(Path::to_path_buf);
    let mut todo: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    with_repo(dir, |d, r| {
        let _ = r.graph(d);
        let graph = r.graph.as_ref().and_then(|g| g.as_ref());
        let mut anc_cache: HashMap<u32, BitSet> = HashMap::new();
        for (a, b) in pairs {
            if a.is_empty()
                || b.is_empty()
                || a.contains(char::is_whitespace)
                || b.contains(char::is_whitespace)
            {
                continue;
            }
            if let Some(g) = graph {
                if let (Some(&na), Some(&nb)) = (g.index.get(a), g.index.get(b)) {
                    let anc_a = anc_cache.entry(na).or_insert_with(|| ancestors(g, na));
                    if !shares_ancestor(g, anc_a, nb) {
                        continue;
                    }
                }
            }
            let cache_key = (scratch.clone(), a.clone(), b.clone());
            if r.merges.contains_key(&cache_key) {
                continue;
            }
            let pair = (a.clone(), b.clone());
            if seen.insert(pair.clone()) {
                todo.push(pair);
            }
        }
    });
    if todo.is_empty() {
        return;
    }
    let mut cmd = git_cmd(dir);
    if let Some(objects) = scratch_objects {
        cmd.env("GIT_OBJECT_DIRECTORY", objects);
    }
    let child = cmd
        .args(["merge-tree", "--stdin", "--name-only", "--no-messages"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(child) = child else { return };
    let input: String = todo.iter().map(|(a, b)| format!("{a} {b}\n")).collect();
    let Ok(out) = kitline_core::wait_output_with_timeout(
        child,
        Some(input.as_bytes()),
        kitline_core::git_timeout(),
        "merge-tree --stdin",
    ) else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let Some(got) = parse_merge_batch(&out.stdout, todo.len()) else {
        return;
    };
    with_repo(dir, |_, r| {
        for ((a, b), m) in todo.into_iter().zip(got) {
            r.merges.insert((scratch.clone(), a, b), m);
        }
    });
}

fn parse_merge_batch(stdout: &[u8], expected: usize) -> Option<Vec<Merge>> {
    // Per merge: status NUL tree NUL (conflicted path NUL)* NUL.
    let text = String::from_utf8_lossy(stdout);
    let mut fields = text.split('\0');
    let mut got: Vec<Merge> = Vec::with_capacity(expected);
    for _ in 0..expected {
        let (Some(status), Some(tree)) = (fields.next(), fields.next()) else {
            return None;
        };
        let clean = match status {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let mut files = Vec::new();
        loop {
            match fields.next() {
                Some("") => break,
                Some(f) => files.push(f.to_string()),
                None => return None,
            }
        }
        got.push((
            clean,
            tree.trim().to_string(),
            if clean { Vec::new() } else { files },
        ));
    }
    Some(got)
}

/// `git rev-list RANGE` once per range and run; the planner reads each
/// node's commits more than once.
pub fn rev_list(dir: &Path, range: &str, run: impl FnOnce() -> Vec<String>) -> Vec<String> {
    if let Some(hit) = with_repo(dir, |_, r| r.ranges.get(range).cloned()) {
        return hit;
    }
    let got = run();
    with_repo(dir, |_, r| {
        r.ranges.insert(range.to_string(), got.clone());
    });
    got
}

/// Whether some commit reachable from `target` (itself included) has the
/// tree `tree`, as a search of `git rev-list --format=%T target` answers.
pub fn tree_on(dir: &Path, target: &str, tree: &str) -> Option<bool> {
    with_repo(dir, |d, r| {
        let key = (target.to_string(), tree.to_string());
        if let Some(&hit) = r.tree_hits.get(&key) {
            return Some(hit);
        }
        let t = r.node(d, target)?;
        let g = r.graph(d)?;
        let seen = ancestors(g, t);
        let mut hit = false;
        for idx in seen.iter_ones() {
            let tr = &g.trees[idx];
            if tr.is_empty() {
                return None; // a commit without its tree: ask git
            }
            if tr == tree {
                hit = true;
            }
        }
        r.tree_hits.insert(key, hit);
        Some(hit)
    })
}

/// Runs the range lists not yet held on up to eight threads, each through
/// `run`, and keeps the answers for rev_list.
pub fn prefetch_ranges(dir: &Path, ranges: &[String], run: impl Fn(&str) -> Vec<String> + Sync) {
    let todo: Vec<String> = with_repo(dir, |_, r| {
        let mut v: Vec<String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for x in ranges {
            if !r.ranges.contains_key(x) && seen.insert(x.as_str()) {
                v.push(x.clone());
            }
        }
        v
    });
    if todo.is_empty() {
        return;
    }
    let chunk = todo.len().div_ceil(8);
    let got: Vec<(String, Vec<String>)> = std::thread::scope(|sc| {
        let handles: Vec<_> = todo
            .chunks(chunk)
            .map(|part| {
                let run = &run;
                sc.spawn(move || part.iter().map(|x| (x.clone(), run(x))).collect::<Vec<_>>())
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_default())
            .collect()
    });
    with_repo(dir, |_, r| {
        for (k, v) in got {
            r.ranges.insert(k, v);
        }
    });
}

fn generations(parents: &[Vec<u32>]) -> Vec<u32> {
    // Generation numbers: 1 at a root, else one more than the largest parent.
    // An ancestor always has a smaller number, which bounds every walk.
    let n = parents.len();
    let mut gen = vec![0u32; n];
    let mut stack: Vec<(u32, bool)> = Vec::new();
    for start in 0..n as u32 {
        if gen[start as usize] != 0 {
            continue;
        }
        stack.push((start, false));
        while let Some((c, expanded)) = stack.pop() {
            if gen[c as usize] != 0 {
                continue;
            }
            if expanded {
                let g = parents[c as usize]
                    .iter()
                    .map(|&p| gen[p as usize])
                    .max()
                    .unwrap_or(0);
                gen[c as usize] = g + 1;
            } else {
                stack.push((c, true));
                for &p in &parents[c as usize] {
                    if gen[p as usize] == 0 {
                        stack.push((p, false));
                    }
                }
            }
        }
    }
    gen
}

fn graph_from_rows(rows: Vec<(String, Vec<String>, String)>) -> Graph {
    let mut index: HashMap<String, u32> = HashMap::new();
    let mut parents: Vec<Vec<u32>> = Vec::new();
    let id = |s: &str, index: &mut HashMap<String, u32>, parents: &mut Vec<Vec<u32>>| -> u32 {
        if let Some(&i) = index.get(s) {
            return i;
        }
        let i = parents.len() as u32;
        index.insert(s.to_string(), i);
        parents.push(Vec::new());
        i
    };
    let mut tree_of: Vec<(u32, String)> = Vec::new();
    for (c, ps, t) in rows {
        let ci = id(&c, &mut index, &mut parents);
        let pi: Vec<u32> = ps.iter().map(|p| id(p, &mut index, &mut parents)).collect();
        parents[ci as usize] = pi;
        tree_of.push((ci, t));
    }
    let mut trees = vec![String::new(); parents.len()];
    for (ci, t) in tree_of {
        trees[ci as usize] = t;
    }
    let gen = generations(&parents);
    Graph {
        index,
        parents,
        gen,
        trees,
    }
}

type Row = (String, Vec<String>, String);

fn rows_of(g: &Graph) -> Vec<Row> {
    let mut names = vec![String::new(); g.parents.len()];
    for (k, &v) in &g.index {
        names[v as usize] = k.clone();
    }
    let mut out: Vec<Row> = (0..g.parents.len())
        .map(|i| {
            let ps = g.parents[i]
                .iter()
                .map(|&p| names[p as usize].clone())
                .collect();
            (names[i].clone(), ps, g.trees[i].clone())
        })
        .collect();
    out.sort();
    out
}

fn check_graph(g: &Graph, git: Option<&Graph>) {
    let Some(git) = git else {
        eprintln!("kitline gix check: graph: git could not list it");
        return;
    };
    let (a, b) = (rows_of(g), rows_of(git));
    if a != b {
        let only_gix: Vec<&Row> = a.iter().filter(|r| !b.contains(r)).take(3).collect();
        let only_git: Vec<&Row> = b.iter().filter(|r| !a.contains(r)).take(3).collect();
        eprintln!(
            "kitline gix check: graph rows only in gix {only_gix:?} only in git {only_git:?}"
        );
        eprintln!(
            "kitline gix check: graph: gix {} commits, git {}, rows differ",
            a.len(),
            b.len()
        );
    }
}

#[cfg(test)]
mod bitset_tests {
    use super::{parse_merge_batch, BitSet};

    #[test]
    fn bitset_handles_word_boundaries_and_and_not() {
        let mut a = BitSet::new(130);
        let mut b = BitSet::new(130);
        for idx in [0, 1, 63, 64, 65, 127, 129] {
            a.set(idx);
        }
        for idx in [1, 64, 129] {
            b.set(idx);
        }
        assert!(a.get(0));
        assert!(!a.get(2));
        assert!(a.get(64));
        assert_eq!(a.count_and_not(&b), 4);
        assert_eq!(b.count_and_not(&a), 0);
        assert_eq!(
            a.iter_ones().collect::<Vec<_>>(),
            vec![0, 1, 63, 64, 65, 127, 129]
        );
        let empty = BitSet::new(0);
        assert_eq!(empty.iter_ones().count(), 0);
        assert_eq!(empty.count_and_not(&empty), 0);
    }

    #[test]
    fn parse_merge_batch_preserves_clean_and_leading_space_conflicts() {
        let raw = b"1\0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0\0\
0\0bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\0 foo.txt\0my file.txt\0\0";
        let got = parse_merge_batch(raw, 2).expect("batch");
        assert_eq!(got.len(), 2);
        assert_eq!(
            got[0],
            (
                true,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                Vec::new()
            )
        );
        assert_eq!(
            got[1],
            (
                false,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
                vec![" foo.txt".to_string(), "my file.txt".to_string()]
            )
        );
        assert!(parse_merge_batch(raw, 3).is_none());
    }
}
