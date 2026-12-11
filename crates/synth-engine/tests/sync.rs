//! Multi-node behaviour over the in-memory transport. Each test cites the spec rules it checks.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use synth_core::protocol::{self, BlockResponse, Message, PROTOCOL_VERSION};
use synth_core::{BLOCK_SIZE, DeviceId, EntryKind, FileEntry, RelPath, ShareId, VersionVector};
use synth_engine::{Member, Node, NodeConfig, Role, ShareConfig, Stats};
use synth_transport::memory::{DialMode, MemoryNetwork};
use synth_transport::{PeerAddr, Transport, read_msg, write_msg, write_raw_frame};

const SHARE: ShareId = ShareId([42; 16]);

fn dev(n: u8) -> DeviceId {
    let mut b = [n; 32];
    b[31] = 0xEE;
    DeviceId(b)
}

struct Harness {
    net: MemoryNetwork,
    /// `None` only once `Drop` has handed it to [`DEFERRED`].
    dir: Option<tempfile::TempDir>,
}

thread_local! {
    /// Fixture directories whose nodes may still hold files open (the index database, a file
    /// being installed). A node's tasks keep running until `#[tokio::test]` shuts its runtime
    /// down, after the test body and so after `Harness` drops. Deleting the directory then fails
    /// on Windows, and `TempDir` ignores the error. These are dropped when the test's thread
    /// exits, after the runtime and every node task are gone.
    static DEFERRED: std::cell::RefCell<Vec<tempfile::TempDir>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            DEFERRED.with(|d| d.borrow_mut().push(dir));
        }
    }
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
            dir: Some(tempfile::tempdir().unwrap()),
        }
    }

    fn base(&self) -> &Path {
        self.dir.as_ref().expect("fixture directory").path()
    }

    fn root(&self, n: u8) -> PathBuf {
        self.base().join(format!("node{n}")).join("share")
    }

    fn config(&self, s: &Spec) -> NodeConfig {
        let base = self.base().join(format!("node{}", s.n));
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
                ignore: vec![],
                keep_versions_days: 30,
                max_delete_percent: 50,
            }],
            peers: s
                .members
                .iter()
                .map(|(m, _)| PeerAddr {
                    id: dev(*m),
                    addrs: vec![],
                    hosts: vec![],
                })
                .collect(),
            scan_interval: Duration::from_secs(3600),
            dial_interval: Duration::from_millis(50),
            dial_backoff_max: Duration::from_millis(400),
            pull_interval: Duration::from_millis(100),
            watch: false,
        }
    }

    async fn start(&self, s: Spec) -> Node {
        self.start_with(s, |_| {}).await
    }

    async fn start_with(&self, s: Spec, tweak: impl FnOnce(&mut NodeConfig)) -> Node {
        let mut cfg = self.config(&s);
        tweak(&mut cfg);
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
            // The engine may be renaming this file into place on Windows right now (briefly
            // missing or locked). Leave it out of this snapshot; callers poll until the trees
            // match, so the comparison itself is unchanged.
            match std::fs::read(&e) {
                Ok(b) => Some(b),
                Err(_) => continue,
            }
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
    // [S-RC-3] Indexes converge too: the winner adopts the loser's merged entry once it
    // arrives. Disk contents can match slightly before that index update lands, so wait.
    wait_until("indexes converge to the merged entry", 10, || {
        a.entry(&SHARE, "doc.txt").unwrap() == b.entry(&SHARE, "doc.txt").unwrap()
    })
    .await;
    let ea = a.entry(&SHARE, "doc.txt").unwrap().unwrap();
    let ta = tree(&h.root(1));
    assert_eq!(ta, tree(&h.root(2)), "disks still identical");
    assert_eq!(conflict_copies(&ta).len(), 1, "exactly one conflict copy");
    assert!(ea.hash == *blake3::hash(b"edited on B (later mtime)").as_bytes());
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

/// Accept a dial from node `b` as raw-protocol peer `n`, finish the handshake and send one
/// full index for SHARE.
async fn fake_peer_sends(
    peer: &synth_transport::memory::MemoryTransport,
    entries: Vec<FileEntry>,
) -> impl Sized {
    let conn = tokio::time::timeout(Duration::from_secs(5), peer.accept())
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
            device_name: "peer".into(),
            shares: vec![SHARE],
        },
    )
    .await
    .unwrap();
    write_msg(
        &mut w,
        &Message::Index {
            share: SHARE,
            entries,
            full: true,
        },
    )
    .await
    .unwrap();
    // The caller holds the connection and both halves: dropping them ends the control stream.
    (conn, w, r)
}

/// An entry authored by `by`. Empty files and directories need no block transfer, so a fake
/// peer never has to serve data.
fn empty_entry(by: DeviceId, p: &str, kind: EntryKind) -> FileEntry {
    FileEntry {
        path: RelPath::parse(p).unwrap(),
        kind,
        version: VersionVector::default().bumped(by.short(), 1),
        deleted: false,
        size: 0,
        mtime_ns: 1_600_000_000_000_000_000,
        hash: if kind == EntryKind::File {
            *blake3::hash(b"").as_bytes()
        } else {
            [0; 32]
        },
        blocks: vec![],
        modified_by: by,
    }
}

fn case_insensitive_node(n: u8, peer: u8) -> Spec {
    Spec {
        n,
        members: vec![(peer, Role::ReadWrite)],
        self_role: Role::ReadWrite,
        case_insensitive: Some(true),
    }
}

