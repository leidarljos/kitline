use crate::gitutil;
use std::ops::Range;
use std::path::Path;
use toml::de::{DeString, DeTable, DeValue};
use toml::Spanned;

#[derive(Clone, Debug, Default)]
pub struct Pin {
    pub file: String,
    pub line: usize,
    pub family: String,
    pub dep: String,
    /// The crate name that cargo knows, where the manifest gives it another key.
    pub package: String,
    pub spec: String,
    pub sha: String,
    pub version: String,
    pub url: String,
    pub depth: String,
    pub diff_files: Vec<String>,
    pub section: String,
    pub root: bool,
    pub raw_hash: String,
    pub path_dep: bool,
    /// Bytes of the `branch = "NAME"` entry of a Cargo branch pin. A Cargo pin of
    /// the default branch has none.
    pub span: Option<Range<usize>>,
}

pub fn scan_rev(dir: &Path, rev: &str, metadata_rev: &[String]) -> Vec<Pin> {
    let mut out = Vec::new();
    let targets: Vec<String> = gitutil::list_files(dir, rev)
        .into_iter()
        .filter(|file| {
            if file == ".cargo/config.toml" || file.ends_with("/.cargo/config.toml") {
                return false;
            }
            file == "build.zig.zon"
                || file.ends_with("/build.zig.zon")
                || file == "Cargo.toml"
                || file.ends_with("/Cargo.toml")
                || file.ends_with(".wrap")
                || file.ends_with(".pin")
                || third_party_pin(file)
        })
        .collect();
    if targets.is_empty() {
        return out;
    }
    let texts = gitutil::show_texts(dir, rev, &targets);
    for (file, text) in targets.into_iter().zip(texts) {
        let Some(text) = text else {
            continue;
        };
        let zon = file == "build.zig.zon" || file.ends_with("/build.zig.zon");
        let cargo = file == "Cargo.toml" || file.ends_with("/Cargo.toml");
        if zon {
            scan_zon(&text, &file, &mut out);
        } else if cargo {
            let root = file == "Cargo.toml";
            scan_cargo(&text, &file, root, metadata_rev, &mut out);
        } else if file.ends_with(".wrap") {
            scan_wrap(&text, &file, &mut out);
        } else if file.ends_with(".pin") {
            scan_pin_file(&text, &file, &mut out);
        } else {
            scan_third_party(&text, &file, &mut out);
        }
    }
    out
}

fn scan_zon(text: &str, file: &str, out: &mut Vec<Pin>) {
    let mut dep = String::new();
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix('.') {
            if rest.contains('=') && (rest.contains(".{") || rest.contains("= .{")) {
                let name = rest.split('=').next().unwrap_or("").trim();
                if !name.is_empty()
                    && name != "dependencies"
                    && name != "url"
                    && name != "hash"
                    && name != "version"
                    && name != "name"
                    && name != "paths"
                {
                    dep = name.to_string();
                }
            }
        }
        if t.contains(".url") {
            if let Some(url) = quoted(t) {
                let (spec, sha, version) = classify_zig(&url);
                out.push(Pin {
                    file: file.to_string(),
                    line: idx + 1,
                    family: "zig".into(),
                    dep: dep.clone(),
                    spec,
                    sha,
                    version,
                    url,
                    depth: String::new(),
                    diff_files: Vec::new(),
                    section: "dependencies".into(),
                    root: true,
                    raw_hash: String::new(),
                    path_dep: false,
                    span: None,
                    package: String::new(),
                });
            }
        }
        if t.contains(".hash") {
            if let Some(hash) = quoted(t) {
                if let Some(pin) = out.last_mut() {
                    if pin.file == file && pin.raw_hash.is_empty() {
                        pin.raw_hash = hash;
                    }
                }
            }
        }
    }
}

fn classify_zig(url: &str) -> (String, String, String) {
    let (base, frag) = url
        .split_once('#')
        .map(|(a, b)| (a, b.to_string()))
        .unwrap_or((url, String::new()));
    let reff = base
        .split_once("?ref=")
        .map(|(_, r)| r.to_string())
        .unwrap_or_default();
    if reff == "main" || reff == "develop" {
        return (format!("branch {reff}"), frag, String::new());
    }
    if !reff.is_empty() {
        return (format!("tag {reff}"), frag, reff);
    }
    if !frag.is_empty() {
        return (format!("commit {frag}"), frag, String::new());
    }
    ("commit".into(), String::new(), String::new())
}

