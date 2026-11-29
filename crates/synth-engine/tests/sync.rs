//! Multi-node behaviour over the in-memory transport. Each test cites the spec rules it checks.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use synth_core::protocol::{self, Message, PROTOCOL_VERSION};
use synth_core::{BLOCK_SIZE, DeviceId, EntryKind, FileEntry, RelPath, ShareId, VersionVector};
use synth_engine::{Member, Node, NodeConfig, Role, ShareConfig, Stats};
use synth_transport::memory::MemoryNetwork;
use synth_transport::{PeerAddr, Transport, read_msg, write_msg, write_raw_frame};

const SHARE: ShareId = ShareId([42; 16]);

fn dev(n: u8) -> DeviceId {
    let mut b = [n; 32];
    b[31] = 0xEE;
    DeviceId(b)
}

struct Harness {
    net: MemoryNetwork,
    dir: tempfile::TempDir,
}

struct Spec {
    n: u8,
    members: Vec<(u8, Role)>,
    self_role: Role,
    case_insensitive: Option<bool>,
}

impl Spec {
    fn rw(n: u8, others: &[u8]) -> Spec {
        Spec {
            n,
            members: others.iter().map(|o| (*o, Role::ReadWrite)).collect(),
            self_role: Role::ReadWrite,
            case_insensitive: None,
        }
    }
}

impl Harness {
    fn new() -> Self {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "warn".into()),
            )
            .with_test_writer()
            .try_init();
        Harness {
            net: MemoryNetwork::new(),
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn root(&self, n: u8) -> PathBuf {
        self.dir.path().join(format!("node{n}")).join("share")
    }

    fn config(&self, s: &Spec) -> NodeConfig {
        let base = self.dir.path().join(format!("node{}", s.n));
        NodeConfig {
            name: format!("node{}", s.n),
            db_path: base.join("index.db"),
            shares: vec![ShareConfig {
                id: SHARE,
                root: self.root(s.n),
                members: s
                    .members
                    .iter()
                    .map(|(m, r)| Member {
                        device: dev(*m),
                        role: *r,
                    })
                    .collect(),
                self_role: s.self_role,
                case_insensitive: s.case_insensitive,
            }],
            peers: s
                .members
                .iter()
                .map(|(m, _)| PeerAddr {
                    id: dev(*m),
                    addrs: vec![],
                })
                .collect(),
            scan_interval: Duration::from_secs(3600),
            dial_interval: Duration::from_millis(50),
            pull_interval: Duration::from_millis(100),
        }
    }

    async fn start(&self, s: Spec) -> Node {
        let cfg = self.config(&s);
        let t = Arc::new(self.net.endpoint(dev(s.n)));
        Node::start(cfg, t).await.unwrap()
    }
}

fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, data).unwrap();
}

/// Snapshot of a share: path -> Some(content) for files, None for directories.
fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    for e in walkdir(root) {
        let rel = e
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if rel.starts_with(".synth") {
            continue;
        }
        let v = if e.is_dir() {
            None
        } else {
            Some(std::fs::read(&e).unwrap())
        };
        out.insert(rel, v);
    }
    out
}

fn walkdir(root: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p.clone());
            }
            v.push(p);
        }
    }
    v
}

