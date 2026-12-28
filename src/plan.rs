use crate::emit::{
    script_of, sh_quote, Block, ConflictRep, EdgeRep, NodeRep, PinRep, Report, ScheduleWave,
};
use crate::gitutil;
use crate::model::{RunFile, Workspace};
use crate::scan::{self, Pin};
use clap::Parser;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Parser)]
#[command(name = "kitline", about = "Plan a kit landing from a workspace file")]
struct Cli {
    #[arg(long)]
    workspace: PathBuf,
    #[arg(long)]
    report: PathBuf,
    #[arg(long)]
    script: PathBuf,
    #[arg(long)]
    public_report: Option<PathBuf>,
    #[arg(long)]
    run: Option<PathBuf>,
    #[arg(long)]
    public: bool,
    #[arg(long)]
    strict: bool,
    /// Read :DEPENDS:/:BLOCKS: edges from the workspace tickets file.
    #[arg(long)]
    tickets: bool,
    /// Write the plan report as a Cap'n Proto PlanReport message.
    #[arg(long)]
    capnp_out: Option<PathBuf>,
    /// Hidden. ls-remote matches ref names, so a sha is reported missing.
    #[arg(long, hide = true)]
    online: bool,
}

#[derive(Clone)]
struct Live {
    id: String,
    kind: String,
    repo: String,
    dir: PathBuf,
    branch: String,
    base_ref: String,
    base_sha: String,
    target_sha: String,
    head_sha: String,
    tree: String,
    lease: String,
    lease_ok: bool,
    claimed_tree: String,
    ahead: u64,
    behind: u64,
    have_counts: bool,
    mt_clean: bool,
    mt_files: Vec<String>,
    pr: Option<u64>,
    pr_state: String,
    base_pr: Option<u64>,
    base_pr_state: String,
    private: bool,
    land: bool,
    open_pr: bool,
    fix: bool,
    drop: bool,
    merge: String,
    sync: String,
    needs: Vec<String>,
    supersedes: String,
    superseded_by: String,
    covered_by: String,
    companions: Vec<String>,
    generated: Vec<String>,
    gate: String,
    tag: String,
    crate_name: String,
    version: String,
    url: String,
    refused: Vec<String>,
    notes: Vec<String>,
    keep_head: Vec<String>,
    done: bool,
    suppress: bool,
}

struct Rewrite {
    consumer: String,
    kind: String,
    dep: String,
    package: String,
    old: String,
    new_sha: String,
    file: String,
    extra: Vec<String>,
    depth: String,
    url: String,
    recipes: Vec<String>,
}

pub fn run() -> i32 {
    execute(Cli::parse())
}

fn execute(cli: Cli) -> i32 {
    let public_path = cli.public_report.clone().unwrap_or_else(|| {
        let mut p = cli.report.clone();
        p.set_extension("public.org");
        p
    });
    match build(&cli) {
        Err(err) => {
            let text = format!("#+title: kitline report\n\n* Error\n\n{err}\n");
            let _ = write_text(&cli.report, &text);
            let _ = fs::remove_file(&cli.script);
            1
        }
        Ok(rep) => {
            let local = crate::emit::render(&rep, false);
            if write_text(&cli.report, &local).is_err() {
                return 1;
            }
            if cli.public {
                let public = crate::emit::render(&rep, true);
                if write_text(&public_path, &public).is_err() {
                    return 1;
                }
            }
            if rep.write_script {
                if write_text(&cli.script, &rep.script).is_err() {
                    return 1;
                }
            } else {
                let _ = fs::remove_file(&cli.script);
            }
            if let Some(capnp_path) = &cli.capnp_out {
                let wire = wire_plan_report(&rep);
                let bytes = kitline_core::wire::encode_plan_report(&wire);
                if write_bytes_file(capnp_path, &bytes).is_err() {
                    return 1;
                }
            }
            rep.exit
        }
    }
}

fn write_bytes_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    fs::write(path, bytes).map_err(|e| e.to_string())
}

fn wire_plan_report(rep: &Report) -> kitline_core::wire::WirePlanReport {
    use kitline_core::wire::{
        WirePlanBlock, WirePlanEdge, WirePlanNode, WirePlanPin, WirePlanReport,
    };
    WirePlanReport {
        exit_code: rep.exit,
        reasons: rep.reasons.clone(),
        nodes: rep
            .nodes
            .iter()
            .map(|n| WirePlanNode {
                id: n.id.clone(),
                kind: n.kind.clone(),
                repo: n.repo.clone(),
                branch: n.branch.clone(),
                base_ref: n.base_ref.clone(),
                base_sha: n.base_sha.clone(),
                head_sha: n.head_sha.clone(),
                lease: n.lease.clone(),
                lease_match: n.lease_match.clone(),
                tree: n.tree.clone(),
                claimed_tree: n.claimed_tree.clone(),
                ahead: n.ahead.clone(),
                behind: n.behind.clone(),
                merge_tree: n.merge_tree.clone(),
                merge_files: n.merge_files.clone(),
                pr: n.pr.clone(),
                pr_state: n.pr_state.clone(),
                base_pr: n.base_pr.clone(),
                base_pr_state: n.base_pr_state.clone(),
                superseded_by: n.superseded_by.clone(),
                supersedes: n.supersedes.clone(),
                landed: n.landed.clone(),
                refused: n.refused.clone(),
                notes: n.notes.clone(),
                merge: n.merge.clone(),
                private: n.private,
                keep_head: n.keep_head.clone(),
            })
            .collect(),
        edges: rep
            .edges
            .iter()
            .map(|e| WirePlanEdge {
                from: e.from.clone(),
                to: e.to.clone(),
                kind: e.kind.clone(),
            })
            .collect(),
        pins: rep
            .pins
            .iter()
            .map(|p| WirePlanPin {
                consumer: p.consumer.clone(),
                file: p.file.clone(),
                line: p.line as u64,
                spec: p.spec.clone(),
                dep: p.dep.clone(),
                note: p.note.clone(),
                private: p.private,
            })
            .collect(),
        notes: rep.notes.clone(),
        batches: rep
            .batches
            .iter()
            .enumerate()
            .map(|(i, ids)| {
                let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                crate::emit::batch_line(i, &ids)
            })
            .collect(),
        blocks: rep
            .blocks
            .iter()
            .map(|b| WirePlanBlock {
                id: b.id.clone(),
                lines: b.lines.clone(),
            })
            .collect(),
        ci: rep.ci.clone(),
        manuals: rep.manuals.clone(),
        script: rep.script.clone(),
        write_script: rep.write_script,
    }
}

/// Append `more` without the lines an earlier node already gave.
fn push_new(lines: &mut Vec<String>, more: Vec<String>) {
    let known: BTreeSet<String> = lines.iter().cloned().collect();
    lines.extend(more.into_iter().filter(|line| !known.contains(line)));
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    fs::write(path, text).map_err(|e| e.to_string())
}

fn build(cli: &Cli) -> Result<Report, String> {
    let ws_text = fs::read_to_string(&cli.workspace).map_err(|e| format!("bad file: {e}"))?;
    let ws: Workspace = toml::from_str(&ws_text).map_err(|e| format!("parse error: {e}"))?;
    let ws_dir = cli
        .workspace
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let run = if let Some(path) = &cli.run {
        let text = fs::read_to_string(path).map_err(|e| format!("bad run file: {e}"))?;
        toml::from_str::<RunFile>(&text).map_err(|e| format!("parse error: {e}"))?
    } else {
        RunFile::default()
    };
    let check = ws.publish_check.as_ref().map(|cmd| run_cmd(cmd));

    prefetch(&ws, &ws_dir);
    let mut lives = Vec::new();
    for node in &ws.node {
        lives.push(inspect(node, &ws, &ws_dir)?);
    }
    mark_done(&mut lives, &run);
    mark_publish(&mut lives, &ws, check);
    pass_refusals(&mut lives);
    mark_supersede(&mut lives);

    // Pins and contracts can hold a node after it was chosen as a cover. The
    // plan then starts again without that cover.
    let mut held = BTreeSet::new();
    loop {
        match assemble(cli, &ws, &ws_dir, &run, check, lives.clone(), &held) {
            Ok(report) => return Ok(report),
            Err(more) => held.extend(more),
        }
    }
}

/// The report on the inspected nodes, or the ids of the covers that turned out
/// not to land. No node in `held` is taken as a cover.
fn assemble(
    cli: &Cli,
    ws: &Workspace,
    ws_dir: &Path,
    run: &RunFile,
    check: Option<i32>,
    mut lives: Vec<Live>,
    held: &BTreeSet<String>,
) -> Result<Report, Vec<String>> {
    let mut reasons = Vec::new();
    let mut exit2 = false;
    let mut edges: Vec<(String, String, String)> = Vec::new();
    let mut rewrites: Vec<Rewrite> = Vec::new();
    let mut pins_out: Vec<PinRep> = Vec::new();
    let mut notes = Vec::new();
    if !cli.online {
        notes.push("on remote: skipped".into());
    }

    mark_covered(&mut lives, held);
    add_ancestry(&lives, &mut edges);
    add_stale_stacks(&lives, &mut edges);
    add_needs(&lives, &mut edges);
    if cli.tickets {
        if let Some(path) = &ws.tickets {
            scan_tickets(&ws_dir.join(path), &lives, &mut edges);
        }
    }
    scan_depends(&lives, &mut edges);
    cover_followers(&mut lives, &edges);

    let mut seen_dirs = BTreeSet::new();
    for i in 0..lives.len() {
        if lives[i].gate == "tag" || lives[i].gate == "publish" || lives[i].head_sha.is_empty() {
            continue;
        }
        // develop and main belong to the clone, the head to the node.
        if seen_dirs.insert(lives[i].dir.clone()) {
            notes.extend(branch_pin_notes(&lives[i].dir));
        }
        let found = scan::scan_rev(&lives[i].dir, &lives[i].head_sha, &ws.metadata_rev);
        let consumer = lives[i].id.clone();
        let private = lives[i].private;
        let mut pin_notes = Vec::new();
        let mut pin_reasons = Vec::new();
        for mut pin in found {
            if pin.spec == scan::DEFAULT_BRANCH {
                if let Some(branch) = default_branch_of(&lives, &pin.url) {
                    pin.spec = format!("branch {branch}");
                }
            }
            pins_out.push(PinRep {
                consumer: consumer.clone(),
                file: pin.file.clone(),
                line: pin.line,
                spec: pin.spec.clone(),
                dep: pin.dep.clone(),
                note: String::new(),
                private,
            });
            // The node that brings this head in has pins of its own.
            if !lives[i].covered_by.is_empty() {
                continue;
            }
            match_pin(
                ws,
                run,
                check,
                &mut lives,
                i,
                &pin,
                &mut edges,
                &mut rewrites,
                &mut pin_notes,
                &mut exit2,
                &mut pin_reasons,
                cli.online,
            );
        }
        // These lines do not name the consumer, and the heads of one clone
        // mostly carry the same pins.
        push_new(&mut notes, pin_notes);
        push_new(&mut reasons, pin_reasons);
    }

    apply_claims(
        &mut lives,
        ws,
        &mut edges,
        &mut notes,
        &mut exit2,
        &mut reasons,
    );
    apply_contracts(&mut lives, ws, &mut notes, &mut exit2, &mut reasons);
    let lost = held_covers(&lives);
    if !lost.is_empty() {
        return Err(lost);
    }
    apply_records(ws, &lives, &mut edges, &mut notes, &mut exit2, &mut reasons);
    note_publish_tags(&lives, ws, check, &mut notes);
    sibling_notes(&lives, &mut notes);
    stacked_heads(&mut lives);
    restack_notes(&mut lives);

    order_after_cover(&lives, &mut edges);

    let ids: Vec<String> = lives.iter().map(|n| n.id.clone()).collect();
    let graph: Vec<(String, String)> = edges
        .iter()
        .map(|(a, b, _)| (a.clone(), b.clone()))
        .collect();
    let cyc = cycle_nodes(&ids, &graph);
    let mut exit = 0;
    if !cyc.is_empty() {
        exit = 3;
        for id in &cyc {
            let kind = lives
                .iter()
                .find(|n| n.id == *id)
                .map(|n| n.kind.as_str())
                .unwrap_or("");
            notes.push(format!("cycle: {id} kind {kind}"));
            reasons.push(format!("cycle {id}"));
        }
    } else if exit2 {
        exit = 2;
    }

    let dropped = edges.iter().any(|(a, b, _)| {
        lives
            .iter()
            .any(|n| n.private && (n.id == *a || n.id == *b))
    });
    if cli.public && dropped {
        notes.push("omitted edges: private".into());
        if exit == 0 {
            exit = 2;
        }
        reasons.push("public report dropped an edge".into());
    }
    if exit == 0 && cli.strict && lives.iter().any(|n| !n.refused.is_empty()) {
        exit = 2;
        reasons.push("strict".into());
    }

    if cyc.is_empty() {
        waiting_notes(&mut lives, &edges);
    }

    let ready = ready_ids(&lives, &edges);
    let mut blocks = Vec::new();
    for id in &ready {
        let Some(n) = lives.iter().find(|n| n.id == *id) else {
            continue;
        };
        let lines = block_lines(n, &rewrites, ws);
        if lines.is_empty() {
            continue;
        }
        blocks.push(Block {
            id: id.clone(),
            lines,
        });
    }
    let batch = if ready.is_empty() {
        Vec::new()
    } else {
        vec![ready.clone()]
    };
    let (waves, critical_path, max_parallelism) = if cyc.is_empty() {
        compute_wave_schedule(&lives, &edges)
    } else {
        (Vec::new(), Vec::new(), 0)
    };
    let conflicts = detect_cross_conflicts(&lives, &waves);
    let script = script_of(&blocks);
    let write_script = exit == 0 && !blocks.is_empty();

    let nodes = lives
        .iter()
        .map(|n| NodeRep {
            id: n.id.clone(),
            kind: n.kind.clone(),
            repo: n.repo.clone(),
            branch: n.branch.clone(),
            base_ref: n.base_ref.clone(),
            base_sha: n.base_sha.clone(),
            head_sha: n.head_sha.clone(),
            lease: n.lease.clone(),
            lease_match: if n.lease_ok { "yes" } else { "no" }.into(),
            tree: n.tree.clone(),
            claimed_tree: n.claimed_tree.clone(),
            ahead: if n.have_counts {
                n.ahead.to_string()
            } else {
                String::new()
            },
            behind: if n.have_counts {
                n.behind.to_string()
            } else {
                String::new()
            },
            merge_tree: if n.head_sha.is_empty() || n.kind == "gate" {
                String::new()
            } else if n.mt_clean {
                "clean".into()
            } else {
                "conflict".into()
            },
            merge_files: n.mt_files.join(" "),
            pr: n.pr.map(|p| p.to_string()).unwrap_or_default(),
            pr_state: n.pr_state.clone(),
            base_pr: n.base_pr.map(|p| p.to_string()).unwrap_or_default(),
            base_pr_state: n.base_pr_state.clone(),
            superseded_by: n.superseded_by.clone(),
            supersedes: n.supersedes.clone(),
            landed: if n.done { "yes" } else { "no" }.into(),
            refused: n.refused.clone(),
            notes: n.notes.clone(),
            merge: n.merge.clone(),
            private: n.private,
            keep_head: n.keep_head.clone(),
        })
        .collect();
    let edge_reps = edges
        .into_iter()
        .map(|(from, to, kind)| EdgeRep { from, to, kind })
        .collect();
    Ok(Report {
        exit,
        reasons,
        nodes,
        edges: edge_reps,
        pins: pins_out,
        notes,
        batches: batch,
        waves,
        critical_path,
        max_parallelism,
        conflicts,
        blocks,
        ci: ws.ci.clone().unwrap_or_default(),
        manuals: ws.manual.clone(),
        script,
        write_script,
    })
}

