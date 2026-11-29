//! Loopback micro-benchmark: Iroh vs rust-libp2p (QUIC), same workload for both.
//!   setup:   dial a fresh endpoint pair -> first bidirectional stream echo (ms, median of N)
//!   1 x S:   one stream, S MiB, sender -> receiver, receiver acks after EOF
//!   8 x S/8: eight concurrent streams on one connection
//! Usage: transport-bench <iroh|libp2p> [MiB=512] [setup_runs=20]
use anyhow::{Result, anyhow};
use std::time::{Duration, Instant};

const CHUNK: usize = 1 << 20;

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn report(name: &str, mib: usize, d: Duration) {
    let mbps = mib as f64 * 8.0 * 1.048576 / d.as_secs_f64();
    println!(
        "{name:>12}: {mib} MiB in {:.2}s = {:.0} Mbit/s",
        d.as_secs_f64(),
        mbps
    );
}

mod iroh_bench {
    use super::*;
    use iroh::endpoint::{Connection, presets};
    use iroh::{Endpoint, RelayMode};
    const ALPN: &[u8] = b"bench/1";

    async fn ep() -> Result<Endpoint> {
        Endpoint::builder(presets::Minimal)
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .map_err(|e| anyhow!("{e}"))?
            .bind()
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    async fn serve(conn: Connection) {
        while let Ok((mut s, mut r)) = conn.accept_bi().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; CHUNK];
                let mut n = 0u64;
                while let Ok(Some(k)) = r.read(&mut buf).await {
                    n += k as u64;
                }
                let _ = s.write_all(&n.to_be_bytes()).await;
                let _ = s.finish();
                let _ = s.stopped().await;
            });
        }
    }

    async fn pair() -> Result<(Endpoint, Endpoint, Connection)> {
        let (a, b) = (ep().await?, ep().await?);
        let b2 = b.clone();
        tokio::spawn(async move {
            while let Some(inc) = b2.accept().await {
                if let Ok(c) = inc.await {
                    tokio::spawn(serve(c));
                }
            }
        });
        let conn = a
            .connect(b.addr(), ALPN)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        Ok((a, b, conn))
    }

    async fn send(conn: &Connection, bytes: usize) -> Result<()> {
        let (mut s, mut r) = conn.open_bi().await?;
        let buf = vec![7u8; CHUNK];
        let mut left = bytes;
        while left > 0 {
            let k = left.min(CHUNK);
            s.write_all(&buf[..k]).await?;
            left -= k;
        }
        s.finish()?;
        let mut ack = [0u8; 8];
        r.read_exact(&mut ack).await?;
        anyhow::ensure!(u64::from_be_bytes(ack) == bytes as u64, "short transfer");
        Ok(())
    }

    pub async fn run(mib: usize, runs: usize) -> Result<()> {
        let mut setup = Vec::new();
        for _ in 0..runs {
            let t = Instant::now();
            let (a, b, conn) = pair().await?;
            send(&conn, 1).await?;
            setup.push(t.elapsed().as_secs_f64() * 1000.0);
            conn.close(0u32.into(), b"");
            a.close().await;
            b.close().await;
        }
        println!(
            "       setup: median {:.1} ms over {runs} fresh pairs",
            median(setup)
        );
        let (_a, _b, conn) = pair().await?;
        let t = Instant::now();
        send(&conn, mib * CHUNK).await?;
        report("1 stream", mib, t.elapsed());
        let t = Instant::now();
        let futs: Vec<_> = (0..8).map(|_| send(&conn, mib / 8 * CHUNK)).collect();
        for r in futures::future::join_all(futs).await {
            r?;
        }
        report("8 streams", mib, t.elapsed());
        Ok(())
    }
}

mod libp2p_bench {
    use super::*;
    use futures::{AsyncReadExt, AsyncWriteExt, StreamExt};
    use libp2p::{Multiaddr, PeerId, StreamProtocol, multiaddr::Protocol, swarm::SwarmEvent};
    use libp2p_stream::Control;
    const PROTO: StreamProtocol = StreamProtocol::new("/bench/1");

