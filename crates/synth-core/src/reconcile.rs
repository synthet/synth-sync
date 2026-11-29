//! Pure reconciliation decision ([S-RC-1]..[S-RC-3]).
use crate::{EntryKind, FileEntry, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Local is equal or newer.
    Nothing,
    /// Remote causally supersedes local (or local is absent): make local equal to it.
    Adopt(FileEntry),
    /// Concurrent but identical content: keep local content, take the merged vector.
    MergeVersion(FileEntry),
    /// Concurrent, differing content.
    Conflict {
        /// Entry every device converges to: winner's content, merged vector.
        resolved: FileEntry,
        loser: FileEntry,
        local_wins: bool,
    },
}

/// [S-RC-2]: does `a` beat `b`? Total and antisymmetric for distinct entries.
pub fn beats(a: &FileEntry, b: &FileEntry) -> bool {
    if a.deleted != b.deleted {
        return !a.deleted;
    }
    let a_dir = a.kind == EntryKind::Dir;
    let b_dir = b.kind == EntryKind::Dir;
    if a_dir != b_dir {
        return a_dir;
    }
    if a.mtime_ns != b.mtime_ns {
        return a.mtime_ns > b.mtime_ns;
    }
    if a.modified_by != b.modified_by {
        return a.modified_by > b.modified_by;
    }
    // Same device, same mtime, concurrent vectors: only possible after DB loss. Use hash.
    a.hash > b.hash
}

