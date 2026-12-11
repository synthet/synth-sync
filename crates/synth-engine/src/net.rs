//! Connections, control streams, index exchange and block serving.
use crate::{ConnHandle, Inner, Stats};
use anyhow::{Result, bail};
use std::sync::Arc;
use std::sync::atomic::Ordering as AtomicOrdering;
use std::time::{Duration, SystemTime};
use synth_core::protocol::{BlockResponse, INDEX_BATCH, Message, PROTOCOL_VERSION};
use synth_core::{DeviceId, ShareId};
use synth_transport::{Connection, PeerAddr, RecvHalf, SendHalf, read_msg, write_msg};
use tokio::io::AsyncWriteExt;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const BLOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the wall clock is compared with the time slept ([S-IX-6]).
const WAKE_TICK: Duration = Duration::from_secs(1);
/// A tick that took this much longer on the wall clock than it slept means the PC was
/// suspended or the clock was set ([S-IX-6]).
const WAKE_SLACK: Duration = Duration::from_secs(5);

pub(crate) async fn accept_loop(inner: Arc<Inner>) {
    while let Some(conn) = inner.transport.accept().await {
        let dialer = conn.remote_id();
        handle_conn(&inner, conn, dialer);
    }
}

/// The wait before the next dial after a failed one ([S-IX-5]): double the last wait, kept
/// between `base` (the dial interval) and `cap`.
pub(crate) fn next_delay(cur: Duration, base: Duration, cap: Duration) -> Duration {
    cur.saturating_mul(2).min(cap.max(base)).max(base)
}

/// Whether a tick that slept `tick` but took `wall` on the wall clock shows a resume from
/// sleep or a clock change ([S-IX-6]). `None` means the wall clock went backwards.
pub(crate) fn clock_jumped(tick: Duration, wall: Option<Duration>) -> bool {
    wall.is_none_or(|w| w > tick + WAKE_SLACK)
}

/// Watch the wall clock and redial every peer after a jump ([S-IX-6]). Compares wall time
/// with the time slept rather than with `Instant`, which counts suspended time on some
/// systems and not on others.
pub(crate) async fn wake_watch(inner: Arc<Inner>) {
    loop {
        let before = SystemTime::now();
        tokio::time::sleep(WAKE_TICK).await;
        if clock_jumped(WAKE_TICK, SystemTime::now().duration_since(before).ok()) {
            tracing::info!("wall clock jumped (resumed from sleep?); dialing peers now");
            inner.redial();
        }
    }
}

/// Redial every peer when this device's network interface addresses change ([S-IX-6]): a
/// peer that was unreachable from the old network may be reachable from the new one, and its
/// backoff may have grown to the cap meanwhile.
pub(crate) async fn network_watch(inner: Arc<Inner>) {
    let mut changes = inner.transport.network_changes();
    while changes.changed().await.is_ok() {
        tracing::info!("network addresses changed; dialing peers now");
        inner.redial();
    }
}

/// Keep one peer connected for the life of the node ([S-IX-5]). Each peer has its own task,
/// so a dial that hangs never delays the others. After a failed dial the wait doubles up to
/// `dial_backoff_max`. Any connection with the peer whose control handshake completes,
/// inbound included, resets it, and so does [`Inner::redial`], which also abandons a dial in
/// flight ([S-IX-6]).
pub(crate) async fn dial_peer(inner: Arc<Inner>, peer: PeerAddr) {
    let base = inner.cfg.dial_interval;
    let cap = inner.cfg.dial_backoff_max.max(base);
    let mut delay = base;
    let mut redial = inner.redial.subscribe();
    let mut seen = inner.conn_gen(&peer.id);
    let mut streak = DialStreak::default();
    loop {
        let conns = inner.conn_gen(&peer.id);
        if conns != seen {
            seen = conns;
            delay = base;
            if let Some(n) = streak.connected() {
                tracing::info!(peer = %peer.id, "connected after {n} failed dial(s)");
            }
        }
        let wait = if inner.shares_with(&peer.id).is_empty() || inner.conn_to(&peer.id).is_some() {
            base
        } else {
            let attempt = tokio::select! {
                ok = dial_once(&inner, &peer) => Some(ok),
                _ = redial.changed() => None,
            };
            match attempt {
                // A connection counts only once its control handshake completes, which bumps
                // the peer's connection count and ends the wait below; until then it backs off
                // like a failure, so a peer that accepts and then rejects the handshake isn't
                // redialed at full rate.
                Some(outcome) => {
                    if let Dialed::Failed(e) = outcome {
                        inner.note_dial_failed(&peer.id, &e);
                        // Only the first failure of a streak reaches INFO: a peer that stays
                        // unreachable would otherwise log a line every dial interval.
                        if streak.failed() {
                            tracing::info!(
                                peer = %peer.id,
                                "dial failed: {e}; until a connection succeeds, further failures are logged at debug level"
                            );
                        } else {
                            tracing::debug!(peer = %peer.id, "dial failed: {e}");
                        }
                    }
                    let w = delay;
                    delay = next_delay(delay, base, cap);
                    w
                }
                // Redial requested while dialing: drop this dial and start a fresh one.
                None => {
                    delay = base;
                    continue;
                }
            }
        };
        // Sleep `wait`, checking every dial interval whether a connection with the peer has
        // completed its handshake since: that resets the backoff ([S-IX-5]) and has to cut a long
        // wait short, or a connection that drops soon after would be redialed only after it.
        let until = tokio::time::Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() || inner.conn_gen(&peer.id) != seen {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(left.min(base)) => {}
                _ = redial.changed() => {
                    delay = base;
                    break;
                }
            }
        }
    }
}

