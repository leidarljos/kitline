//! Cap'n Proto wire codecs for kitline CLI and library data structures.

use capnp::message::{Builder, ReaderOptions};
use capnp::serialize;

use crate::error::{Error, Result};
use crate::kitline_capnp;

/// Origin of a commit identity reported by `kitline track`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireTrackSource {
    None,
    ChangeId,
    PatchId,
}

impl From<WireTrackSource> for kitline_capnp::TrackSource {
    fn from(value: WireTrackSource) -> Self {
        match value {
            WireTrackSource::None => Self::None,
            WireTrackSource::ChangeId => Self::ChangeId,
            WireTrackSource::PatchId => Self::PatchId,
        }
    }
}

impl From<kitline_capnp::TrackSource> for WireTrackSource {
    fn from(value: kitline_capnp::TrackSource) -> Self {
        match value {
            kitline_capnp::TrackSource::None => Self::None,
            kitline_capnp::TrackSource::ChangeId => Self::ChangeId,
            kitline_capnp::TrackSource::PatchId => Self::PatchId,
        }
    }
}

/// Wire payload for `kitline stamp --capnp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireStampResult {
    pub id: String,
    pub message: String,
    pub added: bool,
}

/// Wire payload for `kitline track --capnp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireTrackResult {
    pub rev: String,
    pub commit_sha: String,
    pub id: String,
    pub source: WireTrackSource,
    pub found: bool,
}

/// Wire payload for `kitline kit make|verify --capnp`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireKitSummary {
    pub deed: String,
    pub base: String,
    pub tip: String,
    pub rev: String,
    pub stored: bool,
    pub dir: String,
}

/// Triage bucket tag on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireTriageBucket {
    Keep,
    Drop,
    Rebase,
    Rest,
    Unsorted,
}

impl From<WireTriageBucket> for kitline_capnp::TriageBucket {
    fn from(value: WireTriageBucket) -> Self {
        match value {
            WireTriageBucket::Keep => Self::Keep,
            WireTriageBucket::Drop => Self::Drop,
            WireTriageBucket::Rebase => Self::Rebase,
            WireTriageBucket::Rest => Self::Rest,
            WireTriageBucket::Unsorted => Self::Unsorted,
        }
    }
}

impl From<kitline_capnp::TriageBucket> for WireTriageBucket {
    fn from(value: kitline_capnp::TriageBucket) -> Self {
        match value {
            kitline_capnp::TriageBucket::Keep => Self::Keep,
            kitline_capnp::TriageBucket::Drop => Self::Drop,
            kitline_capnp::TriageBucket::Rebase => Self::Rebase,
            kitline_capnp::TriageBucket::Rest => Self::Rest,
            kitline_capnp::TriageBucket::Unsorted => Self::Unsorted,
        }
    }
}

/// One graded head in a `TriagePlan`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireTriageRow {
    pub branch: Vec<u8>,
    pub sha: String,
    pub base: String,
    pub ahead: u64,
    pub behind: u64,
    pub author_old: String,
    pub author_new: String,
    pub author_new_epoch: i64,
    pub grade: String,
    pub bucket: WireTriageBucket,
    pub check: String,
    pub evidence: String,
    pub applies: String,
    pub conflicts: String,
    pub dropped: String,
    pub reason: String,
    pub builds: String,
}

/// Wire payload for `kitline triage --capnp` / `--capnp-out`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireTriagePlan {
    pub repo: String,
    pub trunk: String,
    pub remote: String,
    pub trunk_sha: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub snapshot: String,
    pub version: String,
    pub rows: Vec<WireTriageRow>,
    pub stacks: u64,
    pub order_count: u64,
    pub runs_count: u64,
    pub order_lines: Vec<String>,
}

/// Outcome of trying to land one graded head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireLandVerdict {
    Landed,
    NotUseful,
    Unresolved,
    TestFailed,
    CommitFailed,
    PushFailed,
}

