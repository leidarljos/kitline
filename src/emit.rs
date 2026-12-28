#[derive(Clone, Debug, Default)]
pub struct NodeRep {
    pub id: String,
    pub kind: String,
    pub repo: String,
    pub branch: String,
    pub base_ref: String,
    pub base_sha: String,
    pub head_sha: String,
    pub lease: String,
    pub lease_match: String,
    pub tree: String,
    pub claimed_tree: String,
    pub ahead: String,
    pub behind: String,
    pub merge_tree: String,
    pub merge_files: String,
    pub pr: String,
    pub pr_state: String,
    pub base_pr: String,
    pub base_pr_state: String,
    pub superseded_by: String,
    pub supersedes: String,
    pub landed: String,
    pub refused: Vec<String>,
    pub notes: Vec<String>,
    pub merge: String,
    pub private: bool,
    pub keep_head: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct EdgeRep {
    pub from: String,
    pub to: String,
    pub kind: String,
}

#[derive(Clone, Debug)]
pub struct PinRep {
    pub consumer: String,
    pub file: String,
    pub line: usize,
    pub spec: String,
    pub dep: String,
    pub note: String,
    pub private: bool,
}

#[derive(Clone, Debug)]
pub struct Block {
    pub id: String,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduleWave {
    pub wave: usize,
    pub nodes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictRep {
    pub a: String,
    pub b: String,
    pub repo: String,
    pub wave: usize,
    pub files: Vec<String>,
    pub private: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub exit: i32,
    pub reasons: Vec<String>,
    pub nodes: Vec<NodeRep>,
    pub edges: Vec<EdgeRep>,
    pub pins: Vec<PinRep>,
    pub notes: Vec<String>,
    /// The ids of the ready nodes, one list per batch.
    pub batches: Vec<Vec<String>>,
    pub waves: Vec<ScheduleWave>,
    pub critical_path: Vec<String>,
    pub max_parallelism: usize,
    pub conflicts: Vec<ConflictRep>,
    pub blocks: Vec<Block>,
    pub ci: String,
    pub manuals: Vec<String>,
    pub script: String,
    pub write_script: bool,
}

/// The text of the report. The public one leaves out what belongs to private
/// nodes. Lines that also stand for public nodes keep their text, with the
/// names of private nodes and repositories replaced.
pub fn render(rep: &Report, public: bool) -> String {
    let text = render_lines(rep, public);
    if !public {
        return text;
    }
    private_names(rep)
        .iter()
        .fold(text, |text, name| hide_name(&text, name))
}

pub fn batch_line(index: usize, ids: &[&str]) -> String {
    format!("batch {} unordered: {}", index + 1, ids.join(", "))
}

/// Ids and repositories of private nodes that no public node uses, the longest
/// first.
fn private_names(rep: &Report) -> Vec<&str> {
    let names = |private: bool| {
        rep.nodes
            .iter()
            .filter(move |n| n.private == private)
            .flat_map(|n| [n.id.as_str(), n.repo.as_str()])
    };
    let mut hidden: Vec<&str> = names(true)
        .filter(|name| !name.is_empty() && !names(false).any(|public| public == *name))
        .collect();
    hidden.sort_by_key(|name| (std::cmp::Reverse(name.len()), *name));
    hidden.dedup();
    hidden
}

/// `text` with each whole `name` replaced. `app` is not a part of `app-docs`,
/// but it is a part of `org/app.git`.
fn hide_name(text: &str, name: &str) -> String {
    let inside = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (at, _) in text.match_indices(name) {
        let end = at + name.len();
        out.push_str(&text[done..at]);
        let whole = !text[..at].ends_with(inside) && !text[end..].starts_with(inside);
        out.push_str(if whole { "(private)" } else { name });
        done = end;
    }
    out.push_str(&text[done..]);
    out
}

fn render_lines(rep: &Report, public: bool) -> String {
    let shown = |id: &str| !public || !rep.nodes.iter().any(|n| n.id == id && n.private);
    let mut s = String::new();
    s.push_str("#+title: kitline report\n#+options: toc:nil num:nil ^:{}\n\n");
    s.push_str(&format!("* Summary\n\nexit: {}\n", rep.exit));
    if !rep.ci.is_empty() {
        s.push_str(&format!("ci: {}\n", rep.ci));
    }
    for r in &rep.reasons {
        s.push_str(&format!("reason: {r}\n"));
    }
    s.push('\n');
    s.push_str("* Nodes\n\n");
    for n in &rep.nodes {
        if public && n.private {
            continue;
        }
        s.push_str(&format!("** {}\n\n", n.id.replace(['\n', '\r'], " ")));
        s.push_str(&format!("kind: {}\n", n.kind));
        s.push_str(&format!("repo: {}\n", n.repo));
        s.push_str(&format!("branch: {}\n", n.branch));
        s.push_str(&format!("base ref: {}\n", n.base_ref));
        s.push_str(&format!("base sha: {}\n", n.base_sha));
        s.push_str(&format!("head sha: {}\n", n.head_sha));
        s.push_str(&format!("lease: {}\n", n.lease));
        s.push_str(&format!("lease match: {}\n", n.lease_match));
        s.push_str(&format!("tree: {}\n", n.tree));
        if !n.claimed_tree.is_empty() {
            s.push_str(&format!("claimed tree: {}\n", n.claimed_tree));
        }
        if !n.ahead.is_empty() {
            s.push_str(&format!("ahead: {}\n", n.ahead));
            s.push_str(&format!("behind: {}\n", n.behind));
        }
        if !n.merge_tree.is_empty() {
            s.push_str(&format!("merge-tree: {}\n", n.merge_tree));
        }
        if !n.merge_files.is_empty() {
            s.push_str(&format!("merge-tree files: {}\n", n.merge_files));
        }
        if !n.pr.is_empty() {
            s.push_str(&format!("pr: {}\n", n.pr));
        }
        if !n.pr_state.is_empty() {
            s.push_str(&format!("pr state: {}\n", n.pr_state));
        }
        if !n.base_pr.is_empty() {
            s.push_str(&format!("base pr: {}\n", n.base_pr));
        }
        if !n.base_pr_state.is_empty() {
            s.push_str(&format!("base pr state: {}\n", n.base_pr_state));
        }
        if !n.superseded_by.is_empty() {
            s.push_str(&format!("superseded-by: {}\n", n.superseded_by));
        }
        if !n.supersedes.is_empty() {
            s.push_str(&format!("supersedes: {}\n", n.supersedes));
        }
        s.push_str(&format!("landed: {}\n", n.landed));
        if !n.merge.is_empty() {
            s.push_str(&format!("merge: {}\n", n.merge));
        }
        for k in &n.keep_head {
            s.push_str(&format!("keep head: {k}\n"));
        }
        for r in &n.refused {
            s.push_str(&format!("refused: {r}\n"));
        }
        for note in &n.notes {
            s.push_str(&format!("{note}\n"));
        }
        s.push('\n');
    }
    s.push_str("* Edges\n\n");
    for e in &rep.edges {
        if public {
            let from_priv = rep.nodes.iter().any(|n| n.id == e.from && n.private);
            let to_priv = rep.nodes.iter().any(|n| n.id == e.to && n.private);
            if from_priv || to_priv {
                continue;
            }
        }
        s.push_str(&format!("edge: {} -> {} {}\n", e.from, e.to, e.kind));
    }
    s.push('\n');
    s.push_str("* Pins\n\n");
    for p in &rep.pins {
        if public && p.private {
            continue;
        }
        s.push_str(&format!(
            "pin: {} {}:{} spec: {} dep: {}\n",
            p.consumer, p.file, p.line, p.spec, p.dep
        ));
        if !p.note.is_empty() {
            s.push_str(&format!("{}\n", p.note));
        }
    }
    s.push('\n');
    let visible_batches: Vec<(usize, Vec<&str>)> = rep
        .batches
        .iter()
        .map(|ids| {
            ids.iter()
                .map(String::as_str)
                .filter(|id| shown(id))
                .collect()
        })
        .enumerate()
        .filter(|(_, ids): &(usize, Vec<&str>)| !ids.is_empty())
        .collect();
    if !visible_batches.is_empty() {
        s.push_str("* Batches\n\n");
        for (i, ids) in &visible_batches {
            s.push_str(&format!("{}\n", batch_line(*i, ids)));
        }
        s.push('\n');
    }
    if !rep.waves.is_empty() {
        let visible_waves: Vec<(usize, Vec<&str>)> = rep
            .waves
            .iter()
            .map(|w| {
                let ids: Vec<&str> = w
                    .nodes
                    .iter()
                    .map(String::as_str)
                    .filter(|id| shown(id))
                    .collect();
                (w.wave, ids)
            })
            .filter(|(_, ids)| !ids.is_empty())
            .collect();
        if !visible_waves.is_empty() {
            s.push_str("* Schedule\n\n");
            let parallelism = if public {
                visible_waves
                    .iter()
                    .map(|(_, ids)| ids.len())
                    .max()
                    .unwrap_or(0)
            } else {
                rep.max_parallelism
            };
            s.push_str(&format!(
                "waves: {} max parallelism: {}\n",
                visible_waves.len(),
                parallelism
            ));
            let hide_cp = public
                && rep
                    .critical_path
                    .iter()
                    .any(|id| rep.nodes.iter().any(|n| &n.id == id && n.private));
            if !hide_cp && !rep.critical_path.is_empty() {
                s.push_str(&format!(
                    "critical path: {}\n",
                    rep.critical_path.join(" -> ")
                ));
            }
            for (wave, ids) in visible_waves {
                s.push_str(&format!("wave {wave}: {}\n", ids.join(", ")));
            }
            s.push('\n');
        }
    }
    let visible_conflicts: Vec<&ConflictRep> = rep
        .conflicts
        .iter()
        .filter(|c| !public || !c.private)
        .collect();
    if !visible_conflicts.is_empty() {
        s.push_str("* Cross-Node Conflicts\n\n");
        for c in visible_conflicts {
            let files = if c.files.is_empty() {
                String::new()
            } else {
                format!(" files: {}", c.files.join(" "))
            };
            s.push_str(&format!(
                "conflict wave {}: {} x {} repo: {}{}\n",
                c.wave, c.a, c.b, c.repo, files
            ));
        }
        s.push('\n');
    }
    if !rep.notes.is_empty() {
        s.push_str("* Notes\n\n");
        for n in &rep.notes {
            s.push_str(&format!("{n}\n"));
        }
        s.push('\n');
    }
    if !rep.manuals.is_empty() {
        s.push_str("* Manual\n\n");
        for m in &rep.manuals {
            s.push_str(&format!("manual: {m}\n"));
        }
        s.push('\n');
    }
    if !rep.blocks.is_empty() {
        s.push_str("* Commands\n\n");
        for b in &rep.blocks {
            let priv_node = rep.nodes.iter().any(|n| n.id == b.id && n.private);
            if public && priv_node {
                continue;
            }
            let name = b.id.replace(['\n', '\r'], " ");
            s.push_str(&format!("command block: {name}\n"));
            for line in &b.lines {
                s.push_str(line);
                s.push('\n');
            }
            s.push('\n');
        }
    }
    s
}

pub fn script_of(blocks: &[Block]) -> String {
    let mut s = String::from("#!/bin/sh\nset -eu\n");
    for b in blocks {
        let name = b.id.replace(['\n', '\r'], " ");
        s.push_str(&format!("\n# node: {}\n", sh_quote(&name)));
        for line in &b.lines {
            s.push_str(line);
            s.push('\n');
        }
    }
    s.push('\n');
    s
}

pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_schedule_does_not_join_across_a_hidden_step() {
        let report = Report {
            nodes: vec![NodeRep {
                private: true,
                id: "hidden".into(),
                ..Default::default()
            }],
            waves: vec![ScheduleWave {
                wave: 1,
                nodes: vec!["visible".into(), "hidden".into()],
            }],
            critical_path: vec!["visible".into(), "hidden".into(), "end".into()],
            max_parallelism: 2,
            ..Default::default()
        };
        let public = render(&report, true);
        assert!(public.contains("max parallelism: 1"));
        assert!(!public.contains("hidden"));
        assert!(!public.contains("critical path:"));
        let full = render(&report, false);
        assert!(full.contains("max parallelism: 2"));
        assert!(full.contains("visible -> hidden -> end"));
    }

    #[test]
    fn node_names_stay_within_one_comment_or_heading() {
        let report = Report {
            nodes: vec![NodeRep {
                id: "one\n* extra".into(),
                ..Default::default()
            }],
            blocks: vec![Block {
                id: "two\r\nextra".into(),
                lines: vec!["true".into()],
            }],
            ..Default::default()
        };
        assert!(!render(&report, false).contains("\n* extra"));
        let script = script_of(&report.blocks);
        assert!(!script.contains("\nextra"));
        assert!(!script.contains('\r'));
        assert!(script.lines().any(|line| line == "true"));
    }
}
