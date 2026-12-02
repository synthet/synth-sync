//! Local scanning: turn disk state into versioned entries ([S-SM-2], [S-VV-3], [S-TB-1]).
use crate::{Inner, Role};
use anyhow::Result;
use std::collections::HashSet;
use std::sync::Arc;
use synth_core::{EntryKind, FileEntry, RelPath, ShareId};
use synth_fs::DiskItem;

pub(crate) async fn scan_loop(inner: Arc<Inner>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(inner.cfg.scan_interval) => {}
            _ = inner.scan_notify.notified() => {
                // Coalesce a burst of change notifications (an editor's save, a copied folder)
                // into one scan.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        }
        for id in inner.shares.keys().copied().collect::<Vec<_>>() {
            if let Err(e) = scan_share(&inner, &id).await {
                tracing::warn!(share = %id, "scan failed: {e:#}");
            }
        }
    }
}

/// Build the entry a scan would record for `item`, given the current local entry.
/// Returns `None` if the item is unchanged.
pub(crate) fn observe(
    inner: &Inner,
    root: &std::path::Path,
    item: &DiskItem,
    local: Option<&FileEntry>,
) -> Result<Option<FileEntry>> {
    if let Some(l) = local {
        if !l.deleted && l.kind == item.kind {
            if item.kind == EntryKind::Dir {
                return Ok(None);
            }
            if l.size == item.size && l.mtime_ns == item.mtime_ns {
                return Ok(None);
            }
        }
    }
    let (size, hash, blocks) = match item.kind {
        EntryKind::File => {
            synth_fs::hash_file(&item.path.to_fs_path(root).map_err(anyhow::Error::msg)?)?
        }
        EntryKind::Dir => (0, [0; 32], vec![]),
    };
    let base = local.map(|l| l.version.clone()).unwrap_or_default();
    Ok(Some(FileEntry {
        path: item.path.clone(),
        kind: item.kind,
        version: base.bumped(inner.me.short(), synth_fs::now_secs()),
        deleted: false,
        size,
        mtime_ns: item.mtime_ns,
        hash,
        blocks,
        modified_by: inner.me,
    }))
}

pub(crate) async fn scan_share(inner: &Arc<Inner>, share: &ShareId) -> Result<()> {
    let rt = &inner.shares[share];
    // [S-AC-7]: a receive-only device never records (and so never advertises) local edits.
    if rt.cfg.self_role == Role::ReadOnly {
        return Ok(());
    }
    let _guard = rt.lock.lock().await;
    let root = rt.cfg.root.clone();
    let inner2 = inner.clone();
    let share = *share;
    // Hashing is blocking work.
    tokio::task::spawn_blocking(move || -> Result<()> {
        synth_fs::check_share_root(&root)?;
        let ignore = inner2.shares[&share].ignore.clone();
        let (items, skipped) = synth_fs::walk(&root, &ignore)?;
        let mut uncertain: Vec<RelPath> = Vec::new();
        let mut problems: Vec<(String, String)> = Vec::new();
        for s in skipped {
            match s.uncertain {
                Some(p) => {
                    problems.push((p.to_string(), s.reason.clone()));
                    tracing::warn!(
                        "cannot read {}, keeping its index entries: {}",
                        s.path.display(),
                        s.reason
                    );
                    uncertain.push(p);
                }
                None => tracing::debug!("skipped {}: {}", s.path.display(), s.reason),
            }
        }
        let mut seen: HashSet<RelPath> = HashSet::new();
        for item in &items {
            seen.insert(item.path.clone());
            let local = inner2.store().get(&share, &item.path)?;
            match observe(&inner2, &root, item, local.as_ref()) {
                Ok(Some(e)) => inner2.put_local(&share, &e)?,
                Ok(None) => {}
                // Locked by another program, no permission, changing under us: skip it this
                // pass. It is in `seen`, so its existing entry is kept, not tombstoned.
                Err(e) => {
                    tracing::warn!(path = %item.path, "cannot read, will retry: {e:#}");
                    problems.push((item.path.to_string(), format!("{e:#}")));
                }
            }
        }
        let all = inner2.store().list(&share)?;
        let under_uncertain = |p: &RelPath| {
            uncertain.iter().any(|u| {
                p == u
                    || p.as_str()
                        .strip_prefix(u.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        for l in all {
            // [S-IG-3] an entry recorded before its path became ignored is kept as it is.
            if !l.deleted
                && !seen.contains(&l.path)
                && !under_uncertain(&l.path)
                && !ignore.is_ignored(&l.path)
            {
                inner2.put_local(&share, &l.tombstone(inner2.me, synth_fs::now_secs()))?;
            }
        }
        inner2.store().replace_local_problems(&share, &problems)?;
        Ok(())
    })
    .await??;
    Ok(())
}

/// Rescan a single path ([S-SM-1]); returns the new local entry.
pub(crate) fn rescan_path(
    inner: &Inner,
    share: &ShareId,
    path: &RelPath,
) -> Result<Option<FileEntry>> {
    let root = &inner.shares[share].cfg.root;
    let local = inner.store().get(share, path)?;
    if inner.shares[share].ignore.is_ignored(path) {
        return Ok(local); // [S-IG-3]
    }
    match synth_fs::stat(root, path)? {
        Some(item) => {
            if let Some(e) = observe(inner, root, &item, local.as_ref())? {
                inner.put_local(share, &e)?;
                return Ok(Some(e));
            }
            Ok(local)
        }
        None => match local {
            Some(l) if !l.deleted => {
                let t = l.tombstone(inner.me, synth_fs::now_secs());
                inner.put_local(share, &t)?;
                Ok(Some(t))
            }
            other => Ok(other),
        },
    }
}
