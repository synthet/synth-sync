use crate::{DeviceId, RelPath, VersionVector};
use serde::{Deserialize, Serialize};

/// Fixed block size for block hashes ([S-CT-1]).
pub const BLOCK_SIZE: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Dir,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: RelPath,
    pub kind: EntryKind,
    pub version: VersionVector,
    pub deleted: bool,
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: i64,
    /// BLAKE3 of the whole file; zero for directories and tombstones.
    pub hash: [u8; 32],
    /// BLAKE3 per [`BLOCK_SIZE`] block.
    pub blocks: Vec<[u8; 32]>,
    pub modified_by: DeviceId,
}

impl FileEntry {
    /// Observable content equality used by [S-RC-1].
    pub fn same_content(&self, other: &FileEntry) -> bool {
        self.deleted == other.deleted
            && (self.deleted || (self.kind == other.kind && self.hash == other.hash))
    }

    pub fn is_live_file(&self) -> bool {
        !self.deleted && self.kind == EntryKind::File
    }

    pub fn tombstone(&self, by: DeviceId, now_secs: u64) -> FileEntry {
        FileEntry {
            version: self.version.bumped(by.short(), now_secs),
            deleted: true,
            size: 0,
            hash: [0; 32],
            blocks: vec![],
            modified_by: by,
            ..self.clone()
        }
    }
}