impl From<WireLandVerdict> for kitline_capnp::LandVerdict {
    fn from(value: WireLandVerdict) -> Self {
        match value {
            WireLandVerdict::Landed => Self::Landed,
            WireLandVerdict::NotUseful => Self::NotUseful,
            WireLandVerdict::Unresolved => Self::Unresolved,
            WireLandVerdict::TestFailed => Self::TestFailed,
            WireLandVerdict::CommitFailed => Self::CommitFailed,
            WireLandVerdict::PushFailed => Self::PushFailed,
        }
    }
}

impl From<kitline_capnp::LandVerdict> for WireLandVerdict {
    fn from(value: kitline_capnp::LandVerdict) -> Self {
        match value {
            kitline_capnp::LandVerdict::Landed => Self::Landed,
            kitline_capnp::LandVerdict::NotUseful => Self::NotUseful,
            kitline_capnp::LandVerdict::Unresolved => Self::Unresolved,
            kitline_capnp::LandVerdict::TestFailed => Self::TestFailed,
            kitline_capnp::LandVerdict::CommitFailed => Self::CommitFailed,
            kitline_capnp::LandVerdict::PushFailed => Self::PushFailed,
        }
    }
}

/// One branch in a landing report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireLandRow {
    pub branch: String,
    pub verdict: WireLandVerdict,
    pub commit_sha: String,
    pub detail: String,
}

/// Wire payload for a landing report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireLandReport {
    pub repo: String,
    pub trunk: String,
    pub remote: String,
    pub trunk_before: String,
    pub trunk_after: String,
    pub rows: Vec<WireLandRow>,
}

/// One node in a workspace landing `PlanReport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WirePlanNode {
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

/// One directed dependency edge in a workspace landing `PlanReport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WirePlanEdge {
    pub from: String,
    pub to: String,
    pub kind: String,
}

/// One scanned pin in a workspace landing `PlanReport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WirePlanPin {
    pub consumer: String,
    pub file: String,
    pub line: u64,
    pub spec: String,
    pub dep: String,
    pub note: String,
    pub private: bool,
}

/// One script command block in a workspace landing `PlanReport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WirePlanBlock {
    pub id: String,
    pub lines: Vec<String>,
}

/// Wire payload for `kitline --workspace ... --capnp-out FILE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WirePlanReport {
    pub exit_code: i32,
    pub reasons: Vec<String>,
    pub nodes: Vec<WirePlanNode>,
    pub edges: Vec<WirePlanEdge>,
    pub pins: Vec<WirePlanPin>,
    pub notes: Vec<String>,
    pub batches: Vec<String>,
    pub blocks: Vec<WirePlanBlock>,
    pub ci: String,
    pub manuals: Vec<String>,
    pub script: String,
    pub write_script: bool,
}

fn capnp_err(err: capnp::Error) -> Error {
    Error::Kit(format!("capnp: {err}"))
}

fn utf8_err(err: std::str::Utf8Error) -> Error {
    Error::Kit(format!("capnp utf-8: {err}"))
}

fn enum_err(err: capnp::NotInSchema) -> Error {
    Error::Kit(format!("capnp enum: {err}"))
}

fn read_text(r: capnp::Result<capnp::text::Reader<'_>>) -> Result<String> {
    let text = r.map_err(capnp_err)?;
    text.to_str().map(str::to_string).map_err(utf8_err)
}

fn write_text_list(mut list: capnp::text_list::Builder<'_>, items: &[String]) {
    for (idx, item) in items.iter().enumerate() {
        list.set(idx as u32, item.as_str());
    }
}

fn read_text_list(r: capnp::Result<capnp::text_list::Reader<'_>>) -> Result<Vec<String>> {
    let list = r.map_err(capnp_err)?;
    let mut out = Vec::with_capacity(list.len() as usize);
    for idx in 0..list.len() {
        out.push(read_text(list.get(idx))?);
    }
    Ok(out)
}

