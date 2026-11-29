//! Applying remote entries: reconcile, fetch blocks, install ([S-RC-*], [S-CT-*], [S-TB-*]).
use crate::{Inner, Role, Stats, scan};
use anyhow::{Result, anyhow, bail};
use std::path::PathBuf;
use std::sync::Arc;
use synth_core::conflict::conflict_path;
use synth_core::protocol::BlockResponse;
use synth_core::{Action, DeviceId, EntryKind, FileEntry, ShareId, reconcile};
use tokio::sync::MutexGuard;

enum Outcome {
    /// Row handled; clear its dirty flag.
    Done,
    /// Local state moved underneath us; process again on the next pass.
    Retry,
}

pub(crate) async fn pull_loop(inner: Arc<Inner>) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(inner.cfg.pull_interval) => {}
            _ = inner.pull_notify.notified() => {}
        }
        for id in inner.shares.keys().copied().collect::<Vec<_>>() {
            if let Err(e) = pull_share(&inner, &id).await {
                tracing::warn!(share = %id, "pull failed: {e:#}");
            }
        }
    }
}

pub(crate) async fn pull_share(inner: &Arc<Inner>, share: &ShareId) -> Result<()> {
    // Never install into, or delete from, a share whose folder is not attached.
    synth_fs::check_share_root(&inner.shares[share].cfg.root)?;
    let mut rows = inner.store().dirty_remote(share)?;
    // [S-TB-2]: creations shallowest first, deletions deepest first.
    rows.sort_by_key(|(_, e)| {
        if e.deleted {
            (1, usize::MAX - e.path.depth())
        } else {
            (0, e.path.depth())
        }
    });
    let mut retry = false;
    for (peer, remote) in rows {
        match process(inner, share, &peer, &remote).await {
            Ok(Outcome::Done) => inner.store().clear_dirty(share, &peer, &remote)?,
            Ok(Outcome::Retry) => retry = true,
            Err(e) => {
                tracing::info!(path = %remote.path, "blocked: {e:#}");
                inner
                    .store()
                    .set_blocked(share, &remote.path, &format!("{e:#}"))?;
            }
        }
    }
    if retry {
        inner.pull_notify.notify_one();
    }
    Ok(())
}

async fn process(
    inner: &Arc<Inner>,
    share: &ShareId,
    peer: &DeviceId,
    remote: &FileEntry,
) -> Result<Outcome> {
    match inner.role_of(share, peer) {
        None => return Ok(Outcome::Done),
        Some(Role::ReadOnly) => {
            // [S-AC-6]
            Stats::inc(&inner.stats.ignored_readonly);
            return Ok(Outcome::Done);
        }
        Some(Role::ReadWrite) => {}
    }
    // [S-IG-3] whatever peers do with this path, this device does not install or delete it.
    if inner.shares[share].ignore.is_ignored(&remote.path) {
        return Ok(Outcome::Done);
    }
    if let Some(p) = remote.path.local_platform_problem() {
        bail!("not representable on this platform: {p}"); // [S-PA-4]
    }
    let rt = &inner.shares[share];
    let guard = rt.lock.lock().await;
    let local = inner.store().get(share, &remote.path)?;
    // [S-PA-3] before creating a path, and before anything compares the disk with the index:
    // on a case-insensitive filesystem a lookup of `photo.nef` finds `Photo.NEF`, so a disk
    // check (in any branch below) would rescan the other spelling and record a phantom entry
    // under the new name.
    if rt.case_insensitive && !remote.deleted && local.as_ref().is_none_or(|l| l.deleted) {
        let root = &rt.cfg.root;
        if let Some(other) = index_collision(inner, share, &remote.path)? {
            bail!("case/normalization collision with {other}");
        }
        if let Some(other) = synth_fs::disk_collision(root, &remote.path)? {
            bail!("case/normalization collision with on-disk {other}");
        }
    }
    match reconcile(local.as_ref(), remote) {
        Action::Nothing => Ok(Outcome::Done),
        Action::MergeVersion(e) => {
            if e.is_live_file() && local.as_ref().map(|l| l.mtime_ns) != Some(e.mtime_ns) {
                if !synth_fs::disk_matches(&rt.cfg.root, &e.path, local.as_ref())? {
                    return mismatch(inner, share, guard, local.as_ref(), &e, *peer).await;
                }
                synth_fs::set_mtime(&rt.cfg.root, &e.path, e.mtime_ns)?;
            }
            inner.put_local(share, &e)?;
            Ok(Outcome::Done)
        }
        Action::Adopt(e) => {
            apply(
                inner,
                share,
                guard,
                local.clone(),
                local.as_ref(),
                &e,
                *peer,
            )
            .await
        }
        Action::Conflict { resolved, loser } => {
            Stats::inc(&inner.stats.conflicts);
            // The local entry is the loser: preserve it, then install the winner ([S-RC-4]).
            if !synth_fs::disk_matches(&rt.cfg.root, &loser.path, local.as_ref())? {
                return mismatch(inner, share, guard, local.as_ref(), &resolved, *peer).await;
            }
            let expect = if loser.is_live_file() {
                let to = conflict_path(&loser)?;
                synth_fs::rename_within(&rt.cfg.root, &loser.path, &to)?;
                tracing::info!(from = %loser.path, to = %to, "conflict copy");
                // [S-RC-5] the copy is an ordinary new file: record it now, not at the next scan.
                scan::rescan_path(inner, share, &to)?;
                None
            } else {
                local.clone()
            };
            apply(
                inner,
                share,
                guard,
                local.clone(),
                expect.as_ref(),
                &resolved,
                *peer,
            )
            .await
        }
    }
}