fn run_cmd(cmd: &str) -> i32 {
    Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .status()
        .ok()
        .and_then(|s| s.code())
        .unwrap_or(1)
}

fn abs_path(base: &Path, p: &str) -> PathBuf {
    let path = PathBuf::from(p);
    let joined = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    if joined.is_absolute() {
        joined
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(joined)
    }
}

/// The short name Git and the forge use to publish a local head.
fn branch_name(branch: &str) -> &str {
    branch.strip_prefix("refs/heads/").unwrap_or(branch)
}

/// The branch of the forge that `base` stands for. Unlike a head that lands, a base
/// can also be written as a remote-tracking ref.
fn base_name(base: &str) -> &str {
    if let Some(tracking) = base.strip_prefix("refs/remotes/") {
        return tracking.split_once('/').map_or(tracking, |(_, name)| name);
    }
    base.strip_prefix("origin/")
        .unwrap_or_else(|| branch_name(base))
}

/// Whether a pull request into `base` lands on `branch`.
fn is_base(base: &str, branch: &str) -> bool {
    !branch.is_empty() && base_name(base) == branch_name(branch)
}

fn same_branch(a: &str, b: &str) -> bool {
    !a.is_empty() && branch_name(a) == branch_name(b)
}

// The trial merges the plan asks for, run per repository in one git process
// before the nodes are inspected: each node's head into its base, and every
// pair of heads in one repository (sibling_notes). A pair missed here is merged
// on its own when asked for, so this changes the cost, not the answers.
fn prefetch(ws: &Workspace, ws_dir: &Path) {
    // repository name, clone, (base, head) per node in workspace order
    type Heads = Vec<(String, String)>;
    let mut by_repo: Vec<(String, PathBuf, Heads)> = Vec::new();
    let mut ranges: Vec<(PathBuf, String, String)> = Vec::new();
    for node in &ws.node {
        let repo = node.repo.clone().unwrap_or_else(|| node.id.clone());
        let rel = node
            .path
            .clone()
            .or_else(|| ws.repos.get(&repo).map(|r| r.path.clone()))
            .unwrap_or_else(|| repo.clone());
        let dir = abs_path(ws_dir, &rel);
        if !dir.exists() || node.gate.is_some() || node.kind.as_deref() == Some("gate") {
            continue;
        }
        let head = node
            .branch
            .as_deref()
            .and_then(|b| gitutil::rev(&dir, b))
            .unwrap_or_default();
        let target = node
            .base
            .as_deref()
            .and_then(|b| gitutil::rev(&dir, b))
            .unwrap_or_default();
        let base = match &node.base_commit {
            Some(c) => gitutil::expand(&dir, c),
            None => target.clone(),
        };
        if !base.is_empty() && !head.is_empty() {
            ranges.push((dir.clone(), base, head.clone()));
        }
        match by_repo.iter_mut().find(|(r, d, _)| *r == repo && *d == dir) {
            Some((_, _, v)) => v.push((target, head)),
            None => by_repo.push((repo, dir, vec![(target, head)])),
        }
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    for (d, _, _) in &ranges {
        if !dirs.contains(d) {
            dirs.push(d.clone());
        }
    }
    for d in &dirs {
        let pairs: Vec<(String, String)> = ranges
            .iter()
            .filter(|(x, _, _)| x == d)
            .map(|(_, b, h)| (b.clone(), h.clone()))
            .collect();
        gitutil::prefetch_commits(d, &pairs);
    }
    for (_, dir, nodes) in &by_repo {
        let mut pairs: Vec<(String, String)> =
            nodes.iter().filter(|(t, h)| t != h).cloned().collect();
        for i in 0..nodes.len() {
            for j in (i + 1)..nodes.len() {
                if nodes[i].1 != nodes[j].1 {
                    pairs.push((nodes[i].1.clone(), nodes[j].1.clone()));
                }
            }
        }
        gitutil::prefetch_merges(dir, &pairs);
    }
}

fn inspect(node: &crate::model::Node, ws: &Workspace, ws_dir: &Path) -> Result<Live, String> {
    let repo = node.repo.clone().unwrap_or_else(|| node.id.clone());
    let rel = node
        .path
        .clone()
        .or_else(|| ws.repos.get(&repo).map(|r| r.path.clone()))
        .unwrap_or_else(|| repo.clone());
    let dir = abs_path(ws_dir, &rel);
    if !dir.exists() {
        return Err(format!("missing clone {}", dir.display()));
    }
    let kind = if let Some(k) = &node.kind {
        k.clone()
    } else if node.gate.is_some() {
        "gate".into()
    } else if node.open_pr.unwrap_or(false) || node.pr.is_some() {
        "pr".into()
    } else {
        "kit".into()
    };
    let gate = node.gate.clone().unwrap_or_default();
    let branch = node.branch.clone().unwrap_or_default();
    let base_ref = node.base.clone().unwrap_or_default();
    if kind != "gate" && branch.is_empty() {
        return Err(format!("node {} has no branch", node.id));
    }
    let head_sha = if branch.is_empty() {
        String::new()
    } else if kind != "gate" && (node.land.unwrap_or(true) || node.open_pr.unwrap_or(false)) {
        let short = branch_name(&branch);
        let refname = format!("refs/heads/{short}");
        let tip = if short.starts_with("refs/") || short.starts_with('-') {
            None
        } else {
            gitutil::ok(&dir, &["show-ref", "--verify", "--hash", &refname])
        };
        tip.ok_or_else(|| {
            format!(
                "node {} needs an existing local branch for publication: {branch}",
                node.id
            )
        })?
    } else {
        gitutil::rev(&dir, &branch)
            .ok_or_else(|| format!("node {} missing ref {branch}", node.id))?
    };
    if node.source.as_deref() == Some("bundle") && node.bundle.is_none() {
        return Err(format!(
            "node {} names a bundle and has no bundle path",
            node.id
        ));
    }
    if let Some(bundle) = &node.bundle {
        let path = abs_path(ws_dir, bundle);
        if !path.exists() {
            return Err(format!("missing bundle {}", path.display()));
        }
        gitutil::verify_bundle(&dir, &path)?;
    }
    let target_sha = if base_ref.is_empty() {
        String::new()
    } else {
        gitutil::rev(&dir, &base_ref).unwrap_or_default()
    };
    let base_sha = if let Some(c) = &node.base_commit {
        gitutil::expand(&dir, c)
    } else {
        target_sha.clone()
    };
    let tree = if head_sha.is_empty() {
        String::new()
    } else {
        gitutil::tree_of(&dir, &head_sha).unwrap_or_default()
    };
    let bundle_lease = node.bundle.as_ref().and_then(|b| {
        gitutil::bundle_prereqs(&abs_path(ws_dir, b))
            .into_iter()
            .next()
    });
    let matches = node.lease_matches.as_deref().unwrap_or("head");
    let expected = if matches == "base" {
        base_sha.clone()
    } else {
        head_sha.clone()
    };
    let recorded = node
        .lease
        .clone()
        .or(bundle_lease)
        .map(|s| gitutil::expand(&dir, &s));
    let (lease, lease_ok) = if kind == "gate" {
        (String::new(), true)
    } else if let Some(got) = recorded {
        (got.clone(), got == expected)
    } else {
        (expected.clone(), true)
    };
    let claimed_tree = node.tree.clone().unwrap_or_default();
    let (ahead, behind, have_counts) = if !target_sha.is_empty() && !head_sha.is_empty() {
        match gitutil::ahead_behind(&dir, &target_sha, &head_sha) {
            Some((a, b)) => (a, b, true),
            None => (0, 0, false),
        }
    } else {
        (0, 0, false)
    };
    let (mt_clean, _tree, mt_files) =
        if kind == "gate" || head_sha.is_empty() || target_sha.is_empty() || head_sha == target_sha
        {
            (true, String::new(), Vec::new())
        } else {
            gitutil::merge_tree(&dir, &target_sha, &head_sha)
        };
    let mut companions = node.companions.clone();
    for c in &ws.companion {
        if c.node == node.id {
            companions.extend(c.paths.clone());
        }
    }
    Ok(Live {
        id: node.id.clone(),
        kind,
        repo,
        dir,
        branch,
        base_ref,
        base_sha,
        target_sha,
        head_sha,
        tree,
        lease,
        lease_ok,
        claimed_tree,
        ahead,
        behind,
        have_counts,
        mt_clean,
        mt_files,
        pr: node.pr,
        pr_state: node.pr_state.clone().unwrap_or_default(),
        base_pr: node.base_pr,
        base_pr_state: node.base_pr_state.clone().unwrap_or_default(),
        private: node.private.unwrap_or(false),
        land: node.land.unwrap_or(true),
        open_pr: node.open_pr.unwrap_or(false),
        fix: node.fix.unwrap_or(false),
        drop: node.drop.unwrap_or(false),
        merge: node.merge.clone().unwrap_or_default(),
        sync: node.sync.clone().unwrap_or_default(),
        needs: node.needs.clone(),
        supersedes: node.supersedes.clone().unwrap_or_default(),
        superseded_by: String::new(),
        covered_by: String::new(),
        companions,
        generated: node.generated.clone(),
        gate,
        tag: node.tag.clone().unwrap_or_default(),
        crate_name: node.crate_name.clone().unwrap_or_default(),
        version: node.version.clone().unwrap_or_default(),
        url: node.url.clone().unwrap_or_default(),
        refused: Vec::new(),
        notes: Vec::new(),
        keep_head: Vec::new(),
        done: false,
        suppress: false,
    })
}

fn mark_done(lives: &mut [Live], run: &RunFile) {
    for n in lives.iter_mut() {
        let from_run = run
            .done
            .iter()
            .any(|d| d.id == n.id && d.landed.unwrap_or(true));
        if n.gate == "tag" {
            let tagged = !n.tag.is_empty() && gitutil::tag_exists(&n.dir, &n.tag);
            n.done = from_run || tagged;
            continue;
        }
        if n.gate == "publish" {
            n.done = from_run;
            continue;
        }
        if from_run {
            n.done = true;
            continue;
        }
        if !n.head_sha.is_empty()
            && !n.target_sha.is_empty()
            && gitutil::is_ancestor(&n.dir, &n.head_sha, &n.target_sha)
        {
            n.done = true;
            continue;
        }
        if same_tree_landed(n) {
            n.done = true;
        }
    }
}

fn mark_publish(lives: &mut [Live], ws: &Workspace, check: Option<i32>) {
    for n in lives.iter_mut() {
        if n.gate != "publish" {
            continue;
        }
        if check == Some(0) || publish_record(ws, &n.crate_name, &n.version) {
            n.done = true;
        }
    }
}

fn same_tree_landed(n: &Live) -> bool {
    if n.tree.is_empty() || n.target_sha.is_empty() || n.base_sha.is_empty() {
        return false;
    }
    let base_tree = gitutil::tree_of(&n.dir, &n.base_sha).unwrap_or_default();
    if n.tree == base_tree {
        return false;
    }
    tree_on(&n.dir, &n.target_sha, &n.tree)
}

fn tree_on(dir: &Path, target: &str, tree: &str) -> bool {
    gitutil::tree_on(dir, target, tree)
}

fn pass_refusals(lives: &mut [Live]) {
    let open_parents: Vec<(String, String, String)> = lives
        .iter()
        .filter(|n| n.pr_state != "closed" && n.superseded_by.is_empty() && !n.branch.is_empty())
        .map(|n| (n.repo.clone(), n.branch.clone(), n.id.clone()))
        .collect();
    for n in lives.iter_mut() {
        if n.kind == "gate" {
            continue;
        }
        let open_parent = open_parents.iter().any(|(repo, branch, id)| {
            repo == &n.repo && same_branch(branch, &n.base_ref) && id != &n.id
        });
        if !n.lease_ok {
            n.refused.push("lease mismatch".into());
        }
        if !n.claimed_tree.is_empty() && !n.lease.is_empty() {
            let actual = gitutil::tree_of(&n.dir, &n.lease).unwrap_or_else(|| n.tree.clone());
            if actual != n.claimed_tree {
                n.refused.push("tree mismatch".into());
                n.notes.push(format!(
                    "tree mismatch: {actual} claimed {}",
                    n.claimed_tree
                ));
            }
        }
        if !n.base_ref.is_empty() && n.target_sha.is_empty() {
            n.refused.push(format!("unresolved base {}", n.base_ref));
        }
        if !n.base_sha.is_empty()
            && !n.target_sha.is_empty()
            && !gitutil::is_ancestor(&n.dir, &n.base_sha, &n.target_sha)
            && !open_parent
        {
            n.refused.push(format!(
                "ancestor failure: fatal: base commit {} is not an ancestor of {}",
                n.base_sha, n.target_sha
            ));
        }
        if n.base_pr_state == "closed" && !open_parent {
            let num = n
                .base_pr
                .map(|p| p.to_string())
                .unwrap_or_else(|| "closed".into());
            n.refused.push(format!("base pull request {num} is closed"));
        }
        if n.pr_state == "closed" {
            n.refused.push("pull request is closed".into());
        }
        if !n.mt_clean {
            n.refused.push("merge-tree conflict".into());
            for g in &n.generated {
                if n.mt_files.iter().any(|f| f == g) {
                    n.notes.push(format!("regenerate: {g}"));
                }
            }
        }
        if n.fix {
            n.refused.push("fix node".into());
        }
    }
}

fn mark_supersede(lives: &mut [Live]) {
    let pairs: Vec<(String, String)> = lives
        .iter()
        .filter(|n| !n.supersedes.is_empty())
        .map(|n| (n.id.clone(), n.supersedes.clone()))
        .collect();
    for (new_id, old_id) in pairs {
        if let Some(old) = lives.iter_mut().find(|n| n.id == old_id) {
            old.superseded_by = new_id;
        }
    }
}

/// A node that cannot land by itself, but whose head is contained in one that
/// can, comes in with it. It gets no wave of its own.
fn mark_covered(lives: &mut [Live], held: &BTreeSet<String>) {
    let mut found: Vec<(usize, String)> = Vec::new();
    for (i, n) in lives.iter().enumerate() {
        if n.kind == "gate" || n.done || !n.land || !n.superseded_by.is_empty() {
            continue;
        }
        if n.refused.is_empty() || !n.refused.iter().all(|r| about_own_base(r)) {
            continue;
        }
        let cover = lives
            .iter()
            .filter(|c| {
                c.kind != "gate"
                    && schedulable(c)
                    && !held.contains(&c.id)
                    && inside(n, c)
                    && lands_on_trunk_of(c, n, lives)
            })
            .min_by(|a, b| a.ahead.cmp(&b.ahead).then(a.id.cmp(&b.id)));
        if let Some(cover) = cover {
            found.push((i, cover.id.clone()));
        }
    }
    for (i, cover) in found {
        let why = lives[i].refused.join(", ");
        lives[i].refused.clear();
        cover_with(lives, i, cover, &why);
    }
}

/// The covers that do not land after all.
fn held_covers(lives: &[Live]) -> Vec<String> {
    lives
        .iter()
        .filter(|c| c.covered_by.is_empty() && !schedulable(c))
        .filter(|c| lives.iter().any(|n| n.covered_by == c.id))
        .map(|c| c.id.clone())
        .collect()
}

fn cover_with(lives: &mut [Live], i: usize, cover: String, why: &str) {
    // The public report prints the notes of a public node.
    let secret = !lives[i].private && lives.iter().any(|n| n.id == cover && n.private);
    let name = if secret { "a private node" } else { &cover };
    let note = format!("covered by: {name} contains this head ({why})");
    lives[i].notes.push(note);
    lives[i].covered_by = cover;
}

/// A node that waits for a covered one can be inside the same cover, and so can
/// the node that brings the waiting one in. The cover then brings it in too:
/// neither of the two can land before the other.
fn cover_followers(lives: &mut [Live], edges: &[(String, String, String)]) {
    loop {
        let found = edges.iter().find_map(|(from, to, _)| {
            let first = lives.iter().find(|n| n.id == *from)?;
            let cover = last_cover(first, lives);
            let n = last_cover(lives.iter().find(|n| n.id == *to)?, lives);
            let i = lives.iter().position(|other| other.id == n.id)?;
            (cover.id != first.id
                && n.kind != "gate"
                && schedulable(n)
                && inside(n, cover)
                && lands_on_trunk_of(cover, n, lives))
            .then(|| (i, cover.id.clone()))
        });
        let Some((i, cover)) = found else { return };
        cover_with(lives, i, cover, "and one that it waits for");
    }
}

fn inside(n: &Live, cover: &Live) -> bool {
    n.repo == cover.repo && gitutil::strict_ancestor(&cover.dir, &n.head_sha, &cover.head_sha)
}

/// The refusals that say how a head stands to its own base. They do not
/// matter when the head lands through another branch.
fn about_own_base(reason: &str) -> bool {
    [
        "merge-tree conflict",
        "unresolved base ",
        "ancestor failure",
        "base pull request ",
    ]
    .iter()
    .any(|r| reason.starts_with(r))
}

fn base_node<'a>(n: &Live, lives: &'a [Live]) -> Option<&'a Live> {
    lives.iter().find(|p| {
        p.id != n.id
            && p.repo == n.repo
            && p.kind != "gate"
            && p.pr_state != "closed"
            && p.superseded_by.is_empty()
            && is_base(&n.base_ref, &p.branch)
            // A node that brings a local trunk to its remote is no stack.
            && !is_base(&p.base_ref, &p.branch)
    })
}