// [S-PA-3] case-only collisions are blocked, not overwritten, on case-insensitive targets.
// The two spellings come from a raw-protocol peer, so the test does not need a case-sensitive
// filesystem on the sending side (Windows and macOS hosts have none by default).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_collision_blocked() {
    let h = Harness::new();
    let peer = h.net.endpoint(dev(5));
    let b = h.start(case_insensitive_node(2, 5)).await;
    let _conn = fake_peer_sends(
        &peer,
        vec![
            empty_entry(dev(5), "Photo.NEF", EntryKind::File),
            empty_entry(dev(5), "photo.nef", EntryKind::File),
        ],
    )
    .await;
    wait_until("one installed, one blocked", 10, || {
        let t = tree(&h.root(2));
        t.len() == 1 && !b.blocked(&SHARE).unwrap().is_empty()
    })
    .await;
    let blocked = b.blocked(&SHARE).unwrap();
    assert!(blocked[0].1.contains("collision"), "{blocked:?}");
    // No phantom entry for the blocked spelling: it would be advertised as this device's file.
    let live: Vec<String> = b
        .entries(&SHARE)
        .unwrap()
        .iter()
        .filter(|e| !e.deleted)
        .map(|e| e.path.to_string())
        .collect();
    assert_eq!(live.len(), 1, "{live:?}");
}

// [S-PA-3] a remote path whose *ancestor* differs only in case from a local directory is
// blocked too; otherwise its children would land inside the local spelling and be recorded
// under two names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_collision_in_ancestor_blocked() {
    let h = Harness::new();
    let peer = h.net.endpoint(dev(5));
    write(&h.root(2), "Photos/keep.txt", b"local");
    let b = h.start(case_insensitive_node(2, 5)).await;
    let _conn = fake_peer_sends(
        &peer,
        vec![
            empty_entry(dev(5), "photos", EntryKind::Dir),
            empty_entry(dev(5), "photos/new.txt", EntryKind::File),
        ],
    )
    .await;
    wait_until("both remote paths blocked", 10, || {
        b.blocked(&SHARE).unwrap().len() == 2
    })
    .await;
    let mut live: Vec<String> = b
        .entries(&SHARE)
        .unwrap()
        .iter()
        .filter(|e| !e.deleted)
        .map(|e| e.path.to_string())
        .collect();
    live.sort();
    assert_eq!(live, vec!["Photos", "Photos/keep.txt"]);
    assert!(!h.root(2).join("Photos").join("new.txt").exists());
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

/// Make a path unreadable to this process until the guard drops. Windows: deny the current
/// user "list folder / read data" with an ACL (the case of a folder another account owns).
/// Unix: `chmod 000`. Returns `None` if the platform still lets us read it (running as root).
struct Unreadable(PathBuf);
impl Unreadable {
    fn make(p: &Path) -> Option<Unreadable> {
        #[cfg(windows)]
        {
            let user = std::env::var("USERNAME").unwrap();
            let st = std::process::Command::new("icacls")
                .arg(p)
                .arg("/deny")
                .arg(format!("{user}:(RD)"))
                .output()
                .unwrap();
            assert!(st.status.success(), "icacls failed: {st:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let readable = if p.is_dir() {
            std::fs::read_dir(p).is_ok()
        } else {
            std::fs::read(p).is_ok()
        };
        let g = Unreadable(p.to_path_buf());
        if readable { None } else { Some(g) }
    }
}
impl Drop for Unreadable {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let user = std::env::var("USERNAME").unwrap();
            let _ = std::process::Command::new("icacls")
                .arg(&self.0)
                .arg("/remove:d")
                .arg(user)
                .output();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if self.0.is_dir() { 0o755 } else { 0o644 };
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(mode));
        }
    }
}

fn live(n: &Node, p: &str) -> bool {
    n.entry(&SHARE, p).unwrap().is_some_and(|e| !e.deleted)
}

// [S-SM-2] one file the scanner cannot read (locked by another program, no permission) is
// skipped and reported; it does not abort the scan of everything else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_file_does_not_stop_scan() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let _b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "locked.txt", b"secret");
    write(&h.root(1), "ok.txt", b"fine");
    let Some(guard) = Unreadable::make(&h.root(1).join("locked.txt")) else {
        eprintln!("skipped: running with privileges that ignore permissions");
        return;
    };
    a.scan_now()
        .await
        .expect("scan succeeds despite one unreadable file");
    wait_until("readable file synced", 10, || {
        h.root(2).join("ok.txt").exists()
    })
    .await;
    assert!(!live(&a, "locked.txt"));
    drop(guard);
    a.scan_now().await.unwrap();
    wait_until("file synced once readable", 10, || {
        h.root(2).join("locked.txt").exists()
    })
    .await;
}

// [S-SM-2] [S-TB-1] a directory the scanner cannot list is not evidence that its contents
// were deleted: nothing under it may be tombstoned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_directory_is_not_a_deletion() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let _b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "d/x.txt", b"x");
    scan_all(&[&a]).await;
    wait_until("initial", 10, || h.root(2).join("d/x.txt").exists()).await;
    let Some(guard) = Unreadable::make(&h.root(1).join("d")) else {
        eprintln!("skipped: running with privileges that ignore permissions");
        return;
    };
    a.scan_now().await.unwrap();
    assert!(live(&a, "d/x.txt"), "tombstoned a file it could not see");
    assert!(live(&a, "d"));
    drop(guard);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(h.root(2).join("d/x.txt").exists());
}