async fn wait_until(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    while tokio::time::Instant::now() < deadline {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn scan_all(nodes: &[&Node]) {
    for n in nodes {
        n.scan_now().await.unwrap();
    }
}

fn conflict_copies(t: &BTreeMap<String, Option<Vec<u8>>>) -> Vec<String> {
    t.keys()
        .filter(|k| k.contains(".sync-conflict-"))
        .cloned()
        .collect()
}

// [S-RC-*] basic: create, edit, delete propagate both ways; mtimes preserved.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_way_sync_and_delete() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "photos/2026/IMG_0001.NEF", b"raw-bytes");
    write(&h.root(1), "photos/2026/IMG_0001.xmp", b"<xmp/>");
    std::fs::create_dir_all(h.root(1).join("empty-dir")).unwrap();
    scan_all(&[&a]).await;
    wait_until("B receives A's tree", 10, || {
        tree(&h.root(2)) == tree(&h.root(1))
    })
    .await;
    let ma = std::fs::metadata(h.root(1).join("photos/2026/IMG_0001.NEF"))
        .unwrap()
        .modified()
        .unwrap();
    let mb = std::fs::metadata(h.root(2).join("photos/2026/IMG_0001.NEF"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(ma, mb, "mtime preserved");

    write(&h.root(2), "photos/2026/IMG_0001.xmp", b"<xmp rating='5'/>");
    scan_all(&[&b]).await;
    wait_until("A receives B's edit", 10, || {
        std::fs::read(h.root(1).join("photos/2026/IMG_0001.xmp"))
            .ok()
            .as_deref()
            == Some(&b"<xmp rating='5'/>"[..])
    })
    .await;

    std::fs::remove_file(h.root(1).join("photos/2026/IMG_0001.NEF")).unwrap();
    std::fs::remove_dir(h.root(1).join("empty-dir")).unwrap();
    scan_all(&[&a]).await;
    wait_until("delete propagates", 10, || {
        tree(&h.root(2)) == tree(&h.root(1))
    })
    .await;
    assert!(!h.root(2).join("photos/2026/IMG_0001.NEF").exists());
    assert!(
        b.entry(&SHARE, "photos/2026/IMG_0001.NEF")
            .unwrap()
            .unwrap()
            .deleted,
        "[S-TB-1] tombstone kept"
    );
    assert!(conflict_copies(&tree(&h.root(1))).is_empty());
    assert_eq!(
        a.connected_peers().len(),
        1,
        "[S-IX-4] exactly one connection"
    );
}

// [S-IX-3] A -> B -> C without A and C ever connecting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_hop_propagation() {
    let h = Harness::new();
    h.net.set_link(dev(1), dev(3), false);
    let a = h.start(Spec::rw(1, &[2, 3])).await;
    let b = h.start(Spec::rw(2, &[1, 3])).await;
    let c = h.start(Spec::rw(3, &[1, 2])).await;
    write(&h.root(1), "a.txt", b"from a");
    scan_all(&[&a]).await;
    wait_until("C receives via B", 10, || {
        tree(&h.root(3)) == tree(&h.root(1))
    })
    .await;
    write(&h.root(3), "c.txt", b"from c");
    scan_all(&[&c]).await;
    wait_until("A receives via B", 10, || {
        tree(&h.root(1)) == tree(&h.root(3))
    })
    .await;
    assert!(a.connected_peers().iter().all(|(p, _)| *p != dev(3)));
    let _ = b;
}

// [S-RC-2] [S-RC-3] [S-RC-4] concurrent edits on partitioned devices keep both versions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_edits_preserve_both() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "doc.txt", b"base");
    scan_all(&[&a]).await;
    wait_until("initial sync", 10, || tree(&h.root(2)) == tree(&h.root(1))).await;

    h.net.set_link(dev(1), dev(2), false);
    write(&h.root(1), "doc.txt", b"edited on A");
    std::thread::sleep(Duration::from_millis(20));
    write(&h.root(2), "doc.txt", b"edited on B (later mtime)");
    scan_all(&[&a, &b]).await;
    h.net.set_link(dev(1), dev(2), true);

    let mut last = (BTreeMap::new(), BTreeMap::new());
    let ok = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let ta = tree(&h.root(1));
            let tb = tree(&h.root(2));
            if ta == tb && conflict_copies(&ta).len() == 1 {
                return;
            }
            last = (ta, tb);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if ok.is_err() {
        let show = |t: &BTreeMap<String, Option<Vec<u8>>>| -> Vec<(String, String)> {
            t.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_ref()
                            .map(|b| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_default(),
                    )
                })
                .collect()
        };
        panic!(
            "not converged:\nA={:?}\nB={:?}\nA idx={:#?}\nB idx={:#?}\nA blocked={:?} B blocked={:?}",
            show(&last.0),
            show(&last.1),
            a.entries(&SHARE).unwrap(),
            b.entries(&SHARE).unwrap(),
            a.blocked(&SHARE).unwrap(),
            b.blocked(&SHARE).unwrap()
        );
    }
    let t = tree(&h.root(1));
    assert_eq!(
        t["doc.txt"].as_deref(),
        Some(&b"edited on B (later mtime)"[..]),
        "later mtime wins"
    );
    let copy = &conflict_copies(&t)[0];
    assert_eq!(
        t[copy].as_deref(),
        Some(&b"edited on A"[..]),
        "loser preserved"
    );
    assert!(Stats::get(&a.stats().conflicts) + Stats::get(&b.stats().conflicts) >= 1);
    // Converged indexes are identical too (same merged vector on both).
    let ea = a.entry(&SHARE, "doc.txt").unwrap().unwrap();
    let eb = b.entry(&SHARE, "doc.txt").unwrap().unwrap();
    assert_eq!(ea, eb);
}