/// Whether landing `cover` brings `n` to where `n` was to go: `cover` lands on
/// the base of `n` or on one further down its stack, or the workspace says that
/// the pull request of the last base has ended. A base that merely differs may
/// be a release branch that still wants `n`.
fn lands_on_trunk_of(cover: &Live, n: &Live, lives: &[Live]) -> bool {
    let target = base_name(&cover.base_ref);
    let mut at = n;
    for _ in 0..lives.len() {
        if is_base(&at.base_ref, target) {
            return true;
        }
        match base_node(at, lives) {
            Some(parent) => at = parent,
            None => break,
        }
    }
    matches!(at.base_pr_state.as_str(), "closed" | "merged") && base_node(cover, lives).is_none()
}

/// The node that brings a covered one in takes over its place in the order.
fn order_after_cover(lives: &[Live], edges: &mut Vec<(String, String, String)>) {
    if lives.iter().all(|n| n.covered_by.is_empty()) {
        return;
    }
    let node = |id: &str| lives.iter().find(|n| n.id == id);
    let mut elsewhere: Vec<(String, String)> = Vec::new();
    for (from, to, kind) in std::mem::take(edges) {
        let (Some(old), Some(then)) = (node(&from), node(&to)) else {
            add_edge(edges, &from, &to, &kind);
            continue;
        };
        let (first, then) = (last_cover(old, lives), last_cover(then, lives));
        if first.id != old.id && inside(then, first) {
            // What the cover contains cannot wait for it, except to land on a
            // branch that the cover does not reach. The cover then goes first.
            if lands_on_trunk_of(first, then, lives) {
                continue;
            }
            elsewhere.push((then.id.clone(), first.id.clone()));
        }
        add_edge(edges, &first.id, &then.id, &kind);
    }
    edges.retain(|(from, to, kind)| {
        kind != "ancestry" || !elsewhere.iter().any(|(a, b)| a == from && b == to)
    });
}

/// The node that `n` lands with. A cover can itself be inside a larger one.
fn last_cover<'a>(n: &'a Live, lives: &'a [Live]) -> &'a Live {
    let mut at = n;
    while let Some(cover) = lives.iter().find(|c| c.id == at.covered_by) {
        at = cover;
    }
    at
}

fn add_ancestry(lives: &[Live], edges: &mut Vec<(String, String, String)>) {
    for child in lives {
        if child.kind == "gate" || child.head_sha.is_empty() || !child.superseded_by.is_empty() {
            continue;
        }
        let mut parents = Vec::new();
        for parent in lives {
            if parent.id == child.id || parent.repo != child.repo || parent.kind == "gate" {
                continue;
            }
            if !parent.superseded_by.is_empty() || parent.head_sha.is_empty() {
                continue;
            }
            if gitutil::strict_ancestor(&child.dir, &parent.head_sha, &child.head_sha) {
                parents.push(parent.id.clone());
            }
        }
        let mut immediate = Vec::new();
        for p in &parents {
            let p_head = lives
                .iter()
                .find(|n| n.id == *p)
                .map(|n| n.head_sha.clone());
            let Some(p_head) = p_head else { continue };
            let between = parents.iter().any(|m| {
                if m == p {
                    return false;
                }
                let m_head = lives
                    .iter()
                    .find(|n| n.id == *m)
                    .map(|n| n.head_sha.as_str())
                    .unwrap_or("");
                gitutil::strict_ancestor(&child.dir, &p_head, m_head)
                    && gitutil::strict_ancestor(&child.dir, m_head, &child.head_sha)
            });
            if !between {
                immediate.push(p.clone());
            }
        }
        for p in immediate {
            add_edge(edges, &p, &child.id, "ancestry");
        }
    }
}

/// Order a stacked child after its parent when the parent's tip has moved past
/// the commit the child was cut from. add_ancestry does not see that pair.
fn add_stale_stacks(lives: &[Live], edges: &mut Vec<(String, String, String)>) {
    for child in lives {
        if child.kind == "gate" || child.head_sha.is_empty() || !child.superseded_by.is_empty() {
            continue;
        }
        for parent in lives {
            if parent.kind == "gate" || !parent.superseded_by.is_empty() {
                continue;
            }
            // A child whose head the parent already contains has landed there.
            if stale_stack(child, parent)
                && !gitutil::is_ancestor(&child.dir, &child.head_sha, &parent.head_sha)
            {
                add_edge(edges, &parent.id, &child.id, "restack");
            }
        }
    }
}

/// `child` is based on the branch of `parent` and does not contain its tip.
fn stale_stack(child: &Live, parent: &Live) -> bool {
    parent.id != child.id
        && parent.repo == child.repo
        && !child.base_ref.is_empty()
        && !parent.head_sha.is_empty()
        && same_branch(&parent.branch, &child.base_ref)
        && !gitutil::is_ancestor(&child.dir, &parent.head_sha, &child.head_sha)
}

fn add_needs(lives: &[Live], edges: &mut Vec<(String, String, String)>) {
    let ids: BTreeSet<&str> = lives.iter().map(|n| n.id.as_str()).collect();
    for n in lives {
        for need in &n.needs {
            if ids.contains(need.as_str()) {
                add_edge(edges, need, &n.id, "needs");
            }
        }
    }
}

fn add_edge(edges: &mut Vec<(String, String, String)>, from: &str, to: &str, kind: &str) {
    if from.is_empty() || to.is_empty() || from == to {
        return;
    }
    if edges
        .iter()
        .any(|(a, b, k)| a == from && b == to && k == kind)
    {
        return;
    }
    edges.push((from.to_string(), to.to_string(), kind.to_string()));
}

fn ticket_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | ';' | '(' | ')' | '[' | ']' | ':' | '|' | '"' | '\''
            )
    })
    .filter(|t| !t.is_empty())
}

fn match_ticket_ids<'a>(text: &'a str, ids: &BTreeSet<&str>) -> Vec<&'a str> {
    ticket_tokens(text)
        .filter(|tok| ids.contains(tok))
        .collect()
}

fn scan_tickets(path: &Path, lives: &[Live], edges: &mut Vec<(String, String, String)>) {
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    scan_tickets_text(&text, lives, edges);
}

