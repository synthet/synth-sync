//! The Synth Sync node: scanning, index exchange, pulling and serving blocks.
//! Rule tags refer to `specs/sync-semantics.md`.
// Nested `if`s are kept where each condition maps to a distinct spec rule.
#![allow(clippy::collapsible_if, clippy::collapsible_match)]
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use synth_core::{DeviceId, FileEntry, IgnoreSet, RelPath, ShareId};
use synth_store::Store;
use synth_transport::{Connection, PeerAddr, Transport};
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;

mod fswatch;
mod net;
mod pull;
mod scan;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    ReadWrite,
    ReadOnly,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Member {
    pub device: DeviceId,
    pub role: Role,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShareConfig {
    pub id: ShareId,
    pub root: PathBuf,
    /// Other devices of this share (static membership, see spec 7.2 *(spike)*).
    pub members: Vec<Member>,
    pub self_role: Role,
    /// Force case-insensitive collision checks; `None` = probe the filesystem ([S-PA-3]).
    #[serde(default)]
    pub case_insensitive: Option<bool>,
    /// Ignore patterns, applied on top of the built-in defaults ([S-IG-1]).
    #[serde(default)]
    pub ignore: Vec<String>,
    /// Days to keep files that sync deleted or replaced; 0 disables the versions area
    /// ([S-TB-5]).
    #[serde(default = "default_keep_versions_days")]
    pub keep_versions_days: u32,
    /// Hold incoming deletions when one pass would delete more than this share of live files
    /// (and at least [`MASS_DELETE_MIN`] of them); 100 disables the hold ([S-TB-6]).
    #[serde(default = "default_max_delete_percent")]
    pub max_delete_percent: u8,
}

pub fn default_max_delete_percent() -> u8 {
    50
}

/// Deletions below this count are never held, so small shares sync normally.
pub const MASS_DELETE_MIN: usize = 10;

pub fn default_keep_versions_days() -> u32 {
    30
}

pub fn default_dial_backoff_max() -> Duration {
    Duration::from_secs(10)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeConfig {
    pub name: String,
    pub db_path: PathBuf,
    pub shares: Vec<ShareConfig>,
    pub peers: Vec<PeerAddr>,
    #[serde(with = "secs")]
    pub scan_interval: Duration,
    #[serde(with = "secs")]
    pub dial_interval: Duration,
    /// Longest wait between dials to a peer that keeps failing. Waits double from
    /// `dial_interval` up to this ([S-IX-5]).
    #[serde(default = "default_dial_backoff_max", with = "secs")]
    pub dial_backoff_max: Duration,
    #[serde(with = "secs")]
    pub pull_interval: Duration,
    /// Watch share folders for changes and scan soon after one, instead of waiting for
    /// `scan_interval` ([S-SM-2]: hints only; the periodic scan stays the safety net).
    #[serde(default)]
    pub watch: bool,
}

mod secs {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;
    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(d.as_secs_f64())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        Ok(Duration::from_secs_f64(f64::deserialize(d)?))
    }
}

#[derive(Default, Debug)]
pub struct Stats {
    pub blocks_fetched: AtomicU64,
    pub blocks_reused: AtomicU64,
    pub blocks_served: AtomicU64,
    pub requests_denied: AtomicU64,
    pub conflicts: AtomicU64,
    pub ignored_readonly: AtomicU64,
    pub rejected_connections: AtomicU64,
}

impl Stats {
    pub fn get(c: &AtomicU64) -> u64 {
        c.load(AtomicOrdering::Relaxed)
    }
    fn inc(c: &AtomicU64) {
        c.fetch_add(1, AtomicOrdering::Relaxed);
    }
}

struct ConnHandle {
    conn: Arc<dyn Connection>,
    dialer: DeviceId,
    serial: u64,
}

struct ShareRt {
    cfg: ShareConfig,
    ignore: IgnoreSet,
    lock: tokio::sync::Mutex<()>,
    case_insensitive: bool,
}

pub(crate) struct Inner {
    me: DeviceId,
    cfg: NodeConfig,
    transport: Arc<dyn Transport>,
    store: Mutex<Store>,
    shares: HashMap<ShareId, ShareRt>,
    conns: Mutex<HashMap<DeviceId, ConnHandle>>,
    conn_serial: AtomicU64,
    /// How many connections each peer has had, so a dial task sees one that came and went
    /// while it waited ([S-IX-5]).
    conn_gen: Mutex<HashMap<DeviceId, u64>>,
    /// Each peer's link for [`Node::peer_states`].
    links: Mutex<HashMap<DeviceId, PeerLink>>,
    /// Bumped to make every dial task drop its backoff and dial now ([S-IX-6]).
    redial: watch::Sender<u64>,
    seq_tx: watch::Sender<i64>,
    pull_notify: Notify,
    scan_notify: Notify,
    tasks: Mutex<JoinSet<()>>,
    /// Staging-file writes on blocking threads; `shutdown` waits for them.
    block_writes: pull::WriteGate,
    watchers: Mutex<Vec<notify::RecommendedWatcher>>,
    /// When each share last received index entries ([S-TB-6] settle time).
    last_index: Mutex<HashMap<ShareId, std::time::Instant>>,
    /// When recent deletions were applied per share ([S-TB-6] window).
    recent_deletes: Mutex<HashMap<ShareId, std::collections::VecDeque<std::time::Instant>>>,
    pub stats: Stats,
}

/// One configured peer's link, as [`Node::peer_states`] reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerState {
    pub id: DeviceId,
    /// The path of the connection, once its control handshake has completed.
    pub connected: Option<String>,
    /// When the last connection that completed its handshake ended.
    pub disconnected_at: Option<std::time::SystemTime>,
    /// Failed dials since a connection last completed its handshake.
    pub failed_dials: u32,
    /// The last failed dial: when, and why. Kept after a reconnect, for reference.
    pub last_error: Option<(std::time::SystemTime, String)>,
}