// [S-RC-2] rule 1: a concurrent edit beats a delete, whatever the mtimes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edit_beats_concurrent_delete() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "keep.txt", b"v1");
    scan_all(&[&a]).await;
    wait_until("initial sync", 10, || tree(&h.root(2)) == tree(&h.root(1))).await;
    h.net.set_link(dev(1), dev(2), false);
    write(&h.root(1), "keep.txt", b"v2 from A");
    std::fs::remove_file(h.root(2).join("keep.txt")).unwrap();
    scan_all(&[&a, &b]).await;
    h.net.set_link(dev(1), dev(2), true);
    wait_until("edit survives", 10, || {
        tree(&h.root(2)).get("keep.txt") == Some(&Some(b"v2 from A".to_vec()))
            && tree(&h.root(1)) == tree(&h.root(2))
    })
    .await;
}

// [S-TB-1] an offline device returning with an old copy does not resurrect a deleted file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_resurrection_after_offline() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2, 3])).await;
    let b = h.start(Spec::rw(2, &[1, 3])).await;
    let c = h.start(Spec::rw(3, &[1, 2])).await;
    write(&h.root(1), "old.txt", b"old");
    scan_all(&[&a]).await;
    wait_until("all have it", 10, || {
        h.root(3).join("old.txt").exists() && h.root(2).join("old.txt").exists()
    })
    .await;
    h.net.isolate(dev(3), &[dev(1), dev(2)]);
    std::fs::remove_file(h.root(1).join("old.txt")).unwrap();
    scan_all(&[&a]).await;
    wait_until("B deletes", 10, || !h.root(2).join("old.txt").exists()).await;
    h.net.set_link(dev(1), dev(2), false); // A gone too: only B can tell C
    h.net.set_link(dev(2), dev(3), true);
    scan_all(&[&c]).await; // C still has its old copy on disk and in its index
    wait_until("C deletes instead of resurrecting", 10, || {
        !h.root(3).join("old.txt").exists()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!h.root(2).join("old.txt").exists(), "not resurrected on B");
    let _ = (b, c);
}

fn big(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (((i as u64 * 2654435761) >> 13) as u8) ^ seed)
        .collect()
}

// [S-CT-4] small edit to a large file transfers only the changed block;
// interrupted download resumes from verified blocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn block_level_transfer_and_resume() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let data = big(8 * BLOCK_SIZE as usize, 1);
    write(&h.root(1), "video.mov", &data);
    scan_all(&[&a]).await;
    let e = a.entry(&SHARE, "video.mov").unwrap().unwrap();
    assert_eq!(e.blocks.len(), 8);

    // Simulate an interrupted transfer on B: 5 of 8 blocks already staged before B starts.
    let staged = synth_fs::part_path(&h.root(2), &e.hash).unwrap();
    std::fs::write(&staged, &data[..5 * BLOCK_SIZE as usize]).unwrap();
    let b = h.start(Spec::rw(2, &[1])).await;
    wait_until("B has file", 15, || {
        std::fs::read(h.root(2).join("video.mov")).ok().as_deref() == Some(&data[..])
    })
    .await;
    assert_eq!(
        Stats::get(&b.stats().blocks_fetched),
        3,
        "only the 3 missing blocks fetched"
    );
    assert!(!staged.exists(), "staging cleaned by atomic rename");

    // Edit one block in the middle on A.
    let mut edited = data.clone();
    edited[3 * BLOCK_SIZE as usize + 100] ^= 0xFF;
    write(&h.root(1), "video.mov", &edited);
    scan_all(&[&a]).await;
    wait_until("B has edit", 15, || {
        std::fs::read(h.root(2).join("video.mov")).ok().as_deref() == Some(&edited[..])
    })
    .await;
    assert_eq!(
        Stats::get(&b.stats().blocks_fetched),
        4,
        "one more block fetched"
    );
    assert!(
        Stats::get(&b.stats().blocks_reused) >= 7,
        "unchanged blocks reused locally"
    );

    // Restart B: no retransmission, file intact.
    b.shutdown().await;
    let b2 = h.start(Spec::rw(2, &[1])).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(std::fs::read(h.root(2).join("video.mov")).unwrap(), edited);
    assert_eq!(
        Stats::get(&b2.stats().blocks_fetched),
        0,
        "nothing re-fetched after restart"
    );
}

