//! In-process transport for deterministic tests, with controllable reachability.
use super::*;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio::sync::{mpsc, watch};

type StreamPair = (SendHalf, RecvHalf);

/// How dials from one device to another behave ([`MemoryNetwork::set_dial`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DialMode {
    #[default]
    Normal,
    /// The dial fails at once, like a closed port.
    Refuse,
    /// The dial never completes, like an address that drops packets.
    Hang,
}

#[derive(Default)]
struct NetState {
    listeners: HashMap<DeviceId, mpsc::UnboundedSender<Arc<dyn Connection>>>,
    blocked: HashSet<(DeviceId, DeviceId)>,
    live: Vec<(DeviceId, DeviceId, Arc<watch::Sender<bool>>)>,
    /// Per direction: (dialer, dialed).
    dial_modes: HashMap<(DeviceId, DeviceId), DialMode>,
    dial_attempts: HashMap<(DeviceId, DeviceId), usize>,
    /// Per device: the signal behind [`Transport::network_changes`].
    net_changes: HashMap<DeviceId, Arc<watch::Sender<u64>>>,
}

/// A simulated network. Clone handles share state.
#[derive(Clone, Default)]
pub struct MemoryNetwork(Arc<Mutex<NetState>>);

fn key(a: DeviceId, b: DeviceId) -> (DeviceId, DeviceId) {
    if a < b { (a, b) } else { (b, a) }
}

impl MemoryNetwork {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn endpoint(&self, id: DeviceId) -> MemoryTransport {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut st = self.0.lock().unwrap();
        st.listeners.insert(id, tx);
        let net_changes = st
            .net_changes
            .entry(id)
            .or_insert_with(|| Arc::new(watch::channel(0).0))
            .clone();
        drop(st);
        MemoryTransport {
            net_changes,
            id,
            net: self.clone(),
            incoming: tokio::sync::Mutex::new(rx),
        }
    }

    /// Make a pair (un)reachable. Blocking also tears down live connections between them.
    pub fn set_link(&self, a: DeviceId, b: DeviceId, up: bool) {
        let mut st = self.0.lock().unwrap();
        if up {
            st.blocked.remove(&key(a, b));
        } else {
            st.blocked.insert(key(a, b));
            st.live.retain(|(x, y, c)| {
                if key(*x, *y) == key(a, b) {
                    c.send_replace(true);
                    false
                } else {
                    true
                }
            });
        }
    }

    /// How dials from `from` to `to` behave, independent of the other direction.
    pub fn set_dial(&self, from: DeviceId, to: DeviceId, mode: DialMode) {
        self.0.lock().unwrap().dial_modes.insert((from, to), mode);
    }

    /// How many times `from` has dialed `to`, whatever the outcome.
    pub fn dial_attempts(&self, from: DeviceId, to: DeviceId) -> usize {
        let st = self.0.lock().unwrap();
        st.dial_attempts.get(&(from, to)).copied().unwrap_or(0)
    }

    /// Signal that `id`'s network interface addresses changed ([`Transport::network_changes`]).
    pub fn change_interfaces(&self, id: DeviceId) {
        if let Some(tx) = self.0.lock().unwrap().net_changes.get(&id) {
            tx.send_modify(|n| *n += 1);
        }
    }

    /// Isolate a device from everyone (simulates going offline).
    pub fn isolate(&self, a: DeviceId, others: &[DeviceId]) {
        for o in others {
            self.set_link(a, *o, false);
        }
    }

    pub fn rejoin(&self, a: DeviceId, others: &[DeviceId]) {
        for o in others {
            self.set_link(a, *o, true);
        }
    }
}

pub struct MemoryTransport {
    id: DeviceId,
    net_changes: Arc<watch::Sender<u64>>,
    net: MemoryNetwork,
    incoming: tokio::sync::Mutex<mpsc::UnboundedReceiver<Arc<dyn Connection>>>,
}

struct MemConn {
    remote: DeviceId,
    out: mpsc::UnboundedSender<StreamPair>,
    inc: tokio::sync::Mutex<mpsc::UnboundedReceiver<StreamPair>>,
    closed: Arc<watch::Sender<bool>>,
}

fn stream_pair() -> (StreamPair, StreamPair) {
    let (a, b) = tokio::io::duplex(256 * 1024);
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    ((Box::new(aw), Box::new(ar)), (Box::new(bw), Box::new(br)))
}

