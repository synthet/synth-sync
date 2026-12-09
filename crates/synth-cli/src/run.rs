//! Start a node from a device home, and summarise it for the tray.
use crate::config::{FileConfig, load, load_secret};
use crate::keyacl;
use crate::tray_state::{ShareSnapshot, Snapshot, peers_down};
use anyhow::{Result, bail};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use synth_engine::{Node, NodeConfig};
use synth_transport::Transport;
use synth_transport_iroh::{IrohOptions, IrohTransport, device_id_for};

/// How often the node dials a peer it is not connected to (before backoff).
pub const DIAL_INTERVAL: Duration = Duration::from_secs(2);

pub struct Running {
    pub node: Node,
    pub config: FileConfig,
    /// When the node started; peers that have not connected since count as down from here.
    pub started: SystemTime,
}

/// Check the key, bind the transport and start the node for `home`.
pub async fn start(home: &Path) -> Result<Running> {
    let c = load(home)?;
    keyacl::verify(&home.join("secret.key"))?;
    let secret = load_secret(home)?;
    if device_id_for(&secret) != c.device_id {
        bail!("secret.key does not match config device_id");
    }
    let transport = Arc::new(
        IrohTransport::bind(
            secret,
            IrohOptions {
                bind: c.listen.clone(),
                relays: c.relays.clone(),
            },
        )
        .await?,
    );
    let policy = if c.relays.is_empty() {
        "private: no discovery, no relays, direct addresses only".to_string()
    } else {
        format!("private + user relays {:?}: no discovery", c.relays)
    };
    tracing::info!(device = %c.device_id, listen = ?transport.local_addrs(), %policy, "starting");
    let cfg = NodeConfig {
        name: c.name.clone(),
        db_path: home.join("index.db"),
        shares: c.shares.clone(),
        peers: c.peers.clone(),
        scan_interval: Duration::from_secs_f64(c.scan_interval_secs),
        dial_interval: DIAL_INTERVAL,
        dial_backoff_max: synth_engine::default_dial_backoff_max(),
        pull_interval: Duration::from_secs(2),
        watch: true,
    };
    let node = Node::start(cfg, transport).await?;
    Ok(Running {
        node,
        config: c,
        started: SystemTime::now(),
    })
}

/// What the tray shows for a running node that started at `started`.
pub fn snapshot(node: &Node, c: &FileConfig, started: SystemTime) -> Snapshot {
    let shares = c
        .shares
        .iter()
        .map(|s| ShareSnapshot {
            root: s.root.clone(),
            live: node
                .entries(&s.id)
                .map(|v| v.iter().filter(|e| !e.deleted).count())
                .unwrap_or(0),
            problems: node.problems(&s.id).map(|v| v.len()).unwrap_or(0),
            blocked: node.blocked(&s.id).map(|v| v.len()).unwrap_or(0),
            held: node.held(&s.id).ok().flatten(),
            detached: node.detached(&s.id),
        })
        .collect();
    Snapshot {
        peers_connected: node.connected_peers().len(),
        peers_configured: c.peers.len(),
        shares,
        // [af-0i7s6] AC-3: a peer gets a line once it has been down for two dial intervals.
        peers_down: peers_down(
            &node.peer_states(),
            started,
            SystemTime::now(),
            2 * DIAL_INTERVAL,
        ),
        error: None,
    }
}