pub fn encode_stamp_result(value: &WireStampResult) -> Vec<u8> {
    let mut msg = Builder::new_default();
    {
        let mut root = msg.init_root::<kitline_capnp::stamp_result::Builder<'_>>();
        root.set_id(&value.id);
        root.set_message(&value.message);
        root.set_added(value.added);
    }
    serialize::write_message_to_words(&msg)
}

pub fn decode_stamp_result(bytes: &[u8]) -> Result<WireStampResult> {
    let mut slice = bytes;
    let reader = serialize::read_message_from_flat_slice(&mut slice, ReaderOptions::new())
        .map_err(capnp_err)?;
    let root = reader
        .get_root::<kitline_capnp::stamp_result::Reader<'_>>()
        .map_err(capnp_err)?;
    Ok(WireStampResult {
        id: read_text(root.get_id())?,
        message: read_text(root.get_message())?,
        added: root.get_added(),
    })
}

pub fn encode_track_result(value: &WireTrackResult) -> Vec<u8> {
    let mut msg = Builder::new_default();
    {
        let mut root = msg.init_root::<kitline_capnp::track_result::Builder<'_>>();
        root.set_rev(&value.rev);
        root.set_commit_sha(&value.commit_sha);
        root.set_id(&value.id);
        root.set_source(value.source.into());
        root.set_found(value.found);
    }
    serialize::write_message_to_words(&msg)
}

pub fn decode_track_result(bytes: &[u8]) -> Result<WireTrackResult> {
    let mut slice = bytes;
    let reader = serialize::read_message_from_flat_slice(&mut slice, ReaderOptions::new())
        .map_err(capnp_err)?;
    let root = reader
        .get_root::<kitline_capnp::track_result::Reader<'_>>()
        .map_err(capnp_err)?;
    Ok(WireTrackResult {
        rev: read_text(root.get_rev())?,
        commit_sha: read_text(root.get_commit_sha())?,
        id: read_text(root.get_id())?,
        source: root.get_source().map_err(enum_err)?.into(),
        found: root.get_found(),
    })
}

pub fn encode_kit_summary(value: &WireKitSummary) -> Vec<u8> {
    let mut msg = Builder::new_default();
    {
        let mut root = msg.init_root::<kitline_capnp::kit_summary::Builder<'_>>();
        root.set_deed(&value.deed);
        root.set_base(&value.base);
        root.set_tip(&value.tip);
        root.set_rev(&value.rev);
        root.set_stored(value.stored);
        root.set_dir(&value.dir);
    }
    serialize::write_message_to_words(&msg)
}

pub fn decode_kit_summary(bytes: &[u8]) -> Result<WireKitSummary> {
    let mut slice = bytes;
    let reader = serialize::read_message_from_flat_slice(&mut slice, ReaderOptions::new())
        .map_err(capnp_err)?;
    let root = reader
        .get_root::<kitline_capnp::kit_summary::Reader<'_>>()
        .map_err(capnp_err)?;
    Ok(WireKitSummary {
        deed: read_text(root.get_deed())?,
        base: read_text(root.get_base())?,
        tip: read_text(root.get_tip())?,
        rev: read_text(root.get_rev())?,
        stored: root.get_stored(),
        dir: read_text(root.get_dir())?,
    })
}