// [S-PA-6] a rename is satisfied from local data, not the network.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rename_reuses_local_content() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h.start(Spec::rw(2, &[1])).await;
    let data = big(3 * BLOCK_SIZE as usize, 7);
    write(&h.root(1), "a/raw.nef", &data);
    scan_all(&[&a]).await;
    wait_until("initial", 15, || tree(&h.root(2)) == tree(&h.root(1))).await;
    let before = Stats::get(&b.stats().blocks_fetched);
    std::fs::create_dir_all(h.root(1).join("b")).unwrap();
    std::fs::rename(h.root(1).join("a/raw.nef"), h.root(1).join("b/raw.nef")).unwrap();
    scan_all(&[&a]).await;
    wait_until("rename applied", 15, || {
        tree(&h.root(2)) == tree(&h.root(1))
    })
    .await;
    assert_eq!(
        Stats::get(&b.stats().blocks_fetched),
        before,
        "no blocks over the network"
    );
}

// [S-AC-6] [S-AC-7] honest receive-only device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn receive_only_device() {
    let h = Harness::new();
    let a = h
        .start(Spec {
            n: 1,
            members: vec![(2, Role::ReadOnly)],
            self_role: Role::ReadWrite,
            case_insensitive: None,
        })
        .await;
    let b = h
        .start(Spec {
            n: 2,
            members: vec![(1, Role::ReadWrite)],
            self_role: Role::ReadOnly,
            case_insensitive: None,
        })
        .await;
    write(&h.root(1), "f.txt", b"master");
    scan_all(&[&a]).await;
    wait_until("B receives", 10, || tree(&h.root(2)) == tree(&h.root(1))).await;

    write(&h.root(2), "f.txt", b"local edit on read-only");
    write(&h.root(2), "new-on-b.txt", b"never leaves B");
    scan_all(&[&b]).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(std::fs::read(h.root(1).join("f.txt")).unwrap(), b"master");
    assert!(!h.root(1).join("new-on-b.txt").exists());

    std::thread::sleep(Duration::from_millis(20));
    write(&h.root(1), "f.txt", b"master v2");
    scan_all(&[&a]).await;
    wait_until(
        "B takes A's update, keeps its edit as conflict copy",
        10,
        || {
            let t = tree(&h.root(2));
            t.get("f.txt") == Some(&Some(b"master v2".to_vec()))
                && conflict_copies(&t)
                    .iter()
                    .any(|c| t[c].as_deref() == Some(&b"local edit on read-only"[..]))
        },
    )
    .await;
}

// [S-AC-6] a device listed as read-only cannot publish even if its own software claims RW.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_only_enforced_by_receiver() {
    let h = Harness::new();
    let a = h
        .start(Spec {
            n: 1,
            members: vec![(2, Role::ReadOnly)],
            self_role: Role::ReadWrite,
            case_insensitive: None,
        })
        .await;
    let b = h.start(Spec::rw(2, &[1])).await; // "malicious": thinks it is read-write
    write(&h.root(1), "f.txt", b"master");
    scan_all(&[&a]).await;
    wait_until("B receives", 10, || tree(&h.root(2)) == tree(&h.root(1))).await;
    write(&h.root(2), "f.txt", b"tampered");
    write(&h.root(2), "injected.txt", b"x");
    scan_all(&[&b]).await;
    wait_until("A saw and ignored B's entries", 10, || {
        Stats::get(&a.stats().ignored_readonly) >= 2
    })
    .await;
    assert_eq!(std::fs::read(h.root(1).join("f.txt")).unwrap(), b"master");
    assert!(!h.root(1).join("injected.txt").exists());
}