/// What the node knows about one peer's link; see [`PeerState`].
#[derive(Clone, Debug, Default)]
struct PeerLink {
    /// The serial of the connection whose control handshake completed, while it lasts. Kept
    /// per connection, so a replaced or racing connection can't stand in for it.
    up: Option<u64>,
    /// A handshaken connection that a newer one displaced before it ended; its end is still
    /// recorded.
    replaced: Option<u64>,
    disconnected_at: Option<std::time::SystemTime>,
    failed_dials: u32,
    last_error: Option<(std::time::SystemTime, String)>,
}

impl PeerLink {
    /// A connection completed its control handshake. `live` is its serial if it is still the
    /// peer's current connection, or `None` if it has already been closed or replaced.
    fn handshaken(&mut self, live: Option<u64>) {
        // The handshake completed, so the dial streak ends either way (as `conn_gen` and the
        // dial task's `DialStreak` see it).
        self.failed_dials = 0;
        if let Some(s) = live {
            if let Some(old) = self.up.filter(|&old| old != s) {
                self.replaced = Some(old);
            }
            self.up = Some(s);
        }
    }

    /// Connection `serial` ended. Recorded only if it was the handshaken one.
    fn ended(&mut self, serial: u64, now: std::time::SystemTime) {
        if self.up == Some(serial) {
            self.up = None;
            self.disconnected_at = Some(now);
        } else if self.replaced == Some(serial) {
            self.replaced = None;
            self.disconnected_at = Some(now);
        }
    }

    /// Whether the peer's current connection (`current`, by serial) is the handshaken one.
    fn is_connected(&self, current: Option<u64>) -> bool {
        current.is_some() && current == self.up
    }
}

/// A running node. Cheap to clone.
#[derive(Clone)]
pub struct Node(Arc<Inner>);

