//! Core types and pure logic for Synth Sync: identities, version vectors, entries,
//! reconciliation and the wire protocol. No I/O lives here.
//!
//! Rule tags such as `[S-VV-2]` refer to `specs/sync-semantics.md`.

pub mod conflict;
pub mod entry;
pub mod ids;
pub mod path;
pub mod protocol;
pub mod reconcile;
pub mod vv;

pub use entry::{EntryKind, FileEntry, BLOCK_SIZE};
pub use ids::{DeviceId, ShareId, ShortId};
pub use path::{PathError, RelPath};
pub use reconcile::{reconcile, Action};
pub use vv::{Ordering, VersionVector};