/// The pins of one manifest, without the metadata keys a workspace lists.
pub fn cargo_pins(text: &str, file: &str) -> Vec<Pin> {
    let mut out = Vec::new();
    scan_cargo(text, file, file == "Cargo.toml", &[], &mut out);
    out
}

/// Whether this manifest is the workspace root of the package at `member`, a path
/// from its directory. The root is its own member, with an empty path.
pub fn workspace_root_of(text: &str, member: &str) -> bool {
    let Ok(doc) = DeTable::parse(text) else {
        return false;
    };
    let Some(workspace) = subtable(doc.get_ref(), "workspace") else {
        return false;
    };
    let lists = |key: &str| {
        let paths = workspace.get(key).and_then(|v| v.get_ref().as_array());
        paths.into_iter().flatten().any(|path| {
            let path = path.get_ref().as_str().unwrap_or_default();
            Path::new(member).starts_with(path.trim_start_matches("./"))
        })
    };
    member.is_empty() || !lists("exclude") || lists("members")
}

fn scan_cargo(text: &str, file: &str, root: bool, metadata_rev: &[String], out: &mut Vec<Pin>) {
    let Ok(doc) = DeTable::parse(text) else {
        return;
    };
    let value = doc.get_ref();
    if !metadata_rev.is_empty() {
        scan_metadata(value, text, file, root, metadata_rev, out);
    }
    let mut sections = Vec::new();
    for key in DEPENDENCIES {
        sections.push((key.to_string(), subtable(value, key)));
    }
    if let Some(workspace) = subtable(value, "workspace") {
        let key = "dependencies";
        sections.push((format!("workspace.{key}"), subtable(workspace, key)));
    }
    for (cfg, body) in subtable(value, "target").into_iter().flatten() {
        for key in DEPENDENCIES {
            let deps = body.get_ref().as_table().and_then(|t| subtable(t, key));
            sections.push((format!("target.{}.{key}", cfg.get_ref()), deps));
        }
    }
    for (reg, body) in subtable(value, "patch").into_iter().flatten() {
        sections.push((
            format!("patch.{}", reg.get_ref()),
            body.get_ref().as_table(),
        ));
    }
    for (section, deps) in sections {
        for (name, dep) in deps.into_iter().flatten() {
            push_dep(text, file, root, &section, name, dep, out);
        }
    }
}

/// The spec of a git dependency without `rev`, `branch`, or `tag`. Only a clone of
/// the repository says which branch that is.
pub const DEFAULT_BRANCH: &str = "branch HEAD";

const DEPENDENCIES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

fn subtable<'a, 'b>(table: &'a DeTable<'b>, key: &str) -> Option<&'a DeTable<'b>> {
    table.get(key)?.get_ref().as_table()
}

/// The text of `key` and where the value stands, unless it is absent or empty.
fn field<'a>(table: &'a DeTable<'_>, key: &str) -> Option<(&'a str, Range<usize>)> {
    let value = table.get(key)?;
    let text = value.get_ref().as_str().filter(|t| !t.is_empty())?;
    Some((text, value.span()))
}

