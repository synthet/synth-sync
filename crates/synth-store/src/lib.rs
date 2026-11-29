//! Durable SQLite index (WAL, synchronous=FULL).
//!
//! * `entries`: the local index, one row per (share, path), each change gets a new `seq`
//!   ([S-IX-1]).
//! * `remote`: the latest entry received from each peer, with a `dirty` flag the puller clears
//!   once the row has been reconciled.
//! * `blocked`: paths that could not be applied ([S-SM-3]).
//! * `local_problems`: paths the last scan could not read or list ([S-SM-5]).
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use synth_core::{DeviceId, FileEntry, RelPath, ShareId};

pub struct Store {
    conn: Connection,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS entries (
    share BLOB NOT NULL, path TEXT NOT NULL, seq INTEGER NOT NULL,
    ckey TEXT NOT NULL, deleted INTEGER NOT NULL, hash BLOB NOT NULL, data BLOB NOT NULL,
    PRIMARY KEY (share, path));
CREATE INDEX IF NOT EXISTS entries_hash ON entries (share, hash);
CREATE INDEX IF NOT EXISTS entries_seq ON entries (share, seq);
CREATE INDEX IF NOT EXISTS entries_ckey ON entries (share, ckey);
CREATE TABLE IF NOT EXISTS remote (
    share BLOB NOT NULL, peer BLOB NOT NULL, path TEXT NOT NULL,
    dirty INTEGER NOT NULL, data BLOB NOT NULL,
    PRIMARY KEY (share, peer, path));
CREATE INDEX IF NOT EXISTS remote_dirty ON remote (share, dirty);
CREATE TABLE IF NOT EXISTS blocked (
    share BLOB NOT NULL, path TEXT NOT NULL, reason TEXT NOT NULL,
    PRIMARY KEY (share, path));
CREATE TABLE IF NOT EXISTS local_problems (
    share BLOB NOT NULL, path TEXT NOT NULL, reason TEXT NOT NULL,
    PRIMARY KEY (share, path));
"#;

fn enc(e: &FileEntry) -> Vec<u8> {
    postcard::to_stdvec(e).expect("entry serialises")
}
fn dec(b: &[u8]) -> Result<FileEntry> {
    postcard::from_bytes(b).context("corrupt entry row")
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_delete(&self, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM meta WHERE key=?1", [key])?;
        Ok(())
    }

    pub fn meta_set(&self, key: &str, value: &[u8]) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=?2",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get(&self, share: &ShareId, path: &RelPath) -> Result<Option<FileEntry>> {
        let row: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT data FROM entries WHERE share=?1 AND path=?2",
                params![&share.0[..], path.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        row.map(|b| dec(&b)).transpose()
    }

    /// Insert or replace a local entry, assigning a new sequence number. Atomic.
    pub fn put(&mut self, share: &ShareId, e: &FileEntry) -> Result<i64> {
        let tx = self.conn.transaction()?;
        let seq = {
            let s = Store::next_seq_tx(&tx)?;
            tx.execute(
                "INSERT INTO entries(share,path,seq,ckey,deleted,hash,data) VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(share,path) DO UPDATE SET seq=?3, ckey=?4, deleted=?5, hash=?6, data=?7",
                params![&share.0[..], e.path.as_str(), s, e.path.collision_key(), e.deleted, &e.hash[..], enc(e)],
            )?;
            tx.execute(
                "DELETE FROM blocked WHERE share=?1 AND path=?2",
                params![&share.0[..], e.path.as_str()],
            )?;
            s
        };
        tx.commit()?;
        Ok(seq)
    }

    fn next_seq_tx(tx: &rusqlite::Transaction<'_>) -> Result<i64> {
        let cur: Option<Vec<u8>> = tx
            .query_row("SELECT value FROM meta WHERE key='seq'", [], |r| r.get(0))
            .optional()?;
        let next = cur
            .map(|b| i64::from_be_bytes(b.try_into().unwrap_or([0; 8])))
            .unwrap_or(0)
            + 1;
        tx.execute(
            "INSERT INTO meta(key,value) VALUES('seq',?1) ON CONFLICT(key) DO UPDATE SET value=?1",
            [&next.to_be_bytes()[..]],
        )?;
        Ok(next)
    }

    /// Live local file entries with this content hash (to serve blocks, [S-CT-2]).
    pub fn find_by_hash(&self, share: &ShareId, hash: &[u8; 32]) -> Result<Vec<FileEntry>> {
        let mut st = self
            .conn
            .prepare("SELECT data FROM entries WHERE share=?1 AND hash=?2 AND deleted=0")?;
        let rows = st.query_map(params![&share.0[..], &hash[..]], |r| r.get::<_, Vec<u8>>(0))?;
        rows.map(|b| dec(&b?)).collect()
    }

    pub fn list(&self, share: &ShareId) -> Result<Vec<FileEntry>> {
        let mut st = self
            .conn
            .prepare("SELECT data FROM entries WHERE share=?1 ORDER BY path")?;
        let rows = st.query_map([&share.0[..]], |r| r.get::<_, Vec<u8>>(0))?;
        rows.map(|b| dec(&b?)).collect()
    }

    /// Entries changed after `seq`, in sequence order ([S-IX-2]).
    pub fn since(&self, share: &ShareId, seq: i64) -> Result<Vec<(i64, FileEntry)>> {
        let mut st = self
            .conn
            .prepare("SELECT seq, data FROM entries WHERE share=?1 AND seq>?2 ORDER BY seq")?;
        let rows = st.query_map(params![&share.0[..], seq], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        rows.map(|r| {
            let (s, b) = r?;
            Ok((s, dec(&b)?))
        })
        .collect()
    }

    /// Replace the scan problems recorded for `share` ([S-SM-5]).
    pub fn replace_local_problems(
        &mut self,
        share: &ShareId,
        problems: &[(String, String)],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM local_problems WHERE share=?1", [&share.0[..]])?;
        {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO local_problems(share,path,reason) VALUES(?1,?2,?3)",
            )?;
            for (p, why) in problems {
                st.execute(params![&share.0[..], p, why])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn local_problems(&self, share: &ShareId) -> Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare("SELECT path, reason FROM local_problems WHERE share=?1 ORDER BY path")?;
        let rows = st.query_map([&share.0[..]], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn max_seq(&self) -> Result<i64> {
        Ok(self
            .meta_get("seq")?
            .map(|b| i64::from_be_bytes(b.try_into().unwrap_or([0; 8])))
            .unwrap_or(0))
    }

    /// Live entries sharing `path`'s collision key but not its exact spelling ([S-PA-3]).
    pub fn colliding(&self, share: &ShareId, path: &RelPath) -> Result<Vec<RelPath>> {
        let mut st = self.conn.prepare(
            "SELECT path FROM entries WHERE share=?1 AND ckey=?2 AND path<>?3 AND deleted=0",
        )?;
        let rows = st.query_map(
            params![&share.0[..], path.collision_key(), path.as_str()],
            |r| r.get::<_, String>(0),
        )?;
        rows.map(|r| Ok(RelPath::parse(&r?)?)).collect()
    }

    pub fn put_remote(
        &mut self,
        share: &ShareId,
        peer: &DeviceId,
        entries: &[FileEntry],
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT INTO remote(share,peer,path,dirty,data) VALUES(?1,?2,?3,1,?4)
                 ON CONFLICT(share,peer,path) DO UPDATE SET dirty=1, data=?4",
            )?;
            for e in entries {
                st.execute(params![&share.0[..], &peer.0[..], e.path.as_str(), enc(e)])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Remote rows awaiting reconciliation, shallowest path first.
    pub fn dirty_remote(&self, share: &ShareId) -> Result<Vec<(DeviceId, FileEntry)>> {
        let mut st = self
            .conn
            .prepare("SELECT peer, data FROM remote WHERE share=?1 AND dirty=1")?;
        let rows = st.query_map([&share.0[..]], |r| {
            Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (p, b) = r?;
            let peer = DeviceId(p.try_into().map_err(|_| anyhow::anyhow!("bad peer id"))?);
            out.push((peer, dec(&b)?));
        }
        Ok(out)
    }

    /// Peers whose latest advertised entry for `path` has this content hash.
    pub fn peers_with(
        &self,
        share: &ShareId,
        path: &RelPath,
        hash: &[u8; 32],
    ) -> Result<Vec<DeviceId>> {
        let mut st = self
            .conn
            .prepare("SELECT peer, data FROM remote WHERE share=?1 AND path=?2")?;
        let rows = st.query_map(params![&share.0[..], path.as_str()], |r| {
            Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (p, b) = r?;
            let e = dec(&b)?;
            if !e.deleted && &e.hash == hash {
                out.push(DeviceId(
                    p.try_into().map_err(|_| anyhow::anyhow!("bad peer id"))?,
                ));
            }
        }
        Ok(out)
    }

    /// Clear the dirty flag only if the row still holds exactly `entry` (a newer update that
    /// arrived meanwhile stays dirty).
    pub fn clear_dirty(&self, share: &ShareId, peer: &DeviceId, entry: &FileEntry) -> Result<()> {
        self.conn.execute(
            "UPDATE remote SET dirty=0 WHERE share=?1 AND peer=?2 AND path=?3 AND data=?4",
            params![&share.0[..], &peer.0[..], entry.path.as_str(), enc(entry)],
        )?;
        Ok(())
    }

    pub fn mark_all_remote_dirty(&self, share: &ShareId) -> Result<()> {
        self.conn
            .execute("UPDATE remote SET dirty=1 WHERE share=?1", [&share.0[..]])?;
        Ok(())
    }

    pub fn set_blocked(&self, share: &ShareId, path: &RelPath, reason: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO blocked(share,path,reason) VALUES(?1,?2,?3)
             ON CONFLICT(share,path) DO UPDATE SET reason=?3",
            params![&share.0[..], path.as_str(), reason],
        )?;
        Ok(())
    }

    pub fn blocked(&self, share: &ShareId) -> Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare("SELECT path, reason FROM blocked WHERE share=?1 ORDER BY path")?;
        let rows = st.query_map([&share.0[..]], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use synth_core::{EntryKind, VersionVector};

    fn e(p: &str, c: u8) -> FileEntry {
        FileEntry {
            path: RelPath::parse(p).unwrap(),
            kind: EntryKind::File,
            version: VersionVector::new().bumped(DeviceId([1; 32]).short(), c as u64),
            deleted: false,
            size: 1,
            mtime_ns: 0,
            hash: [c; 32],
            blocks: vec![],
            modified_by: DeviceId([1; 32]),
        }
    }

    #[test]
    fn put_get_seq_since() {
        let mut s = Store::open_in_memory().unwrap();
        let sh = ShareId([1; 16]);
        let a = s.put(&sh, &e("a", 1)).unwrap();
        let b = s.put(&sh, &e("b", 1)).unwrap();
        let a2 = s.put(&sh, &e("a", 2)).unwrap();
        assert!(a < b && b < a2);
        assert_eq!(
            s.get(&sh, &RelPath::parse("a").unwrap())
                .unwrap()
                .unwrap()
                .hash,
            [2; 32]
        );
        let since: Vec<_> = s
            .since(&sh, b - 1)
            .unwrap()
            .into_iter()
            .map(|(_, e)| e.path.to_string())
            .collect();
        assert_eq!(since, vec!["b", "a"]);
        assert_eq!(s.max_seq().unwrap(), a2);
        assert_eq!(s.find_by_hash(&sh, &[2; 32]).unwrap().len(), 1);
        assert!(s.find_by_hash(&sh, &[9; 32]).unwrap().is_empty());
    }

    // [S-PA-3]
    #[test]
    fn collision_lookup() {
        let mut s = Store::open_in_memory().unwrap();
        let sh = ShareId([1; 16]);
        s.put(&sh, &e("Dir/IMG.NEF", 1)).unwrap();
        let c = s
            .colliding(&sh, &RelPath::parse("dir/img.nef").unwrap())
            .unwrap();
        assert_eq!(c.len(), 1);
        assert!(
            s.colliding(&sh, &RelPath::parse("Dir/IMG.NEF").unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn remote_dirty_lifecycle() {
        let mut s = Store::open_in_memory().unwrap();
        let sh = ShareId([1; 16]);
        let p = DeviceId([9; 32]);
        s.put_remote(&sh, &p, &[e("a", 1)]).unwrap();
        assert_eq!(s.dirty_remote(&sh).unwrap().len(), 1);
        // A newer update arriving before clear keeps the row dirty.
        s.put_remote(&sh, &p, &[e("a", 2)]).unwrap();
        s.clear_dirty(&sh, &p, &e("a", 1)).unwrap();
        assert_eq!(s.dirty_remote(&sh).unwrap().len(), 1);
        s.clear_dirty(&sh, &p, &e("a", 2)).unwrap();
        assert!(s.dirty_remote(&sh).unwrap().is_empty());
        assert_eq!(
            s.peers_with(&sh, &RelPath::parse("a").unwrap(), &[2; 32])
                .unwrap(),
            vec![p]
        );
    }

    #[test]
    fn persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("idx.db");
        let sh = ShareId([1; 16]);
        {
            let mut s = Store::open(&db).unwrap();
            s.put(&sh, &e("a", 1)).unwrap();
        }
        let s = Store::open(&db).unwrap();
        assert!(s.get(&sh, &RelPath::parse("a").unwrap()).unwrap().is_some());
        assert_eq!(s.max_seq().unwrap(), 1);
    }
}