/// The disk does not match the index ([S-SM-1]).
async fn mismatch(
    inner: &Arc<Inner>,
    share: &ShareId,
    guard: MutexGuard<'_, ()>,
    local: Option<&FileEntry>,
    want: &FileEntry,
    peer: DeviceId,
) -> Result<Outcome> {
    let rt = &inner.shares[share];
    if rt.cfg.self_role == Role::ReadWrite {
        // Record the local change first; the next pass will see it as a conflict if needed.
        scan::rescan_path(inner, share, &want.path)?;
        return Ok(Outcome::Retry);
    }
    // [S-AC-7] receive-only: keep the local edit as a conflict copy, then take the remote.
    let root = &rt.cfg.root;
    match synth_fs::stat(root, &want.path)? {
        Some(item) if item.kind == EntryKind::File => {
            let fsp = synth_fs::safe_target(root, &want.path)?;
            let (_, h, _) = synth_fs::hash_file(&fsp)?;
            if want.is_live_file() && h == want.hash {
                synth_fs::set_mtime(root, &want.path, want.mtime_ns)?;
                inner.put_local(share, want)?;
                return Ok(Outcome::Done);
            }
            let pseudo = FileEntry {
                mtime_ns: item.mtime_ns,
                modified_by: inner.me,
                ..want.clone()
            };
            synth_fs::rename_within(root, &want.path, &conflict_path(&pseudo)?)?;
            Box::pin(apply(inner, share, guard, local.cloned(), None, want, peer)).await
        }
        Some(_) => bail!("local directory blocks receive-only update"),
        None => Box::pin(apply(inner, share, guard, local.cloned(), None, want, peer)).await,
    }
}

/// Make the disk and index match `e`, given that the disk currently holds `expect`.
async fn apply(
    inner: &Arc<Inner>,
    share: &ShareId,
    guard: MutexGuard<'_, ()>,
    local_snapshot: Option<FileEntry>,
    expect: Option<&FileEntry>,
    e: &FileEntry,
    src: DeviceId,
) -> Result<Outcome> {
    let rt = &inner.shares[share];
    let root = rt.cfg.root.clone();
    if !synth_fs::disk_matches(&root, &e.path, expect)? {
        return mismatch(inner, share, guard, expect, e, src).await;
    }
    let disk_kind = expect.filter(|x| !x.deleted).map(|x| x.kind);
    if e.deleted {
        match disk_kind {
            None => {}
            Some(EntryKind::File) => synth_fs::remove_file(&root, &e.path)?,
            Some(EntryKind::Dir) => {
                if !synth_fs::remove_dir_if_empty(&root, &e.path)? {
                    // [S-TB-3]: local content keeps the directory alive.
                    let x = expect.expect("dir exists");
                    let keep = FileEntry {
                        version: x
                            .version
                            .merge(&e.version)
                            .bumped(inner.me.short(), synth_fs::now_secs()),
                        modified_by: inner.me,
                        ..x.clone()
                    };
                    inner.put_local(share, &keep)?;
                    return Ok(Outcome::Done);
                }
            }
        }
        inner.put_local(share, e)?;
        return Ok(Outcome::Done);
    }
    match e.kind {
        EntryKind::Dir => {
            if disk_kind == Some(EntryKind::File) {
                synth_fs::remove_file(&root, &e.path)?;
            }
            synth_fs::create_dir(&root, &e.path)?;
            inner.put_local(share, e)?;
            Ok(Outcome::Done)
        }
        EntryKind::File => {
            // Same content already on disk (e.g. the winner adopting a loser's merged vector).
            if let Some(x) = expect.filter(|x| x.is_live_file() && x.hash == e.hash) {
                if x.mtime_ns != e.mtime_ns {
                    synth_fs::set_mtime(&root, &e.path, e.mtime_ns)?;
                }
                inner.put_local(share, e)?;
                return Ok(Outcome::Done);
            }
            if disk_kind == Some(EntryKind::Dir) && !synth_fs::remove_dir_if_empty(&root, &e.path)?
            {
                bail!("directory not empty, cannot replace with file");
            }
            drop(guard);
            let staged = fetch(inner, share, e, src, expect).await?;
            let _guard = rt.lock.lock().await;
            // Anything changed while we were downloading? Then start over (staged data is kept).
            if inner.store().get(share, &e.path)? != local_snapshot
                || !synth_fs::disk_matches(&root, &e.path, expect)?
            {
                return Ok(Outcome::Retry);
            }
            synth_fs::install_file(&root, &e.path, &staged, e.mtime_ns)?;
            inner.put_local(share, e)?;
            Ok(Outcome::Done)
        }
    }
}