/// What one dial did.
enum Dialed {
    /// It produced a connection. That resets the backoff only once its control handshake
    /// completes ([S-IX-5]).
    Connection,
    /// No connection, for the reason given.
    Failed(String),
}

/// One dial.
async fn dial_once(inner: &Arc<Inner>, peer: &PeerAddr) -> Dialed {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, inner.transport.connect(peer)).await {
        Ok(Ok(conn)) => {
            if conn.remote_id() != peer.id {
                // Logged at WARN every time, not only as the first failure of a streak: it
                // means the address answers as a different device.
                let e = format!("dialed {} but authenticated {}", peer.id, conn.remote_id());
                tracing::warn!(peer = %peer.id, "{e}");
                conn.close();
                return Dialed::Failed(e);
            }
            handle_conn(inner, conn, inner.me);
            Dialed::Connection
        }
        Ok(Err(e)) => Dialed::Failed(format!("{e:#}")),
        Err(_) => Dialed::Failed(format!("timed out after {HANDSHAKE_TIMEOUT:?}")),
    }
}

/// Failed dials to one peer since a connection with it last completed its handshake. Keeps
/// an unreachable peer visible at INFO without a line every dial interval: the first failure
/// of a streak is reported, and so is the connection that ends it.
#[derive(Default)]
pub(crate) struct DialStreak {
    failures: u32,
}

impl DialStreak {
    /// Count a failed dial. True for the first failure of a streak, the one to report.
    pub(crate) fn failed(&mut self) -> bool {
        self.failures = self.failures.saturating_add(1);
        self.failures == 1
    }

    /// A connection with the peer completed its handshake: end the streak. Returns how many
    /// failed dials it ended, if any.
    pub(crate) fn connected(&mut self) -> Option<u32> {
        let n = std::mem::take(&mut self.failures);
        (n > 0).then_some(n)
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
        let current = conns.get(&peer).map(|h| h.serial) == Some(serial);
        if current {
            conns.remove(&peer);
        }
        drop(conns);
        // Also for a replaced connection: its end is recorded if it was the handshaken one.
        i.note_disconnected(&peer, serial);
        if current {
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
    // [S-IX-5]: a connection whose control handshake completed resets the peer's dial backoff.
    inner.note_connected(&conn);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// [af-cgyql] Only the first failure of a streak is reported, the connection that ends
    /// the streak says how many failures it ended, and the next failure starts a new streak.
    #[test]
    fn a_dial_streak_reports_its_first_failure_and_its_end() {
        let mut s = DialStreak::default();
        assert_eq!(s.connected(), None, "no streak, nothing to report");
        assert!(s.failed(), "the first failure is reported");
        assert!(!s.failed());
        assert!(!s.failed());
        assert_eq!(s.connected(), Some(3));
        assert_eq!(s.connected(), None, "a streak is reported once");
        assert!(
            s.failed(),
            "a failure after a connection starts a new streak"
        );
    }

    // [S-IX-5]
    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let (base, cap) = (Duration::from_millis(50), Duration::from_millis(300));
        let mut d = base;
        let mut seen = vec![];
        for _ in 0..5 {
            seen.push(d.as_millis());
            d = next_delay(d, base, cap);
        }
        assert_eq!(seen, [50, 100, 200, 300, 300]);
        // A cap below the dial interval never makes dials faster than the interval.
        assert_eq!(next_delay(base, base, Duration::from_millis(10)), base);
    }

    // [S-IX-6]
    #[test]
    fn clock_jump_is_a_wall_time_well_past_the_tick() {
        let tick = Duration::from_secs(1);
        assert!(!clock_jumped(tick, Some(Duration::from_millis(1_050))));
        assert!(!clock_jumped(tick, Some(tick + WAKE_SLACK)));
        assert!(clock_jumped(tick, Some(Duration::from_secs(3_600))));
        assert!(
            clock_jumped(tick, None),
            "a clock that went backwards counts as a jump"
        );
    }
}