pub fn encode_triage_plan(value: &WireTriagePlan) -> Vec<u8> {
    let mut msg = Builder::new_default();
    {
        let mut root = msg.init_root::<kitline_capnp::triage_plan::Builder<'_>>();
        root.set_repo(&value.repo);
        root.set_trunk(&value.trunk);
        root.set_remote(&value.remote);
        root.set_trunk_sha(&value.trunk_sha);
        write_text_list(
            root.reborrow().init_include(value.include.len() as u32),
            &value.include,
        );
        write_text_list(
            root.reborrow().init_exclude(value.exclude.len() as u32),
            &value.exclude,
        );
        root.set_snapshot(&value.snapshot);
        root.set_version(&value.version);
        {
            let mut rows = root.reborrow().init_rows(value.rows.len() as u32);
            for (idx, row) in value.rows.iter().enumerate() {
                let mut dst = rows.reborrow().get(idx as u32);
                dst.set_branch(&row.branch);
                dst.set_sha(&row.sha);
                dst.set_base(&row.base);
                dst.set_ahead(row.ahead);
                dst.set_behind(row.behind);
                dst.set_author_old(&row.author_old);
                dst.set_author_new(&row.author_new);
                dst.set_author_new_epoch(row.author_new_epoch);
                dst.set_grade(&row.grade);
                dst.set_bucket(row.bucket.into());
                dst.set_check(&row.check);
                dst.set_evidence(&row.evidence);
                dst.set_applies(&row.applies);
                dst.set_conflicts(&row.conflicts);
                dst.set_dropped(&row.dropped);
                dst.set_reason(&row.reason);
                dst.set_builds(&row.builds);
            }
        }
        root.set_stacks(value.stacks);
        root.set_order_count(value.order_count);
        root.set_runs_count(value.runs_count);
        write_text_list(
            root.reborrow()
                .init_order_lines(value.order_lines.len() as u32),
            &value.order_lines,
        );
    }
    serialize::write_message_to_words(&msg)
}

pub fn decode_triage_plan(bytes: &[u8]) -> Result<WireTriagePlan> {
    let mut slice = bytes;
    let reader = serialize::read_message_from_flat_slice(&mut slice, ReaderOptions::new())
        .map_err(capnp_err)?;
    let root = reader
        .get_root::<kitline_capnp::triage_plan::Reader<'_>>()
        .map_err(capnp_err)?;
    let rows_reader = root.get_rows().map_err(capnp_err)?;
    let mut rows = Vec::with_capacity(rows_reader.len() as usize);
    for idx in 0..rows_reader.len() {
        let r = rows_reader.get(idx);
        rows.push(WireTriageRow {
            branch: r.get_branch().map_err(capnp_err)?.to_vec(),
            sha: read_text(r.get_sha())?,
            base: read_text(r.get_base())?,
            ahead: r.get_ahead(),
            behind: r.get_behind(),
            author_old: read_text(r.get_author_old())?,
            author_new: read_text(r.get_author_new())?,
            author_new_epoch: r.get_author_new_epoch(),
            grade: read_text(r.get_grade())?,
            bucket: r.get_bucket().map_err(enum_err)?.into(),
            check: read_text(r.get_check())?,
            evidence: read_text(r.get_evidence())?,
            applies: read_text(r.get_applies())?,
            conflicts: read_text(r.get_conflicts())?,
            dropped: read_text(r.get_dropped())?,
            reason: read_text(r.get_reason())?,
            builds: read_text(r.get_builds())?,
        });
    }
    Ok(WireTriagePlan {
        repo: read_text(root.get_repo())?,
        trunk: read_text(root.get_trunk())?,
        remote: read_text(root.get_remote())?,
        trunk_sha: read_text(root.get_trunk_sha())?,
        include: read_text_list(root.get_include())?,
        exclude: read_text_list(root.get_exclude())?,
        snapshot: read_text(root.get_snapshot())?,
        version: read_text(root.get_version())?,
        rows,
        stacks: root.get_stacks(),
        order_count: root.get_order_count(),
        runs_count: root.get_runs_count(),
        order_lines: read_text_list(root.get_order_lines())?,
    })
}

