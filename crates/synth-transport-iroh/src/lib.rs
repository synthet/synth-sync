//! [`Transport`] over Iroh QUIC, configured for **no vendor infrastructure** by default:
//! no address lookup (no n0 DNS / pkarr), no relays, no port mapping. Peers are dialed by
//! public key at explicitly configured socket addresses. Optional relays must be
//! user-supplied URLs (self-hosted `iroh-relay`).
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use iroh::endpoint::{Connection as IrohConnection, QuicTransportConfig, presets};
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayMode, RelayUrl, SecretKey};
use std::net::SocketAddr;
use std::sync::Arc;
use synth_core::DeviceId;
use synth_core::protocol::ALPN;
use synth_transport::{Connection, PeerAddr, RecvHalf, SendHalf, Transport};
use tokio::sync::{Mutex, mpsc};

#[derive(Clone, Debug, Default)]
pub struct IrohOptions {
    /// Sockets to bind; empty = Iroh's default (all interfaces, ephemeral ports).
    pub bind: Vec<SocketAddr>,
    /// User-operated relay servers. Empty = relays disabled.
    pub relays: Vec<String>,
}

/// QUIC keep-alive: must stay well below [`IDLE_TIMEOUT`] on both peers.
pub const KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(2);
/// A connection silent this long is considered dead.
pub const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6);
/// Failed incoming handshakes reach INFO at most this often.
const HANDSHAKE_REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Lets a log line through at most once per interval, counting the ones it holds back, so a
/// repeated failure stays visible at INFO without flooding the log.
struct Throttle {
    every: std::time::Duration,
    state: std::sync::Mutex<(Option<std::time::Instant>, u64)>,
}

impl Throttle {
    fn new(every: std::time::Duration) -> Self {
        Throttle {
            every,
            state: std::sync::Mutex::new((None, 0)),
        }
    }

    /// Whether a line may be logged at `now`: `Some(n)` with the number held back since the
    /// last one, or `None` (counted) when the last one was less than an interval ago.
    fn allow(&self, now: std::time::Instant) -> Option<u64> {
        let mut s = self.state.lock().unwrap();
        match s.0 {
            Some(last) if now.saturating_duration_since(last) < self.every => {
                s.1 += 1;
                None
            }
            _ => {
                s.0 = Some(now);
                Some(std::mem::take(&mut s.1))
            }
        }
    }
}

pub fn generate_secret() -> [u8; 32] {
    rand::random()
}

pub fn device_id_for(secret: &[u8; 32]) -> DeviceId {
    DeviceId(*SecretKey::from_bytes(secret).public().as_bytes())
}

pub struct IrohTransport {
    ep: Endpoint,
    incoming: Mutex<mpsc::Receiver<Arc<dyn Connection>>>,
    accept_task: tokio::task::JoinHandle<()>,
    net_changes: tokio::sync::watch::Sender<u64>,
    net_task: tokio::task::JoinHandle<()>,
}

/// How often this device's interface addresses are compared with the last look.
const INTERFACE_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Interface name and addresses of every interface that is up, sorted, so two looks at an
/// unchanged network compare equal.
type InterfaceSnapshot = Vec<(String, Vec<std::net::IpAddr>)>;

fn normalize(mut snap: InterfaceSnapshot) -> InterfaceSnapshot {
    for (_, addrs) in &mut snap {
        addrs.sort();
        addrs.dedup();
    }
    snap.sort();
    snap
}

fn interface_snapshot() -> InterfaceSnapshot {
    normalize(
        netdev::get_interfaces()
            .into_iter()
            .filter(|i| i.is_up())
            .map(|i| {
                let v4 = i.ipv4.iter().map(|n| std::net::IpAddr::V4(n.addr()));
                let v6 = i.ipv6.iter().map(|n| std::net::IpAddr::V6(n.addr()));
                (i.name, v4.chain(v6).collect())
            })
            .collect(),
    )
}

