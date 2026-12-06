//! Two engine nodes syncing over real Iroh QUIC on loopback, with discovery and relays off.
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use synth_core::ShareId;
use synth_engine::{Member, Node, NodeConfig, Role, ShareConfig};
use synth_transport::{PeerAddr, Transport};
use synth_transport_iroh::{IrohOptions, IrohTransport, device_id_for, generate_secret};

const SHARE: ShareId = ShareId([7; 16]);

fn cfg(dir: &Path, name: &str, peer: PeerAddr) -> NodeConfig {
    NodeConfig {
        name: name.into(),
        db_path: dir.join(name).join("index.db"),
        shares: vec![ShareConfig {
            id: SHARE,
            root: dir.join(name).join("share"),
            members: vec![Member {
                device: peer.id,
                role: Role::ReadWrite,
            }],
            self_role: Role::ReadWrite,
            case_insensitive: None,
            ignore: vec![],
            keep_versions_days: 30,
            max_delete_percent: 50,
        }],
        peers: vec![peer],
        scan_interval: Duration::from_millis(300),
        dial_interval: Duration::from_millis(200),
        dial_backoff_max: Duration::from_secs(1),
        pull_interval: Duration::from_millis(200),
        watch: false,
    }
}

async fn wait(what: &str, f: impl Fn() -> bool) {
    for _ in 0..300 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timeout: {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_nodes_over_iroh_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let (sa, sb) = (generate_secret(), generate_secret());
    let opts = IrohOptions {
        bind: vec!["127.0.0.1:0".parse().unwrap()],
        relays: vec![],
    };
    let ta = Arc::new(IrohTransport::bind(sa, opts.clone()).await.unwrap());
    let tb = Arc::new(IrohTransport::bind(sb, opts).await.unwrap());
    assert_eq!(ta.local_id(), device_id_for(&sa));
    let addr_a = PeerAddr {
        id: ta.local_id(),
        addrs: ta.local_addrs(),
        hosts: vec![],
    };
    let addr_b = PeerAddr {
        id: tb.local_id(),
        addrs: tb.local_addrs(),
        hosts: vec![],
    };
    assert!(
        addr_a.addrs.iter().all(|a| a.ip().is_loopback()),
        "{:?}",
        addr_a.addrs
    );

    let a = Node::start(cfg(dir.path(), "a", addr_b), ta).await.unwrap();
    let b = Node::start(cfg(dir.path(), "b", addr_a), tb).await.unwrap();
    let ra = dir.path().join("a/share");
    let rb = dir.path().join("b/share");

    let big: Vec<u8> = (0..3 * 1024 * 1024 + 17)
        .map(|i| (i * 31 % 253) as u8)
        .collect();
    std::fs::create_dir_all(ra.join("raw")).unwrap();
    std::fs::write(ra.join("raw/DSC_0001.NEF"), &big).unwrap();
    std::fs::write(ra.join("raw/DSC_0001.xmp"), b"<x/>").unwrap();
    a.scan_now().await.unwrap();
    wait("B receives over QUIC", || {
        std::fs::read(rb.join("raw/DSC_0001.NEF")).ok().as_deref() == Some(&big[..])
    })
    .await;

    std::fs::write(rb.join("from-b.txt"), b"hello A").unwrap();
    b.scan_now().await.unwrap();
    wait("A receives", || ra.join("from-b.txt").exists()).await;

    let peers = a.connected_peers();
    assert_eq!(peers.len(), 1);
    assert!(peers[0].1.starts_with("direct"), "path: {}", peers[0].1);
    println!("A sees B via {}", peers[0].1);
    a.shutdown().await;
    b.shutdown().await;
}

/// A peer configured only by host name (no IP) is found by resolving it at dial time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dial_peer_by_host_name() {
    let dir = tempfile::tempdir().unwrap();
    let opts = IrohOptions {
        bind: vec!["127.0.0.1:0".parse().unwrap()],
        relays: vec![],
    };
    let ta = Arc::new(
        IrohTransport::bind(generate_secret(), opts.clone())
            .await
            .unwrap(),
    );
    let tb = Arc::new(IrohTransport::bind(generate_secret(), opts).await.unwrap());
    let port_b = tb.local_addrs()[0].port();
    // A knows B only as localhost:<port>; B has no address for A (A must dial).
    let addr_b = PeerAddr {
        id: tb.local_id(),
        addrs: vec![],
        hosts: vec![format!("localhost:{port_b}")],
    };
    let addr_a = PeerAddr {
        id: ta.local_id(),
        addrs: vec![],
        hosts: vec![],
    };
    let a = Node::start(cfg(dir.path(), "a", addr_b), ta).await.unwrap();
    let b = Node::start(cfg(dir.path(), "b", addr_a), tb).await.unwrap();
    std::fs::write(dir.path().join("a/share/hello.txt"), b"by name").unwrap();
    a.scan_now().await.unwrap();
    let rb = dir.path().join("b/share/hello.txt");
    wait("B receives via host name", || rb.exists()).await;
    a.shutdown().await;
    b.shutdown().await;
}

