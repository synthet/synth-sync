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
    let rows = hold_mass_deletion(inner, share, rows)?;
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
            Some(EntryKind::File) => remove_keeping_version(inner, share, &e.path)?,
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
                remove_keeping_version(inner, share, &e.path)?;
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
            // [S-TB-5] keep the content being replaced; a link, so the path keeps the old file
            // until the atomic rename below.
            if rt.cfg.keep_versions_days > 0 && disk_kind == Some(EntryKind::File) {
                synth_fs::preserve_version(
                    &root,
                    &e.path,
                    synth_fs::now_secs(),
                    synth_fs::Preserve::Link,
                )?;
            }
            synth_fs::install_file(&root, &e.path, &staged, e.mtime_ns)?;
            inner.put_local(share, e)?;
            Ok(Outcome::Done)
        }
    }
}

/// [S-TB-6] Drop this pass's deletions from `rows` (they stay dirty) when they would remove
/// too much of the share at once, unless an operator accepted the current hold.
fn hold_mass_deletion(
    inner: &Inner,
    share: &ShareId,
    rows: Vec<(DeviceId, FileEntry)>,
) -> Result<Vec<(DeviceId, FileEntry)>> {
    let rt = &inner.shares[share];
    let pct = usize::from(rt.cfg.max_delete_percent);
    let store = inner.store();
    let mut deletes = Vec::with_capacity(rows.len());
    for (peer, remote) in &rows {
        deletes.push(would_delete(inner, &store, share, peer, remote)?);
    }
    let n = deletes.iter().filter(|d| **d).count();
    let without_deletes = |rows: Vec<(DeviceId, FileEntry)>, deletes: Vec<bool>| {
        rows.into_iter()
            .zip(deletes)
            .filter(|(_, d)| !d)
            .map(|(r, _)| r)
            .collect::<Vec<_>>()
    };
    if n == 0 {
        return Ok(rows);
    }
    // A wipe reaches us as a burst of index batches. Apply deletions only once the burst is
    // over, so it is judged as a whole and cannot slip under the threshold in pieces.
    let quiet = inner
        .last_index
        .lock()
        .unwrap()
        .get(share)
        .is_none_or(|t| t.elapsed() >= DELETE_SETTLE);
    if !quiet {
        inner.pull_notify.notify_one();
        return Ok(without_deletes(rows, deletes));
    }
    // Deletions applied shortly before count too, so a slow trickle is caught as well.
    let recent = {
        let mut map = inner.recent_deletes.lock().unwrap();
        let q = map.entry(*share).or_default();
        while q.front().is_some_and(|t| t.elapsed() > DELETE_WINDOW) {
            q.pop_front();
        }
        q.len()
    };
    let live = store.list(share)?.iter().filter(|e| !e.deleted).count();
    let (total, base) = (n + recent, live + recent);
    let (held, accepted) = (crate::held_key(share), crate::accept_key(share));
    let record = |count: usize| {
        let mut map = inner.recent_deletes.lock().unwrap();
        let q = map.entry(*share).or_default();
        let now = std::time::Instant::now();
        q.extend(std::iter::repeat_n(now, count));
    };
    if pct >= 100 || total < crate::MASS_DELETE_MIN || total * 100 <= base * pct {
        store.meta_delete(&held)?;
        store.meta_delete(&accepted)?;
        record(n);
        return Ok(rows);
    }
    if store.meta_get(&accepted)?.is_some() {
        tracing::warn!(share = %share, deletions = n, live, "applying accepted mass deletion");
        store.meta_delete(&held)?;
        store.meta_delete(&accepted)?;
        inner.recent_deletes.lock().unwrap().remove(share);
        return Ok(rows);
    }
    let why = format!(
        "peers would delete {total} of {base} live entries (over {pct}%); deletions are held. \
         Check the other devices, then run `synth-sync share accept-deletes {share}`"
    );
    if crate::held_reason(&store, share)?.as_deref() != Some(why.as_str()) {
        tracing::error!(share = %share, "{why}");
        store.meta_set(&held, why.as_bytes())?;
    }
    Ok(without_deletes(rows, deletes))
}

