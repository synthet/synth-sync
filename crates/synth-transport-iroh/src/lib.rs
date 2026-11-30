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
        let accept_task = tokio::spawn(async move {
            while let Some(incoming) = ep2.accept().await {
                let tx = tx.clone();
                // Handshakes run concurrently so a slow peer cannot stall others.
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            let c: Arc<dyn Connection> = Arc::new(IrohConn(conn));
                            let _ = tx.send(c).await;
                        }
                        Err(e) => tracing::debug!("incoming handshake failed: {e}"),
                    }
                });
            }
        });
        Ok(IrohTransport {
            ep,
            incoming: Mutex::new(rx),
            accept_task,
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
    async fn close(&self) {
        self.accept_task.abort();
        self.ep.close().await;
    }
}