/// Plan AC-8 / cutover-gaps AC-4: A knows B at two addresses, one of which never answers. A must
/// still connect over Iroh and sync, whichever address comes first. The dead address is a UDP
/// socket the test binds and never reads, so packets to it vanish silently (a closed port could
/// draw ICMP resets on Windows and fail fast, which would prove less).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dials_alternate_addresses() {
    // The engine's handshake timeout (synth-engine net.rs); the connect must not need to wait it out.
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
    for dead_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let opts = IrohOptions {
            bind: vec!["127.0.0.1:0".parse().unwrap()],
            relays: vec![],
        };
        let ta = Arc::new(
            IrohTransport::bind(generate_secret(), opts.clone())
                .await
                .unwrap(),
        );
        let tb = Arc::new(IrohTransport::bind(generate_secret(), opts).await.unwrap());
        let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead.local_addr().unwrap();
        let live_addr = tb.local_addrs()[0];
        let addrs = if dead_first {
            vec![dead_addr, live_addr]
        } else {
            vec![live_addr, dead_addr]
        };
        // B has no address for A, so only A's dial can create the connection.
        let addr_b = PeerAddr {
            id: tb.local_id(),
            addrs,
            hosts: vec![],
        };
        let addr_a = PeerAddr {
            id: ta.local_id(),
            addrs: vec![],
            hosts: vec![],
        };
        let started = std::time::Instant::now();
        let a = Node::start(cfg(dir.path(), "a", addr_b), ta).await.unwrap();
        let b = Node::start(cfg(dir.path(), "b", addr_a), tb).await.unwrap();
        wait("A connects to B", || a.connected_peers().len() == 1).await;
        let took = started.elapsed();
        assert!(
            took < HANDSHAKE_TIMEOUT,
            "dead_first={dead_first}: connecting took {took:?}"
        );
        let path = a.connected_peers()[0].1.clone();
        assert!(
            path.starts_with("direct") && path.contains(&live_addr.port().to_string()),
            "dead_first={dead_first}: path {path}"
        );
        std::fs::write(dir.path().join("a/share/alt.txt"), b"second address").unwrap();
        a.scan_now().await.unwrap();
        let rb = dir.path().join("b/share/alt.txt");
        wait("B receives over the reachable address", || {
            std::fs::read(&rb).ok().as_deref() == Some(&b"second address"[..])
        })
        .await;
        println!("dead_first={dead_first}: connected in {took:?} via {path}");
        a.shutdown().await;
        b.shutdown().await;
        drop(dead);
    }
}

/// Engine throughput over Iroh loopback (run: cargo test --release -p synth-transport-iroh
/// --test iroh_sync -- --ignored --nocapture). Includes scan/hash on A, block fetch, per-block
/// verification, final whole-file hash and atomic install on B.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn bench_engine_sync_throughput() {
    let mib: usize = std::env::var("BENCH_MIB")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(256);
    let dir = tempfile::tempdir().unwrap();
    let opts = IrohOptions {
        bind: vec!["127.0.0.1:0".parse().unwrap()],
        relays: vec![],
    };
    let ta = Arc::new(
        IrohTransport::bind(generate_secret(), opts.clone())
            .await
            .unwrap(),
    );
    let tb = Arc::new(IrohTransport::bind(generate_secret(), opts).await.unwrap());
    let addr_a = PeerAddr {
        id: ta.local_id(),
        addrs: ta.local_addrs(),
        hosts: vec![],
    };
    let addr_b = PeerAddr {
        id: tb.local_id(),
        addrs: tb.local_addrs(),
        hosts: vec![],
    };
    let mut ca = cfg(dir.path(), "a", addr_b);
    ca.scan_interval = Duration::from_secs(3600);
    let mut cb = cfg(dir.path(), "b", addr_a);
    cb.scan_interval = Duration::from_secs(3600);
    let a = Node::start(ca, ta).await.unwrap();
    let _b = Node::start(cb, tb).await.unwrap();
    let ra = dir.path().join("a/share");
    let rb = dir.path().join("b/share");
    let data: Vec<u8> = (0..mib * 1024 * 1024)
        .map(|i| (i as u64).wrapping_mul(0x9E3779B97F4A7C15).rotate_left(17) as u8)
        .collect();
    std::fs::write(ra.join("big.bin"), &data).unwrap();
    let t_scan = std::time::Instant::now();
    a.scan_now().await.unwrap();
    let scan = t_scan.elapsed();
    let t = std::time::Instant::now();
    loop {
        if std::fs::metadata(rb.join("big.bin"))
            .map(|m| m.len() as usize == data.len())
            .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let d = t.elapsed();
    assert_eq!(std::fs::read(rb.join("big.bin")).unwrap(), data);
    println!(
        "engine: scan+hash {mib} MiB on A {:.2}s; sync to B {:.2}s = {:.0} Mbit/s",
        scan.as_secs_f64(),
        d.as_secs_f64(),
        mib as f64 * 8.388608 / d.as_secs_f64()
    );
}
