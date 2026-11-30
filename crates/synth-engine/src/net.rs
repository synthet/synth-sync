//! Connections, control streams, index exchange and block serving.
use crate::{ConnHandle, Inner, Stats};
use anyhow::{Result, bail};
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::time::Duration;
use synth_core::protocol::{BlockResponse, INDEX_BATCH, Message, PROTOCOL_VERSION};
use synth_core::{DeviceId, ShareId};
use synth_transport::{Connection, RecvHalf, SendHalf, read_msg, write_msg};
use tokio::io::AsyncWriteExt;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const BLOCK_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn accept_loop(inner: Arc<Inner>) {
    while let Some(conn) = inner.transport.accept().await {
        let dialer = conn.remote_id();
        handle_conn(&inner, conn, dialer);
    }
}

pub(crate) async fn dial_loop(inner: Arc<Inner>) {
    loop {
        for peer in inner.cfg.peers.clone() {
            if inner.shares_with(&peer.id).is_empty() || inner.conn_to(&peer.id).is_some() {
                continue;
            }
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, inner.transport.connect(&peer)).await {
                Ok(Ok(conn)) => {
                    if conn.remote_id() != peer.id {
                        tracing::warn!("dialed {} but authenticated {}", peer.id, conn.remote_id());
                        conn.close();
                        continue;
                    }
                    handle_conn(&inner, conn, inner.me);
                }
                Ok(Err(e)) => tracing::debug!(peer = %peer.id, "dial failed: {e:#}"),
                Err(_) => tracing::debug!(peer = %peer.id, "dial timed out"),
            }
        }
        tokio::time::sleep(inner.cfg.dial_interval).await;
    }
}

fn handle_conn(inner: &Arc<Inner>, conn: Arc<dyn Connection>, dialer: DeviceId) {
    let peer = conn.remote_id();
    // [S-AC-5]: strangers get nothing.
    if inner.shares_with(&peer).is_empty() {
        Stats::inc(&inner.stats.rejected_connections);
        tracing::info!(%peer, "rejecting connection from unknown device");
        conn.close();
        return;
    }
    let serial = inner.conn_serial.fetch_add(1, AtomicOrdering::Relaxed);
    {
        let mut conns = inner.conns.lock().unwrap();
        if let Some(old) = conns.get(&peer) {
            // [S-IX-4]: keep the connection dialed by the smaller DeviceId.
            let preferred = inner.me.min(peer);
            if old.dialer == preferred && dialer != preferred {
                conn.close();
                return;
            }
            old.conn.close();
        }
        conns.insert(
            peer,
            ConnHandle {
                conn: conn.clone(),
                dialer,
                serial,
            },
        );
    }
    tracing::info!(%peer, path = conn.path_kind(), "connected");
    let i = inner.clone();
    let c = conn.clone();
    inner.spawn(async move {
        c.closed().await;
        let mut conns = i.conns.lock().unwrap();
        if conns.get(&peer).map(|h| h.serial) == Some(serial) {
            conns.remove(&peer);
            tracing::info!(%peer, "disconnected");
        }
    });
    let i = inner.clone();
    let c = conn.clone();
    inner.spawn(async move {
        while let Ok((w, r)) = c.accept_bi().await {
            let i2 = i.clone();
            let c2 = c.clone();
            i.spawn(async move { handle_stream(i2, c2, w, r).await });
        }
    });
    if dialer == inner.me {
        let i = inner.clone();
        inner.spawn(async move {
            if let Err(e) = run_dialer_control(i, conn.clone()).await {
                tracing::debug!(%peer, "control ended: {e:#}");
            }
            conn.close();
        });
    }
}

fn hello(inner: &Inner, peer: &DeviceId) -> Message {
    Message::Hello {
        version: PROTOCOL_VERSION,
        device_name: inner.cfg.name.clone(),
        shares: inner.shares_with(peer),
    }
}

async fn run_dialer_control(inner: Arc<Inner>, conn: Arc<dyn Connection>) -> Result<()> {
    let peer = conn.remote_id();
    let (mut w, mut r) = conn.open_bi().await?;
    write_msg(&mut w, &hello(&inner, &peer)).await?;
    let theirs = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_msg(&mut r)).await??;
    let Some(Message::Hello {
        version, shares, ..
    }) = theirs
    else {
        bail!("expected Hello")
    };
    control(inner, conn, w, r, version, shares).await
}

async fn handle_stream(
    inner: Arc<Inner>,
    conn: Arc<dyn Connection>,
    mut w: SendHalf,
    mut r: RecvHalf,
) {
    let peer = conn.remote_id();
    let first = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_msg(&mut r)).await {
        Ok(Ok(Some(m))) => m,
        Ok(Err(e)) => {
            tracing::warn!(%peer, "malformed message, closing connection: {e:#}");
            conn.close();
            return;
        }
        _ => return,
    };
    match first {
        Message::Hello {
            version, shares, ..
        } => {
            if write_msg(&mut w, &hello(&inner, &peer)).await.is_err() {
                return;
            }
            if let Err(e) = control(inner, conn.clone(), w, r, version, shares).await {
                tracing::debug!(%peer, "control ended: {e:#}");
            }
            conn.close();
        }
        Message::BlockRequest { share, hash, index } => {
            let resp = serve_block(&inner, &peer, &share, &hash, index).await;
            let _ = write_msg(&mut w, &Message::BlockResponse(resp)).await;
            let _ = w.shutdown().await;
        }
        _ => {}
    }
}