// [S-SM-2] a share root that vanished (unplugged drive, unmounted volume, moved folder) must
// not be scanned as "everything deleted", and must not be silently re-created empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_share_root_is_not_a_mass_deletion() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let _b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "keep.txt", b"keep");
    scan_all(&[&a]).await;
    wait_until("initial", 10, || h.root(2).join("keep.txt").exists()).await;
    let moved = h.root(1).with_file_name("moved-away");
    std::fs::rename(h.root(1), &moved).unwrap();
    assert!(
        a.scan_now().await.is_err(),
        "scan of a missing root must fail"
    );
    assert!(live(&a, "keep.txt"));
    assert!(!h.root(1).exists(), "share root was re-created");
    // An empty folder in its place (e.g. a mount point with nothing mounted) is no better.
    std::fs::create_dir(h.root(1)).unwrap();
    assert!(
        a.scan_now().await.is_err(),
        "scan of a root without its marker must fail"
    );
    assert!(live(&a, "keep.txt"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(h.root(2).join("keep.txt").exists());
}

// [S-IG-1] [S-IG-3] ignored paths are never recorded or sent, and never installed from a peer
// that does not ignore them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ignored_paths_neither_sent_nor_installed() {
    let h = Harness::new();
    let mut cfg = h.config(&Spec::rw(1, &[2]));
    cfg.shares[0].ignore = vec!["*.tmp".into(), "/cache".into()];
    let a = Node::start(cfg, Arc::new(h.net.endpoint(dev(1))))
        .await
        .unwrap();
    let b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "a.txt", b"a");
    write(&h.root(1), "x.tmp", b"tmp");
    write(&h.root(1), "cache/big.bin", b"big");
    write(&h.root(1), ".sync/IgnoreList", b"resilio");
    write(&h.root(1), "sub/desktop.ini", b"[.ShellClassInfo]");
    scan_all(&[&a]).await;
    wait_until("a.txt synced", 10, || h.root(2).join("a.txt").exists()).await;
    let mut names: Vec<String> = a
        .entries(&SHARE)
        .unwrap()
        .iter()
        .map(|e| e.path.to_string())
        .collect();
    names.sort();
    assert_eq!(names, vec!["a.txt", "sub"]);
    // B does not ignore *.tmp; A must still not install what B sends.
    write(&h.root(2), "y.tmp", b"from b");
    write(&h.root(2), "cache/c.bin", b"c");
    write(&h.root(2), "b.txt", b"b");
    scan_all(&[&b]).await;
    wait_until("b.txt synced", 10, || h.root(1).join("b.txt").exists()).await;
    assert!(!h.root(1).join("y.tmp").exists());
    assert!(!h.root(1).join("cache/c.bin").exists());
    // Ignored local files are left alone, not deleted, by A's later scans.
    a.scan_now().await.unwrap();
    assert!(h.root(1).join("x.tmp").exists());
    assert!(a.entry(&SHARE, "x.tmp").unwrap().is_none());
}

// Migration from another sync tool: every device already holds the same files when it first
// starts. Independent first scans give concurrent vectors with identical content, which
// [S-RC-1] merges: no conflict copies and no block transfer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_seed_converges_without_transfer_or_conflicts() {
    let h = Harness::new();
    let big: Vec<u8> = (0..(BLOCK_SIZE as usize * 2 + 7))
        .map(|i| (i % 253) as u8)
        .collect();
    for n in [1u8, 2, 3] {
        write(&h.root(n), "docs/readme.md", b"same everywhere");
        write(&h.root(n), "big.bin", &big);
        std::fs::create_dir_all(h.root(n).join("empty-dir")).unwrap();
    }
    let a = h.start(Spec::rw(1, &[2, 3])).await;
    let b = h.start(Spec::rw(2, &[1, 3])).await;
    let c = h.start(Spec::rw(3, &[1, 2])).await;
    wait_until("all versions merged", 15, || {
        let va: Vec<_> = a
            .entries(&SHARE)
            .unwrap()
            .into_iter()
            .map(|e| e.version)
            .collect();
        let vb: Vec<_> = b
            .entries(&SHARE)
            .unwrap()
            .into_iter()
            .map(|e| e.version)
            .collect();
        let vc: Vec<_> = c
            .entries(&SHARE)
            .unwrap()
            .into_iter()
            .map(|e| e.version)
            .collect();
        va.len() == 4 && va == vb && vb == vc
    })
    .await;
    for (n, node) in [(1u8, &a), (2, &b), (3, &c)] {
        assert!(conflict_copies(&tree(&h.root(n))).is_empty(), "node {n}");
        assert_eq!(
            Stats::get(&node.stats().blocks_fetched),
            0,
            "node {n} fetched blocks"
        );
        assert_eq!(Stats::get(&node.stats().conflicts), 0, "node {n}");
    }
}

// [S-SM-4] a node restarted while one share's folder is missing keeps that share detached
// (not re-created, not scanned) and still starts and syncs its other work.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_with_missing_share_root_stays_detached() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let _b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "keep.txt", b"keep");
    scan_all(&[&a]).await;
    wait_until("initial", 10, || h.root(2).join("keep.txt").exists()).await;
    a.shutdown().await;
    drop(a);
    let moved = h.root(1).with_file_name("moved-away");
    std::fs::rename(h.root(1), &moved).unwrap();
    let a = Node::start(
        h.config(&Spec::rw(1, &[2])),
        Arc::new(h.net.endpoint(dev(1))),
    )
    .await
    .expect("node starts with a detached share");
    assert!(!h.root(1).exists(), "share root was re-created");
    assert!(live(&a, "keep.txt"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(h.root(2).join("keep.txt").exists());
    // Re-attaching the folder resumes syncing.
    std::fs::rename(&moved, h.root(1)).unwrap();
    write(&h.root(1), "after.txt", b"back");
    a.scan_now().await.unwrap();
    wait_until("synced after re-attach", 10, || {
        h.root(2).join("after.txt").exists()
    })
    .await;
}

// [S-PA-3] the collision check also guards the conflict path: a local tombstone for
// `photo.nef`, a live local `Photo.NEF`, and a concurrent live remote `photo.nef`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn case_collision_blocked_against_local_tombstone() {
    let h = Harness::new();
    let peer = h.net.endpoint(dev(5));
    let mut cfg = h.config(&case_insensitive_node(2, 5));
    cfg.peers.clear(); // do not dial the fake peer until the local history is in place
    let b = Node::start(cfg, Arc::new(h.net.endpoint(dev(2))))
        .await
        .unwrap();
    write(&h.root(2), "photo.nef", b"old");
    b.scan_now().await.unwrap();
    std::fs::remove_file(h.root(2).join("photo.nef")).unwrap();
    b.scan_now().await.unwrap();
    write(&h.root(2), "Photo.NEF", b"local upper");
    b.scan_now().await.unwrap();
    assert!(!live(&b, "photo.nef") && live(&b, "Photo.NEF"));
    b.shutdown().await;
    drop(b);
    let b = h.start(case_insensitive_node(2, 5)).await;
    let _conn = fake_peer_sends(
        &peer,
        vec![empty_entry(dev(5), "photo.nef", EntryKind::File)],
    )
    .await;
    wait_until("remote spelling blocked", 10, || {
        !b.blocked(&SHARE).unwrap().is_empty()
    })
    .await;
    assert!(
        !live(&b, "photo.nef"),
        "phantom entry for the second spelling"
    );
    assert_eq!(
        std::fs::read(h.root(2).join("Photo.NEF")).unwrap(),
        b"local upper"
    );
}