fn scan_tickets_text(text: &str, lives: &[Live], edges: &mut Vec<(String, String, String)>) {
    let ids: BTreeSet<&str> = lives.iter().map(|n| n.id.as_str()).collect();
    if ids.is_empty() {
        return;
    }

    let mut current: Option<String> = None;
    let mut pending_depends: Vec<String> = Vec::new();
    let mut pending_blocks: Vec<String> = Vec::new();

    let flush = |current: &mut Option<String>,
                 pending_depends: &mut Vec<String>,
                 pending_blocks: &mut Vec<String>,
                 edges: &mut Vec<(String, String, String)>| {
        if let Some(node) = current.as_deref() {
            for dep in pending_depends.iter() {
                add_edge(edges, dep, node, "needs");
            }
            for target in pending_blocks.iter() {
                add_edge(edges, node, target, "needs");
            }
        }
        *current = None;
        pending_depends.clear();
        pending_blocks.clear();
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('*') && trimmed.trim_start_matches('*').starts_with(' ') {
            flush(
                &mut current,
                &mut pending_depends,
                &mut pending_blocks,
                edges,
            );
            let heading = trimmed.trim_start_matches('*').trim();
            if let Some(found) = match_ticket_ids(heading, &ids).into_iter().next() {
                current = Some(found.to_string());
            }
            continue;
        }
        for key in [":ID:", ":CUSTOM_ID:", ":KITLINE_ID:", ":NODE:"] {
            if let Some((_, rest)) = trimmed.split_once(key) {
                if let Some(found) = match_ticket_ids(rest, &ids).into_iter().next() {
                    current = Some(found.to_string());
                }
            }
        }
        for key in [":DEPENDS:", ":BLOCKED_BY:"] {
            if let Some((before, rest)) = trimmed.split_once(key) {
                let deps = match_ticket_ids(rest, &ids);
                if current.is_none() {
                    if let Some(lhs) = match_ticket_ids(before, &ids).into_iter().next() {
                        for dep in deps {
                            add_edge(edges, dep, lhs, "needs");
                        }
                        continue;
                    }
                }
                for dep in deps {
                    pending_depends.push(dep.to_string());
                }
            }
        }
        if let Some((before, rest)) = trimmed.split_once(":BLOCKS:") {
            let targets = match_ticket_ids(rest, &ids);
            if current.is_none() {
                if let Some(lhs) = match_ticket_ids(before, &ids).into_iter().next() {
                    for target in targets {
                        add_edge(edges, lhs, target, "needs");
                    }
                    continue;
                }
            }
            for target in targets {
                pending_blocks.push(target.to_string());
            }
        }
    }
    flush(
        &mut current,
        &mut pending_depends,
        &mut pending_blocks,
        edges,
    );
}

/// The node ids that `text` names whole: not `d-1` in `d-12`, and not `walk` in
/// `feat/walk` when that is an id too.
fn named_ids<'a>(text: &str, lives: &'a [Live]) -> Vec<&'a str> {
    let word = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let mut found: Vec<(Range<usize>, &str)> = Vec::new();
    for id in lives
        .iter()
        .map(|n| n.id.as_str())
        .filter(|id| !id.is_empty())
    {
        for (start, _) in text.match_indices(id) {
            let end = start + id.len();
            let mut after = text[end..].chars();
            let runs_on = match after.next() {
                // `v1.2` does not name `v1`, but a sentence can end after an id.
                Some('.') => after.next().is_some_and(word),
                Some(c) => word(c),
                None => false,
            };
            if !runs_on && !text[..start].ends_with(word) {
                found.push((start..end, id));
            }
        }
    }
    found
        .iter()
        .filter(|(at, _)| {
            !found.iter().any(|(other, _)| {
                other.len() > at.len() && other.start <= at.start && at.end <= other.end
            })
        })
        .map(|(_, id)| *id)
        .collect()
}

fn scan_depends(lives: &[Live], edges: &mut Vec<(String, String, String)>) {
    for n in lives {
        if n.head_sha.is_empty() || n.base_sha.is_empty() {
            continue;
        }
        for sha in gitutil::commits_on(&n.dir, &n.base_sha, &n.head_sha) {
            let msg = gitutil::commit_message(&n.dir, &sha);
            for line in msg.lines() {
                let low = line.to_ascii_lowercase();
                if !(low.starts_with("depends-on:") || low.starts_with("depends-on ")) {
                    continue;
                }
                for id in named_ids(&line["depends-on".len()..], lives) {
                    add_edge(edges, id, &n.id, "needs");
                }
            }
        }
    }
}

enum PinSha {
    Unique(String),
    Missing,
    Ambiguous,
}

fn resolve_pin_sha(dir: &Path, sha: &str) -> PinSha {
    let short = sha.len() == 8 && sha.chars().all(|c| c.is_ascii_hexdigit());
    if short {
        let out = gitutil::git(dir, &["rev-parse", &format!("--disambiguate={sha}")]);
        let mut commits = Vec::new();
        for line in out.stdout.lines() {
            let name = line.trim();
            if name.is_empty() {
                continue;
            }
            if gitutil::rev(dir, &format!("{name}^{{commit}}")).as_deref() == Some(name) {
                commits.push(name.to_string());
            }
        }
        return match commits.len() {
            0 => PinSha::Missing,
            1 => PinSha::Unique(commits.pop().unwrap_or_default()),
            _ => PinSha::Ambiguous,
        };
    }
    match gitutil::rev(dir, sha) {
        Some(full) => PinSha::Unique(full),
        None => PinSha::Missing,
    }
}

/// The default branch of the repository at `url`, from the clone of a node there.
fn default_branch_of(lives: &[Live], url: &str) -> Option<String> {
    let slug = scan::slug(url);
    lives
        .iter()
        .filter(|n| n.kind != "gate" && slug_hit(n, &slug, url))
        .find_map(|n| gitutil::default_branch(&n.dir))
}

#[allow(clippy::too_many_arguments)]
fn match_branch(
    run: &RunFile,
    lives: &[Live],
    consumer_idx: usize,
    pin: &Pin,
    branch: &str,
    edges: &mut Vec<(String, String, String)>,
    rewrites: &mut Vec<Rewrite>,
    notes: &mut Vec<String>,
    exit2: &mut bool,
    reasons: &mut Vec<String>,
) {
    if branch.is_empty() {
        return;
    }
    let slug = scan::slug(&pin.url);
    let ups: Vec<usize> = (0..lives.len())
        .filter(|i| slug_hit(&lives[*i], &slug, &pin.url))
        .collect();
    if ups.is_empty() {
        notes.push(format!("pin unmatched: {}", pin.dep));
        return;
    }
    if pin.spec == scan::DEFAULT_BRANCH {
        notes.push(format!("default branch unknown: {}", pin.dep));
        return;
    }
    let cid = lives[consumer_idx].id.clone();
    let kind = if pin.family == "zig" { "zig" } else { "cargo" };
    let follow = |consumer: String| Rewrite {
        consumer,
        kind: kind.into(),
        dep: pin.dep.clone(),
        package: pin.package.clone(),
        old: String::new(),
        new_sha: String::new(),
        file: pin.file.clone(),
        extra: Vec::new(),
        depth: String::new(),
        url: pin.url.clone(),
        recipes: Vec::new(),
    };
    // A node that brings the local head of `branch` to its remote one is no topic
    // on it. It lands the pinned branch itself, like the topics below.
    let itself = |n: &Live| base_name(&n.branch) == branch;
    let on_branch = |n: &Live| {
        n.kind != "gate"
            && base_name(&n.base_ref) == branch
            && (!itself(n) || same_branch(&n.branch, &n.base_ref))
    };
    if ups.iter().any(|&i| on_branch(&lives[i])) {
        let mut linked = false;
        for i in &ups {
            let n = &lives[*i];
            if !on_branch(n) || itself(n) || n.branch.is_empty() {
                continue;
            }
            // Two heads of one repository that both follow its trunk would
            // each wait for the other.
            if n.repo == lives[consumer_idx].repo {
                continue;
            }
            add_edge(edges, &n.id, &cid, "branch");
            linked = true;
        }
        if linked {
            rewrites.push(follow(cid));
        }
        return;
    }
    let topics: Vec<usize> = ups
        .iter()
        .copied()
        .filter(|&i| lives[i].kind != "gate" && same_branch(&lives[i].branch, branch))
        .collect();
    if topics.len() > 1 {
        *exit2 = true;
        let ids: Vec<&str> = topics.iter().map(|i| lives[*i].id.as_str()).collect();
        let line = format!("ambiguous: {}", ids.join(" "));
        reasons.push(line.clone());
        notes.push(line);
        return;
    }
    let Some(up) = topics.first().copied() else {
        return;
    };
    let landed = landed_sha(&lives[up], run);
    let gid = lives[up].id.clone();
    add_edge(edges, &gid, &cid, kind);
    if landed.is_empty() {
        return;
    }
    // The manifest names no branch to replace, and the default branch stays.
    if pin.family == "cargo" && pin.span.is_none() {
        rewrites.push(follow(cid));
        return;
    }
    rewrites.push(Rewrite {
        consumer: cid,
        kind: "branch-sha".into(),
        dep: pin.dep.clone(),
        package: pin.package.clone(),
        old: branch.to_string(),
        new_sha: landed,
        file: pin.file.clone(),
        extra: Vec::new(),
        depth: String::new(),
        url: pin.url.clone(),
        recipes: Vec::new(),
    });
}

fn sh_commit(lines: &mut Vec<String>, paths: &[String], message: &str) -> bool {
    if paths.is_empty() {
        return false;
    }
    let listed = paths
        .iter()
        .map(|p| sh_quote(p))
        .collect::<Vec<_>>()
        .join(" ");
    lines.push(format!("git add -- {listed}"));
    lines.push(format!(
        "if ! git diff --cached --quiet; then git commit -m {}; fi",
        sh_quote(message)
    ));
    true
}

fn sh_replace(lines: &mut Vec<String>, expr: &str, file: &str) {
    let q = sh_quote(file);
    lines.push(format!("sed {} {q} > {q}.new", sh_quote(expr)));
    lines.push(format!("mv {q}.new {q}"));
}