#[async_trait]
impl Connection for MemConn {
    fn remote_id(&self) -> DeviceId {
        self.remote
    }
    async fn open_bi(&self) -> Result<StreamPair> {
        if *self.closed.borrow() {
            bail!("connection closed");
        }
        let (mine, theirs) = stream_pair();
        self.out
            .send(theirs)
            .map_err(|_| anyhow::anyhow!("connection closed"))?;
        Ok(mine)
    }
    async fn accept_bi(&self) -> Result<StreamPair> {
        let mut closed = self.closed.subscribe();
        let mut inc = self.inc.lock().await;
        tokio::select! {
            s = inc.recv() => s.ok_or_else(|| anyhow::anyhow!("connection closed")),
            _ = closed.wait_for(|c| *c) => bail!("connection closed"),
        }
    }
    async fn closed(&self) {
        let mut rx = self.closed.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }
    fn close(&self) {
        self.closed.send_replace(true);
    }
    fn path_kind(&self) -> String {
        "memory".into()
    }
}

#[async_trait]
impl Transport for MemoryTransport {
    fn local_id(&self) -> DeviceId {
        self.id
    }
    async fn connect(&self, peer: &PeerAddr) -> Result<Arc<dyn Connection>> {
        let hang = {
            let mut st = self.net.0.lock().unwrap();
            *st.dial_attempts.entry((self.id, peer.id)).or_default() += 1;
            match st.dial_modes.get(&(self.id, peer.id)).copied() {
                Some(DialMode::Refuse) => bail!("refused"),
                Some(DialMode::Hang) => true,
                _ => false,
            }
        };
        if hang {
            std::future::pending::<()>().await;
        }
        let mut st = self.net.0.lock().unwrap();
        if st.blocked.contains(&key(self.id, peer.id)) {
            bail!("unreachable");
        }
        let listener = st
            .listeners
            .get(&peer.id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no such peer"))?;
        let closed = Arc::new(watch::channel(false).0);
        let (a_tx, a_rx) = mpsc::unbounded_channel();
        let (b_tx, b_rx) = mpsc::unbounded_channel();
        let mine = Arc::new(MemConn {
            remote: peer.id,
            out: a_tx,
            inc: tokio::sync::Mutex::new(b_rx),
            closed: closed.clone(),
        });
        let theirs = Arc::new(MemConn {
            remote: self.id,
            out: b_tx,
            inc: tokio::sync::Mutex::new(a_rx),
            closed: closed.clone(),
        });
        listener
            .send(theirs)
            .map_err(|_| anyhow::anyhow!("peer not listening"))?;
        st.live.push((self.id, peer.id, closed));
        Ok(mine)
    }
    async fn accept(&self) -> Option<Arc<dyn Connection>> {
        self.incoming.lock().await.recv().await
    }
    fn local_addrs(&self) -> Vec<SocketAddr> {
        vec![]
    }
    fn network_changes(&self) -> watch::Receiver<u64> {
        self.net_changes.subscribe()
    }
    async fn close(&self) {
        let mut st = self.net.0.lock().unwrap();
        st.listeners.remove(&self.id);
        st.live.retain(|(x, y, c)| {
            if *x == self.id || *y == self.id {
                c.send_replace(true);
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use synth_core::protocol::{Message, PROTOCOL_VERSION};

    #[tokio::test]
    async fn streams_and_partition() {
        let net = MemoryNetwork::new();
        let (a, b) = (DeviceId([1; 32]), DeviceId([2; 32]));
        let ta = net.endpoint(a);
        let tb = net.endpoint(b);
        let ca = ta
            .connect(&PeerAddr {
                id: b,
                addrs: vec![],
                hosts: vec![],
            })
            .await
            .unwrap();
        let cb = tb.accept().await.unwrap();
        assert_eq!(cb.remote_id(), a);
        let (mut w, _r) = ca.open_bi().await.unwrap();
        let hello = Message::Hello {
            version: PROTOCOL_VERSION,
            device_name: "a".into(),
            shares: vec![],
        };
        write_msg(&mut w, &hello).await.unwrap();
        let (_w2, mut r2) = cb.accept_bi().await.unwrap();
        assert_eq!(read_msg(&mut r2).await.unwrap().unwrap(), hello);
        net.set_link(a, b, false);
        tokio::time::timeout(std::time::Duration::from_secs(1), cb.closed())
            .await
            .unwrap();
        assert!(
            ta.connect(&PeerAddr {
                id: b,
                addrs: vec![],
                hosts: vec![],
            })
            .await
            .is_err()
        );
    }
}