/// Files in a share's versions area: (path relative to it, content).
fn versions(root: &Path) -> Vec<(String, Vec<u8>)> {
    let base = root.join(".synth").join("versions");
    let mut v: Vec<_> = walkdir(&base)
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| {
            let rel = p
                .strip_prefix(&base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, std::fs::read(&p).unwrap())
        })
        .collect();
    v.sort();
    v
}

// [S-TB-5] a file deleted by a peer is kept in the receiver's versions area.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_delete_keeps_version() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let _b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "notes/a.txt", b"v1");
    scan_all(&[&a]).await;
    wait_until("initial", 10, || h.root(2).join("notes/a.txt").exists()).await;
    std::fs::remove_file(h.root(1).join("notes/a.txt")).unwrap();
    scan_all(&[&a]).await;
    wait_until("deleted on B", 10, || {
        !h.root(2).join("notes/a.txt").exists()
    })
    .await;
    let v = versions(&h.root(2));
    assert_eq!(v.len(), 1, "{v:?}");
    assert!(
        v[0].0.starts_with("notes/a~") && v[0].0.ends_with(".txt"),
        "{v:?}"
    );
    assert_eq!(v[0].1, b"v1");
    assert!(
        versions(&h.root(1)).is_empty(),
        "the deleting device keeps nothing extra"
    );
}

// [S-TB-5] a file replaced by a newer remote version keeps its old content as a version.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_overwrite_keeps_version() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let _b = h.start(Spec::rw(2, &[1])).await;
    write(&h.root(1), "a.txt", b"version one");
    scan_all(&[&a]).await;
    wait_until("initial", 10, || h.root(2).join("a.txt").exists()).await;
    write(&h.root(1), "a.txt", b"version two, longer");
    scan_all(&[&a]).await;
    wait_until("updated on B", 10, || {
        std::fs::read(h.root(2).join("a.txt")).unwrap() == b"version two, longer"
    })
    .await;
    let v = versions(&h.root(2));
    assert_eq!(v.len(), 1, "{v:?}");
    assert_eq!(v[0].1, b"version one");
}

// [S-TB-5] keep_versions_days = 0 turns the versions area off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn versions_disabled_with_zero_days() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let mut cfg = h.config(&Spec::rw(2, &[1]));
    cfg.shares[0].keep_versions_days = 0;
    let _b = Node::start(cfg, Arc::new(h.net.endpoint(dev(2))))
        .await
        .unwrap();
    write(&h.root(1), "a.txt", b"x");
    scan_all(&[&a]).await;
    wait_until("initial", 10, || h.root(2).join("a.txt").exists()).await;
    std::fs::remove_file(h.root(1).join("a.txt")).unwrap();
    scan_all(&[&a]).await;
    wait_until("deleted on B", 10, || !h.root(2).join("a.txt").exists()).await;
    assert!(versions(&h.root(2)).is_empty());
}

// [S-SM-3] [S-SM-5] [S-SM-4] what a scan could not read, and a detached share, are reported,
// and the report clears once the cause is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_reports_scan_problems() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    write(&h.root(1), "d/inner.txt", b"y");
    write(&h.root(1), "fine.txt", b"z");
    a.scan_now().await.unwrap();
    assert!(a.problems(&SHARE).unwrap().is_empty());
    assert_eq!(a.detached(&SHARE), None);
    // A new file that cannot be read (an unchanged indexed file is not re-read, so it would
    // not be a problem), and a directory that cannot be listed.
    write(&h.root(1), "locked.txt", b"x");
    let (Some(g1), Some(g2)) = (
        Unreadable::make(&h.root(1).join("locked.txt")),
        Unreadable::make(&h.root(1).join("d")),
    ) else {
        eprintln!("skipped: running with privileges that ignore permissions");
        return;
    };
    a.scan_now().await.unwrap();
    let p = a.problems(&SHARE).unwrap();
    let paths: Vec<&str> = p.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(paths, vec!["d", "locked.txt"], "{p:?}");
    assert!(p.iter().all(|(_, why)| !why.is_empty()));
    drop((g1, g2));
    a.scan_now().await.unwrap();
    assert!(a.problems(&SHARE).unwrap().is_empty());
    std::fs::rename(h.root(1), h.root(1).with_file_name("gone")).unwrap();
    assert!(
        a.detached(&SHARE)
            .is_some_and(|why| why.contains("not available"))
    );
}

// [S-TB-6] a peer that suddenly deletes most of the share (wiped folder, bad restore, wrong
// drive) does not get its deletions applied here until an operator accepts them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mass_delete_from_peer_is_held() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h.start(Spec::rw(2, &[1])).await;
    for i in 0..20 {
        write(
            &h.root(1),
            &format!("f{i:02}.txt"),
            format!("{i}").as_bytes(),
        );
    }
    scan_all(&[&a]).await;
    wait_until("initial", 10, || tree(&h.root(2)).len() == 20).await;
    for i in 0..15 {
        std::fs::remove_file(h.root(1).join(format!("f{i:02}.txt"))).unwrap();
    }
    write(&h.root(1), "new.txt", b"still syncs");
    scan_all(&[&a]).await;
    wait_until("held", 10, || b.held(&SHARE).unwrap().is_some()).await;
    wait_until("other changes still sync", 10, || {
        h.root(2).join("new.txt").exists()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(tree(&h.root(2)).len(), 21, "deletions were applied");
    let why = b.held(&SHARE).unwrap().unwrap();
    assert!(why.contains("15"), "{why}");
    b.accept_deletes(&SHARE).unwrap();
    wait_until("accepted deletions applied", 10, || {
        tree(&h.root(2)).len() == 6
    })
    .await;
    assert_eq!(b.held(&SHARE).unwrap(), None);
}

// [S-TB-6] ordinary deletions are not held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn small_delete_is_not_held() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    let b = h.start(Spec::rw(2, &[1])).await;
    for i in 0..20 {
        write(&h.root(1), &format!("f{i:02}.txt"), b"x");
    }
    scan_all(&[&a]).await;
    wait_until("initial", 10, || tree(&h.root(2)).len() == 20).await;
    for i in 0..9 {
        std::fs::remove_file(h.root(1).join(format!("f{i:02}.txt"))).unwrap();
    }
    scan_all(&[&a]).await;
    wait_until("deleted", 10, || tree(&h.root(2)).len() == 11).await;
    assert_eq!(b.held(&SHARE).unwrap(), None);
}