#[allow(clippy::too_many_arguments)]
fn match_pin(
    ws: &Workspace,
    run: &RunFile,
    check: Option<i32>,
    lives: &mut [Live],
    consumer_idx: usize,
    pin: &Pin,
    edges: &mut Vec<(String, String, String)>,
    rewrites: &mut Vec<Rewrite>,
    notes: &mut Vec<String>,
    exit2: &mut bool,
    reasons: &mut Vec<String>,
    online: bool,
) {
    if pin.section.starts_with("patch") && !pin.root {
        notes.push(format!("ignored: {}", pin.file));
        return;
    }
    if pin.path_dep {
        let kept = kept_crate(ws, &pin.dep);
        if pin.section.starts_with("patch") && !kept {
            notes.push(format!("unmarked patch: {}", pin.dep));
        }
        return;
    }
    if pin.family == "registry" {
        let ver = scan::version_key(&pin.version);
        if let Some(g) = find_publish(lives, &pin.dep, &ver) {
            let gid = lives[g].id.clone();
            let cid = lives[consumer_idx].id.clone();
            add_edge(edges, &gid, &cid, "registry");
            if lives[g].done || publish_record(ws, &pin.dep, &ver) || check == Some(0) {
                rewrites.push(Rewrite {
                    consumer: cid,
                    kind: "cargo-ver".into(),
                    dep: pin.dep.clone(),
                    package: pin.package.clone(),
                    old: String::new(),
                    new_sha: String::new(),
                    file: pin.file.clone(),
                    extra: Vec::new(),
                    depth: String::new(),
                    url: String::new(),
                    recipes: Vec::new(),
                });
            }
        }
        return;
    }
    if pin.family == "meson" && pin.section == "wrap-file" {
        let cid = lives[consumer_idx].id.clone();
        let slug = scan::slug(&pin.url);
        let ups: Vec<&Live> = lives
            .iter()
            .filter(|n| slug_hit(n, &slug, &pin.url))
            .collect();
        if !ups.is_empty() {
            // Wait for each head that is to land. A closed, held or gate node
            // beside them says nothing about the archive.
            let open = |n: &&&Live| n.superseded_by.is_empty() && n.pr_state != "closed";
            let landing: Vec<&&Live> = ups
                .iter()
                .filter(open)
                .filter(|n| n.kind != "gate" && n.land)
                .collect();
            let waits: Vec<&&Live> = if landing.is_empty() {
                ups.iter().filter(open).take(1).collect()
            } else {
                landing
            };
            for up in waits {
                if up.repo != lives[consumer_idx].repo {
                    add_edge(edges, &up.id, &cid, "meson");
                }
            }
            if ws.hash_command.is_none() {
                lives[consumer_idx]
                    .refused
                    .push("hash command is absent".into());
            } else {
                rewrites.push(Rewrite {
                    consumer: cid,
                    kind: "hash".into(),
                    dep: pin.dep.clone(),
                    package: pin.package.clone(),
                    old: String::new(),
                    new_sha: String::new(),
                    file: pin.file.clone(),
                    extra: Vec::new(),
                    depth: String::new(),
                    url: String::new(),
                    recipes: Vec::new(),
                });
            }
        } else {
            notes.push(format!("pin unmatched: {}", pin.dep));
        }
        return;
    }
    if let Some(branch) = pin.spec.strip_prefix("branch ") {
        match_branch(
            run,
            lives,
            consumer_idx,
            pin,
            branch.trim(),
            edges,
            rewrites,
            notes,
            exit2,
            reasons,
        );
        return;
    }
    if pin.spec.starts_with("tag ")
        || (pin.family == "meson" && !pin.version.is_empty() && pin.sha.is_empty())
    {
        let tag = pin
            .spec
            .strip_prefix("tag ")
            .unwrap_or(pin.version.as_str())
            .to_string();
        let slug = scan::slug(&pin.url);
        if let Some(g) = find_tag(lives, &slug, &tag) {
            let gid = lives[g].id.clone();
            let cid = lives[consumer_idx].id.clone();
            add_edge(edges, &gid, &cid, "tag");
            // The manifest already names the tag. Only what is computed from its
            // commit has to follow.
            let kind = match pin.family.as_str() {
                "cargo" => "cargo-tag",
                "zig" => "zig",
                _ => "",
            };
            if lives[g].done && !kind.is_empty() {
                rewrites.push(Rewrite {
                    consumer: cid,
                    kind: kind.into(),
                    dep: pin.dep.clone(),
                    package: pin.package.clone(),
                    old: String::new(),
                    new_sha: String::new(),
                    file: pin.file.clone(),
                    extra: Vec::new(),
                    depth: String::new(),
                    url: pin.url.clone(),
                    recipes: Vec::new(),
                });
            }
        }
        return;
    }
    if pin.sha.is_empty() {
        if pin.family == "meson" {
            notes.push(format!("pin unmatched: {}", pin.dep));
        }
        return;
    }
    if is_fix(&ws.fix_sha, &pin.sha) {
        lives[consumer_idx]
            .refused
            .push(format!("fix sha {}", pin.sha));
        return;
    }
    let slug = scan::slug(&pin.url);
    let ups: Vec<usize> = (0..lives.len())
        .filter(|i| slug_hit(&lives[*i], &slug, &pin.url))
        .collect();
    if ups.is_empty() {
        notes.push(format!("pin unmatched: {}", pin.dep));
        return;
    }
    let dir = lives[ups[0]].dir.clone();
    let full = match resolve_pin_sha(&dir, &pin.sha) {
        PinSha::Unique(full) => full,
        PinSha::Missing => {
            lives[consumer_idx]
                .refused
                .push(format!("pin sha absent {}", pin.sha));
            return;
        }
        PinSha::Ambiguous => {
            *exit2 = true;
            reasons.push(format!("ambiguous: {}", pin.sha));
            notes.push(format!("ambiguous: {}", pin.sha));
            return;
        }
    };
    if online {
        let out = gitutil::git(&dir, &["ls-remote", "origin", &full]);
        let on = if out.stdout.contains(&full) {
            "yes"
        } else {
            "no"
        };
        notes.push(format!("on remote: {on} {full}"));
    }
    let tree = gitutil::tree_of(&dir, &full).unwrap_or_default();
    let mut contained = Vec::new();
    for i in &ups {
        let n = &lives[*i];
        if n.head_sha.is_empty() || n.kind == "gate" || !n.covered_by.is_empty() {
            continue;
        }
        let on_head = gitutil::is_ancestor(&dir, &full, &n.head_sha);
        let on_base = !n.base_sha.is_empty() && gitutil::is_ancestor(&dir, &full, &n.base_sha);
        if on_head && !on_base {
            contained.push(*i);
        }
    }
    if contained.len() > 1 {
        if let Some(follow) = ws
            .follows
            .iter()
            .find(|f| full.starts_with(&f.sha) || f.sha == full)
        {
            if let Some(i) = lives.iter().position(|n| n.id == follow.node) {
                contained = vec![i];
            }
        }
    }
    if contained.len() > 1 {
        *exit2 = true;
        let ids: Vec<&str> = contained.iter().map(|i| lives[*i].id.as_str()).collect();
        reasons.push(format!("ambiguous: {}", ids.join(" ")));
        notes.push(format!("ambiguous: {}", ids.join(" ")));
        return;
    }
    if contained.is_empty() {
        let on_base = ups.iter().any(|i| {
            let n = &lives[*i];
            (!n.base_sha.is_empty() && gitutil::is_ancestor(&dir, &full, &n.base_sha))
                || (!n.target_sha.is_empty() && gitutil::is_ancestor(&dir, &full, &n.target_sha))
        });
        let trunks = [
            "refs/heads/develop",
            "refs/heads/main",
            "refs/remotes/origin/develop",
            "refs/remotes/origin/main",
        ];
        let on_named = trunks.iter().any(|name| {
            gitutil::rev(&dir, name)
                .map(|tip| gitutil::is_ancestor(&dir, &full, &tip))
                .unwrap_or(false)
        });
        if on_base || on_named {
            let dev = ups.iter().copied().find(|&i| {
                base_name(&lives[i].base_ref) == "develop"
                    || same_branch(&lives[i].branch, "develop")
            });
            if let Some(dev) = dev {
                notes.push(format!("pin sha: {full}"));
                notes.push(format!("upstream develop: {}", lives[dev].head_sha));
            }
            if let Some(tag) = gitutil::latest_tag(&dir) {
                notes.push(format!("latest tag: {tag}"));
            }
            return;
        }
        let mut hits = Vec::new();
        for i in &ups {
            if lives[*i].kind == "gate" {
                continue;
            }
            if node_has_tree(&lives[*i], &tree, run) {
                hits.push(*i);
            }
        }
        if hits.len() > 1 {
            *exit2 = true;
            let ids: Vec<&str> = hits.iter().map(|i| lives[*i].id.as_str()).collect();
            reasons.push(format!("ambiguous: {}", ids.join(" ")));
            notes.push(format!("ambiguous: {}", ids.join(" ")));
            return;
        }
        if hits.is_empty() {
            let why = if tree.is_empty() {
                "pin sha absent"
            } else {
                "pin on no trunk or planned branch"
            };
            lives[consumer_idx]
                .refused
                .push(format!("{why} {}", pin.sha));
            return;
        }
        contained = hits;
    }
    let up = contained[0];
    let landed = landed_sha(&lives[up], run);
    let gid = lives[up].id.clone();
    let cid = lives[consumer_idx].id.clone();
    let kind = if pin.family == "meson" {
        "meson"
    } else if pin.family == "zig" {
        "zig"
    } else if pin.family == "vendored" {
        "vendored"
    } else {
        "cargo"
    };
    if pin.section.starts_with("patch") && publish_gate_idx(lives, &pin.dep).is_some() {
        let satisfied = publish_satisfied(lives, ws, check, &pin.dep);
        if !satisfied {
            notes.push(format!("patch: {}", pin.dep));
            add_edge(edges, &gid, &cid, kind);
            return;
        }
        let drop = lives[consumer_idx].drop || ws.drop_crate.iter().any(|c| c == &pin.dep);
        if !drop {
            lives[consumer_idx]
                .refused
                .push(format!("git patch {} remains and drop is not set", pin.dep));
            return;
        }
        if let Some(g) = publish_gate_idx(lives, &pin.dep) {
            let gate_id = lives[g].id.clone();
            add_edge(edges, &gate_id, &cid, "registry");
        }
        rewrites.push(Rewrite {
            consumer: cid,
            kind: "drop-table".into(),
            dep: pin.dep.clone(),
            package: pin.package.clone(),
            old: String::new(),
            new_sha: String::new(),
            file: pin.file.clone(),
            extra: Vec::new(),
            depth: String::new(),
            url: String::new(),
            recipes: Vec::new(),
        });
        return;
    }
    if landed == full {
        add_edge(edges, &gid, &cid, kind);
        return;
    }
    if pin.family == "vendored" {
        // The files beside the pin have to be copied with it.
        // The public report prints the notes of a public node.
        if lives[consumer_idx].private || !lives[up].private {
            lives[consumer_idx].notes.push(format!(
                "vendored: {} is at {full}, {gid} is at {landed}",
                pin.file
            ));
        }
        add_edge(edges, &gid, &cid, kind);
        return;
    }
    if !check_companions(lives, consumer_idx, &full) {
        return;
    }
    let extra = companion_paths(lives, consumer_idx, &full);
    let mut recipes = Vec::new();
    if !pin.diff_files.is_empty() {
        let head = lives[consumer_idx].head_sha.clone();
        let cdir = lives[consumer_idx].dir.clone();
        for name in &pin.diff_files {
            notes.push(format!("patch files: {} {name}", pin.file));
            for file in gitutil::list_files(&cdir, &head) {
                if file == pin.file {
                    continue;
                }
                if let Some(text) = gitutil::show_text(&cdir, &head, &file) {
                    if text.contains(name) {
                        recipes.push(file);
                    }
                }
            }
        }
        for r in &recipes {
            notes.push(format!("patch files: {r}"));
        }
        if !lives[up].done {
            notes.push("still required".into());
        }
    }
    if !pin.depth.is_empty() {
        notes.push(format!("depth: {}", pin.depth));
        notes.push(format!(
            "planned:\nrevision = {landed}\ndepth = {}",
            pin.depth
        ));
    }
    let rewrite_kind = if pin.section == "metadata" {
        "meta"
    } else if pin.family == "meson" {
        "meson"
    } else if pin.family == "zig" {
        "zig"
    } else {
        "cargo"
    };
    if pin.section.starts_with("patch") && pin.root {
        notes.push(format!("rewrite: {}", pin.file));
    }
    rewrites.push(Rewrite {
        consumer: cid.clone(),
        kind: rewrite_kind.into(),
        dep: pin.dep.clone(),
        package: pin.package.clone(),
        old: if pin.sha.is_empty() {
            full.clone()
        } else {
            pin.sha.clone()
        },
        new_sha: landed.clone(),
        file: pin.file.clone(),
        extra,
        depth: pin.depth.clone(),
        url: pin.url.clone(),
        recipes: recipes.clone(),
    });
    if pin.family == "meson"
        && lives[up].done
        && (lives[consumer_idx].drop || ws.drop_crate.iter().any(|c| c == &pin.dep))
    {
        rewrites.push(Rewrite {
            consumer: cid.clone(),
            kind: "drop-diff".into(),
            dep: pin.dep.clone(),
            package: pin.package.clone(),
            old: String::new(),
            new_sha: String::new(),
            file: pin.file.clone(),
            extra: pin.diff_files.clone(),
            depth: String::new(),
            url: String::new(),
            recipes,
        });
    }
    add_edge(edges, &gid, &cid, kind);
}

fn kept_crate(ws: &Workspace, name: &str) -> bool {
    if ws.keep.iter().any(|k| k == name) {
        return true;
    }
    ws.crate_policy
        .iter()
        .any(|p| p.crate_name == name && (p.keep.unwrap_or(false) || p.upstream == Some(false)))
}

fn publish_record(ws: &Workspace, crate_name: &str, version: &str) -> bool {
    let v = scan::version_key(version);
    ws.publish
        .iter()
        .any(|p| p.crate_name == crate_name && scan::version_key(&p.version) == v)
}

fn find_publish(lives: &[Live], crate_name: &str, version: &str) -> Option<usize> {
    let v = scan::version_key(version);
    lives.iter().position(|n| {
        n.gate == "publish" && n.crate_name == crate_name && scan::version_key(&n.version) == v
    })
}

fn publish_gate_idx(lives: &[Live], crate_name: &str) -> Option<usize> {
    lives
        .iter()
        .position(|n| n.gate == "publish" && n.crate_name == crate_name)
}

fn publish_satisfied(lives: &[Live], ws: &Workspace, check: Option<i32>, crate_name: &str) -> bool {
    if check == Some(0) {
        return true;
    }
    if let Some(i) = publish_gate_idx(lives, crate_name) {
        if lives[i].done {
            return true;
        }
        if publish_record(ws, crate_name, &lives[i].version) {
            return true;
        }
    }
    false
}

fn find_tag(lives: &[Live], slug: &str, tag: &str) -> Option<usize> {
    lives.iter().position(|n| {
        n.gate == "tag" && n.tag == tag && (n.repo == slug || slug.is_empty() || n.repo.is_empty())
    })
}

fn slug_hit(n: &Live, slug: &str, url: &str) -> bool {
    if slug.is_empty() {
        return false;
    }
    if n.repo == slug {
        return true;
    }
    if !n.url.is_empty() && (scan::slug(&n.url) == slug || url.contains(&n.url)) {
        return true;
    }
    false
}

fn is_fix(list: &[String], sha: &str) -> bool {
    list.iter().any(|f| {
        let f = f.trim();
        sha == f || (f.len() >= 7 && sha.starts_with(f))
    })
}

fn node_has_tree(n: &Live, tree: &str, run: &RunFile) -> bool {
    if tree.is_empty() {
        return false;
    }
    if run
        .done
        .iter()
        .any(|d| d.id == n.id && d.tree.as_deref() == Some(tree))
    {
        return true;
    }
    if n.tree == tree {
        return true;
    }
    for sha in gitutil::commits_on(&n.dir, &n.base_sha, &n.head_sha) {
        if gitutil::tree_of(&n.dir, &sha).as_deref() == Some(tree) {
            return true;
        }
    }
    false
}

fn landed_sha(n: &Live, run: &RunFile) -> String {
    if let Some(d) = run.done.iter().find(|d| d.id == n.id) {
        if let Some(s) = d.sha.clone().or(d.tip.clone()) {
            return s;
        }
    }
    n.head_sha.clone()
}