// [S-AC-5] a device that is not a member gets no index and no data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unauthorized_device_gets_nothing() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    write(&h.root(1), "secret.txt", b"top secret");
    scan_all(&[&a]).await;
    // Device 9 claims membership of the share and knows A's address.
    let c = h.start(Spec::rw(9, &[1])).await;
    wait_until("A rejected device 9", 10, || {
        Stats::get(&a.stats().rejected_connections) >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(tree(&h.root(9)).is_empty());
    assert!(c.entries(&SHARE).unwrap().is_empty());
    assert!(a.connected_peers().is_empty());
}

/// Encode an Index message whose entry path is `bad`, bypassing RelPath validation.
fn index_with_raw_path(bad: &str) -> Vec<u8> {
    let placeholder = "Z".repeat(bad.len());
    let e = FileEntry {
        path: RelPath::parse(&placeholder).unwrap(),
        kind: EntryKind::File,
        version: VersionVector::new().bumped(dev(5).short(), 1),
        deleted: false,
        size: 4,
        mtime_ns: 0,
        hash: [1; 32],
        blocks: vec![[1; 32]],
        modified_by: dev(5),
    };
    let mut b = protocol::encode(&Message::Index {
        share: SHARE,
        entries: vec![e],
        full: true,
    });
    let pos = b
        .windows(placeholder.len())
        .position(|w| w == placeholder.as_bytes())
        .unwrap();
    b[pos..pos + bad.len()].copy_from_slice(bad.as_bytes());
    b
}

// [S-PA-1] [S-PA-2] a member sending a traversal path is disconnected and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_paths_rejected() {
    let h = Harness::new();
    // The rogue member waits for A to dial it (A dials every configured peer), then answers
    // A's Hello and sends a crafted Index.
    let rogue = h.net.endpoint(dev(5));
    let a = h.start(Spec::rw(1, &[2, 5])).await;
    let conn = tokio::time::timeout(Duration::from_secs(5), rogue.accept())
        .await
        .unwrap()
        .unwrap();
    let (mut w, mut r) = conn.accept_bi().await.unwrap();
    assert!(matches!(
        read_msg(&mut r).await.unwrap(),
        Some(Message::Hello { .. })
    ));
    write_msg(
        &mut w,
        &Message::Hello {
            version: PROTOCOL_VERSION,
            device_name: "rogue".into(),
            shares: vec![SHARE],
        },
    )
    .await
    .unwrap();
    write_raw_frame(&mut w, &index_with_raw_path("../escape"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), conn.closed())
        .await
        .expect("A closes the connection");
    assert!(!h.root(1).parent().unwrap().join("escape").exists());
    assert!(a.entries(&SHARE).unwrap().is_empty());

    // A keeps working with legitimate peers.
    let _b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "ok.txt", b"fine");
    scan_all(&[&a]).await;
    wait_until("still syncs", 10, || h.root(2).join("ok.txt").exists()).await;
}

// [S-PA-3] case-only collisions are blocked, not overwritten, on case-insensitive targets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_collision_blocked() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h
        .start(Spec {
            n: 2,
            members: vec![(1, Role::ReadWrite)],
            self_role: Role::ReadWrite,
            case_insensitive: Some(true),
        })
        .await;
    write(&h.root(1), "Photo.NEF", b"upper");
    write(&h.root(1), "photo.nef", b"lower");
    scan_all(&[&a]).await;
    wait_until("one installed, one blocked", 10, || {
        let t = tree(&h.root(2));
        t.len() == 1 && !b.blocked(&SHARE).unwrap().is_empty()
    })
    .await;
    let blocked = b.blocked(&SHARE).unwrap();
    assert!(blocked[0].1.contains("collision"), "{blocked:?}");
    // A, a case-sensitive filesystem, still has both.
    assert_eq!(tree(&h.root(1)).len(), 2);
}

// [S-TB-3] a peer deletes a directory while another adds a file inside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn directory_delete_keeps_new_local_files() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "d/x.txt", b"x");
    scan_all(&[&a]).await;
    wait_until("initial", 10, || tree(&h.root(2)) == tree(&h.root(1))).await;
    h.net.set_link(dev(1), dev(2), false);
    std::fs::remove_dir_all(h.root(1).join("d")).unwrap();
    write(&h.root(2), "d/new.txt", b"new");
    scan_all(&[&a, &b]).await;
    h.net.set_link(dev(1), dev(2), true);
    wait_until("converged", 15, || {
        let t = tree(&h.root(1));
        t == tree(&h.root(2)) && t.contains_key("d/new.txt") && !t.contains_key("d/x.txt")
    })
    .await;
}
