//! Transport abstraction: authenticated, encrypted, multiplexed connections addressed by
//! [`DeviceId`]. Implementations: [`memory`] (tests) and `synth-transport-iroh`.
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use synth_core::DeviceId;
use synth_core::protocol::{self, MAX_FRAME, Message};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub mod memory;

pub type SendHalf = Box<dyn AsyncWrite + Send + Unpin>;
pub type RecvHalf = Box<dyn AsyncRead + Send + Unpin>;

/// How to reach a peer. Addresses are hints; identity is always verified by the transport.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerAddr {
    pub id: DeviceId,
    pub addrs: Vec<SocketAddr>,
    /// `host:port` names (e.g. `nas.lan:47910`), resolved at every dial so a peer whose
    /// DHCP address changed is still found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

impl PeerAddr {
    /// Socket addresses to try now: the fixed ones plus whatever `hosts` resolve to.
    pub async fn resolve(&self) -> Vec<SocketAddr> {
        let mut out = self.addrs.clone();
        for h in &self.hosts {
            match tokio::net::lookup_host(h.as_str()).await {
                Ok(found) => {
                    for a in found {
                        if !out.contains(&a) {
                            out.push(a);
                        }
                    }
                }
                Err(e) => tracing::debug!(host = %h, "cannot resolve: {e}"),
            }
        }
        out
    }
}

#[async_trait]
pub trait Connection: Send + Sync {
    /// Cryptographically authenticated identity of the remote device.
    fn remote_id(&self) -> DeviceId;
    async fn open_bi(&self) -> Result<(SendHalf, RecvHalf)>;
    async fn accept_bi(&self) -> Result<(SendHalf, RecvHalf)>;
    /// Resolves when the connection is closed by either side.
    async fn closed(&self);
    fn close(&self);
    /// Path description for status output, e.g. "memory", "direct 192.0.2.1:22000".
    fn path_kind(&self) -> String;
}

#[async_trait]
pub trait Transport: Send + Sync {
    fn local_id(&self) -> DeviceId;
    async fn connect(&self, peer: &PeerAddr) -> Result<Arc<dyn Connection>>;
    /// Next authenticated incoming connection; `None` once the transport is closed.
    async fn accept(&self) -> Option<Arc<dyn Connection>>;
    fn local_addrs(&self) -> Vec<SocketAddr>;
    /// Bumped whenever this device's network interface addresses change (a Wi-Fi switch, a VPN
    /// coming up). The engine redials every peer then ([S-IX-6]). The default never changes.
    fn network_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        static NEVER: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
            std::sync::OnceLock::new();
        NEVER
            .get_or_init(|| tokio::sync::watch::channel(0).0)
            .subscribe()
    }
    async fn close(&self);
}

/// Write one length-prefixed message.
pub async fn write_msg(w: &mut SendHalf, m: &Message) -> Result<()> {
    let b = protocol::encode(m);
    if b.len() > MAX_FRAME {
        bail!("frame too large: {}", b.len());
    }
    w.write_all(&(b.len() as u32).to_be_bytes()).await?;
    w.write_all(&b).await?;
    w.flush().await?;
    Ok(())
}

/// Read one length-prefixed message. `Ok(None)` on clean end of stream.
pub async fn read_msg(r: &mut RecvHalf) -> Result<Option<Message>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let n = u32::from_be_bytes(len) as usize;
    if n > MAX_FRAME {
        bail!("frame too large: {n}");
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).await?;
    Ok(Some(protocol::decode(&buf)?))
}

/// Write raw bytes as a frame (tests use this to send malformed messages).
pub async fn write_raw_frame(w: &mut SendHalf, b: &[u8]) -> Result<()> {
    w.write_all(&(b.len() as u32).to_be_bytes()).await?;
    w.write_all(b).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod resolve_tests {
    use super::*;

    #[tokio::test]
    async fn hosts_are_resolved_and_bad_ones_skipped() {
        let p = PeerAddr {
            id: DeviceId([1; 32]),
            addrs: vec!["192.0.2.1:9".parse().unwrap()],
            hosts: vec![
                "localhost:4".into(),
                "no-such-host.invalid:5".into(),
                "bad".into(),
            ],
        };
        let got = p.resolve().await;
        assert!(got.contains(&"192.0.2.1:9".parse().unwrap()));
        assert!(
            got.iter().any(|a| a.port() == 4 && a.ip().is_loopback()),
            "{got:?}"
        );
        assert!(got.iter().all(|a| a.port() != 5));
    }
}