// [S-SM-2] a filesystem change is picked up promptly by the watcher, without waiting for the
// periodic scan (here one hour) and without an explicit scan.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watcher_triggers_scan_without_waiting_for_interval() {
    let h = Harness::new();
    let mut ca = h.config(&Spec::rw(1, &[2]));
    ca.watch = true;
    let _a = Node::start(ca, Arc::new(h.net.endpoint(dev(1))))
        .await
        .unwrap();
    let _b = h.start(Spec::rw(2, &[1])).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    write(&h.root(1), "watched/new.txt", b"noticed");
    wait_until("B receives a change nobody scanned for", 10, || {
        std::fs::read(h.root(2).join("watched/new.txt"))
            .ok()
            .as_deref()
            == Some(b"noticed")
    })
    .await;
}

// [S-CT-2] [S-CT-3] multi-source: a file held by two peers downloads from both, verified per
// block. Blocks start at a rotated peer, so each peer serves some blocks; a fetch that asks one
// peer at a time would take them all from the first. C's staging folder is blocked until it
// holds both peers' indexes, so its fetch has both as sources whichever index came first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_source_download() {
    let h = Harness::new();
    h.net.set_link(dev(1), dev(3), false);
    h.net.set_link(dev(2), dev(3), false);
    let a = h.start(Spec::rw(1, &[2, 3])).await;
    let b = h.start(Spec::rw(2, &[1, 3])).await;
    let data = big(24 * BLOCK_SIZE as usize, 3);
    write(&h.root(1), "shoot/raw.nef", &data);
    scan_all(&[&a]).await;
    wait_until("B has it", 20, || {
        std::fs::read(h.root(2).join("shoot/raw.nef"))
            .ok()
            .as_deref()
            == Some(&data[..])
    })
    .await;
    let (sa0, sb0) = (
        Stats::get(&a.stats().blocks_served),
        Stats::get(&b.stats().blocks_served),
    );
    // A file where C's staging folder goes makes every fetch fail until it is removed.
    let staging = h.root(3).join(".synth").join("tmp");
    std::fs::create_dir_all(staging.parent().unwrap()).unwrap();
    std::fs::write(&staging, b"not a folder").unwrap();
    let c = h.start(Spec::rw(3, &[1, 2])).await;
    h.net.set_link(dev(1), dev(3), true);
    h.net.set_link(dev(2), dev(3), true);
    wait_until(
        "C is connected to A and B and has tried the file",
        20,
        || connected(&c, 1) && connected(&c, 2) && !c.blocked(&SHARE).unwrap().is_empty(),
    )
    .await;
    // Each peer sends its index right after the handshake.
    tokio::time::sleep(Duration::from_millis(500)).await;
    std::fs::remove_file(&staging).unwrap();
    wait_until("C has it", 20, || {
        std::fs::read(h.root(3).join("shoot/raw.nef"))
            .ok()
            .as_deref()
            == Some(&data[..])
    })
    .await;
    let sa = Stats::get(&a.stats().blocks_served) - sa0;
    let sb = Stats::get(&b.stats().blocks_served) - sb0;
    let fetched = Stats::get(&c.stats().blocks_fetched);
    println!("C fetched {fetched} blocks: {sa} from A, {sb} from B");
    assert_eq!(fetched, 24);
    assert_eq!(
        sa + sb,
        fetched,
        "every fetched block was served exactly once"
    );
    assert!(
        sa >= 1 && sb >= 1,
        "both peers serve blocks: {sa} from A, {sb} from B"
    );
}

/// How a raw-protocol peer answers block requests.
#[derive(Clone, Copy, Debug)]
enum BadServe {
    /// Data whose hash does not match the block.
    WrongData,
    Unavailable,
}

/// Raw-protocol peer `5`: accept node `b`'s dial, announce `entries`, then answer every block
/// request the way `serve` says, counting the requests in `asked`.
async fn bad_block_server(
    peer: synth_transport::memory::MemoryTransport,
    entries: Vec<FileEntry>,
    serve: BadServe,
    asked: Arc<std::sync::atomic::AtomicU64>,
) {
    let conn = tokio::time::timeout(Duration::from_secs(5), peer.accept())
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
            device_name: "bad".into(),
            shares: vec![SHARE],
        },
    )
    .await
    .unwrap();
    write_msg(
        &mut w,
        &Message::Index {
            share: SHARE,
            entries,
            full: true,
        },
    )
    .await
    .unwrap();
    // Keep the control stream open; read and drop whatever b sends on it.
    tokio::spawn(async move {
        let _w = w;
        while let Ok(Some(_)) = read_msg(&mut r).await {}
    });
    while let Ok((mut bw, mut br)) = conn.accept_bi().await {
        let asked = asked.clone();
        tokio::spawn(async move {
            if let Ok(Some(Message::BlockRequest { .. })) = read_msg(&mut br).await {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let reply = match serve {
                    BadServe::WrongData => BlockResponse::Data(vec![0xAB; 1024]),
                    BadServe::Unavailable => BlockResponse::Unavailable,
                };
                let _ = write_msg(&mut bw, &Message::BlockResponse(reply)).await;
                let _ = tokio::io::AsyncWriteExt::shutdown(&mut bw).await;
            }
        });
    }
}