/// Take `snapshot` every `period` and bump `tx` when it differs from the last one ([S-IX-6]).
async fn watch_interfaces<F>(
    tx: tokio::sync::watch::Sender<u64>,
    period: std::time::Duration,
    snapshot: F,
) where
    F: Fn() -> InterfaceSnapshot + Clone + Send + 'static,
{
    let mut last = tokio::task::spawn_blocking(snapshot.clone())
        .await
        .unwrap_or_default();
    loop {
        tokio::time::sleep(period).await;
        let Ok(now) = tokio::task::spawn_blocking(snapshot.clone()).await else {
            continue;
        };
        if now != last {
            tracing::info!("network interface addresses changed");
            last = now;
            tx.send_modify(|n| *n += 1);
        }
    }
}

impl IrohTransport {
    pub async fn bind(secret: [u8; 32], opts: IrohOptions) -> Result<Self> {
        // `Minimal` = crypto provider only: no address lookup, relays disabled.
        // Notice a dead connection (peer asleep, restarted or off the network) within seconds.
        // Until it is noticed, the duplicate-connection rule ([S-IX-4]) can keep rejecting the
        // peer's fresh connections, so this bounds how long a reconnect can take.
        let quic = QuicTransportConfig::builder()
            .keep_alive_interval(KEEP_ALIVE)
            .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().expect("idle timeout fits")))
            .build();
        let mut b = Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::from_bytes(&secret))
            .alpns(vec![ALPN.to_vec()])
            .transport_config(quic);
        if !opts.bind.is_empty() {
            b = b.clear_ip_transports();
            for a in &opts.bind {
                b = b.bind_addr(*a).map_err(|e| anyhow!("bind {a}: {e}"))?;
            }
        }
        if !opts.relays.is_empty() {
            let urls: Vec<RelayUrl> = opts
                .relays
                .iter()
                .map(|u| {
                    u.parse::<RelayUrl>()
                        .with_context(|| format!("relay url {u}"))
                })
                .collect::<Result<_>>()?;
            b = b.relay_mode(RelayMode::custom(urls));
        } else {
            b = b.relay_mode(RelayMode::Disabled);
        }
        let ep = b.bind().await.map_err(|e| anyhow!("bind endpoint: {e}"))?;
        let (tx, rx) = mpsc::channel(64);
        let ep2 = ep.clone();
        let failed = Arc::new(Throttle::new(HANDSHAKE_REPORT_EVERY));
        let accept_task = tokio::spawn(async move {
            while let Some(incoming) = ep2.accept().await {
                let tx = tx.clone();
                let failed = failed.clone();
                // Handshakes run concurrently so a slow peer cannot stall others.
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let c: Arc<dyn Connection> = Arc::new(IrohConn(conn));
                            let _ = tx.send(c).await;
                        }
                        Err(e) => match failed.allow(std::time::Instant::now()) {
                            Some(0) => tracing::info!("incoming handshake failed: {e}"),
                            Some(n) => tracing::info!(
                                "incoming handshake failed: {e} ({n} more since the last report)"
                            ),
                            None => tracing::debug!("incoming handshake failed: {e}"),
                        },
                    }
                });
            }
        });
        let net_changes = tokio::sync::watch::channel(0).0;
        let net_task = tokio::spawn(watch_interfaces(
            net_changes.clone(),
            INTERFACE_POLL,
            interface_snapshot,
        ));
        Ok(IrohTransport {
            ep,
            incoming: Mutex::new(rx),
            accept_task,
            net_changes,
            net_task,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.ep
    }
}

struct IrohConn(IrohConnection);

#[async_trait]
impl Connection for IrohConn {
    fn remote_id(&self) -> DeviceId {
        DeviceId(*self.0.remote_id().as_bytes())
    }
    async fn open_bi(&self) -> Result<(SendHalf, RecvHalf)> {
        let (s, r) = self.0.open_bi().await?;
        Ok((Box::new(s), Box::new(r)))
    }
    async fn accept_bi(&self) -> Result<(SendHalf, RecvHalf)> {
        let (s, r) = self.0.accept_bi().await?;
        Ok((Box::new(s), Box::new(r)))
    }
    async fn closed(&self) {
        let _ = self.0.closed().await;
    }
    fn close(&self) {
        self.0.close(0u32.into(), b"close");
    }
    fn path_kind(&self) -> String {
        let paths = self.0.paths();
        let sel = paths.iter().find(|p| p.is_selected());
        match sel {
            Some(p) if p.is_relay() => format!("relay {:?}", p.remote_addr()),
            Some(p) => format!("direct {:?} rtt={:?}", p.remote_addr(), p.rtt()),
            None => "unknown".into(),
        }
    }
}