fn check_companions(lives: &mut [Live], idx: usize, sha: &str) -> bool {
    let paths = lives[idx].companions.clone();
    let dir = lives[idx].dir.clone();
    let head = lives[idx].head_sha.clone();
    for path in paths {
        let text = gitutil::show_text(&dir, &head, &path).unwrap_or_default();
        if !text.contains(sha) {
            lives[idx]
                .refused
                .push(format!("companions disagree {path}"));
            return false;
        }
    }
    true
}

fn companion_paths(lives: &[Live], idx: usize, sha: &str) -> Vec<String> {
    let mut out = Vec::new();
    for path in &lives[idx].companions {
        if let Some(text) = gitutil::show_text(&lives[idx].dir, &lives[idx].head_sha, path) {
            if text.contains(sha) {
                out.push(path.clone());
            }
        }
    }
    out
}

fn apply_claims(
    lives: &mut [Live],
    ws: &Workspace,
    edges: &mut Vec<(String, String, String)>,
    notes: &mut Vec<String>,
    exit2: &mut bool,
    reasons: &mut Vec<String>,
) {
    let mut groups: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    for claim in &ws.claim {
        let Some(n) = lives.iter().find(|n| n.id == claim.node) else {
            continue;
        };
        let target = gitutil::show_text(&n.dir, &n.base_ref, &claim.path).unwrap_or_default();
        let head = gitutil::show_text(&n.dir, &n.head_sha, &claim.path).unwrap_or_default();
        let cur = scan::read_symbol(&target, &claim.symbol).unwrap_or(0);
        let Some(val) = scan::read_symbol(&head, &claim.symbol) else {
            continue;
        };
        if val <= cur {
            notes.push(format!(
                "claim: {} value {val} already on the target",
                claim.node
            ));
            continue;
        }
        groups
            .entry(claim.symbol.clone())
            .or_default()
            .push((claim.node.clone(), val));
    }
    for (_symbol, mut rows) in groups {
        rows.sort_by_key(|r| r.1);
        let mut seen: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        for (id, val) in &rows {
            seen.entry(*val).or_default().push(id.clone());
        }
        let mut conflict = false;
        for (val, ids) in &seen {
            if ids.len() > 1 {
                conflict = true;
                *exit2 = true;
                notes.push(format!("claim conflict: {} value {val}", ids.join(" ")));
                reasons.push(format!("claim conflict {}", ids.join(" ")));
            }
        }
        if conflict {
            continue;
        }
        for (i, (id, val)) in rows.iter().enumerate() {
            if i + 1 < rows.len() {
                notes.push(format!("claim batch: {id} value {val}"));
            } else if rows.len() > 1 {
                notes.push(format!("claim batch: {id} value {val} re-merge"));
            } else {
                notes.push(format!("claim batch: {id} value {val}"));
            }
            if i > 0 {
                add_edge(edges, &rows[i - 1].0, id, "claim");
            }
        }
    }
}

fn apply_contracts(
    lives: &mut [Live],
    ws: &Workspace,
    notes: &mut Vec<String>,
    exit2: &mut bool,
    reasons: &mut Vec<String>,
) {
    for c in &ws.contract {
        if c.compare == "integer" {
            notes.push(format!("ungated: {}", c.consumer));
            continue;
        }
        if c.compare == "exact" {
            let prod = lives.iter().find(|n| n.id == c.producer);
            let cons = lives.iter().find(|n| n.id == c.consumer);
            if let (Some(p), Some(n), Some(pp), Some(ps), Some(cp), Some(cs)) = (
                prod,
                cons,
                c.producer_path.as_ref(),
                c.producer_symbol.as_ref(),
                c.consumer_path.as_ref(),
                c.consumer_symbol.as_ref(),
            ) {
                let pt = gitutil::show_text(&p.dir, &p.head_sha, pp).unwrap_or_default();
                let ct = gitutil::show_text(&n.dir, &n.head_sha, cp).unwrap_or_default();
                let a = scan::read_symbol(&pt, ps);
                let b = scan::read_symbol(&ct, cs);
                notes.push(format!("schema: {pp}"));
                notes.push(format!("schema: {cp}"));
                if let Some(label) = &c.label {
                    notes.push(label.clone());
                }
                if a != b {
                    *exit2 = true;
                    reasons.push(format!("schema mismatch {pp} {cp}"));
                }
            }
            continue;
        }
        if c.compare == "callers" {
            if let Some(n) = lives.iter_mut().find(|n| n.id == c.consumer) {
                let names = gitutil::diff_names(&n.dir, &n.base_sha, &n.head_sha);
                let touches = c.paths.iter().any(|p| names.iter().any(|n| n == p));
                if !touches {
                    n.suppress = true;
                    n.notes.push("caller paths untouched".into());
                }
            }
        }
    }
}

fn apply_records(
    ws: &Workspace,
    lives: &[Live],
    edges: &mut Vec<(String, String, String)>,
    notes: &mut Vec<String>,
    exit2: &mut bool,
    reasons: &mut Vec<String>,
) {
    let Some(rec) = &ws.records else {
        return;
    };
    let hosts = lives
        .iter()
        .filter(|n| n.repo == rec.repo || n.id == rec.repo);
    // Each open head can add a record, and they fork only when read together.
    let revs: Vec<(&Path, String)> = match &rec.rev {
        Some(rev) => hosts
            .take(1)
            .map(|n| (n.dir.as_path(), rev.clone()))
            .collect(),
        None => hosts
            .filter(|n| n.superseded_by.is_empty() && n.pr_state != "closed")
            .map(|n| (n.dir.as_path(), n.head_sha.clone()))
            .collect(),
    };
    let mut kids: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for (dir, rev) in revs {
        for file in gitutil::list_files(dir, &rev) {
            if !file.starts_with(&rec.directory) || !file.ends_with(".json") {
                continue;
            }
            let Some(text) = gitutil::show_text(dir, &rev, &file) else {
                continue;
            };
            let Some(parent) = scan::json_field(&text, &rec.field) else {
                continue;
            };
            let stem = Path::new(&file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            kids.entry(parent).or_default().insert((stem, file));
        }
    }
    for (parent, children) in kids {
        if children.len() > 1 {
            *exit2 = true;
            let paths: Vec<&str> = children.iter().map(|(_, p)| p.as_str()).collect();
            notes.push(format!("supersedes fork: {}", paths.join(" ")));
            reasons.push(format!("supersedes fork {}", paths.join(" ")));
            continue;
        }
        for (child, _) in &children {
            add_edge(edges, &parent, child, "record");
            notes.push(format!("record edge: {parent} -> {child}"));
        }
    }
}

fn note_publish_tags(lives: &[Live], ws: &Workspace, check: Option<i32>, notes: &mut Vec<String>) {
    for n in lives {
        if n.gate != "publish" {
            continue;
        }
        let ver = scan::version_key(&n.version);
        let tag = format!("v{ver}");
        let present = gitutil::tag_exists(&n.dir, &tag) || gitutil::tag_exists(&n.dir, &ver);
        if present {
            notes.push(format!("tag present: {tag}"));
        }
        if publish_record(ws, &n.crate_name, &n.version) {
            notes.push(format!("publish record: {} {}", n.crate_name, n.version));
        } else {
            notes.push(format!("publish record: empty {}", n.crate_name));
        }
        if let Some(code) = check {
            notes.push(format!("publish check: {code}"));
        }
        if present && !publish_record(ws, &n.crate_name, &n.version) && check != Some(0) {
            notes.push("tag is not a publish".into());
        }
    }
}

fn sibling_notes(lives: &[Live], notes: &mut Vec<String>) {
    for i in 0..lives.len() {
        for j in (i + 1)..lives.len() {
            let a = &lives[i];
            let b = &lives[j];
            if a.repo != b.repo || a.kind == "gate" || b.kind == "gate" {
                continue;
            }
            if a.head_sha.is_empty() || b.head_sha.is_empty() {
                continue;
            }
            if gitutil::strict_ancestor(&a.dir, &a.head_sha, &b.head_sha)
                || gitutil::strict_ancestor(&a.dir, &b.head_sha, &a.head_sha)
            {
                continue;
            }
            let (clean, _tree, files) = gitutil::merge_tree(&a.dir, &a.head_sha, &b.head_sha);
            if !clean {
                notes.push(format!(
                    "sibling: {} {} file: {}",
                    a.id,
                    b.id,
                    files.join(" ")
                ));
            }
        }
    }
}

fn restack_notes(lives: &mut [Live]) {
    for i in 0..lives.len() {
        let n = &lives[i];
        if n.lease.is_empty() {
            continue;
        }
        let found: Vec<String> = lives
            .iter()
            .filter(|parent| n.lease != parent.head_sha && stale_stack(n, parent))
            .map(|parent| format!("restack: {} {} {}", n.id, n.lease, parent.head_sha))
            .collect();
        lives[i].notes.extend(found);
    }
}

fn stacked_heads(lives: &mut [Live]) {
    let kids: Vec<(String, String, String)> = lives
        .iter()
        .filter(|n| !n.base_ref.is_empty() && !n.branch.is_empty())
        .map(|n| (n.repo.clone(), n.base_ref.clone(), n.id.clone()))
        .collect();
    for n in lives.iter_mut() {
        if n.branch.is_empty() {
            continue;
        }
        for (repo, base, id) in &kids {
            if repo == &n.repo && same_branch(base, &n.branch) && id != &n.id {
                n.keep_head.push(format!(
                    "{} because stacked pull request {id} still bases on it",
                    n.branch
                ));
            }
        }
    }
}

fn branch_pin_notes(dir: &Path) -> Vec<String> {
    if !gitutil::ref_exists(dir, "main") || !gitutil::ref_exists(dir, "develop") {
        return Vec::new();
    }
    let mut notes = Vec::new();
    for rev in ["develop", "main"] {
        let sha = gitutil::rev(dir, rev).unwrap_or_default();
        for file in gitutil::list_files(dir, rev) {
            if !(file.ends_with("build.zig.zon") || file.ends_with("Cargo.toml")) {
                continue;
            }
            let Some(text) = gitutil::show_text(dir, rev, &file) else {
                continue;
            };
            for hex in hex40(&text) {
                notes.push(format!("{rev} pin: {hex}"));
            }
        }
        let _ = sha;
    }
    notes
}

fn hex40(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_hexdigit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i - start == 40 {
                out.push(chars[start..i].iter().collect());
            }
        } else {
            i += 1;
        }
    }
    out
}

fn cycle_nodes(ids: &[String], edges: &[(String, String)]) -> Vec<String> {
    let mut indeg: BTreeMap<&str, usize> = ids.iter().map(|id| (id.as_str(), 0)).collect();
    let mut adj: BTreeMap<&str, Vec<&str>> =
        ids.iter().map(|id| (id.as_str(), Vec::new())).collect();
    for (from, to) in edges {
        if indeg.contains_key(from.as_str()) && indeg.contains_key(to.as_str()) {
            adj.get_mut(from.as_str()).unwrap().push(to.as_str());
            *indeg.get_mut(to.as_str()).unwrap() += 1;
        }
    }
    let mut q: Vec<&str> = indeg
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(k, _)| *k)
        .collect();
    q.sort_unstable();
    let mut seen = 0usize;
    while let Some(n) = q.pop() {
        seen += 1;
        let mut nexts = adj[n].clone();
        nexts.sort_unstable();
        for m in nexts {
            let d = indeg.get_mut(m).unwrap();
            *d -= 1;
            if *d == 0 {
                q.push(m);
            }
        }
    }
    if seen == ids.len() {
        return Vec::new();
    }
    let mut left: Vec<String> = indeg
        .into_iter()
        .filter(|(_, d)| *d > 0)
        .map(|(k, _)| k.to_string())
        .collect();
    left.sort();
    left
}

fn ready_ids(lives: &[Live], edges: &[(String, String, String)]) -> Vec<String> {
    let mut ids: Vec<String> = lives
        .iter()
        .filter(|n| ready_one(n, lives, edges))
        .map(|n| n.id.clone())
        .collect();
    ids.sort_by(|a, b| {
        let na = lives.iter().find(|n| n.id == *a).unwrap();
        let nb = lives.iter().find(|n| n.id == *b).unwrap();
        na.repo
            .cmp(&nb.repo)
            .then(na.branch.cmp(&nb.branch))
            .then(na.id.cmp(&nb.id))
    });
    ids
}

fn ready_one(n: &Live, lives: &[Live], edges: &[(String, String, String)]) -> bool {
    if n.suppress
        || n.fix
        || !n.superseded_by.is_empty()
        || !n.covered_by.is_empty()
        || !n.refused.is_empty()
    {
        return false;
    }
    let preds_done = edges
        .iter()
        .filter(|(_, to, _)| to == &n.id)
        .all(|(from, _, _)| {
            lives
                .iter()
                .find(|p| p.id == *from)
                .map(|p| p.done)
                .unwrap_or(true)
        });
    if !preds_done {
        return false;
    }
    if n.gate == "publish" {
        return false;
    }
    if n.gate == "tag" {
        return !n.done;
    }
    if !n.land || n.done {
        return false;
    }
    true
}