/// A live local entry spelled differently from `p` or from one of its ancestors ([S-PA-3]).
fn index_collision(
    inner: &Inner,
    share: &ShareId,
    p: &synth_core::RelPath,
) -> Result<Option<synth_core::RelPath>> {
    let mut cur = Some(p.clone());
    while let Some(q) = cur {
        if let Some(other) = inner.store().colliding(share, &q)?.into_iter().next() {
            return Ok(Some(other));
        }
        cur = q.parent();
    }
    Ok(None)
}

/// Assemble `e` in the staging area, reusing verified local data ([S-CT-3], [S-CT-4]).
async fn fetch(
    inner: &Arc<Inner>,
    share: &ShareId,
    e: &FileEntry,
    src: DeviceId,
    expect: Option<&FileEntry>,
) -> Result<PathBuf> {
    let root = inner.shares[share].cfg.root.clone();
    let staged = synth_fs::part_path(&root, &e.hash)?;
    // Local sources: the file currently at this path, and any live file with the same content
    // (which makes renames and copies free, [S-PA-6]).
    let mut local_sources: Vec<PathBuf> = Vec::new();
    for c in inner.store().find_by_hash(share, &e.hash)? {
        if synth_fs::disk_matches(&root, &c.path, Some(&c)).unwrap_or(false) {
            local_sources.push(synth_fs::safe_target(&root, &c.path)?);
        }
    }
    if let Some(x) = expect.filter(|x| x.is_live_file()) {
        local_sources.push(synth_fs::safe_target(&root, &x.path)?);
    }
    let (staged2, blocks, size) = (staged.clone(), e.blocks.clone(), e.size);
    let (have, reused) = tokio::task::spawn_blocking(move || -> Result<(Vec<bool>, u64)> {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&staged2)?;
        f.set_len(size)?;
        drop(f);
        let mut have = synth_fs::verified_blocks(&staged2, &blocks);
        let mut reused = 0;
        for src in &local_sources {
            for (i, want) in blocks.iter().enumerate() {
                if have[i] {
                    continue;
                }
                if let Ok(b) = synth_fs::read_block(src, i as u32) {
                    if blake3::hash(&b).as_bytes() == want {
                        synth_fs::write_block(&staged2, i as u32, &b)?;
                        have[i] = true;
                        reused += 1;
                    }
                }
            }
        }
        Ok((have, reused))
    })
    .await??;
    for _ in 0..reused {
        Stats::inc(&inner.stats.blocks_reused);
    }
    let mut sources = vec![src];
    for p in inner.store().peers_with(share, &e.path, &e.hash)? {
        if !sources.contains(&p) {
            sources.push(p);
        }
    }
    for (i, want) in e.blocks.iter().enumerate() {
        if have[i] {
            continue;
        }
        let mut got = false;
        for p in &sources {
            let Some(conn) = inner.conn_to(p) else {
                continue;
            };
            match crate::net::request_block(&conn, *share, e.hash, i as u32).await {
                Ok(BlockResponse::Data(d)) if blake3::hash(&d).as_bytes() == want => {
                    synth_fs::write_block(&staged, i as u32, &d)?;
                    Stats::inc(&inner.stats.blocks_fetched);
                    got = true;
                    break;
                }
                Ok(other) => {
                    tracing::debug!(peer = %p, block = i, "block not served: {:?}", matches!(other, BlockResponse::Data(_)))
                }
                Err(err) => tracing::debug!(peer = %p, block = i, "block request failed: {err:#}"),
            }
        }
        if !got {
            return Err(anyhow!(
                "block {i} of {} unavailable from connected peers",
                e.path
            ));
        }
    }
    let staged2 = staged.clone();
    let (size, hash, _) =
        tokio::task::spawn_blocking(move || synth_fs::hash_file(&staged2)).await??;
    if hash != e.hash || size != e.size {
        let _ = std::fs::remove_file(&staged);
        bail!("assembled file failed verification");
    }
    Ok(staged)
}