/// Deletions wait until a share's incoming index has been quiet this long ([S-TB-6]).
const DELETE_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);
/// Deletions applied within this window count towards the mass-deletion threshold.
const DELETE_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);

/// Would processing this row delete a live local entry?
fn would_delete(
    inner: &Inner,
    store: &synth_store::Store,
    share: &ShareId,
    peer: &DeviceId,
    remote: &FileEntry,
) -> Result<bool> {
    if !remote.deleted
        || inner.role_of(share, peer) != Some(Role::ReadWrite)
        || inner.shares[share].ignore.is_ignored(&remote.path)
    {
        return Ok(false);
    }
    let Some(local) = store.get(share, &remote.path)? else {
        return Ok(false);
    };
    if local.deleted {
        return Ok(false);
    }
    Ok(match reconcile(Some(&local), remote) {
        Action::Adopt(e) => e.deleted,
        Action::Conflict { resolved, .. } => resolved.deleted,
        _ => false,
    })
}

/// Delete a local file on behalf of sync, keeping it in the versions area ([S-TB-5]).
fn remove_keeping_version(inner: &Inner, share: &ShareId, p: &synth_core::RelPath) -> Result<()> {
    let rt = &inner.shares[share];
    if rt.cfg.keep_versions_days > 0
        && synth_fs::preserve_version(
            &rt.cfg.root,
            p,
            synth_fs::now_secs(),
            synth_fs::Preserve::Move,
        )?
        .is_some()
    {
        return Ok(());
    }
    synth_fs::remove_file(&rt.cfg.root, p)
}

