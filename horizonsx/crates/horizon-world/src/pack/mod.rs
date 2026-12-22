//! Worlds in the least space: chunks nobody has changed for a while, packed
//! by what a chunk is instead of as plain bytes. Nothing is left out; what
//! comes back is the chunk as it was saved, tag for tag.
//!
//! Packed chunks stay in their region file (`region.rs`). Its header sends
//! each of them to one sector, a chunk of compression 80, which starts the
//! pack: a table of groups of 4 x 4 chunks, then the groups. A chunk that is
//! saved again goes to sectors of its own, like any other.
//!
//! An engine without this module cannot read such chunks and generates them
//! anew: unpack a world before an older engine, or vanilla, opens it.
mod cells;
mod chunks;
mod file;
mod model;
#[cfg(test)]
mod tests;
pub use chunks::{Saved, decode, encode};
pub(crate) use file::{Directory, Packed, STUB_ENTRY};
pub use file::{Outcome, is_old, pack_region, unpack_region};