// [S-CT-3] a peer that answers a block with the wrong data, or says it is unavailable, costs a
// retry: the block comes from the other peer that has the file, and the file is correct.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_block_answers_fall_back_to_another_peer() {
    for serve in [BadServe::WrongData, BadServe::Unavailable] {
        let h = Harness::new();
        h.net.set_link(dev(1), dev(2), false);
        let a = h.start(Spec::rw(1, &[2])).await;
        let data = big(4 * BLOCK_SIZE as usize, 7);
        write(&h.root(1), "pic.raw", &data);
        scan_all(&[&a]).await;
        let entries = a.entries(&SHARE).unwrap();
        // B learns of the file from the bad peer first, then from A as well.
        let asked = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let bad = h.net.endpoint(dev(5));
        let server = tokio::spawn(bad_block_server(bad, entries, serve, asked.clone()));
        let b = h.start(Spec::rw(2, &[1, 5])).await;
        wait_until("B asks the bad peer for a block", 10, || {
            asked.load(std::sync::atomic::Ordering::SeqCst) > 0
        })
        .await;
        h.net.set_link(dev(1), dev(2), true);
        wait_until("B has the file from A", 20, || {
            std::fs::read(h.root(2).join("pic.raw")).ok().as_deref() == Some(&data[..])
        })
        .await;
        assert_eq!(
            Stats::get(&b.stats().blocks_fetched),
            4,
            "{serve:?}: every block was fetched once, from A"
        );
        server.abort();
    }
}

// [S-CT-3] when no connected peer can serve a block, the download stops with an error and
// nothing is installed; it is retried later rather than finished with bad data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_no_peer_can_serve_stops_the_file() {
    let h = Harness::new();
    h.net.set_link(dev(1), dev(2), false);
    let a = h.start(Spec::rw(1, &[])).await;
    let data = big(2 * BLOCK_SIZE as usize, 9);
    write(&h.root(1), "lost.raw", &data);
    scan_all(&[&a]).await;
    let entries = a.entries(&SHARE).unwrap();
    let asked = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let bad = h.net.endpoint(dev(5));
    let server = tokio::spawn(bad_block_server(
        bad,
        entries,
        BadServe::Unavailable,
        asked.clone(),
    ));
    let b = h.start(Spec::rw(2, &[5])).await;
    // Two rounds of requests: the first fetch failed and the puller tried the file again.
    wait_until("B retries the file", 15, || {
        asked.load(std::sync::atomic::Ordering::SeqCst) > 2
    })
    .await;
    assert!(
        !h.root(2).join("lost.raw").exists(),
        "nothing was installed"
    );
    assert_eq!(Stats::get(&b.stats().blocks_fetched), 0);
    // The fetch stopped with an error rather than asking forever.
    wait_until(
        "B lists the file as blocked by an unavailable block",
        10,
        || {
            b.blocked(&SHARE)
                .unwrap()
                .iter()
                .any(|(p, err)| p == "lost.raw" && err.contains("unavailable"))
        },
    )
    .await;
    server.abort();
}

fn connected(node: &Node, n: u8) -> bool {
    node.connected_peers().iter().any(|(d, _)| *d == dev(n))
}

// [S-IX-5]: a peer whose dial hangs does not delay dials to the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hung_peer_does_not_delay_other_peers() {
    let h = Harness::new();
    // 1 dials 2 first and that dial never completes. 3 cannot dial 1, so only 1's own dial
    // can connect 1 and 3.
    h.net.set_dial(dev(1), dev(2), DialMode::Hang);
    h.net.set_dial(dev(3), dev(1), DialMode::Hang);
    let _c = h.start(Spec::rw(3, &[1])).await;
    let a = h.start(Spec::rw(1, &[2, 3])).await;
    let t0 = std::time::Instant::now();
    wait_until("1 connects to 3", 8, || connected(&a, 3)).await;
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "took {:?}; the hung dial to 2 times out only after 10 s",
        t0.elapsed()
    );
}

// [S-IX-5]: failing dials back off up to the cap, and any connection with the peer (here an
// inbound one) resets the wait to the dial interval.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_dials_back_off_and_a_connection_resets_the_wait() {
    let h = Harness::new();
    h.net.set_dial(dev(1), dev(2), DialMode::Refuse);
    h.net.set_dial(dev(2), dev(1), DialMode::Refuse);
    let cap = |c: &mut NodeConfig| c.dial_backoff_max = Duration::from_secs(2);
    let a = h.start_with(Spec::rw(1, &[2]), cap).await;
    let _b = h.start_with(Spec::rw(2, &[1]), cap).await;
    // Waits of 50, 100, 200 ... 1600 ms: about 7 dials in 3 s, against 60 at a fixed 50 ms.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let n = h.net.dial_attempts(dev(1), dev(2));
    assert!((4..=12).contains(&n), "{n} dials from 1 to 2 in 3 s");

    // 2 dials in. 1's own dials still fail, so only the inbound connection can reset 1's wait.
    h.net.set_dial(dev(2), dev(1), DialMode::Normal);
    wait_until("2 connects to 1", 6, || connected(&a, 2)).await;
    // Give 1's dial task time to finish its current wait (at most the 2 s cap).
    tokio::time::sleep(Duration::from_millis(2_500)).await;

    // Drop the connection. With the wait reset to 50 ms, 1 redials several times within a
    // second; without the reset it would wait the 2 s cap after its first failure.
    h.net.set_dial(dev(2), dev(1), DialMode::Refuse);
    let before = h.net.dial_attempts(dev(1), dev(2));
    h.net.set_link(dev(1), dev(2), false);
    h.net.set_link(dev(1), dev(2), true);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = h.net.dial_attempts(dev(1), dev(2)) - before;
    assert!(
        after >= 3,
        "only {after} dials in the second after the connection dropped"
    );
}