pub fn encode_land_report(value: &WireLandReport) -> Vec<u8> {
    let mut msg = Builder::new_default();
    {
        let mut root = msg.init_root::<kitline_capnp::land_report::Builder<'_>>();
        root.set_repo(&value.repo);
        root.set_trunk(&value.trunk);
        root.set_remote(&value.remote);
        root.set_trunk_before(&value.trunk_before);
        root.set_trunk_after(&value.trunk_after);
        {
            let mut rows = root.reborrow().init_rows(value.rows.len() as u32);
            for (idx, row) in value.rows.iter().enumerate() {
                let mut dst = rows.reborrow().get(idx as u32);
                dst.set_branch(&row.branch);
                dst.set_verdict(row.verdict.into());
                dst.set_commit_sha(&row.commit_sha);
                dst.set_detail(&row.detail);
            }
        }
    }
    serialize::write_message_to_words(&msg)
}

pub fn decode_land_report(bytes: &[u8]) -> Result<WireLandReport> {
    let mut slice = bytes;
    let reader = serialize::read_message_from_flat_slice(&mut slice, ReaderOptions::new())
        .map_err(capnp_err)?;
    let root = reader
        .get_root::<kitline_capnp::land_report::Reader<'_>>()
        .map_err(capnp_err)?;
    let rows_reader = root.get_rows().map_err(capnp_err)?;
    let mut rows = Vec::with_capacity(rows_reader.len() as usize);
    for idx in 0..rows_reader.len() {
        let r = rows_reader.get(idx);
        rows.push(WireLandRow {
            branch: read_text(r.get_branch())?,
            verdict: r.get_verdict().map_err(enum_err)?.into(),
            commit_sha: read_text(r.get_commit_sha())?,
            detail: read_text(r.get_detail())?,
        });
    }
    Ok(WireLandReport {
        repo: read_text(root.get_repo())?,
        trunk: read_text(root.get_trunk())?,
        remote: read_text(root.get_remote())?,
        trunk_before: read_text(root.get_trunk_before())?,
        trunk_after: read_text(root.get_trunk_after())?,
        rows,
    })
}

pub fn encode_plan_report(value: &WirePlanReport) -> Vec<u8> {
    let mut msg = Builder::new_default();
    {
        let mut root = msg.init_root::<kitline_capnp::plan_report::Builder<'_>>();
        root.set_exit_code(value.exit_code);
        write_text_list(
            root.reborrow().init_reasons(value.reasons.len() as u32),
            &value.reasons,
        );
        {
            let mut nodes = root.reborrow().init_nodes(value.nodes.len() as u32);
            for (idx, n) in value.nodes.iter().enumerate() {
                let mut dst = nodes.reborrow().get(idx as u32);
                dst.set_id(&n.id);
                dst.set_kind(&n.kind);
                dst.set_repo(&n.repo);
                dst.set_branch(&n.branch);
                dst.set_base_ref(&n.base_ref);
                dst.set_base_sha(&n.base_sha);
                dst.set_head_sha(&n.head_sha);
                dst.set_lease(&n.lease);
                dst.set_lease_match(&n.lease_match);
                dst.set_tree(&n.tree);
                dst.set_claimed_tree(&n.claimed_tree);
                dst.set_ahead(&n.ahead);
                dst.set_behind(&n.behind);
                dst.set_merge_tree(&n.merge_tree);
                dst.set_merge_files(&n.merge_files);
                dst.set_pr(&n.pr);
                dst.set_pr_state(&n.pr_state);
                dst.set_base_pr(&n.base_pr);
                dst.set_base_pr_state(&n.base_pr_state);
                dst.set_superseded_by(&n.superseded_by);
                dst.set_supersedes(&n.supersedes);
                dst.set_landed(&n.landed);
                write_text_list(
                    dst.reborrow().init_refused(n.refused.len() as u32),
                    &n.refused,
                );
                write_text_list(dst.reborrow().init_notes(n.notes.len() as u32), &n.notes);
                dst.set_merge(&n.merge);
                dst.set_private(n.private);
                write_text_list(
                    dst.reborrow().init_keep_head(n.keep_head.len() as u32),
                    &n.keep_head,
                );
            }
        }
        {
            let mut edges = root.reborrow().init_edges(value.edges.len() as u32);
            for (idx, e) in value.edges.iter().enumerate() {
                let mut dst = edges.reborrow().get(idx as u32);
                dst.set_from(&e.from);
                dst.set_to(&e.to);
                dst.set_kind(&e.kind);
            }
        }
        {
            let mut pins = root.reborrow().init_pins(value.pins.len() as u32);
            for (idx, p) in value.pins.iter().enumerate() {
                let mut dst = pins.reborrow().get(idx as u32);
                dst.set_consumer(&p.consumer);
                dst.set_file(&p.file);
                dst.set_line(p.line);
                dst.set_spec(&p.spec);
                dst.set_dep(&p.dep);
                dst.set_note(&p.note);
                dst.set_private(p.private);
            }
        }
        write_text_list(
            root.reborrow().init_notes(value.notes.len() as u32),
            &value.notes,
        );
        write_text_list(
            root.reborrow().init_batches(value.batches.len() as u32),
            &value.batches,
        );
        {
            let mut blocks = root.reborrow().init_blocks(value.blocks.len() as u32);
            for (idx, b) in value.blocks.iter().enumerate() {
                let mut dst = blocks.reborrow().get(idx as u32);
                dst.set_id(&b.id);
                write_text_list(dst.reborrow().init_lines(b.lines.len() as u32), &b.lines);
            }
        }
        root.set_ci(&value.ci);
        write_text_list(
            root.reborrow().init_manuals(value.manuals.len() as u32),
            &value.manuals,
        );
        root.set_script(&value.script);
        root.set_write_script(value.write_script);
    }
    serialize::write_message_to_words(&msg)
}