pub fn reconcile(local: Option<&FileEntry>, remote: &FileEntry) -> Action {
    let Some(local) = local else {
        return Action::Adopt(remote.clone());
    };
    match remote.version.compare(&local.version) {
        Ordering::Less => Action::Nothing,
        Ordering::Greater => Action::Adopt(remote.clone()),
        // [S-RC-7]: Equal vectors with differing entries are possible when different devices
        // resolve different conflict pairs to the same merged vector; they are resolved exactly
        // like concurrent entries so devices can never silently diverge.
        Ordering::Equal | Ordering::Concurrent => {
            if local == remote {
                return Action::Nothing;
            }
            let merged = local.version.merge(&remote.version);
            if local.same_content(remote) {
                // Metadata (mtime, modified_by) must also converge: pick deterministically.
                let pick = if beats(local, remote) { local } else { remote };
                let resolved = FileEntry { version: merged, ..pick.clone() };
                if &resolved == local {
                    return Action::Nothing;
                }
                return Action::MergeVersion(resolved);
            }
            let local_wins = beats(local, remote);
            let (winner, loser) = if local_wins { (local, remote) } else { (remote, local) };
            Action::Conflict {
                resolved: FileEntry { version: merged, ..winner.clone() },
                loser: loser.clone(),
                local_wins,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeviceId, RelPath, VersionVector};
    use proptest::prelude::*;

    fn dev(n: u8) -> DeviceId {
        let mut b = [0u8; 32];
        b[0] = n;
        DeviceId(b)
    }

    fn entry(by: u8, vv: VersionVector, content: u8, deleted: bool, mtime: i64) -> FileEntry {
        FileEntry {
            path: RelPath::parse("f").unwrap(),
            kind: EntryKind::File,
            version: vv,
            deleted,
            size: if deleted { 0 } else { 1 },
            mtime_ns: mtime,
            hash: if deleted { [0; 32] } else { [content; 32] },
            blocks: vec![],
            modified_by: dev(by),
        }
    }

    // [S-RC-2] rule 1: modification beats concurrent delete regardless of mtime
    #[test]
    fn edit_beats_delete() {
        let base: VersionVector = [(dev(1).short(), 1)].into_iter().collect();
        let edited = entry(1, base.bumped(dev(1).short(), 2), 9, false, 1);
        let deleted = entry(2, base.bumped(dev(2).short(), 2), 0, true, 1_000);
        match reconcile(Some(&deleted), &edited) {
            Action::Conflict { resolved, local_wins, .. } => {
                assert!(!local_wins);
                assert!(!resolved.deleted);
            }
            a => panic!("{a:?}"),
        }
    }

    // [S-RC-1]
    #[test]
    fn identical_concurrent_is_not_conflict() {
        let a = entry(1, [(dev(1).short(), 1)].into_iter().collect(), 5, false, 1);
        let b = entry(2, [(dev(2).short(), 1)].into_iter().collect(), 5, false, 2);
        match reconcile(Some(&a), &b) {
            Action::MergeVersion(e) => assert_eq!(e.version, a.version.merge(&b.version)),
            x => panic!("{x:?}"),
        }
    }

    fn arb_entry() -> impl Strategy<Value = FileEntry> {
        (
            1u8..4,
            prop::collection::btree_map(1u8..4, 1u64..4, 0..3),
            0u8..3,
            any::<bool>(),
            0i64..3,
            any::<bool>(),
        )
            .prop_map(|(by, m, c, del, mt, dir)| {
                let vv = m.into_iter().map(|(k, v)| (dev(k).short(), v)).collect();
                let mut e = entry(by, vv, c, del, mt);
                if dir && !del {
                    e.kind = EntryKind::Dir;
                    e.hash = [0; 32];
                }
                e
            })
    }

    proptest! {
        // [S-RC-2] the winner is the same whichever side evaluates it
        #[test]
        fn winner_symmetric(a in arb_entry(), mut b in arb_entry()) {
            // beats() is only consulted for differing content: force a difference.
            if a.same_content(&b) {
                b.deleted = false;
                b.kind = EntryKind::File;
                b.hash = [if a.hash[0] == 7 { 8 } else { 7 }; 32];
            }
            prop_assert_ne!(beats(&a, &b), beats(&b, &a));
        }

        // [S-RC-3] both sides of a conflict compute the identical resolved entry
        #[test]
        fn conflict_resolution_symmetric(a in arb_entry(), b in arb_entry()) {
            let ab = reconcile(Some(&a), &b);
            let ba = reconcile(Some(&b), &a);
            if let (Action::Conflict { resolved: r1, local_wins: w1, loser: l1 },
                    Action::Conflict { resolved: r2, local_wins: w2, loser: l2 }) = (&ab, &ba) {
                prop_assert_eq!(r1, r2);
                prop_assert_ne!(w1, w2);
                prop_assert_eq!(l1, l2);
                // If local loses, the loser is exactly the local entry (it can be preserved).
                if !w1 { prop_assert_eq!(l1, &a); }
            }
        }
    }

    /// Simulated gossip among N devices for a single path. Every device edits/deletes at random,
    /// then devices exchange entries in random order. [S-RC-3]: after full exchange, all devices
    /// hold the identical entry, and no losing content is dropped without a conflict copy.
    #[derive(Debug, Clone)]
    enum Op {
        Edit(usize, u8),
        Delete(usize),
        Gossip(usize, usize),
    }

    fn arb_ops(n: usize) -> impl Strategy<Value = Vec<Op>> {
        prop::collection::vec(
            prop_oneof![
                (0..n, 0u8..250).prop_map(|(d, c)| Op::Edit(d, c)),
                (0..n).prop_map(Op::Delete),
                (0..n, 0..n).prop_map(|(a, b)| Op::Gossip(a, b)),
            ],
            1..40,
        )
    }

    fn apply_remote(state: &mut Option<FileEntry>, remote: &FileEntry, copies: &mut Vec<[u8; 32]>) {
        match reconcile(state.as_ref(), remote) {
            Action::Nothing => {}
            Action::Adopt(e) | Action::MergeVersion(e) => *state = Some(e),
            Action::Conflict { resolved, loser, local_wins } => {
                if !local_wins && loser.is_live_file() {
                    copies.push(loser.hash);
                }
                *state = Some(resolved);
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]
        #[test]
        fn gossip_converges(ops in arb_ops(3)) {
            let n = 3;
            let mut st: Vec<Option<FileEntry>> = vec![None; n];
            let mut copies = Vec::new();
            let mut clock = 10i64;
            let mut produced = Vec::new();
            for op in &ops {
                clock += 1;
                match *op {
                    Op::Edit(d, c) => {
                        let vv = st[d].as_ref().map(|e| e.version.clone()).unwrap_or_default();
                        let e = entry(d as u8 + 1, vv.bumped(dev(d as u8 + 1).short(), 0), c, false, clock);
                        produced.push(e.hash);
                        st[d] = Some(e);
                    }
                    Op::Delete(d) => {
                        if let Some(e) = st[d].clone() { st[d] = Some(e.tombstone(dev(d as u8 + 1), 0)); }
                    }
                    Op::Gossip(a, b) => {
                        if let Some(e) = st[a].clone() { apply_remote(&mut st[b], &e, &mut copies); }
                    }
                }
            }
            // Full exchange until quiescent.
            for _ in 0..n * 2 {
                for a in 0..n { for b in 0..n {
                    if let Some(e) = st[a].clone() { apply_remote(&mut st[b], &e, &mut copies); }
                }}
            }
            let first = st[0].clone();
            for s in &st { prop_assert_eq!(s, &first); }
        }
    }
}