// [S-IX-6]: a redial request (what a resume from sleep triggers) skips the rest of the
// backoff and dials at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redial_now_skips_the_remaining_backoff() {
    let h = Harness::new();
    h.net.set_dial(dev(1), dev(2), DialMode::Refuse);
    // 2 cannot dial 1, so only 1's dial can connect them.
    h.net.set_dial(dev(2), dev(1), DialMode::Hang);
    let cap = |c: &mut NodeConfig| c.dial_backoff_max = Duration::from_secs(30);
    let a = h.start_with(Spec::rw(1, &[2]), cap).await;
    let _b = h.start_with(Spec::rw(2, &[1]), cap).await;
    // Dials at about 0, 0.05, 0.15, 0.35, 0.75, 1.55 and 3.15 s; the next one is due at 6.35 s.
    tokio::time::sleep(Duration::from_secs(4)).await;
    h.net.set_dial(dev(1), dev(2), DialMode::Normal);
    let t0 = std::time::Instant::now();
    a.redial_now();
    wait_until("1 connects to 2", 8, || connected(&a, 2)).await;
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "took {:?}; without the reset the next dial is about 2.3 s away",
        t0.elapsed()
    );
}

/// Raw-protocol peer `5`: accept node `b`'s dial and announce `entries`. Block requests are
/// answered `Unavailable` until `hang` is set; after that they are read and never answered,
/// with the stream left open, like a peer that is connected but stuck.
async fn hanging_block_server(
    peer: synth_transport::memory::MemoryTransport,
    entries: Vec<FileEntry>,
    hang: Arc<std::sync::atomic::AtomicBool>,
    asked: Arc<std::sync::atomic::AtomicU64>,
) {
    let conn = tokio::time::timeout(Duration::from_secs(5), peer.accept())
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
            device_name: "stuck".into(),
            shares: vec![SHARE],
        },
    )
    .await
    .unwrap();
    write_msg(
        &mut w,
        &Message::Index {
            share: SHARE,
            entries,
            full: true,
        },
    )
    .await
    .unwrap();
    tokio::spawn(async move {
        let _w = w;
        while let Ok(Some(_)) = read_msg(&mut r).await {}
    });
    while let Ok((mut bw, mut br)) = conn.accept_bi().await {
        let (hang, asked) = (hang.clone(), asked.clone());
        tokio::spawn(async move {
            if let Ok(Some(Message::BlockRequest { .. })) = read_msg(&mut br).await {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if hang.load(std::sync::atomic::Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
                let reply =
                    Message::BlockResponse(synth_core::protocol::BlockResponse::Unavailable);
                let _ = write_msg(&mut bw, &reply).await;
                let _ = tokio::io::AsyncWriteExt::shutdown(&mut bw).await;
            }
        });
    }
}

// [S-CT-2] a peer that stays connected but never answers block requests costs one block
// timeout (30 s, BLOCK_TIMEOUT in net.rs) for the file, not one per block that starts at it:
// after its first timeout the other peer serves the rest. This test takes about 30 s. Without
// that, half of the 48 blocks start at the stuck peer and wait 30 s in waves of the fetch
// window (8): at least 90 s. The bound allows one extra timeout, for a fetch with only the
// stuck peer as source that was in flight when it stopped answering.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hung_peer_costs_one_block_timeout_per_file() {
    let h = Harness::new();
    h.net.set_link(dev(1), dev(2), false);
    let a = h.start(Spec::rw(1, &[2])).await;
    let data = big(48 * BLOCK_SIZE as usize, 5);
    write(&h.root(1), "slow.raw", &data);
    scan_all(&[&a]).await;
    let entries = a.entries(&SHARE).unwrap();
    let hang = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let asked = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let server = tokio::spawn(hanging_block_server(
        h.net.endpoint(dev(5)),
        entries,
        hang.clone(),
        asked.clone(),
    ));
    // B learns of the file from the stuck peer first; its answers fail fast until A is
    // reachable, so the measured fetch is one that has both peers as sources.
    let b = h.start(Spec::rw(2, &[1, 5])).await;
    wait_until("B asks the stuck peer", 10, || {
        asked.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;
    // Stop answering between two of B's attempts, not during one.
    loop {
        let n = asked.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(30)).await;
        if asked.load(std::sync::atomic::Ordering::SeqCst) == n {
            break;
        }
    }
    hang.store(true, std::sync::atomic::Ordering::SeqCst);
    h.net.set_link(dev(1), dev(2), true);
    let t0 = std::time::Instant::now();
    wait_until("B has the file", 120, || {
        std::fs::read(h.root(2).join("slow.raw")).ok().as_deref() == Some(&data[..])
    })
    .await;
    let took = t0.elapsed();
    assert!(
        took < Duration::from_secs(75),
        "took {took:?}: the stuck peer cost a 30 s block timeout more than once"
    );
    assert_eq!(Stats::get(&b.stats().blocks_fetched), 48);
    server.abort();
}

// [S-IX-6]: a change of this device's network addresses skips the rest of the backoff and
// dials at once, like a resume from sleep.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_change_skips_the_remaining_backoff() {
    let h = Harness::new();
    h.net.set_dial(dev(1), dev(2), DialMode::Refuse);
    // 2 cannot dial 1, so only 1's dial can connect them.
    h.net.set_dial(dev(2), dev(1), DialMode::Hang);
    let cap = |c: &mut NodeConfig| c.dial_backoff_max = Duration::from_secs(30);
    let a = h.start_with(Spec::rw(1, &[2]), cap).await;
    let _b = h.start_with(Spec::rw(2, &[1]), cap).await;
    // Dials at about 0, 0.05, 0.15, 0.35, 0.75, 1.55 and 3.15 s; the next one is due at 6.35 s.
    tokio::time::sleep(Duration::from_secs(4)).await;
    h.net.set_dial(dev(1), dev(2), DialMode::Normal);
    let t0 = std::time::Instant::now();
    h.net.change_interfaces(dev(1));
    wait_until("1 connects to 2", 8, || connected(&a, 2)).await;
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "took {:?}; without the reset the next dial is about 2.3 s away",
        t0.elapsed()
    );
}

/// Raw-protocol peer: accept every dial, read the Hello, then drop the connection without
/// answering, like a peer that rejects the control handshake.
async fn handshake_rejecter(peer: synth_transport::memory::MemoryTransport) {
    while let Some(conn) = peer.accept().await {
        tokio::spawn(async move {
            if let Ok((_w, mut r)) = conn.accept_bi().await {
                let _ = read_msg(&mut r).await;
            }
            conn.close();
        });
    }
}

