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
mod rev;
mod trailer;
mod work;

pub use change::{ChangeId, ObjectId, RevId};
pub use deedar::DeedId;
pub use error::{Error, Result};
pub use forge::{LandedSha, ReviewHandle, ReviewedHead, SetId};
pub use kit::{kit_check, kit_freeze, kit_make, kit_pack, kit_verify, Made};
pub use rev::{identical, patch_equal, revision, tree_equal, Revision};
pub use trailer::{carry, mint, read, read_commit, stamp, Stamped};
pub use work::work_id;