    struct Node {
        peer: PeerId,
        control: Control,
        addr: Multiaddr,
        dial: tokio::sync::mpsc::UnboundedSender<Multiaddr>,
        connected: tokio::sync::mpsc::UnboundedReceiver<PeerId>,
        task: tokio::task::JoinHandle<()>,
    }

    async fn node() -> Result<Node> {
        let mut swarm = libp2p::SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_quic()
            .with_behaviour(|_| libp2p_stream::Behaviour::new())?
            .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(60)))
            .build();
        swarm.listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse()?)?;
        let addr = loop {
            if let SwarmEvent::NewListenAddr { address, .. } = swarm.select_next_some().await {
                break address;
            }
        };
        let peer = *swarm.local_peer_id();
        let control = swarm.behaviour().new_control();
        let (dial_tx, mut dial_rx) = tokio::sync::mpsc::unbounded_channel::<Multiaddr>();
        let (conn_tx, conn_rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(a) = dial_rx.recv() => { let _ = swarm.dial(a); }
                    ev = swarm.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { peer_id, .. } = ev {
                            let _ = conn_tx.send(peer_id);
                        }
                    }
                }
            }
        });
        Ok(Node {
            peer,
            control,
            addr,
            dial: dial_tx,
            connected: conn_rx,
            task,
        })
    }

    fn serve(mut control: Control) {
        let mut incoming = control.accept(PROTO).expect("register protocol");
        tokio::spawn(async move {
            while let Some((_peer, mut s)) = incoming.next().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; CHUNK];
                    let mut n = 0u64;
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(k) => n += k as u64,
                        }
                    }
                    let _ = s.write_all(&n.to_be_bytes()).await;
                    let _ = s.close().await;
                });
            }
        });
    }

    async fn pair() -> Result<(Node, Node)> {
        let (mut a, b) = (node().await?, node().await?);
        serve(b.control.clone());
        a.dial.send(b.addr.clone().with(Protocol::P2p(b.peer)))?;
        let got = a
            .connected
            .recv()
            .await
            .ok_or_else(|| anyhow!("no connection"))?;
        anyhow::ensure!(got == b.peer);
        Ok((a, b))
    }

    async fn send(mut control: Control, peer: PeerId, bytes: usize) -> Result<()> {
        let mut s = control
            .open_stream(peer, PROTO)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let buf = vec![7u8; CHUNK];
        let mut left = bytes;
        while left > 0 {
            let k = left.min(CHUNK);
            s.write_all(&buf[..k]).await?;
            left -= k;
        }
        s.close().await?; // half-close write side
        let mut ack = [0u8; 8];
        s.read_exact(&mut ack).await?;
        anyhow::ensure!(u64::from_be_bytes(ack) == bytes as u64, "short transfer");
        Ok(())
    }

    pub async fn run(mib: usize, runs: usize) -> Result<()> {
        let mut setup = Vec::new();
        for _ in 0..runs {
            let t = Instant::now();
            let (a, b) = pair().await?;
            send(a.control.clone(), b.peer, 1).await?;
            setup.push(t.elapsed().as_secs_f64() * 1000.0);
            a.task.abort();
            b.task.abort();
        }
        println!(
            "       setup: median {:.1} ms over {runs} fresh pairs",
            median(setup)
        );
        let (a, b) = pair().await?;
        let t = Instant::now();
        send(a.control.clone(), b.peer, mib * CHUNK).await?;
        report("1 stream", mib, t.elapsed());
        let t = Instant::now();
        let futs: Vec<_> = (0..8)
            .map(|_| send(a.control.clone(), b.peer, mib / 8 * CHUNK))
            .collect();
        for r in futures::future::join_all(futs).await {
            r?;
        }
        report("8 streams", mib, t.elapsed());
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let which = args.get(1).map(String::as_str).unwrap_or("iroh");
    let mib: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(512);
    let runs: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
    println!(
        "== {which} (loopback, QUIC, {} cores) ==",
        std::thread::available_parallelism()?
    );
    match which {
        "iroh" => iroh_bench::run(mib, runs).await,
        "libp2p" => libp2p_bench::run(mib, runs).await,
        _ => Err(anyhow!(
            "usage: transport-bench <iroh|libp2p> [MiB] [setup_runs]"
        )),
    }
}