impl Inner {
    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.store.lock().expect("store mutex poisoned")
    }

    /// Persist a local entry and notify index senders ([S-IX-1]).
    fn put_local(&self, share: &ShareId, e: &FileEntry) -> Result<()> {
        let seq = self.store().put(share, e)?;
        self.seq_tx.send_replace(seq);
        Ok(())
    }

    fn role_of(&self, share: &ShareId, peer: &DeviceId) -> Option<Role> {
        self.shares
            .get(share)?
            .cfg
            .members
            .iter()
            .find(|m| &m.device == peer)
            .map(|m| m.role)
    }

    fn shares_with(&self, peer: &DeviceId) -> Vec<ShareId> {
        let mut v: Vec<ShareId> = self
            .shares
            .values()
            .filter(|s| s.cfg.members.iter().any(|m| &m.device == peer))
            .map(|s| s.cfg.id)
            .collect();
        v.sort();
        v
    }

    fn spawn<F: std::future::Future<Output = ()> + Send + 'static>(&self, f: F) {
        self.tasks.lock().unwrap().spawn(f);
    }

    fn conn_to(&self, peer: &DeviceId) -> Option<Arc<dyn Connection>> {
        self.conns.lock().unwrap().get(peer).map(|h| h.conn.clone())
    }

    fn conn_gen(&self, peer: &DeviceId) -> u64 {
        self.conn_gen
            .lock()
            .unwrap()
            .get(peer)
            .copied()
            .unwrap_or(0)
    }

    fn note_connected(&self, conn: &Arc<dyn Connection>) {
        let peer = conn.remote_id();
        *self.conn_gen.lock().unwrap().entry(peer).or_default() += 1;
        // Lock order: `links`, then `conns` (as in `peer_states`). Holding `links` here means a
        // close task that removed `conn` first is seen, and one that removes it later finds
        // the link up when it calls `note_disconnected`.
        let mut links = self.links.lock().unwrap();
        let live = self
            .conns
            .lock()
            .unwrap()
            .get(&peer)
            .filter(|h| Arc::ptr_eq(&h.conn, conn))
            .map(|h| h.serial);
        links.entry(peer).or_default().handshaken(live);
    }

    /// Connection `serial` with `peer` ended. Recorded only if it had completed its handshake.
    fn note_disconnected(&self, peer: &DeviceId, serial: u64) {
        let mut links = self.links.lock().unwrap();
        links
            .entry(*peer)
            .or_default()
            .ended(serial, std::time::SystemTime::now());
    }

    fn note_dial_failed(&self, peer: &DeviceId, why: &str) {
        let mut links = self.links.lock().unwrap();
        let l = links.entry(*peer).or_default();
        l.failed_dials = l.failed_dials.saturating_add(1);
        l.last_error = Some((std::time::SystemTime::now(), why.to_string()));
    }

    fn redial(&self) {
        self.redial.send_modify(|g| *g = g.wrapping_add(1));
    }
}

fn held_key(share: &ShareId) -> String {
    format!("held_deletes:{share}")
}

fn accept_key(share: &ShareId) -> String {
    format!("accept_deletes:{share}")
}

/// Why deletions for `share` are held ([S-TB-6]); readable from any process using the index.
pub fn held_reason(store: &Store, share: &ShareId) -> Result<Option<String>> {
    Ok(store
        .meta_get(&held_key(share))?
        .map(|b| String::from_utf8_lossy(&b).into_owned()))
}

/// Release a current hold ([S-TB-6]). Errors when nothing is held, so an accept can never
/// pre-authorise a future mass deletion.
pub fn accept_held_deletes(store: &Store, share: &ShareId) -> Result<()> {
    if held_reason(store, share)?.is_none() {
        anyhow::bail!("no deletions are held for share {share}");
    }
    store.meta_set(&accept_key(share), b"1")
}

fn probe_case_insensitive(root: &std::path::Path) -> bool {
    let dir = root.join(synth_core::path::RESERVED_DIR);
    if std::fs::create_dir_all(&dir).is_err() {
        return true; // fail safe: do the stricter check
    }
    let upper = dir.join("CaseProbe");
    if std::fs::write(&upper, b"").is_err() {
        return true;
    }
    let ci = dir.join("caseprobe").exists();
    let _ = std::fs::remove_file(&upper);
    ci
}