// [S-IX-5]: a connection the peer accepts and then drops before the control handshake counts
// as a failed dial, so the wait still doubles instead of resetting on every attempt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejected_handshake_still_backs_off() {
    let h = Harness::new();
    let rejecter = tokio::spawn(handshake_rejecter(h.net.endpoint(dev(5))));
    let _a = h.start(Spec::rw(1, &[5])).await;
    // Waits of 50, 100, 200, 400, 400 ... ms (cap 400 ms): about 9 dials in 3 s, against 40
    // or more if every accepted connection reset the wait to 50 ms.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let n = h.net.dial_attempts(dev(1), dev(5));
    assert!(
        (3..=14).contains(&n),
        "{n} dials from 1 to the rejecting peer in 3 s"
    );
    rejecter.abort();
}

// [S-IX-5]: after dials backed off to a long wait, a connection that then drops is redialed
// within the dial interval, not after the wait the failed dials had built up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_connection_is_redialed_at_once_after_a_backoff() {
    let h = Harness::new();
    h.net.set_dial(dev(1), dev(2), DialMode::Refuse);
    // 2 cannot dial 1, so only 1's dial can connect them.
    h.net.set_dial(dev(2), dev(1), DialMode::Hang);
    let cap = |c: &mut NodeConfig| c.dial_backoff_max = Duration::from_secs(30);
    let a = h.start_with(Spec::rw(1, &[2]), cap).await;
    let _b = h.start_with(Spec::rw(2, &[1]), cap).await;
    // Dials at about 0, 0.05, 0.15, 0.35, 0.75, 1.55 and 3.15 s; the next one is due at 6.35 s.
    tokio::time::sleep(Duration::from_secs(4)).await;
    h.net.set_dial(dev(1), dev(2), DialMode::Normal);
    wait_until("1 connects to 2", 8, || connected(&a, 2)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.net.set_link(dev(1), dev(2), false);
    wait_until("1 sees the connection drop", 5, || !connected(&a, 2)).await;
    h.net.set_link(dev(1), dev(2), true);
    let t0 = std::time::Instant::now();
    wait_until("1 reconnects to 2", 10, || connected(&a, 2)).await;
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "took {:?} to redial a dropped connection",
        t0.elapsed()
    );
}

// [S-IX-6]: after a network change the dial delay restarts at the dial interval, so a peer
// that is still unreachable is retried several times at once rather than once per long wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_network_change_resets_the_dial_delay() {
    let h = Harness::new();
    h.net.set_dial(dev(1), dev(2), DialMode::Refuse);
    h.net.set_dial(dev(2), dev(1), DialMode::Hang);
    let cap = |c: &mut NodeConfig| c.dial_backoff_max = Duration::from_secs(30);
    let _a = h.start_with(Spec::rw(1, &[2]), cap).await;
    let _b = h.start_with(Spec::rw(2, &[1]), cap).await;
    // The last dial was at about 3.15 s and the next is due at 6.35 s.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let before = h.net.dial_attempts(dev(1), dev(2));
    h.net.change_interfaces(dev(1));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = h.net.dial_attempts(dev(1), dev(2)) - before;
    assert!(
        after >= 3,
        "only {after} dials in the second after the change"
    );
}

/// [af-r0d9z] AC-1, AC-2: a configured peer's link state before it can be reached, while it
/// is connected, and after it goes away.
#[tokio::test]
async fn peer_states_report_failed_dials_the_connection_and_its_end() {
    let h = Harness::new();
    let a = h.start(Spec::rw(1, &[2])).await;
    // Node 2 has no endpoint yet, so every dial to it fails.
    wait_until("A records failed dials", 10, || {
        a.peer_states()[0].failed_dials >= 2
    })
    .await;
    let s = a.peer_states().remove(0);
    assert_eq!(s.id, dev(2));
    assert_eq!(s.connected, None);
    assert_eq!(s.disconnected_at, None, "never connected");
    let (when, why) = s.last_error.expect("the last dial error");
    assert!(why.contains("no such peer"), "{why}");
    assert!(when <= std::time::SystemTime::now());

    let b = h.start(Spec::rw(2, &[1])).await;
    wait_until("A reports B connected", 10, || {
        a.peer_states()[0].connected.is_some()
    })
    .await;
    let s = a.peer_states().remove(0);
    assert_eq!(s.failed_dials, 0, "a completed handshake ends the streak");
    assert_eq!(s.disconnected_at, None);
    assert!(s.last_error.is_some(), "the last error stays for reference");

    b.shutdown().await;
    wait_until("A reports B gone", 10, || {
        a.peer_states()[0].connected.is_none()
    })
    .await;
    assert!(a.peer_states()[0].disconnected_at.is_some());
}

/// [af-ke1vf] A connection that ends before its control handshake was never up, so its end is
/// not reported as a disconnect.
#[tokio::test]
async fn a_connection_dropped_before_its_handshake_is_not_a_disconnect() {
    let h = Harness::new();
    let fake = h.net.endpoint(dev(2));
    let a = h.start(Spec::rw(1, &[2])).await;
    // A dials device 2. The fake peer reads A's Hello and hangs up without answering.
    let conn = tokio::time::timeout(Duration::from_secs(5), fake.accept())
        .await
        .unwrap()
        .unwrap();
    let (_w, mut r) = conn.accept_bi().await.unwrap();
    assert!(matches!(
        read_msg(&mut r).await.unwrap(),
        Some(Message::Hello { .. })
    ));
    assert_eq!(a.connected_peers().len(), 1, "A holds the connection");
    conn.close();
    fake.close().await;
    // Device 2 is gone: A's later dials fail, and no connection is left.
    wait_until("A's connection ended and a dial failed", 15, || {
        a.connected_peers().is_empty() && a.peer_states()[0].failed_dials >= 1
    })
    .await;
    let s = a.peer_states().remove(0);
    assert_eq!(s.connected, None);
    assert_eq!(
        s.disconnected_at, None,
        "a connection that never completed its handshake did not disconnect"
    );
}