/// A pin is on the line of the value that fixes it, which in a
/// `[dependencies.NAME]` table is not the line that names the crate.
fn push_dep(
    text: &str,
    file: &str,
    root: bool,
    section: &str,
    name: &Spanned<DeString<'_>>,
    dep: &Spanned<DeValue<'_>>,
    out: &mut Vec<Pin>,
) {
    let mut pin = Pin {
        file: file.to_string(),
        family: "cargo".into(),
        dep: name.get_ref().to_string(),
        package: name.get_ref().to_string(),
        section: section.to_string(),
        root,
        ..Pin::default()
    };
    if let Some((package, _)) = dep.get_ref().as_table().and_then(|t| field(t, "package")) {
        pin.package = package.to_string();
    }
    let version = match dep.get_ref() {
        DeValue::String(v) => Some((v.as_ref(), dep.span())),
        DeValue::Table(table) => {
            let version = field(table, "version");
            pin.version = version.as_ref().map_or("", |v| v.0).to_string();
            if let Some((git, at)) = field(table, "git") {
                if let Some((rev, at)) = field(table, "rev") {
                    pin.line = line_at(text, at.start);
                    pin.spec = format!("commit {rev}");
                    pin.sha = rev.to_string();
                    pin.url = git.to_string();
                    out.push(pin);
                    return;
                }
                if let Some((branch, at)) = field(table, "branch") {
                    let key = table.get_key_value("branch").map(|(k, _)| k.span());
                    pin.line = line_at(text, at.start);
                    pin.spec = format!("branch {branch}");
                    pin.url = git.to_string();
                    pin.span = key.map(|k| k.start..at.end);
                    out.push(pin);
                    return;
                }
                if let Some((tag, at)) = field(table, "tag") {
                    pin.line = line_at(text, at.start);
                    pin.spec = format!("tag {tag}");
                    pin.url = git.to_string();
                    out.push(pin);
                    return;
                }
                pin.line = line_at(text, at.start);
                pin.spec = DEFAULT_BRANCH.into();
                pin.url = git.to_string();
                out.push(pin);
                return;
            } else if let Some(path) = table.get("path") {
                pin.line = line_at(text, path.span().start);
                pin.spec = "path".into();
                pin.path_dep = true;
                out.push(pin);
                return;
            }
            version
        }
        _ => return,
    };
    if let Some((version, at)) = version.filter(|(v, _)| !v.is_empty() && exact_version(v)) {
        pin.line = line_at(text, at.start);
        pin.family = "registry".into();
        pin.spec = format!("version {version}");
        pin.version = version.to_string();
        out.push(pin);
    }
}

fn scan_metadata(
    table: &DeTable<'_>,
    text: &str,
    file: &str,
    root: bool,
    keys: &[String],
    out: &mut Vec<Pin>,
) {
    for (key, child) in table {
        let key = key.get_ref().as_ref();
        if keys.iter().any(|k| k == key) {
            if let Some(raw) = child.get_ref().as_str() {
                let sha = raw.trim();
                let hex = sha.chars().all(|c| c.is_ascii_hexdigit());
                if hex && (sha.len() == 8 || sha.len() == 40) {
                    let url = key
                        .strip_suffix("-rev")
                        .and_then(|p| field(table, &format!("{p}-git")))
                        .map_or("", |v| v.0)
                        .to_string();
                    out.push(Pin {
                        file: file.to_string(),
                        line: line_at(text, child.span().start),
                        family: "cargo".into(),
                        dep: key.strip_suffix("-rev").unwrap_or(key).to_string(),
                        spec: format!("commit {sha}"),
                        sha: sha.to_string(),
                        url,
                        section: "metadata".into(),
                        root,
                        ..Pin::default()
                    });
                }
            }
        }
        if let Some(inner) = child.get_ref().as_table() {
            scan_metadata(inner, text, file, root, keys, out);
        }
    }
}

fn exact_version(v: &str) -> bool {
    let t = v.trim();
    if t.starts_with('^')
        || t.starts_with('~')
        || t.starts_with('>')
        || t.starts_with('<')
        || t.starts_with('*')
    {
        return false;
    }
    true
}