pub fn decode_plan_report(bytes: &[u8]) -> Result<WirePlanReport> {
    let mut slice = bytes;
    let reader = serialize::read_message_from_flat_slice(&mut slice, ReaderOptions::new())
        .map_err(capnp_err)?;
    let root = reader
        .get_root::<kitline_capnp::plan_report::Reader<'_>>()
        .map_err(capnp_err)?;

    let nodes_r = root.get_nodes().map_err(capnp_err)?;
    let mut nodes = Vec::with_capacity(nodes_r.len() as usize);
    for idx in 0..nodes_r.len() {
        let n = nodes_r.get(idx);
        nodes.push(WirePlanNode {
            id: read_text(n.get_id())?,
            kind: read_text(n.get_kind())?,
            repo: read_text(n.get_repo())?,
            branch: read_text(n.get_branch())?,
            base_ref: read_text(n.get_base_ref())?,
            base_sha: read_text(n.get_base_sha())?,
            head_sha: read_text(n.get_head_sha())?,
            lease: read_text(n.get_lease())?,
            lease_match: read_text(n.get_lease_match())?,
            tree: read_text(n.get_tree())?,
            claimed_tree: read_text(n.get_claimed_tree())?,
            ahead: read_text(n.get_ahead())?,
            behind: read_text(n.get_behind())?,
            merge_tree: read_text(n.get_merge_tree())?,
            merge_files: read_text(n.get_merge_files())?,
            pr: read_text(n.get_pr())?,
            pr_state: read_text(n.get_pr_state())?,
            base_pr: read_text(n.get_base_pr())?,
            base_pr_state: read_text(n.get_base_pr_state())?,
            superseded_by: read_text(n.get_superseded_by())?,
            supersedes: read_text(n.get_supersedes())?,
            landed: read_text(n.get_landed())?,
            refused: read_text_list(n.get_refused())?,
            notes: read_text_list(n.get_notes())?,
            merge: read_text(n.get_merge())?,
            private: n.get_private(),
            keep_head: read_text_list(n.get_keep_head())?,
        });
    }

    let edges_r = root.get_edges().map_err(capnp_err)?;
    let mut edges = Vec::with_capacity(edges_r.len() as usize);
    for idx in 0..edges_r.len() {
        let e = edges_r.get(idx);
        edges.push(WirePlanEdge {
            from: read_text(e.get_from())?,
            to: read_text(e.get_to())?,
            kind: read_text(e.get_kind())?,
        });
    }

    let pins_r = root.get_pins().map_err(capnp_err)?;
    let mut pins = Vec::with_capacity(pins_r.len() as usize);
    for idx in 0..pins_r.len() {
        let p = pins_r.get(idx);
        pins.push(WirePlanPin {
            consumer: read_text(p.get_consumer())?,
            file: read_text(p.get_file())?,
            line: p.get_line(),
            spec: read_text(p.get_spec())?,
            dep: read_text(p.get_dep())?,
            note: read_text(p.get_note())?,
            private: p.get_private(),
        });
    }

    let blocks_r = root.get_blocks().map_err(capnp_err)?;
    let mut blocks = Vec::with_capacity(blocks_r.len() as usize);
    for idx in 0..blocks_r.len() {
        let b = blocks_r.get(idx);
        blocks.push(WirePlanBlock {
            id: read_text(b.get_id())?,
            lines: read_text_list(b.get_lines())?,
        });
    }

    Ok(WirePlanReport {
        exit_code: root.get_exit_code(),
        reasons: read_text_list(root.get_reasons())?,
        nodes,
        edges,
        pins,
        notes: read_text_list(root.get_notes())?,
        batches: read_text_list(root.get_batches())?,
        blocks,
        ci: read_text(root.get_ci())?,
        manuals: read_text_list(root.get_manuals())?,
        script: read_text(root.get_script())?,
        write_script: root.get_write_script(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_track_kit_roundtrip() {
        let stamp = WireStampResult {
            id: "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz".into(),
            message: "feat: hi\n\nKitline-Change: zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n".into(),
            added: true,
        };
        assert_eq!(
            decode_stamp_result(&encode_stamp_result(&stamp)).unwrap(),
            stamp
        );

        let track = WireTrackResult {
            rev: "HEAD".into(),
            commit_sha: "a".repeat(40),
            id: "patch-id:0123456789abcdef0123456789abcdef01234567".into(),
            source: WireTrackSource::PatchId,
            found: true,
        };
        assert_eq!(
            decode_track_result(&encode_track_result(&track)).unwrap(),
            track
        );

        let summary = WireKitSummary {
            deed: "deed-set-kit-abc".into(),
            base: "b".repeat(40),
            tip: "c".repeat(40),
            rev: "d".repeat(64),
            stored: true,
            dir: "/tmp/kit".into(),
        };
        assert_eq!(
            decode_kit_summary(&encode_kit_summary(&summary)).unwrap(),
            summary
        );
    }

    #[test]
    fn triage_and_plan_roundtrip() {
        let triage = WireTriagePlan {
            repo: "/tmp/repo".into(),
            trunk: "main".into(),
            remote: "origin".into(),
            trunk_sha: "1".repeat(40),
            include: vec!["feat/*".into()],
            exclude: vec!["wip/*".into()],
            snapshot: "sha256:abcd".into(),
            version: "0.1.3".into(),
            rows: vec![WireTriageRow {
                branch: b"refs/heads/feat/one".to_vec(),
                sha: "2".repeat(40),
                base: "1".repeat(40),
                ahead: 2,
                behind: 0,
                author_old: "2026-01-01T00:00:00Z".into(),
                author_new: "2026-01-02T00:00:00Z".into(),
                author_new_epoch: 1_767_312_000,
                grade: "open".into(),
                bucket: WireTriageBucket::Rest,
                check: String::new(),
                evidence: String::new(),
                applies: "yes".into(),
                conflicts: String::new(),
                dropped: String::new(),
                reason: "applies".into(),
                builds: "ci/linux".into(),
            }],
            stacks: 1,
            order_count: 1,
            runs_count: 0,
            order_lines: vec!["1. land refs/heads/feat/one".into()],
        };
        assert_eq!(
            decode_triage_plan(&encode_triage_plan(&triage)).unwrap(),
            triage
        );

        let report = WirePlanReport {
            exit_code: 0,
            reasons: vec![],
            nodes: vec![WirePlanNode {
                id: "n1".into(),
                kind: "kit".into(),
                repo: "r1".into(),
                branch: "feat".into(),
                base_ref: "main".into(),
                base_sha: "1".repeat(40),
                head_sha: "2".repeat(40),
                lease: "2".repeat(40),
                lease_match: "yes".into(),
                tree: "3".repeat(40),
                claimed_tree: String::new(),
                ahead: "1".into(),
                behind: "0".into(),
                merge_tree: "clean".into(),
                merge_files: String::new(),
                pr: String::new(),
                pr_state: String::new(),
                base_pr: String::new(),
                base_pr_state: String::new(),
                superseded_by: String::new(),
                supersedes: String::new(),
                landed: "no".into(),
                refused: vec![],
                notes: vec!["ok".into()],
                merge: String::new(),
                private: false,
                keep_head: vec![],
            }],
            edges: vec![WirePlanEdge {
                from: "n0".into(),
                to: "n1".into(),
                kind: "needs".into(),
            }],
            pins: vec![WirePlanPin {
                consumer: "n1".into(),
                file: "Cargo.toml".into(),
                line: 12,
                spec: "git".into(),
                dep: "foo".into(),
                note: String::new(),
                private: false,
            }],
            notes: vec!["on remote: skipped".into()],
            batches: vec!["batch 1 unordered: n1".into()],
            blocks: vec![WirePlanBlock {
                id: "n1".into(),
                lines: vec!["echo ok".into()],
            }],
            ci: String::new(),
            manuals: vec![],
            script: "#!/bin/sh\n".into(),
            write_script: true,
        };
        assert_eq!(
            decode_plan_report(&encode_plan_report(&report)).unwrap(),
            report
        );
    }

    #[test]
    fn land_report_roundtrip() {
        let report = WireLandReport {
            repo: "/tmp/repo".into(),
            trunk: "main".into(),
            remote: "origin".into(),
            trunk_before: "a".repeat(40),
            trunk_after: "b".repeat(40),
            rows: vec![
                WireLandRow {
                    branch: "refs/heads/feat".into(),
                    verdict: WireLandVerdict::Landed,
                    commit_sha: "c".repeat(40),
                    detail: String::new(),
                },
                WireLandRow {
                    branch: "refs/heads/wip".into(),
                    verdict: WireLandVerdict::NotUseful,
                    commit_sha: String::new(),
                    detail: "empty".into(),
                },
                WireLandRow {
                    branch: "refs/heads/open".into(),
                    verdict: WireLandVerdict::Unresolved,
                    commit_sha: String::new(),
                    detail: "conflict".into(),
                },
                WireLandRow {
                    branch: "refs/heads/red".into(),
                    verdict: WireLandVerdict::TestFailed,
                    commit_sha: String::new(),
                    detail: "test failed".into(),
                },
                WireLandRow {
                    branch: "refs/heads/commit".into(),
                    verdict: WireLandVerdict::CommitFailed,
                    commit_sha: String::new(),
                    detail: "commit failed".into(),
                },
                WireLandRow {
                    branch: "refs/heads/push".into(),
                    verdict: WireLandVerdict::PushFailed,
                    commit_sha: "d".repeat(40),
                    detail: "push failed".into(),
                },
            ],
        };
        assert_eq!(
            decode_land_report(&encode_land_report(&report)).unwrap(),
            report
        );
        let empty = WireLandReport {
            repo: String::new(),
            trunk: "main".into(),
            remote: String::new(),
            trunk_before: String::new(),
            trunk_after: String::new(),
            rows: Vec::new(),
        };
        assert_eq!(
            decode_land_report(&encode_land_report(&empty)).unwrap(),
            empty
        );
    }
}