/// A node this plan is to land, or a tag gate it waits at.
fn schedulable(n: &Live) -> bool {
    !n.done
        && !n.suppress
        && !n.fix
        && n.superseded_by.is_empty()
        && n.covered_by.is_empty()
        && n.refused.is_empty()
        && (n.gate == "tag" || (n.gate != "publish" && n.land))
}

/// Schedulable nodes that wait for a node outside the schedule, directly or
/// through another such node, each with the ids it waits for.
fn waiting<'a>(
    lives: &'a [Live],
    edges: &'a [(String, String, String)],
) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let mut stuck: BTreeSet<&str> = lives
        .iter()
        .filter(|n| !n.done && !schedulable(n))
        .map(|n| n.id.as_str())
        .collect();
    let open: BTreeSet<&str> = lives
        .iter()
        .filter(|n| schedulable(n))
        .map(|n| n.id.as_str())
        .collect();
    let mut out: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    loop {
        let mut grew = false;
        for (from, to, _) in edges {
            if stuck.contains(from.as_str()) && open.contains(to.as_str()) {
                grew |= stuck.insert(to);
                out.entry(to).or_default().insert(from);
            }
        }
        if !grew {
            return out;
        }
    }
}

fn waiting_notes(lives: &mut [Live], edges: &[(String, String, String)]) {
    let why = |p: &Live| {
        if let Some(reason) = p.refused.first() {
            reason.clone()
        } else if !p.superseded_by.is_empty() {
            "superseded".into()
        } else if p.gate == "publish" {
            "not published".into()
        } else if p.suppress {
            "caller paths untouched".into()
        } else if !p.land {
            "land = false".into()
        } else {
            "waits too".to_string()
        }
    };
    let mut notes: Vec<(usize, String)> = Vec::new();
    for (id, parents) in waiting(lives, edges) {
        let Some(i) = lives.iter().position(|n| n.id == id) else {
            continue;
        };
        for p in parents
            .iter()
            .filter_map(|p| lives.iter().find(|n| n.id == *p))
        {
            // The public report prints the notes of a public node.
            notes.push((
                i,
                if p.private && !lives[i].private {
                    "waits for: a private node".into()
                } else {
                    format!("waits for: {} ({})", p.id, why(p))
                },
            ));
        }
    }
    for (i, note) in notes {
        lives[i].notes.push(note);
    }
}

/// Multi-wave topological schedule over all pending, schedulable nodes plus
/// the longest dependency chain (critical path) and maximum parallelism width.
fn compute_wave_schedule(
    lives: &[Live],
    edges: &[(String, String, String)],
) -> (Vec<ScheduleWave>, Vec<String>, usize) {
    let held = waiting(lives, edges);
    let active: Vec<&Live> = lives
        .iter()
        .filter(|n| schedulable(n) && !held.contains_key(n.id.as_str()))
        .collect();
    if active.is_empty() {
        return (Vec::new(), Vec::new(), 0);
    }

    let active_set: BTreeSet<&str> = active.iter().map(|n| n.id.as_str()).collect();
    let mut indeg: BTreeMap<&str, usize> = active_set.iter().map(|&id| (id, 0usize)).collect();
    let mut adj: BTreeMap<&str, Vec<&str>> =
        active_set.iter().map(|&id| (id, Vec::new())).collect();
    let mut preds: BTreeMap<&str, Vec<&str>> =
        active_set.iter().map(|&id| (id, Vec::new())).collect();

    let mut seen_pair: BTreeSet<(&str, &str)> = BTreeSet::new();
    for (from, to, _) in edges {
        let (u, v) = (from.as_str(), to.as_str());
        if active_set.contains(u) && active_set.contains(v) && seen_pair.insert((u, v)) {
            adj.get_mut(u).unwrap().push(v);
            preds.get_mut(v).unwrap().push(u);
            *indeg.get_mut(v).unwrap() += 1;
        }
    }

    let mut level: BTreeMap<&str, usize> = BTreeMap::new();
    let mut best_pred: BTreeMap<&str, &str> = BTreeMap::new();
    let mut ready_q: Vec<&str> = indeg
        .iter()
        .filter(|(_, &d)| d == 0)
        .map(|(&id, _)| id)
        .collect();
    ready_q.sort_unstable();

    let mut order = Vec::with_capacity(active_set.len());
    while let Some(u) = ready_q.first().copied() {
        ready_q.remove(0);
        order.push(u);
        let mut lv = 1usize;
        let mut bp = None;
        for &p in &preds[u] {
            let cand = level[p] + 1;
            if cand > lv || (cand == lv && bp.is_some_and(|old| p < old)) {
                lv = cand;
                bp = Some(p);
            }
        }
        level.insert(u, lv);
        if let Some(p) = bp {
            best_pred.insert(u, p);
        }
        let mut nexts = adj[u].clone();
        nexts.sort_unstable();
        for v in nexts {
            let d = indeg.get_mut(v).unwrap();
            *d -= 1;
            if *d == 0 {
                ready_q.push(v);
                ready_q.sort_unstable();
            }
        }
    }

    if order.is_empty() {
        return (Vec::new(), Vec::new(), 0);
    }

    let mut by_wave: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for &u in &order {
        by_wave.entry(level[u]).or_default().push(u.to_string());
    }
    let mut waves = Vec::with_capacity(by_wave.len());
    let mut max_parallelism = 0usize;
    for (wave, mut nodes) in by_wave {
        nodes.sort();
        max_parallelism = max_parallelism.max(nodes.len());
        waves.push(ScheduleWave { wave, nodes });
    }

    let max_lv = level.values().copied().max().unwrap_or(0);
    let mut critical_path = Vec::new();
    if let Some((&end, _)) = level
        .iter()
        .filter(|(_, &lv)| lv == max_lv)
        .min_by_key(|(&id, _)| id)
    {
        let mut cur = Some(end);
        while let Some(u) = cur {
            critical_path.push(u.to_string());
            cur = best_pred.get(u).copied();
        }
        critical_path.reverse();
    }

    (waves, critical_path, max_parallelism)
}

/// Pairwise in-memory `git merge-tree --write-tree` conflict matrix across
/// concurrent same-repo nodes scheduled in the same wave.
fn detect_cross_conflicts(lives: &[Live], waves: &[ScheduleWave]) -> Vec<ConflictRep> {
    let by_id: BTreeMap<&str, &Live> = lives.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut conflicts = Vec::new();
    for w in waves {
        for i in 0..w.nodes.len() {
            let Some(&a) = by_id.get(w.nodes[i].as_str()) else {
                continue;
            };
            if a.kind == "gate" || a.head_sha.is_empty() {
                continue;
            }
            for j in (i + 1)..w.nodes.len() {
                let Some(&b) = by_id.get(w.nodes[j].as_str()) else {
                    continue;
                };
                if b.kind == "gate" || b.head_sha.is_empty() {
                    continue;
                }
                if a.repo != b.repo || a.dir != b.dir || a.head_sha == b.head_sha {
                    continue;
                }
                let (clean, _tree, files) = gitutil::merge_tree(&a.dir, &a.head_sha, &b.head_sha);
                if !clean {
                    conflicts.push(ConflictRep {
                        a: a.id.clone(),
                        b: b.id.clone(),
                        repo: a.repo.clone(),
                        wave: w.wave,
                        files,
                        private: a.private || b.private,
                    });
                }
            }
        }
    }
    conflicts
}

/// A change of a manifest that a tracked `Cargo.lock` has to follow.
#[derive(Default)]
struct Edit {
    lines: Vec<String>,
    paths: Vec<String>,
    message: String,
    lock: Option<String>,
}

/// The tracked `Cargo.lock` that cargo uses for the manifest `file`: the one of
/// its workspace, else its own.
fn lock_of(dir: &Path, tree: &str, files: &[String], file: &str) -> Option<String> {
    let above = |path: &str| path.rsplit_once('/').map_or("", |(up, _)| up).to_string();
    let beside = |at: &str, name: &str| {
        let path = if at.is_empty() {
            name.to_string()
        } else {
            format!("{at}/{name}")
        };
        files.contains(&path).then_some(path)
    };
    let own = above(file);
    let mut at = own.clone();
    loop {
        let member = own[at.len()..].trim_start_matches('/');
        let root = beside(&at, "Cargo.toml")
            .and_then(|manifest| gitutil::show_text(dir, tree, &manifest))
            .is_some_and(|text| scan::workspace_root_of(&text, member));
        if root {
            return beside(&at, "Cargo.lock");
        }
        if at.is_empty() {
            return beside(&own, "Cargo.lock");
        }
        at = above(&at);
    }
}

fn cargo_update(what: &str, lock: Option<&str>) -> String {
    match lock.and_then(|l| l.strip_suffix("/Cargo.lock")) {
        Some(dir) => format!(
            "cargo update {what} --manifest-path {}",
            sh_quote(&format!("{dir}/Cargo.toml"))
        ),
        None => format!("cargo update {what}"),
    }
}

/// Commit the edits in order. The last edit of each lock brings the lock along:
/// between two bumps the manifests can disagree, and cargo would find no lock.
fn commit_edits(lines: &mut Vec<String>, edits: Vec<Edit>) -> bool {
    let locks: Vec<Option<String>> = edits.iter().map(|e| e.lock.clone()).collect();
    let mut moved = false;
    for (i, mut edit) in edits.into_iter().enumerate() {
        lines.append(&mut edit.lines);
        if let Some(lock) = edit.lock.filter(|_| !locks[i + 1..].contains(&locks[i])) {
            lines.push(cargo_update("--workspace", Some(&lock)));
            edit.paths.push(lock);
        }
        moved |= sh_commit(lines, &edit.paths, &edit.message);
    }
    moved
}

/// Turn each `branch = "NAME"` of a manifest into the landed `rev`, one edit a
/// dependency, each written on top of the ones before it. `from` is the tree that
/// the script has checked out by then.
fn branch_bumps(n: &Live, from: &str, files: &[String], rewrites: &[Rewrite]) -> Vec<Edit> {
    let mut manifests: BTreeMap<&str, Vec<&Rewrite>> = BTreeMap::new();
    for rw in rewrites {
        if rw.consumer == n.id && rw.kind == "branch-sha" {
            manifests.entry(&rw.file).or_default().push(rw);
        }
    }
    let mut edits = Vec::new();
    for (file, bumps) in manifests {
        let shown = gitutil::git(&n.dir, &["show", &format!("{from}:{file}")]);
        if shown.status != 0 {
            continue;
        }
        let mut text = shown.stdout;
        for rw in bumps {
            let mut places: Vec<Range<usize>> = scan::cargo_pins(&text, file)
                .into_iter()
                .filter(|pin| pin.dep == rw.dep && pin.url == rw.url)
                .filter(|pin| {
                    pin.spec
                        .strip_prefix("branch ")
                        .is_some_and(|b| b.trim() == rw.old)
                })
                .filter_map(|pin| pin.span)
                .collect();
            if places.is_empty() {
                continue;
            }
            // From the end, so that the earlier places stay where they are.
            places.sort_by_key(|at| std::cmp::Reverse(at.start));
            for at in places {
                text.replace_range(at, &format!("rev = \"{}\"", rw.new_sha));
            }
            edits.push(Edit {
                lines: vec![format!(
                    "printf '%s' {} > {}",
                    sh_quote(&text),
                    sh_quote(file)
                )],
                paths: vec![file.to_string()],
                message: format!("bump {}", rw.dep),
                lock: lock_of(&n.dir, from, files, file),
            });
        }
    }
    edits
}