fn scan_wrap(text: &str, file: &str, out: &mut Vec<Pin>) {
    let mut section = String::new();
    let mut url = String::new();
    let mut revision = String::new();
    let mut depth = String::new();
    let mut source_url = String::new();
    let mut source_hash = String::new();
    let mut diff_files = Vec::new();
    let mut line_url = 1usize;
    let flush = |out: &mut Vec<Pin>,
                 section: &str,
                 url: &str,
                 revision: &str,
                 depth: &str,
                 source_url: &str,
                 source_hash: &str,
                 diff_files: &[String],
                 line_url: usize,
                 file: &str| {
        if section == "wrap-git" && !url.is_empty() {
            let spec = if revision.is_empty() {
                "wrap-git".to_string()
            } else if looks_like_sha(revision) {
                format!("commit {revision}")
            } else {
                format!("tag {revision}")
            };
            out.push(Pin {
                file: file.to_string(),
                line: line_url,
                family: "meson".into(),
                dep: wrap_name(file),
                spec,
                sha: if looks_like_sha(revision) {
                    revision.to_string()
                } else {
                    String::new()
                },
                version: if looks_like_sha(revision) {
                    String::new()
                } else {
                    revision.to_string()
                },
                url: url.to_string(),
                depth: depth.to_string(),
                diff_files: diff_files.to_vec(),
                section: "wrap-git".into(),
                root: true,
                raw_hash: String::new(),
                path_dep: false,
                span: None,
                package: String::new(),
            });
        }
        if section == "wrap-file" && !source_url.is_empty() {
            out.push(Pin {
                file: file.to_string(),
                line: line_url,
                family: "meson".into(),
                dep: wrap_name(file),
                spec: "wrap-file".into(),
                sha: String::new(),
                version: String::new(),
                url: source_url.to_string(),
                depth: String::new(),
                diff_files: diff_files.to_vec(),
                section: "wrap-file".into(),
                root: true,
                raw_hash: source_hash.to_string(),
                path_dep: false,
                span: None,
                package: String::new(),
            });
        }
    };
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            flush(
                out,
                &section,
                &url,
                &revision,
                &depth,
                &source_url,
                &source_hash,
                &diff_files,
                line_url,
                file,
            );
            section = t.trim_matches(['[', ']']).to_string();
            url.clear();
            revision.clear();
            depth.clear();
            source_url.clear();
            source_hash.clear();
            diff_files.clear();
            line_url = idx + 1;
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let key = k.trim();
            let val = v.trim().trim_matches('"').to_string();
            match key {
                "url" => {
                    url = val;
                    line_url = idx + 1;
                }
                "revision" => revision = val,
                "depth" => depth = val,
                "source_url" => {
                    source_url = val;
                    line_url = idx + 1;
                }
                "source_hash" => source_hash = val,
                "diff_files" => diff_files.push(val),
                _ => {}
            }
        }
    }
    flush(
        out,
        &section,
        &url,
        &revision,
        &depth,
        &source_url,
        &source_hash,
        &diff_files,
        line_url,
        file,
    );
}

/// `third_party/NAME/PIN`, at the root or below a directory.
fn third_party_pin(file: &str) -> bool {
    let mut parts = file.rsplit('/');
    parts.next() == Some("PIN") && parts.next().is_some() && parts.next() == Some("third_party")
}

/// The record of files that were copied in from `url` at `revision`.
fn vendored(file: &str, line: usize, dep: &str, url: &str, revision: &str) -> Pin {
    let sha = looks_like_sha(revision);
    Pin {
        file: file.to_string(),
        line,
        family: "vendored".into(),
        dep: dep.to_string(),
        spec: format!("{} {revision}", if sha { "commit" } else { "tag" }),
        sha: if sha { revision } else { "" }.to_string(),
        version: if sha { "" } else { revision }.to_string(),
        // Without a URL the name still says which repository it is.
        url: if url.is_empty() { dep } else { url }.to_string(),
        section: "vendored".into(),
        root: true,
        ..Pin::default()
    }
}