impl Node {
    pub async fn start(cfg: NodeConfig, transport: Arc<dyn Transport>) -> Result<Node> {
        let me = transport.local_id();
        if let Some(parent) = cfg.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let store = Store::open(&cfg.db_path).context("open index")?;
        // Re-evaluate every remote row after restart: retries anything left half done.
        let mut shares = HashMap::new();
        for s in &cfg.shares {
            // A share with no index yet is new: create its folder and marker. A share with an
            // index whose folder or marker is missing stays detached; scans and pulls refuse to
            // touch it ([S-SM-2]) until the folder is back.
            if store.list(&s.id)?.is_empty() {
                std::fs::create_dir_all(s.root.join(synth_core::path::RESERVED_DIR))
                    .with_context(|| format!("create {}", s.root.display()))?;
            } else if let Err(e) = synth_fs::check_share_root(&s.root) {
                tracing::error!(share = %s.id, "share detached, not syncing it: {e:#}");
            }
            store.mark_all_remote_dirty(&s.id)?;
            let attached = synth_fs::check_share_root(&s.root).is_ok();
            let ci = s
                .case_insensitive
                .unwrap_or_else(|| !attached || probe_case_insensitive(&s.root));
            let ignore = IgnoreSet::with_defaults(s.ignore.iter().map(String::as_str))
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("ignore patterns of share {}", s.id))?;
            shares.insert(
                s.id,
                ShareRt {
                    cfg: s.clone(),
                    ignore,
                    lock: tokio::sync::Mutex::new(()),
                    case_insensitive: ci,
                },
            );
        }
        let seq = store.max_seq()?;
        let inner = Arc::new(Inner {
            me,
            cfg,
            transport,
            store: Mutex::new(store),
            shares,
            conns: Mutex::new(HashMap::new()),
            conn_serial: AtomicU64::new(0),
            conn_gen: Mutex::new(HashMap::new()),
            links: Mutex::new(HashMap::new()),
            redial: watch::channel(0).0,
            seq_tx: watch::channel(seq).0,
            pull_notify: Notify::new(),
            scan_notify: Notify::new(),
            tasks: Mutex::new(JoinSet::new()),
            block_writes: pull::WriteGate::default(),
            watchers: Mutex::new(Vec::new()),
            last_index: Mutex::new(HashMap::new()),
            recent_deletes: Mutex::new(HashMap::new()),
            stats: Stats::default(),
        });
        let node = Node(inner.clone());
        // [S-SM-2] full scan at startup, before talking to anyone. A share that cannot be
        // scanned (detached, [S-SM-4]) is logged and left alone; the others still sync.
        for id in node.0.shares.keys().copied().collect::<Vec<_>>() {
            if let Err(e) = scan::scan_share(&node.0, &id).await {
                tracing::error!(share = %id, "initial scan failed: {e:#}");
            }
        }
        inner.spawn(net::accept_loop(inner.clone()));
        // [S-IX-5]: one dial task per peer, spawned here so `shutdown` aborts them.
        for peer in inner.cfg.peers.clone() {
            inner.spawn(net::dial_peer(inner.clone(), peer));
        }
        inner.spawn(net::wake_watch(inner.clone()));
        inner.spawn(net::network_watch(inner.clone()));
        if inner.cfg.watch {
            *inner.watchers.lock().unwrap() = fswatch::start(&inner);
        }
        inner.spawn(scan::scan_loop(inner.clone()));
        inner.spawn(pull::pull_loop(inner.clone()));
        inner.spawn(pull::versions_loop(inner.clone()));
        Ok(node)
    }

    pub fn id(&self) -> DeviceId {
        self.0.me
    }

    pub fn stats(&self) -> &Stats {
        &self.0.stats
    }

    pub async fn scan_now(&self) -> Result<()> {
        for id in self.0.shares.keys().copied().collect::<Vec<_>>() {
            scan::scan_share(&self.0, &id).await?;
        }
        Ok(())
    }

    /// Ask the background scanner to run soon (e.g. from a filesystem watcher, [S-SM-2]).
    pub fn request_scan(&self) {
        self.0.scan_notify.notify_one();
    }

    pub async fn pull_now(&self) -> Result<()> {
        for id in self.0.shares.keys().copied().collect::<Vec<_>>() {
            pull::pull_share(&self.0, &id).await?;
        }
        Ok(())
    }

    pub fn entry(&self, share: &ShareId, path: &str) -> Result<Option<FileEntry>> {
        self.0.store().get(share, &RelPath::parse(path)?)
    }

    pub fn entries(&self, share: &ShareId) -> Result<Vec<FileEntry>> {
        self.0.store().list(share)
    }

    /// Paths the last scan could not read or list, with the reason ([S-SM-5]).
    pub fn problems(&self, share: &ShareId) -> Result<Vec<(String, String)>> {
        self.0.store().local_problems(share)
    }

    /// Why incoming deletions for a share are held ([S-TB-6]), or `None`.
    pub fn held(&self, share: &ShareId) -> Result<Option<String>> {
        held_reason(&self.0.store(), share)
    }

    /// Let the held deletions of a share proceed on the next pull pass ([S-TB-6]).
    pub fn accept_deletes(&self, share: &ShareId) -> Result<()> {
        accept_held_deletes(&self.0.store(), share)?;
        self.0.pull_notify.notify_one();
        Ok(())
    }

    /// Why a share is detached ([S-SM-4]), or `None` while it is attached.
    pub fn detached(&self, share: &ShareId) -> Option<String> {
        let rt = self.0.shares.get(share)?;
        synth_fs::check_share_root(&rt.cfg.root)
            .err()
            .map(|e| format!("{e:#}"))
    }

    pub fn blocked(&self, share: &ShareId) -> Result<Vec<(String, String)>> {
        self.0.store().blocked(share)
    }

    /// Drop every peer's dial backoff and dial unconnected peers now, for example after the PC
    /// resumed from sleep or its network changed ([S-IX-6]).
    pub fn redial_now(&self) {
        self.0.redial();
    }

    /// The link to each configured peer, sorted by device id.
    pub fn peer_states(&self) -> Vec<PeerState> {
        let links = self.0.links.lock().unwrap();
        let conns = self.0.conns.lock().unwrap();
        let mut v: Vec<PeerState> = self
            .0
            .cfg
            .peers
            .iter()
            .map(|p| {
                let l = links.get(&p.id).cloned().unwrap_or_default();
                PeerState {
                    id: p.id,
                    connected: conns
                        .get(&p.id)
                        .filter(|h| l.is_connected(Some(h.serial)))
                        .map(|h| h.conn.path_kind()),
                    disconnected_at: l.disconnected_at,
                    failed_dials: l.failed_dials,
                    last_error: l.last_error,
                }
            })
            .collect();
        v.sort_by_key(|s| s.id);
        v.dedup_by_key(|s| s.id);
        v
    }

    pub fn connected_peers(&self) -> Vec<(DeviceId, String)> {
        let mut v: Vec<_> = self
            .0
            .conns
            .lock()
            .unwrap()
            .iter()
            .map(|(k, h)| (*k, h.conn.path_kind()))
            .collect();
        v.sort();
        v
    }

    pub async fn shutdown(&self) {
        self.0.watchers.lock().unwrap().clear();
        let conns: Vec<_> = self
            .0
            .conns
            .lock()
            .unwrap()
            .drain()
            .map(|(_, h)| h.conn)
            .collect();
        for c in conns {
            c.close();
        }
        self.0.transport.close().await;
        let mut tasks = std::mem::take(&mut *self.0.tasks.lock().unwrap());
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        // Aborted pulls can leave block writes running on blocking threads, and an aborted
        // task that is mid-poll can still start one: wait for those and refuse new ones, so
        // nothing writes to a share after shutdown returns.
        self.0.block_writes.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::PeerLink;
    use std::time::{Duration, SystemTime};

    /// [af-t5oep] The link follows the connection whose handshake completed, not the peer.
    #[test]
    fn a_peer_link_follows_the_handshaken_connection() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);

        // Replacement: connection 2 replaces handshaken connection 1 before its own handshake.
        let mut l = PeerLink::default();
        l.handshaken(Some(1));
        assert!(l.is_connected(Some(1)));
        assert!(
            !l.is_connected(Some(2)),
            "2 has not completed its handshake"
        );
        l.ended(1, t);
        assert_eq!(l.disconnected_at, Some(t), "the end of 1 is recorded");
        l.handshaken(Some(2));
        assert!(l.is_connected(Some(2)));

        // Race: connection 3 closed before its handshake was noted, so it was never up.
        let mut l = PeerLink::default();
        l.handshaken(None);
        assert!(!l.is_connected(None));
        l.ended(3, t);
        assert_eq!(l.disconnected_at, None, "a connection that never came up");

        // A replaced connection that ends after its successor came up: its end is still
        // recorded, and the successor stays connected.
        let mut l = PeerLink::default();
        l.handshaken(Some(1));
        l.handshaken(Some(2));
        l.ended(1, t);
        assert_eq!(l.disconnected_at, Some(t), "the end of 1 is recorded");
        assert!(l.is_connected(Some(2)));
        l.ended(1, t + Duration::from_secs(1));
        assert_eq!(l.disconnected_at, Some(t), "recorded once");
        l.ended(2, t + Duration::from_secs(2));
        assert_eq!(l.disconnected_at, Some(t + Duration::from_secs(2)));
        assert!(!l.is_connected(Some(2)));

        // A completed handshake ends the dial streak, as the dial task's own count does, even if
        // the connection closed before it was noted.
        let mut l = PeerLink {
            failed_dials: 5,
            ..Default::default()
        };
        l.handshaken(None);
        assert_eq!(l.failed_dials, 0);
        assert!(!l.is_connected(None));
    }
}