async fn control(
    inner: Arc<Inner>,
    conn: Arc<dyn Connection>,
    w: SendHalf,
    mut r: RecvHalf,
    version: u32,
    their_shares: Vec<ShareId>,
) -> Result<()> {
    let peer = conn.remote_id();
    if version != PROTOCOL_VERSION {
        bail!("unsupported protocol version {version}");
    }
    let shares: Vec<ShareId> = inner
        .shares_with(&peer)
        .into_iter()
        .filter(|s| their_shares.contains(s))
        .collect();
    let sender = {
        let i = inner.clone();
        tokio::spawn(index_sender(i, shares, w))
    };
    let res = loop {
        let m = tokio::select! {
            m = read_msg(&mut r) => m,
            _ = conn.closed() => break Ok(()),
        };
        match m {
            Ok(Some(Message::Index { share, entries, .. })) => {
                if inner.role_of(&share, &peer).is_none() {
                    continue; // [S-AC-5]
                }
                if let Err(e) = inner.store().put_remote(&share, &peer, &entries) {
                    break Err(e);
                }
                inner
                    .last_index
                    .lock()
                    .unwrap()
                    .insert(share, std::time::Instant::now());
                inner.pull_notify.notify_one();
            }
            Ok(Some(_)) => {}
            Ok(None) => break Ok(()),
            Err(e) => {
                // A closed or lost connection (including the duplicate that [S-IX-4] closes) is
                // routine; only a frame that does not decode is a protocol violation.
                if conn_lost(&e) {
                    tracing::debug!(%peer, "control stream ended: {e:#}");
                } else {
                    tracing::warn!(%peer, "malformed message, closing connection: {e:#}");
                }
                break Err(e);
            }
        }
    };
    sender.abort();
    res
}

/// Did reading fail because the stream or connection went away (an I/O error), rather than
/// because the peer sent bytes that do not decode?
fn conn_lost(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<std::io::Error>())
}

/// [S-IX-2]: full index first, then increments.
async fn index_sender(inner: Arc<Inner>, shares: Vec<ShareId>, mut w: SendHalf) {
    let mut rx = inner.seq_tx.subscribe();
    let mut last = 0i64;
    loop {
        rx.borrow_and_update();
        let cur = match inner.store().max_seq() {
            Ok(c) => c,
            Err(_) => return,
        };
        for share in &shares {
            let batch = match inner.store().since(share, last) {
                Ok(v) => v,
                Err(_) => return,
            };
            let entries: Vec<_> = batch
                .into_iter()
                .filter(|(s, _)| *s <= cur)
                .map(|(_, e)| e)
                .collect();
            let mut first = last == 0;
            for chunk in entries.chunks(INDEX_BATCH) {
                let m = Message::Index {
                    share: *share,
                    entries: chunk.to_vec(),
                    full: first,
                };
                first = false;
                if write_msg(&mut w, &m).await.is_err() {
                    return;
                }
            }
        }
        last = cur;
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn serve_block(
    inner: &Arc<Inner>,
    peer: &DeviceId,
    share: &ShareId,
    hash: &[u8; 32],
    index: u32,
) -> BlockResponse {
    if inner.role_of(share, peer).is_none() {
        Stats::inc(&inner.stats.requests_denied);
        return BlockResponse::Denied;
    }
    let root = inner.shares[share].cfg.root.clone();
    let candidates = inner.store().find_by_hash(share, hash).unwrap_or_default();
    let res = tokio::task::spawn_blocking(move || {
        for c in candidates {
            let Some(want) = c.blocks.get(index as usize) else {
                continue;
            };
            if !synth_fs::disk_matches(&root, &c.path, Some(&c)).unwrap_or(false) {
                continue;
            }
            let Ok(p) = synth_fs::safe_target(&root, &c.path) else {
                continue;
            };
            if let Ok(data) = synth_fs::read_block(&p, index) {
                if blake3::hash(&data).as_bytes() == want {
                    return Some(data);
                }
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    match res {
        Some(d) => {
            Stats::inc(&inner.stats.blocks_served);
            BlockResponse::Data(d)
        }
        None => BlockResponse::Unavailable,
    }
}

pub(crate) async fn request_block(
    conn: &Arc<dyn Connection>,
    share: ShareId,
    hash: [u8; 32],
    index: u32,
) -> Result<BlockResponse> {
    let fut = async {
        let (mut w, mut r) = conn.open_bi().await?;
        write_msg(&mut w, &Message::BlockRequest { share, hash, index }).await?;
        w.shutdown().await?;
        match read_msg(&mut r).await? {
            Some(Message::BlockResponse(b)) => Ok(b),
            other => bail!("unexpected reply {other:?}"),
        }
    };
    tokio::time::timeout(BLOCK_TIMEOUT, fut).await?
}