/// The keys of one source: `url` or `upstream`, and `revision` or `commit`. They
/// stand in a `[NAME]` section or, for a file with one source, at the top. A line
/// `OWNER/REPO COMMIT` is a source of its own.
fn scan_pin_file(text: &str, file: &str, out: &mut Vec<Pin>) {
    let mut name = String::new();
    let mut url = String::new();
    let mut revision: Option<(String, usize)> = None;
    let mut flush = |name: &str, url: &str, revision: Option<(String, usize)>| {
        let Some((rev, line)) = revision else {
            return;
        };
        let repo = source_name(url, file);
        let dep = if name.is_empty() { &repo } else { name };
        out.push(vendored(file, line, dep, url, &rev));
    };
    for (idx, line) in text.lines().enumerate() {
        let t = line.trim();
        if t.starts_with(['#', ';']) {
            continue;
        }
        if let Some(header) = t.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            flush(&name, &url, revision.take());
            name = header.trim().to_string();
            url.clear();
            continue;
        }
        let mut words = t.split_whitespace();
        let repo = words.next().filter(|w| w.contains('/'));
        if let (Some(repo), Some(sha)) = (repo, words.find(|w| looks_like_sha(w))) {
            flush("", repo, Some((sha.to_string(), idx + 1)));
            continue;
        }
        let Some((key, value)) = t.split_once(['=', ':']) else {
            continue;
        };
        let Some(value) = value.split_whitespace().next() else {
            continue;
        };
        match key.trim() {
            "url" => url = value.to_string(),
            "upstream" if url.is_empty() => url = value.to_string(),
            "revision" | "commit" => revision = Some((value.to_string(), idx + 1)),
            _ => {}
        }
    }
    flush(&name, &url, revision);
}

/// The repository that `url` names, else the name of the pin file.
fn source_name(url: &str, file: &str) -> String {
    let repo = slug(url);
    if repo.is_empty() {
        wrap_name(file)
    } else {
        repo
    }
}

/// First `NAME [VERSION] COMMIT`, then one `KEY VALUE` a line, `url` among them.
fn scan_third_party(text: &str, file: &str, out: &mut Vec<Pin>) {
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(idx, line)| (idx + 1, line.split_whitespace().collect::<Vec<_>>()))
        .filter(|(_, words)| words.first().is_some_and(|w| !w.starts_with('#')));
    let Some((line, head)) = lines.next() else {
        return;
    };
    let (Some(dep), Some(sha)) = (
        head.first(),
        head.iter().skip(1).rfind(|word| looks_like_sha(word)),
    ) else {
        return;
    };
    let url = lines
        .find(|(_, words)| words[0] == "url")
        .and_then(|(_, words)| words.get(1).copied())
        .unwrap_or("");
    out.push(vendored(file, line, dep, url, sha));
}

fn wrap_name(file: &str) -> String {
    Path::new(file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wrap")
        .to_string()
}

fn quoted(line: &str) -> Option<String> {
    let a = line.find('"')?;
    let b = line[a + 1..].find('"')?;
    Some(line[a + 1..a + 1 + b].to_string())
}

fn line_at(text: &str, offset: usize) -> usize {
    text[..offset].matches('\n').count() + 1
}

pub fn looks_like_sha(s: &str) -> bool {
    let t = s.trim();
    (t.len() == 40 || t.len() == 7) && t.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn slug(url: &str) -> String {
    let no_git = url.trim_start_matches("git+");
    let no_frag = no_git.split('#').next().unwrap_or(no_git);
    let no_q = no_frag.split('?').next().unwrap_or(no_frag);
    let trimmed = no_q.trim_end_matches('/').trim_end_matches(".git");
    trimmed.rsplit('/').next().unwrap_or("").to_string()
}

pub fn version_key(v: &str) -> String {
    v.trim().trim_start_matches('=').to_string()
}

pub fn read_symbol(text: &str, symbol: &str) -> Option<u64> {
    for line in text.lines() {
        let Some(i) = line.find(symbol) else {
            continue;
        };
        let before = i
            .checked_sub(1)
            .and_then(|n| line.chars().nth(n))
            .unwrap_or(' ');
        let after_idx = i + symbol.len();
        let after = line.chars().nth(after_idx).unwrap_or(' ');
        if before.is_ascii_alphanumeric()
            || before == '_'
            || after.is_ascii_alphanumeric()
            || after == '_'
        {
            continue;
        }
        let rest = &line[after_idx..];
        let digits: String = rest
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(n) = digits.parse() {
            return Some(n);
        }
    }
    None
}

pub fn json_field(text: &str, field: &str) -> Option<String> {
    let key = format!("\"{field}\"");
    let i = text.find(&key)?;
    let rest = &text[i + key.len()..];
    let q1 = rest.find('"')?;
    let after = &rest[q1 + 1..];
    let q2 = after.find('"')?;
    Some(after[..q2].to_string())
}