#[async_trait]
impl Transport for IrohTransport {
    fn local_id(&self) -> DeviceId {
        DeviceId(*self.ep.id().as_bytes())
    }
    async fn connect(&self, peer: &PeerAddr) -> Result<Arc<dyn Connection>> {
        let pk = PublicKey::from_bytes(&peer.id.0).map_err(|e| anyhow!("bad peer key: {e}"))?;
        let mut addr = EndpointAddr::new(pk);
        for a in peer.resolve().await {
            addr = addr.with_ip_addr(a);
        }
        let conn = self
            .ep
            .connect(addr, ALPN)
            .await
            .map_err(|e| anyhow!("connect: {e}"))?;
        Ok(Arc::new(IrohConn(conn)))
    }
    async fn accept(&self) -> Option<Arc<dyn Connection>> {
        self.incoming.lock().await.recv().await
    }
    fn local_addrs(&self) -> Vec<SocketAddr> {
        self.ep.bound_sockets()
    }
    fn network_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.net_changes.subscribe()
    }
    async fn close(&self) {
        self.accept_task.abort();
        self.net_task.abort();
        self.ep.close().await;
    }
}

#[cfg(test)]
mod interface_tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn snapshots_ignore_order_and_duplicates() {
        let a: IpAddr = "192.168.1.10".parse().unwrap();
        let b: IpAddr = "fe80::1".parse().unwrap();
        let one = normalize(vec![("wifi".into(), vec![b, a]), ("eth".into(), vec![])]);
        let two = normalize(vec![("eth".into(), vec![]), ("wifi".into(), vec![a, b, a])]);
        assert_eq!(one, two);
        let moved = normalize(vec![
            ("eth".into(), vec![]),
            ("wifi".into(), vec!["192.168.1.11".parse().unwrap(), b]),
        ]);
        assert_ne!(one, moved, "a new address is a change");
    }

    /// The poller bumps the counter once per change, not once per look.
    #[tokio::test]
    async fn the_poller_signals_each_change_once() {
        let wifi = |a: &str| vec![("wifi".to_string(), vec![a.parse::<IpAddr>().unwrap()])];
        let looks = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            wifi("10.0.0.2"),
            wifi("10.0.0.2"),
            wifi("10.0.0.2"),
            wifi("192.168.1.10"),
        ])));
        let last = wifi("192.168.1.10");
        let source = {
            let looks = looks.clone();
            move || {
                looks
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| last.clone())
            }
        };
        let tx = tokio::sync::watch::channel(0).0;
        let mut rx = tx.subscribe();
        let task = tokio::spawn(watch_interfaces(
            tx,
            std::time::Duration::from_millis(10),
            source,
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.changed())
            .await
            .expect("no change signalled")
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(*rx.borrow(), 1, "one change, signalled once");
        assert!(looks.lock().unwrap().is_empty());
        task.abort();
    }

    /// Two looks at this machine's interfaces, moments apart, agree.
    #[test]
    fn a_snapshot_of_this_machine_is_stable() {
        assert_eq!(interface_snapshot(), interface_snapshot());
    }
    /// [af-cgyql] A failed incoming handshake is reported at most once a minute, with a count
    /// of the ones held back since the last report.
    #[test]
    fn the_throttle_reports_once_per_interval_and_counts_the_rest() {
        let t = Throttle::new(std::time::Duration::from_secs(60));
        let t0 = std::time::Instant::now();
        let at = |s| t0 + std::time::Duration::from_secs(s);
        assert_eq!(t.allow(at(0)), Some(0), "the first one is reported");
        assert_eq!(t.allow(at(1)), None);
        assert_eq!(t.allow(at(59)), None);
        assert_eq!(
            t.allow(at(60)),
            Some(2),
            "a minute later, with the 2 held back"
        );
        assert_eq!(t.allow(at(61)), None);
        assert_eq!(t.allow(at(200)), Some(1));
    }
}
