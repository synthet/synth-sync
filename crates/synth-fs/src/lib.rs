//! Filesystem side: walking, hashing, safe path resolution and atomic installation.
//! Rule tags refer to `specs/sync-semantics.md`.
use anyhow::{Context, Result, anyhow, bail};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use synth_core::path::RESERVED_DIR;
use synth_core::{BLOCK_SIZE, EntryKind, FileEntry, RelPath};

/// What a walk observed for one path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskItem {
    pub path: RelPath,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ns: i64,
}

#[derive(Clone, Debug)]
pub struct Skipped {
    pub path: PathBuf,
    pub reason: String,
}

pub fn mtime_ns(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn item_from(path: RelPath, md: &fs::Metadata) -> Option<DiskItem> {
    let ft = md.file_type();
    let kind = if ft.is_file() {
        EntryKind::File
    } else if ft.is_dir() {
        EntryKind::Dir
    } else {
        return None; // symlinks ([S-PA-5]), sockets, devices
    };
    Some(DiskItem {
        path,
        kind,
        size: if ft.is_file() { md.len() } else { 0 },
        mtime_ns: mtime_ns(md),
    })
}

/// Walk a share root. Never follows symlinks and never enters `.synth` ([S-CT-6], [S-PA-5]).
pub fn walk(root: &Path) -> Result<(Vec<DiskItem>, Vec<Skipped>)> {
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .into_iter();
    let it = it.filter_entry(|e| !(e.depth() == 1 && e.file_name() == RESERVED_DIR));
    for ent in it {
        let ent = match ent {
            Ok(e) => e,
            Err(err) => {
                skipped.push(Skipped {
                    path: err.path().map(Path::to_path_buf).unwrap_or_default(),
                    reason: err.to_string(),
                });
                continue;
            }
        };
        let rel = ent
            .path()
            .strip_prefix(root)
            .expect("walkdir yields children of root");
        let rel = match RelPath::from_fs_relative(rel) {
            Ok(r) => r,
            Err(e) => {
                skipped.push(Skipped {
                    path: ent.path().to_path_buf(),
                    reason: e.to_string(),
                });
                continue;
            }
        };
        let md = match fs::symlink_metadata(ent.path()) {
            Ok(m) => m,
            Err(e) => {
                skipped.push(Skipped {
                    path: ent.path().to_path_buf(),
                    reason: e.to_string(),
                });
                continue;
            }
        };
        match item_from(rel, &md) {
            Some(i) => items.push(i),
            None => skipped.push(Skipped {
                path: ent.path().to_path_buf(),
                reason: "not a regular file or directory".into(),
            }),
        }
    }
    Ok((items, skipped))
}

/// Stat one path without following a final symlink. `Ok(None)` if absent (or not syncable).
pub fn stat(root: &Path, p: &RelPath) -> Result<Option<DiskItem>> {
    let fsp = safe_target(root, p)?;
    match fs::symlink_metadata(&fsp) {
        Ok(md) => Ok(item_from(p.clone(), &md)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Whole-file BLAKE3 plus per-block BLAKE3 ([S-CT-1]).
pub fn hash_file(path: &Path) -> Result<(u64, [u8; 32], Vec<[u8; 32]>)> {
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut whole = blake3::Hasher::new();
    let mut blocks = Vec::new();
    let mut buf = vec![0u8; BLOCK_SIZE as usize];
    let mut total = 0u64;
    loop {
        let n = read_full(&mut f, &mut buf)?;
        if n == 0 {
            break;
        }
        whole.update(&buf[..n]);
        blocks.push(*blake3::hash(&buf[..n]).as_bytes());
        total += n as u64;
        if n < buf.len() {
            break;
        }
    }
    Ok((total, *whole.finalize().as_bytes(), blocks))
}

fn read_full(f: &mut File, buf: &mut [u8]) -> Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let r = f.read(&mut buf[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    Ok(n)
}

/// Resolve `p` under `root`, refusing any existing ancestor that is not a real directory
/// ([S-PA-2]). Residual check-then-use race documented in the spec.
pub fn safe_target(root: &Path, p: &RelPath) -> Result<PathBuf> {
    let target = p
        .to_fs_path(root)
        .map_err(|e| anyhow!("unrepresentable path {p}: {e}"))?;
    let mut cur = root.to_path_buf();
    let comps: Vec<&str> = p.components().collect();
    for c in &comps[..comps.len() - 1] {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(md) if md.file_type().is_dir() => {}
            Ok(_) => bail!("ancestor {} of {p} is not a directory", cur.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    if let Ok(md) = fs::symlink_metadata(&target)
        && md.file_type().is_symlink()
    {
        bail!("refusing to touch symlink {}", target.display());
    }
    Ok(target)
}

/// Does the disk currently match `entry` (by kind/size/mtime/existence)? ([S-SM-1])
pub fn disk_matches(root: &Path, p: &RelPath, entry: Option<&FileEntry>) -> Result<bool> {
    let item = stat(root, p)?;
    Ok(match (item, entry) {
        (None, None) => true,
        (None, Some(e)) => e.deleted,
        (Some(_), None) => false,
        (Some(i), Some(e)) => {
            !e.deleted
                && i.kind == e.kind
                && (i.kind == EntryKind::Dir || (i.size == e.size && i.mtime_ns == e.mtime_ns))
        }
    })
}

/// A differently-spelled sibling with the same collision key on disk ([S-PA-3]).
pub fn disk_collision(root: &Path, p: &RelPath) -> Result<Option<String>> {
    let parent = match p.parent() {
        Some(pp) => safe_target(root, &pp)?,
        None => root.to_path_buf(),
    };
    let rd = match fs::read_dir(&parent) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let want = p.file_name();
    let key = want.to_lowercase();
    for ent in rd {
        let ent = ent?;
        let name = ent.file_name();
        let Some(name) = name.to_str() else { continue };
        let nfc = RelPath::parse(name)
            .map(|r| r.as_str().to_string())
            .unwrap_or_default();
        if nfc != want && nfc.to_lowercase() == key {
            return Ok(Some(name.to_string()));
        }
    }
    Ok(None)
}

/// Staging area for downloads ([S-CT-5]).
pub fn part_path(root: &Path, hash: &[u8; 32]) -> Result<PathBuf> {
    let dir = root.join(RESERVED_DIR).join("tmp");
    fs::create_dir_all(&dir)?;
    Ok(dir.join(format!("{}.part", hex::encode(hash))))
}

fn sync_dir(dir: &Path) {
    // Best effort: directory fsync is unsupported on some platforms.
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Create the parent directories of `p` safely.
pub fn ensure_parents(root: &Path, p: &RelPath) -> Result<()> {
    if let Some(parent) = p.parent() {
        let mut acc: Option<RelPath> = None;
        for c in parent.components() {
            let next = match &acc {
                Some(a) => RelPath::parse(&format!("{a}/{c}"))?,
                None => RelPath::parse(c)?,
            };
            let fsp = safe_target(root, &next)?;
            match fs::symlink_metadata(&fsp) {
                Ok(md) if md.is_dir() => {}
                Ok(_) => bail!("{} exists and is not a directory", fsp.display()),
                Err(_) => {
                    fs::create_dir(&fsp).or_else(|e| if fsp.is_dir() { Ok(()) } else { Err(e) })?
                }
            }
            acc = Some(next);
        }
    }
    Ok(())
}

/// Atomically install a verified staged file at `p` ([S-CT-5]).
pub fn install_file(root: &Path, p: &RelPath, staged: &Path, mtime_ns: i64) -> Result<()> {
    ensure_parents(root, p)?;
    let target = safe_target(root, p)?;
    {
        let f = fs::OpenOptions::new().write(true).open(staged)?;
        f.sync_all()?;
    }
    let ft = filetime::FileTime::from_unix_time(
        mtime_ns.div_euclid(1_000_000_000),
        mtime_ns.rem_euclid(1_000_000_000) as u32,
    );
    filetime::set_file_mtime(staged, ft)?;
    if let Ok(md) = fs::symlink_metadata(&target)
        && md.is_dir()
    {
        bail!("{} is a directory", target.display());
    }
    fs::rename(staged, &target).with_context(|| format!("rename onto {}", target.display()))?;
    if let Some(parent) = target.parent() {
        sync_dir(parent);
    }
    Ok(())
}

pub fn set_mtime(root: &Path, p: &RelPath, mtime_ns: i64) -> Result<()> {
    let t = safe_target(root, p)?;
    let ft = filetime::FileTime::from_unix_time(
        mtime_ns.div_euclid(1_000_000_000),
        mtime_ns.rem_euclid(1_000_000_000) as u32,
    );
    filetime::set_file_mtime(t, ft)?;
    Ok(())
}

pub fn create_dir(root: &Path, p: &RelPath) -> Result<()> {
    ensure_parents(root, p)?;
    let t = safe_target(root, p)?;
    match fs::symlink_metadata(&t) {
        Ok(md) if md.is_dir() => Ok(()),
        Ok(_) => bail!("{} exists and is not a directory", t.display()),
        Err(_) => Ok(fs::create_dir(&t)?),
    }
}

pub fn remove_file(root: &Path, p: &RelPath) -> Result<()> {
    let t = safe_target(root, p)?;
    match fs::remove_file(&t) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Remove a directory only if empty ([S-TB-2]). Returns false if it still has children.
pub fn remove_dir_if_empty(root: &Path, p: &RelPath) -> Result<bool> {
    let t = safe_target(root, p)?;
    match fs::read_dir(&t) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
        Ok(mut rd) => {
            if rd.next().is_some() {
                return Ok(false);
            }
        }
    }
    fs::remove_dir(&t)?;
    Ok(true)
}

/// Rename a local file aside (conflict copy, [S-RC-4]).
pub fn rename_within(root: &Path, from: &RelPath, to: &RelPath) -> Result<()> {
    let f = safe_target(root, from)?;
    ensure_parents(root, to)?;
    let t = safe_target(root, to)?;
    if t.exists() {
        // Same deterministic conflict name already exists: keep the existing copy.
        fs::remove_file(&f)?;
        return Ok(());
    }
    fs::rename(&f, &t)?;
    Ok(())
}

/// Write `data` at block `index` of a staged file.
pub fn write_block(staged: &Path, index: u32, data: &[u8]) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(staged)?;
    f.seek(SeekFrom::Start(index as u64 * BLOCK_SIZE))?;
    f.write_all(data)?;
    Ok(())
}

/// Read block `index` of a file (used both to serve peers and to reuse local blocks).
pub fn read_block(path: &Path, index: u32) -> Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(index as u64 * BLOCK_SIZE))?;
    let mut buf = vec![0u8; BLOCK_SIZE as usize];
    let n = read_full(&mut f, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Indices of blocks in `path` whose content already matches `want` ([S-CT-4]).
pub fn verified_blocks(path: &Path, want: &[[u8; 32]]) -> Vec<bool> {
    want.iter()
        .enumerate()
        .map(|(i, h)| {
            read_block(path, i as u32)
                .map(|b| blake3::hash(&b).as_bytes() == h)
                .unwrap_or(false)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn rp(s: &str) -> RelPath {
        RelPath::parse(s).unwrap()
    }

    #[test]
    fn hash_blocks() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("f");
        let data: Vec<u8> = (0..(BLOCK_SIZE as usize * 2 + 10))
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&p, &data).unwrap();
        let (size, h, blocks) = hash_file(&p).unwrap();
        assert_eq!(size, data.len() as u64);
        assert_eq!(&h, blake3::hash(&data).as_bytes());
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            &blocks[2],
            blake3::hash(&data[BLOCK_SIZE as usize * 2..]).as_bytes()
        );
        let empty = d.path().join("e");
        fs::write(&empty, b"").unwrap();
        assert_eq!(hash_file(&empty).unwrap().2.len(), 0);
    }

    // [S-CT-6] [S-PA-5]
    #[test]
    fn walk_skips_reserved_and_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join(".synth/tmp")).unwrap();
        fs::write(r.join(".synth/tmp/x.part"), b"x").unwrap();
        fs::create_dir(r.join("sub")).unwrap();
        fs::write(r.join("sub/a"), b"a").unwrap();
        symlink("/etc", r.join("link")).unwrap();
        let (items, skipped) = walk(r).unwrap();
        let names: Vec<_> = items.iter().map(|i| i.path.to_string()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.contains(&"sub".to_string()) && names.contains(&"sub/a".to_string()));
        assert_eq!(skipped.len(), 1);
    }

    // [S-PA-2]
    #[test]
    fn safe_target_refuses_symlinked_ancestor() {
        let d = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), d.path().join("evil")).unwrap();
        assert!(safe_target(d.path(), &rp("evil/x")).is_err());
        assert!(install_file(d.path(), &rp("evil/x"), &d.path().join("nope"), 0).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(safe_target(d.path(), &rp("fine/x")).is_ok());
    }

    // [S-CT-5]
    #[test]
    fn install_is_atomic_and_sets_mtime() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let staged = part_path(r, &[3; 32]).unwrap();
        fs::write(&staged, b"new").unwrap();
        install_file(r, &rp("a/b/c.txt"), &staged, 1_600_000_000_123_000_000).unwrap();
        assert_eq!(fs::read(r.join("a/b/c.txt")).unwrap(), b"new");
        assert!(!staged.exists());
        let it = stat(r, &rp("a/b/c.txt")).unwrap().unwrap();
        assert_eq!(it.mtime_ns, 1_600_000_000_123_000_000);
    }

    // [S-PA-3]
    #[test]
    fn detects_case_collision_on_disk() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("Photos")).unwrap();
        fs::write(d.path().join("Photos/IMG_001.NEF"), b"x").unwrap();
        assert_eq!(
            disk_collision(d.path(), &rp("Photos/img_001.nef"))
                .unwrap()
                .as_deref(),
            Some("IMG_001.NEF")
        );
        assert_eq!(
            disk_collision(d.path(), &rp("Photos/IMG_001.NEF")).unwrap(),
            None
        );
    }

    #[test]
    fn blocks_roundtrip_and_verify() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        let data: Vec<u8> = (0..(BLOCK_SIZE as usize + 5))
            .map(|i| (i % 7) as u8)
            .collect();
        fs::write(&src, &data).unwrap();
        let (_, _, blocks) = hash_file(&src).unwrap();
        let dst = d.path().join("dst");
        write_block(&dst, 1, &read_block(&src, 1).unwrap()).unwrap();
        assert_eq!(verified_blocks(&dst, &blocks), vec![false, true]);
        write_block(&dst, 0, &read_block(&src, 0).unwrap()).unwrap();
        assert_eq!(verified_blocks(&dst, &blocks), vec![true, true]);
        assert_eq!(fs::read(&dst).unwrap(), data);
    }

    #[test]
    fn remove_dir_only_if_empty() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("x")).unwrap();
        fs::write(d.path().join("x/f"), b"").unwrap();
        assert!(!remove_dir_if_empty(d.path(), &rp("x")).unwrap());
        fs::remove_file(d.path().join("x/f")).unwrap();
        assert!(remove_dir_if_empty(d.path(), &rp("x")).unwrap());
    }
}
