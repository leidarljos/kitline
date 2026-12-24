//! Change identity, revision ids, and kit deeds.
//!
//! A change is a [`ChangeId`] carried in a `Kitline-Change` trailer.
//! A [`RevId`] names the series. The base commit is recorded on
//! [`Revision`] and is not part of that hash.

mod change;
mod error;
mod forge;
mod gitcmd;
pub mod gitenv;
mod kit;
#[rustfmt::skip]
#[allow(dead_code, unused_imports, clippy::all)]
pub mod kitline_capnp;
mod rev;
mod trailer;
pub mod wire;
mod work;

pub use change::{ChangeId, ObjectId, RevId};
pub use deedar::DeedId;
pub use error::{Error, Result};
pub use forge::{LandedSha, ReviewHandle, ReviewedHead, SetId};
pub use gitcmd::{
    cat_file_batch, git_timeout, set_process_group, wait_output_with_timeout,
    wait_pgrp_output_with_timeout, wait_pipeline_with_timeout, BatchObject, PipelineOutput,
    TimedOutput, DEFAULT_GIT_TIMEOUT_SECS, GIT_TIMEOUT_ENV,
};
pub use kit::{
    default_deedar_store, kit_check, kit_diff, kit_freeze, kit_make, kit_pack, kit_preflight,
    kit_provenance, kit_verify, kit_verify_made, kit_verify_with, parse_kit_patches, KitDiffItem,
    KitDiffReport, KitPatchEntry, KitStore, Made, PatchStatus, SeriesRelation,
};
pub use rev::{identical, patch_equal, revision, tree_equal, Revision};
pub use trailer::{carry, mint, read, read_commit, read_lenient, stamp, LenientTrailers, Stamped};
pub use work::work_id;