/// Hourly retention sweep of every share's versions area ([S-TB-5]).
pub(crate) async fn versions_loop(inner: Arc<Inner>) {
    loop {
        for rt in inner.shares.values() {
            let days = rt.cfg.keep_versions_days;
            if days == 0 || synth_fs::check_share_root(&rt.cfg.root).is_err() {
                continue;
            }
            let root = rt.cfg.root.clone();
            let cutoff = synth_fs::now_secs().saturating_sub(u64::from(days) * 86_400);
            match tokio::task::spawn_blocking(move || synth_fs::sweep_versions(&root, cutoff)).await
            {
                Ok(Ok(n)) if n > 0 => {
                    tracing::info!(share = %rt.cfg.id, removed = n, "expired versions")
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => tracing::warn!(share = %rt.cfg.id, "version sweep failed: {e:#}"),
                Err(e) => tracing::warn!("version sweep panicked: {e}"),
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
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

/// Block requests in flight per file. One request per round trip capped the engine at about
/// 30% of raw transport throughput; a small window hides the latency without large buffers
/// (at most this many 1 MiB blocks are held in memory per file).
pub const FETCH_WINDOW: usize = 8;

/// Peers to ask for block `i`, rotated so consecutive blocks start at different peers.
fn source_order(i: u32, sources: &[DeviceId]) -> impl Iterator<Item = DeviceId> + '_ {
    let n = sources.len().max(1);
    (0..sources.len()).map(move |k| sources[(i as usize + k) % n])
}

/// Tracks writes to staging files that run on blocking threads. Aborting the task that
/// started such a write does not stop it, so code that must know no write is still running
/// (a failed fetch, [`Node::shutdown`](crate::Node::shutdown)) waits for the gate to drain.
#[derive(Clone, Default)]
pub(crate) struct WriteGate {
    lock: Arc<tokio::sync::RwLock<()>>,
    /// Set by `close`: the write side, held for good so no new write can start.
    closed: Arc<tokio::sync::OnceCell<tokio::sync::OwnedRwLockWriteGuard<()>>>,
    /// Test hook: every write through this gate waits this long before it starts, so a test
    /// can stop a fetch while a write is in flight.
    #[cfg(test)]
    delay_ms: Arc<std::sync::atomic::AtomicU64>,
}

impl WriteGate {
    /// Run `f` on a blocking thread, holding a lease on each gate until `f` returns.
    pub(crate) async fn run<R: Send + 'static>(
        gates: &[&WriteGate],
        f: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R> {
        let mut leases = Vec::with_capacity(gates.len());
        for g in gates {
            leases.push(g.lock.clone().read_owned().await);
        }
        #[cfg(test)]
        let delay = gates
            .iter()
            .map(|g| g.delay_ms.load(std::sync::atomic::Ordering::SeqCst))
            .max()
            .unwrap_or(0);
        Ok(tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            std::thread::sleep(std::time::Duration::from_millis(delay));
            let r = f();
            drop(leases);
            r
        })
        .await?)
    }

    /// Wait until every write started through this gate has finished.
    pub(crate) async fn drained(&self) {
        drop(self.lock.write().await);
    }

    /// Wait for the writes in flight, then refuse new ones for good: a later `run` never
    /// starts its closure. A task that was aborted but is still mid-poll can reach `run`
    /// after its owner stopped, so draining alone is not enough at shutdown.
    pub(crate) async fn close(&self) {
        self.closed
            .get_or_init(|| self.lock.clone().write_owned())
            .await;
    }
}

/// Stop a fetch's block tasks and wait for the writes they started on blocking threads,
/// which aborting does not cancel. Once this returns, nothing writes to the staging file.
async fn abort_and_drain(tasks: &mut tokio::task::JoinSet<Result<()>>, gate: &WriteGate) {
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    gate.drained().await;
}

/// Fetch every missing block, up to [`FETCH_WINDOW`] at a time. Block `i` is asked of the
/// sources starting at `i mod n`, so a file held by several peers downloads from all of them
/// (multi-source transfer). Each block is verified against its hash before it is written
/// ([S-CT-3]), so a wrong or malicious peer can only cost a retry, never corrupt data.
async fn fetch_blocks(
    inner: &Arc<Inner>,
    share: &ShareId,
    e: &FileEntry,
    sources: &[DeviceId],
    have: &[bool],
    staged: &std::path::Path,
) -> Result<()> {
    let missing: Vec<u32> = (0..e.blocks.len() as u32)
        .filter(|i| !have[*i as usize])
        .collect();
    let mut pending = missing.into_iter();
    let mut tasks: tokio::task::JoinSet<Result<()>> = tokio::task::JoinSet::new();
    // This fetch's block writes, so the error path can wait for them to finish.
    let gate = WriteGate::default();
    // Peers that timed out on a block of this file. A peer that stays connected but never
    // answers would otherwise cost the full block timeout on every block that starts at it,
    // and those blocks fill the window. After its first timeout it is asked last.
    let slow: Arc<std::sync::Mutex<Vec<DeviceId>>> = Arc::default();
    let spawn_one = |tasks: &mut tokio::task::JoinSet<Result<()>>, i: u32| {
        let (gate, slow) = (gate.clone(), slow.clone());
        let (inner, share, hash, want) = (inner.clone(), *share, e.hash, e.blocks[i as usize]);
        let (sources, staged, path) = (sources.to_vec(), staged.to_path_buf(), e.path.clone());
        tasks.spawn(async move {
            let mut order: Vec<DeviceId> = source_order(i, &sources).collect();
            {
                let slow = slow.lock().unwrap();
                order.sort_by_key(|p| slow.contains(p));
            }
            for p in order {
                let Some(conn) = inner.conn_to(&p) else {
                    continue;
                };
                match crate::net::request_block(&conn, share, hash, i).await {
                    Ok(BlockResponse::Data(d)) if blake3::hash(&d).as_bytes() == &want => {
                        let st = staged.clone();
                        WriteGate::run(&[&gate, &inner.block_writes], move || {
                            synth_fs::write_block(&st, i, &d)
                        })
                        .await??;
                        Stats::inc(&inner.stats.blocks_fetched);
                        return Ok(());
                    }
                    Ok(other) => tracing::debug!(
                        peer = %p, block = i, "block not served (data with bad hash: {})",
                        matches!(other, BlockResponse::Data(_))
                    ),
                    Err(err) => {
                        tracing::debug!(peer = %p, block = i, "block request failed: {err:#}");
                        if err.is::<tokio::time::error::Elapsed>() {
                            let mut slow = slow.lock().unwrap();
                            if !slow.contains(&p) {
                                slow.push(p);
                            }
                        }
                    }
                }
            }
            Err(anyhow!(
                "block {i} of {path} unavailable from connected peers"
            ))
        });
    };
    for i in pending.by_ref().take(FETCH_WINDOW) {
        spawn_one(&mut tasks, i);
    }
    while let Some(res) = tasks.join_next().await {
        if let Err(err) = res.map_err(anyhow::Error::from).and_then(|r| r) {
            abort_and_drain(&mut tasks, &gate).await;
            return Err(err);
        }
        if let Some(i) = pending.next() {
            spawn_one(&mut tasks, i);
        }
    }
    Ok(())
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
    let prepare = move || -> Result<(Vec<bool>, u64)> {
        // A partial download from an interrupted transfer is resumed from its verified
        // blocks ([S-CT-4]); a staging file created just now has nothing worth checking.
        let resuming = staged2.exists();
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&staged2)?;
        f.set_len(size)?;
        drop(f);
        let mut have = if resuming {
            synth_fs::verified_blocks(&staged2, &blocks)
        } else {
            vec![false; blocks.len()]
        };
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
    };
    let (have, reused) = WriteGate::run(&[&inner.block_writes], prepare).await??;
    for _ in 0..reused {
        Stats::inc(&inner.stats.blocks_reused);
    }
    let mut sources = vec![src];
    for p in inner.store().peers_with(share, &e.path, &e.hash)? {
        if !sources.contains(&p) {
            sources.push(p);
        }
    }
    fetch_blocks(inner, share, e, &sources, &have, &staged).await?;
    let staged2 = staged.clone();
    let (size, hash, _) =
        tokio::task::spawn_blocking(move || synth_fs::hash_file(&staged2)).await??;
    if hash != e.hash || size != e.size {
        let _ = std::fs::remove_file(&staged);
        bail!("assembled file failed verification");
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hazard this gate exists for: aborting a task does not stop the blocking write it
    /// started. `drained` must still wait for that write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drained_waits_for_a_write_whose_task_was_aborted() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let gate = WriteGate::default();
        let done = Arc::new(AtomicBool::new(false));
        let (g, d) = (gate.clone(), done.clone());
        let task = tokio::spawn(async move {
            WriteGate::run(&[&g], move || {
                std::thread::sleep(std::time::Duration::from_millis(400));
                d.store(true, Ordering::SeqCst);
            })
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        task.abort();
        let _ = task.await;
        assert!(
            !done.load(Ordering::SeqCst),
            "the aborted task returned only after the write"
        );
        gate.drained().await;
        assert!(
            done.load(Ordering::SeqCst),
            "drained returned while the write ran"
        );
    }

    /// A slow write started through `gates`; the flag turns true when it has finished.
    fn slow_write(
        gates: Vec<WriteGate>,
    ) -> (
        tokio::task::JoinHandle<Result<()>>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = done.clone();
        let task = tokio::spawn(async move {
            let refs: Vec<&WriteGate> = gates.iter().collect();
            WriteGate::run(&refs, move || {
                std::thread::sleep(std::time::Duration::from_millis(400));
                d.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .await
        });
        (task, done)
    }

    fn is_set(flag: &std::sync::atomic::AtomicBool) -> bool {
        flag.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_fetch_waits_for_the_writes_its_tasks_started() {
        let gate = WriteGate::default();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut tasks: tokio::task::JoinSet<Result<()>> = tokio::task::JoinSet::new();
        let (g, d) = (gate.clone(), done.clone());
        tasks.spawn(async move {
            WriteGate::run(&[&g], move || {
                std::thread::sleep(std::time::Duration::from_millis(400));
                d.store(true, std::sync::atomic::Ordering::SeqCst);
            })
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        abort_and_drain(&mut tasks, &gate).await;
        assert!(is_set(&done), "returned while a block write still ran");
    }

    /// AC-1 for [`Node::shutdown`](crate::Node::shutdown): it waits for a block write in
    /// flight, and no write starts after it returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_block_writes_and_refuses_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        let me = DeviceId([7; 32]);
        let cfg = crate::NodeConfig {
            name: "gate".into(),
            db_path: dir.path().join("index.db"),
            shares: vec![],
            peers: vec![],
            scan_interval: std::time::Duration::from_secs(3600),
            dial_interval: std::time::Duration::from_secs(3600),
            dial_backoff_max: std::time::Duration::from_secs(3600),
            pull_interval: std::time::Duration::from_secs(3600),
            watch: false,
        };
        let net = synth_transport::memory::MemoryNetwork::new();
        let node = crate::Node::start(cfg, Arc::new(net.endpoint(me)))
            .await
            .unwrap();
        let (_task, done) = slow_write(vec![node.0.block_writes.clone()]);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        node.shutdown().await;
        assert!(
            is_set(&done),
            "shutdown returned while a block write still ran"
        );

        let (late, late_done) = slow_write(vec![node.0.block_writes.clone()]);
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert!(!is_set(&late_done), "a block write started after shutdown");
        late.abort();
        let second = tokio::time::timeout(std::time::Duration::from_secs(5), node.shutdown());
        assert!(second.await.is_ok(), "a second shutdown hung");
    }

    /// af-3f4qp: a real fetch whose block 1 no peer can serve fails while the write of block 0
    /// is still running. `fetch_blocks` must return only after that write, and nothing may
    /// write to the staging file afterwards.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_failed_fetch_returns_only_after_its_block_writes() {
        use synth_core::protocol::{Message, PROTOCOL_VERSION};
        use synth_core::{BLOCK_SIZE, RelPath, VersionVector};
        use synth_transport::{Transport, read_msg, write_msg};
        let secs = std::time::Duration::from_secs;
        let ms = std::time::Duration::from_millis;
        let dir = tempfile::tempdir().unwrap();
        let (me, peer_id, share) = (DeviceId([7; 32]), DeviceId([5; 32]), ShareId([42; 16]));
        let root = dir.path().join("share");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = crate::NodeConfig {
            name: "fetcher".into(),
            db_path: dir.path().join("index.db"),
            shares: vec![crate::ShareConfig {
                id: share,
                root: root.clone(),
                members: vec![crate::Member {
                    device: peer_id,
                    role: Role::ReadWrite,
                }],
                self_role: Role::ReadWrite,
                case_insensitive: None,
                ignore: vec![],
                keep_versions_days: 30,
                max_delete_percent: 50,
            }],
            peers: vec![synth_transport::PeerAddr {
                id: peer_id,
                addrs: vec![],
                hosts: vec![],
            }],
            scan_interval: secs(3600),
            dial_interval: ms(50),
            dial_backoff_max: ms(400),
            pull_interval: secs(3600),
            watch: false,
        };
        let net = synth_transport::memory::MemoryNetwork::new();
        let peer = net.endpoint(peer_id);
        let node = crate::Node::start(cfg, Arc::new(net.endpoint(me)))
            .await
            .unwrap();

        // A raw-protocol peer: finish the handshake, then serve block 0 and answer block 1
        // "unavailable" 100 ms after block 0 went out.
        let conn = tokio::time::timeout(secs(5), peer.accept())
            .await
            .unwrap()
            .unwrap();
        let (mut w, mut r) = conn.accept_bi().await.unwrap();
        assert!(matches!(
            read_msg(&mut r).await.unwrap(),
            Some(Message::Hello { .. })
        ));
        write_msg(
            &mut w,
            &Message::Hello {
                version: PROTOCOL_VERSION,
                device_name: "peer".into(),
                shares: vec![share],
            },
        )
        .await
        .unwrap();
        tokio::spawn(async move {
            let _w = w;
            while let Ok(Some(_)) = read_msg(&mut r).await {}
        });
        let b0 = vec![1u8; BLOCK_SIZE as usize];
        let b1 = vec![2u8; BLOCK_SIZE as usize];
        let served0 = Arc::new(tokio::sync::Notify::new());
        let (data0, s0) = (b0.clone(), served0.clone());
        tokio::spawn(async move {
            while let Ok((mut bw, mut br)) = conn.accept_bi().await {
                let (data0, s0) = (data0.clone(), s0.clone());
                tokio::spawn(async move {
                    let Ok(Some(Message::BlockRequest { index, .. })) = read_msg(&mut br).await
                    else {
                        return;
                    };
                    let reply = if index == 0 {
                        BlockResponse::Data(data0)
                    } else {
                        s0.notified().await;
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        BlockResponse::Unavailable
                    };
                    let _ = write_msg(&mut bw, &Message::BlockResponse(reply)).await;
                    if index == 0 {
                        s0.notify_one();
                    }
                    let _ = tokio::io::AsyncWriteExt::shutdown(&mut bw).await;
                });
            }
        });
        for _ in 0..250 {
            if node.0.conn_to(&peer_id).is_some() {
                break;
            }
            tokio::time::sleep(ms(20)).await;
        }
        assert!(
            node.0.conn_to(&peer_id).is_some(),
            "the node connects to the peer"
        );

        let whole: Vec<u8> = [b0.as_slice(), b1.as_slice()].concat();
        let e = FileEntry {
            path: RelPath::parse("two.bin").unwrap(),
            kind: EntryKind::File,
            version: VersionVector::default().bumped(peer_id.short(), 1),
            deleted: false,
            size: whole.len() as u64,
            mtime_ns: 0,
            hash: *blake3::hash(&whole).as_bytes(),
            blocks: vec![*blake3::hash(&b0).as_bytes(), *blake3::hash(&b1).as_bytes()],
            modified_by: peer_id,
        };
        let staged = synth_fs::part_path(&root, &e.hash).unwrap();
        // Block 0's write takes 500 ms; block 1 fails about 100 ms into it.
        node.0
            .block_writes
            .delay_ms
            .store(500, std::sync::atomic::Ordering::SeqCst);
        let res = fetch_blocks(&node.0, &share, &e, &[peer_id], &[false, false], &staged).await;
        let err = res.expect_err("block 1 is unavailable");
        assert!(err.to_string().contains("unavailable"), "{err:#}");
        let at_return = std::fs::read(&staged).ok();
        tokio::time::sleep(ms(900)).await;
        let later = std::fs::read(&staged).ok();
        assert!(
            at_return
                .as_deref()
                .is_some_and(|d| d.len() >= b0.len() && d[..b0.len()] == b0[..]),
            "fetch_blocks returned before the write of block 0 finished"
        );
        assert_eq!(
            at_return, later,
            "the staging file changed after the fetch failed"
        );
        node.shutdown().await;
    }

    #[test]
    fn source_order_rotates_and_covers_all_peers() {
        let peers: Vec<DeviceId> = (1..=3).map(|n| DeviceId([n; 32])).collect();
        for i in 0..6u32 {
            let order: Vec<_> = source_order(i, &peers).collect();
            assert_eq!(order.len(), 3);
            assert_eq!(
                order[0],
                peers[i as usize % 3],
                "block {i} starts at a rotated peer"
            );
            let mut sorted = order.clone();
            sorted.sort();
            assert_eq!(sorted, peers, "every peer is tried once as a fallback");
        }
        assert_eq!(source_order(5, &[]).count(), 0);
    }
}