fn block_lines(n: &Live, rewrites: &[Rewrite], ws: &Workspace) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "cd {} || exit 1",
        sh_quote(&n.dir.to_string_lossy())
    ));
    if n.gate == "tag" {
        lines.push(format!(
            "printf '%s\\n' {}",
            sh_quote(&format!(
                "kitline: tag gate {} {} is not present",
                n.id, n.tag
            ))
        ));
        return lines;
    }
    let mut from = n.head_sha.clone();
    let mut moved = false;
    if n.sync == "no-ff" && !n.base_ref.is_empty() {
        lines.push(format!("git merge --no-ff {}", sh_quote(&n.base_ref)));
        moved = true;
        // The files then hold the changes of the base too.
        let (clean, tree, _) = gitutil::merge_tree(&n.dir, &n.head_sha, &n.base_ref);
        if clean && !tree.is_empty() {
            from = tree;
        }
    }
    let mine = || rewrites.iter().filter(|r| r.consumer == n.id);
    let files = if mine().next().is_some() {
        gitutil::list_files(&n.dir, &from)
    } else {
        Vec::new()
    };
    // These write whole files, so they go before the bumps that edit in place.
    let mut edits = branch_bumps(n, &from, &files, rewrites);
    for rw in mine() {
        let lock = lock_of(&n.dir, &from, &files, &rw.file);
        let message = format!("bump {}", rw.dep);
        match rw.kind.as_str() {
            "cargo" if !rw.old.is_empty() && !rw.new_sha.is_empty() => {
                let mut edit = Edit {
                    message,
                    ..Edit::default()
                };
                if lock.is_none() {
                    edit.lines
                        .push(cargo_update(&format!("-p {}", sh_quote(&rw.package)), None));
                }
                edit.paths.push(rw.file.clone());
                // Cargo writes the lock. A short rev would also match inside the
                // full commit there.
                let companions = rw.extra.iter().filter(|p| Some(*p) != lock.as_ref());
                edit.paths.extend(companions.cloned());
                let expr = format!("s/{}/{}/g", rw.old, rw.new_sha);
                for p in &edit.paths {
                    sh_replace(&mut edit.lines, &expr, p);
                }
                edit.lock = lock;
                edits.push(edit);
            }
            "cargo-tag" => edits.push(Edit {
                message,
                lock,
                ..Edit::default()
            }),
            "drop-table" => edits.push(Edit {
                lines: vec![
                    "awk 'BEGIN { skip = 0 } /^\\[patch\\.crates-io\\]/ { skip = 1; next } /^\\[/ { skip = 0 } skip == 0 { print }' Cargo.toml > Cargo.toml.new"
                        .into(),
                    "mv Cargo.toml.new Cargo.toml".into(),
                ],
                paths: vec!["Cargo.toml".into()],
                message: "drop patch".into(),
                lock,
            }),
            _ => {}
        }
    }
    moved |= commit_edits(&mut lines, edits);
    for rw in mine() {
        match rw.kind.as_str() {
            // Another node of this clone is checked out next, so an updated lock
            // has to be in this node's commit.
            "cargo" | "cargo-ver" if rw.old.is_empty() || rw.new_sha.is_empty() => {
                let lock = lock_of(&n.dir, &from, &files, &rw.file);
                let what = format!("-p {}", sh_quote(&rw.package));
                lines.push(cargo_update(&what, lock.as_deref()));
                let mut paths = Vec::new();
                if rw.kind == "cargo" {
                    paths.push(rw.file.clone());
                    paths.extend(rw.extra.clone());
                }
                paths.extend(lock);
                moved |= sh_commit(&mut lines, &paths, &format!("bump {}", rw.dep));
            }
            "zig" => {
                let url = if rw.url.is_empty() {
                    String::new()
                } else {
                    format!(" {}", sh_quote(&rw.url))
                };
                lines.push(format!("zig fetch --save={}{url}", sh_quote(&rw.dep)));
                moved |= sh_commit(
                    &mut lines,
                    std::slice::from_ref(&rw.file),
                    &format!("bump {}", rw.dep),
                );
            }
            "meson" => {
                if !rw.depth.is_empty() {
                    lines.push(format!("# depth = {}", sh_quote(&rw.depth)));
                }
                let expr = format!("s/^revision = .*/revision = {}/", rw.new_sha);
                sh_replace(&mut lines, &expr, &rw.file);
                moved |= sh_commit(
                    &mut lines,
                    std::slice::from_ref(&rw.file),
                    &format!("bump {}", rw.dep),
                );
            }
            "hash" => {
                if let Some(cmd) = &ws.hash_command {
                    lines.push(format!("{} {}", sh_quote(cmd), sh_quote(&rw.file)));
                    moved |= sh_commit(
                        &mut lines,
                        std::slice::from_ref(&rw.file),
                        &format!("bump {}", rw.dep),
                    );
                }
            }
            "drop-diff" => {
                sh_replace(&mut lines, "/^diff_files/d", &rw.file);
                let mut paths = vec![rw.file.clone()];
                for recipe in &rw.recipes {
                    for name in &rw.extra {
                        let base = name.rsplit('/').next().unwrap_or(name);
                        sh_replace(&mut lines, &format!("/{base}/d"), recipe);
                    }
                    paths.push(recipe.clone());
                }
                moved |= sh_commit(&mut lines, &paths, &format!("bump {}", rw.dep));
            }
            "meta" => {
                let expr = format!("s/{}/{}/g", rw.old, rw.new_sha);
                sh_replace(&mut lines, &expr, &rw.file);
                moved |= sh_commit(
                    &mut lines,
                    std::slice::from_ref(&rw.file),
                    &format!("bump {}", rw.dep),
                );
            }
            _ => {}
        }
    }
    if n.land && n.kind != "gate" && !n.branch.is_empty() && !n.head_sha.is_empty() {
        let branch_ref = format!("refs/heads/{}", branch_name(&n.branch));
        lines.insert(
            1,
            format!(
                "test \"$(git rev-parse --verify {})\" = {}",
                sh_quote(&branch_ref),
                sh_quote(&n.head_sha)
            ),
        );
        if moved {
            lines.insert(
                2,
                format!("git checkout --detach {}", sh_quote(&n.head_sha)),
            );
            // The commits made here get another hash in a second run, by their date or
            // signature. The remote branch has them when it adds the same trees to the
            // verified head.
            let head = sh_quote(&n.head_sha);
            let trees = |tip: &str| {
                format!("\"$(git log --no-show-signature --topo-order --format=%T {head}..{tip})\"")
            };
            lines.push(format!(
                "if git fetch -q --no-tags origin {} 2>/dev/null && git merge-base --is-ancestor {head} FETCH_HEAD && test {} = {}; then",
                sh_quote(&branch_ref),
                trees("HEAD"),
                trees("FETCH_HEAD")
            ));
            lines.push(format!(
                "printf '%s\\n' {}",
                sh_quote(&format!(
                    "kitline: origin has {} already",
                    branch_name(&n.branch)
                ))
            ));
            lines.push("else".into());
            lines.push(format!(
                "spec=$(printf '%s:%s' \"$(git rev-parse --verify HEAD)\" {})",
                sh_quote(&branch_ref)
            ));
            lines.push("git push origin \"$spec\"".into());
            lines.push("fi".into());
        } else {
            lines.push(format!(
                "git push origin {}",
                sh_quote(&format!("{}:{branch_ref}", n.head_sha))
            ));
        }
    }
    // `gh pr create --head` does not push, and GitHub refuses a head it does not have.
    if n.open_pr && n.pr.is_none() {
        let head = sh_quote(branch_name(&n.branch));
        let base = sh_quote(base_name(&n.base_ref));
        lines.push(format!(
            "prs=$(gh pr list --head {head} --base {base} --state all --json number) || exit 1"
        ));
        lines.push("if ! printf '%s\\n' \"$prs\" | grep -q '\"number\"'; then".into());
        lines.push(format!(
            "gh pr create --head {head} --base {base} --title {head}"
        ));
        lines.push("fi".into());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Workspace;

    fn live_at(dir: &Path, sha: &str) -> Live {
        Live {
            id: "anneal".into(),
            kind: "kit".into(),
            repo: "anneal".into(),
            dir: dir.to_path_buf(),
            branch: "bump".into(),
            base_ref: "develop".into(),
            base_sha: sha.into(),
            target_sha: sha.into(),
            head_sha: sha.into(),
            tree: String::new(),
            lease: sha.into(),
            lease_ok: true,
            claimed_tree: String::new(),
            ahead: 1,
            behind: 0,
            have_counts: true,
            mt_clean: true,
            mt_files: Vec::new(),
            pr: None,
            pr_state: String::new(),
            base_pr: None,
            base_pr_state: String::new(),
            private: false,
            land: false,
            open_pr: false,
            fix: false,
            drop: false,
            merge: String::new(),
            sync: String::new(),
            needs: Vec::new(),
            supersedes: String::new(),
            superseded_by: String::new(),
            covered_by: String::new(),
            companions: Vec::new(),
            generated: Vec::new(),
            gate: String::new(),
            tag: String::new(),
            crate_name: String::new(),
            version: String::new(),
            url: String::new(),
            refused: Vec::new(),
            notes: Vec::new(),
            keep_head: Vec::new(),
            done: false,
            suppress: false,
        }
    }

    #[test]
    fn branch_rewrite_keeps_hostile_ref_text() {
        let dir = std::env::temp_dir().join(format!(
            "kitline-branch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?} {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "develop"]);
        git(&["config", "user.email", "rgoswami@ieee.org"]);
        git(&["config", "user.name", "Rohit Goswami"]);
        git(&["config", "commit.gpgsign", "false"]);
        let branch = "/&.|*[]\\\n";
        let url = "https://github.com/example/topic";
        let body = format!(
            "[dependencies]\ntopic = {{ git = \"{url}\", branch = {} }}\n",
            toml::Value::String(branch.into())
        );
        fs::write(dir.join("Cargo.toml"), &body).unwrap();
        git(&["add", "Cargo.toml"]);
        git(&["commit", "-qm", "pin"]);
        git(&["checkout", "-q", "-b", "bump"]);
        let out = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&dir)
            .output()
            .unwrap();
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let new_sha = "0123456789abcdef0123456789abcdef01234567";
        let rw = Rewrite {
            consumer: "anneal".into(),
            kind: "branch-sha".into(),
            dep: "topic".into(),
            package: "topic".into(),
            old: branch.trim().to_string(),
            new_sha: new_sha.into(),
            file: "Cargo.toml".into(),
            extra: Vec::new(),
            depth: String::new(),
            url: url.into(),
            recipes: Vec::new(),
        };
        let ws: Workspace = toml::from_str("").unwrap();
        let lines = block_lines(&live_at(&dir, &sha), &[rw], &ws);
        let mut text = String::from("#!/bin/sh\nset -eu\n");
        for line in &lines {
            text.push_str(line);
            text.push('\n');
        }
        assert!(!text.contains("sed "), "{text}");
        let script = dir.join("run.sh");
        fs::write(&script, &text).unwrap();
        let ran = Command::new("sh").arg(&script).status().unwrap();
        assert!(ran.success(), "{text}");
        let got = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
        assert_eq!(
            got,
            format!("[dependencies]\ntopic = {{ git = \"{url}\", rev = \"{new_sha}\" }}\n")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_tickets_adds_directed_exact_token_edges() {
        let mut a = live_at(Path::new("."), "1");
        a.id = "a".into();
        let mut ab = live_at(Path::new("."), "2");
        ab.id = "ab".into();
        let mut b = live_at(Path::new("."), "3");
        b.id = "b".into();
        let mut c = live_at(Path::new("."), "4");
        c.id = "c".into();
        let lives = vec![a, ab, b, c];
        let org = "\
* TODO Land b after ab
:PROPERTIES:
:DEPENDS: ab
:ID: b
:END:

* TODO a blocks c
:PROPERTIES:
:ID: a
:BLOCKS: c
:END:
";
        let mut edges = Vec::new();
        scan_tickets_text(org, &lives, &mut edges);
        assert_eq!(
            edges,
            vec![
                ("ab".to_string(), "b".to_string(), "needs".to_string()),
                ("a".to_string(), "c".to_string(), "needs".to_string()),
            ]
        );
    }

    #[test]
    fn wave_schedule_and_pairwise_cross_node_merge_tree_conflict() {
        let dir = std::env::temp_dir().join(format!(
            "kitline-cross-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?} {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "rgoswami@ieee.org"]);
        run_git(&["config", "user.name", "Rohit Goswami"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        fs::write(dir.join("shared.txt"), "base\n").unwrap();
        run_git(&["add", "shared.txt"]);
        run_git(&["commit", "-qm", "base"]);

        // Branch A edits shared.txt -> "branch-a"
        run_git(&["checkout", "-q", "-b", "feat-a", "main"]);
        fs::write(dir.join("shared.txt"), "branch-a\n").unwrap();
        run_git(&["add", "shared.txt"]);
        run_git(&["commit", "-qm", "feat-a"]);
        let sha_a = run_git(&["rev-parse", "HEAD"]);

        // Branch B edits shared.txt -> "branch-b" (clean vs main, conflicts with feat-a!)
        run_git(&["checkout", "-q", "-b", "feat-b", "main"]);
        fs::write(dir.join("shared.txt"), "branch-b\n").unwrap();
        run_git(&["add", "shared.txt"]);
        run_git(&["commit", "-qm", "feat-b"]);
        let sha_b = run_git(&["rev-parse", "HEAD"]);

        // Branch C touches disjoint.txt and depends on feat-a -> lands in wave 2
        run_git(&["checkout", "-q", "-b", "feat-c", "main"]);
        fs::write(dir.join("disjoint.txt"), "only-c\n").unwrap();
        run_git(&["add", "disjoint.txt"]);
        run_git(&["commit", "-qm", "feat-c"]);
        let sha_c = run_git(&["rev-parse", "HEAD"]);

        let mut a = live_at(&dir, &sha_a);
        a.id = "feat-a".into();
        a.land = true;
        let mut b = live_at(&dir, &sha_b);
        b.id = "feat-b".into();
        b.land = true;
        let mut c = live_at(&dir, &sha_c);
        c.id = "feat-c".into();
        c.land = true;

        let lives = vec![a, b, c];
        let edges = vec![("feat-a".into(), "feat-c".into(), "needs".into())];
        let (waves, cp, max_par) = compute_wave_schedule(&lives, &edges);
        assert_eq!(waves.len(), 2);
        assert_eq!(waves[0].nodes, vec!["feat-a", "feat-b"]);
        assert_eq!(waves[1].nodes, vec!["feat-c"]);
        assert_eq!(cp, vec!["feat-a", "feat-c"]);
        assert_eq!(max_par, 2);

        let conflicts = detect_cross_conflicts(&lives, &waves);
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        assert_eq!(conflicts[0].a, "feat-a");
        assert_eq!(conflicts[0].b, "feat-b");
        assert_eq!(conflicts[0].wave, 1);
        assert!(conflicts[0].files.iter().any(|f| f == "shared.txt"));
        let _ = fs::remove_dir_all(&dir);
    }
}
