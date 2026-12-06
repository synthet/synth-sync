//! Filesystem side: walking, hashing, safe path resolution and atomic installation.
//! Rule tags refer to `specs/sync-semantics.md`.
use anyhow::{Context, Result, anyhow, bail};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use synth_core::path::RESERVED_DIR;
use synth_core::{BLOCK_SIZE, EntryKind, FileEntry, IgnoreSet, RelPath};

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
    /// Set when the walk could not observe this path (or, for a directory, its contents):
    /// whatever the index holds at or below it must be treated as unknown, never as deleted.
    pub uncertain: Option<RelPath>,
}

/// Is `root` an attached share? It must be a directory holding the reserved `.synth` marker
/// directory. A missing root (unplugged drive, unmounted volume, moved folder) or an empty
/// folder in its place must never be scanned, because every indexed file would look deleted.
pub fn check_share_root(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root) {
        Ok(md) if md.file_type().is_dir() => {}
        Ok(_) => bail!("share root {} is not a directory", root.display()),
        Err(e) => bail!("share root {} is not available: {e}", root.display()),
    }
    match fs::symlink_metadata(root.join(RESERVED_DIR)) {
        Ok(md) if md.file_type().is_dir() => Ok(()),
        _ => bail!(
            "share root {} has no {RESERVED_DIR} marker; is the right folder or drive attached?",
            root.display()
        ),
    }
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

/// Walk a share root. Never follows symlinks, never enters `.synth` ([S-CT-6], [S-PA-5]) and
/// never enters or reports ignored paths ([S-IG-3]).
pub fn walk(root: &Path, ignore: &IgnoreSet) -> Result<(Vec<DiskItem>, Vec<Skipped>)> {
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let it = walkdir::WalkDir::new(root)
        .follow_links(false)
        .min_depth(1)
        .into_iter();
    let it = it.filter_entry(|e| {
        if e.depth() == 1 && e.file_name() == RESERVED_DIR {
            return false;
        }
        // Paths that are not valid RelPaths are reported by the loop below.
        match e.path().strip_prefix(root).map(RelPath::from_fs_relative) {
            Ok(Ok(rel)) => !ignore.is_ignored(&rel),
            _ => true,
        }
    });
    for ent in it {
        let ent = match ent {
            Ok(e) => e,
            Err(err) => {
                let path = err.path().map(Path::to_path_buf).unwrap_or_default();
                let rel = path.strip_prefix(root).ok().map(Path::to_path_buf);
                match rel {
                    // The root itself could not be read: there is no partial answer.
                    None => bail!("cannot read share root {}: {err}", root.display()),
                    Some(r) if r.as_os_str().is_empty() => {
                        bail!("cannot read share root {}: {err}", root.display())
                    }
                    Some(r) => skipped.push(Skipped {
                        uncertain: RelPath::from_fs_relative(&r).ok(),
                        path,
                        reason: err.to_string(),
                    }),
                }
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
                    uncertain: None,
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
                    uncertain: Some(rel),
                });
                continue;
            }
        };
        match item_from(rel, &md) {
            Some(i) => items.push(i),
            None => skipped.push(Skipped {
                path: ent.path().to_path_buf(),
                reason: "not a regular file or directory".into(),
                uncertain: None,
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

/// The on-disk name that has the same collision key as some component of `p` but a
/// different spelling, checking every ancestor as well as the final name ([S-PA-3]).
/// A remote `photos/new.jpg` collides with a local `Photos/` directory just as a remote
/// `photo.jpg` collides with a local `Photo.jpg`. Stops at the first component that does not
/// exist on disk in any spelling, since nothing below it can collide.
pub fn disk_collision(root: &Path, p: &RelPath) -> Result<Option<String>> {
    let comps: Vec<&str> = p.components().collect();
    let mut dir = root.to_path_buf();
    for (i, want) in comps.iter().enumerate() {
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let key = want.to_lowercase();
        let mut exact = false;
        let mut other = None;
        for ent in rd {
            let ent = ent?;
            let name = ent.file_name();
            let Some(name) = name.to_str() else { continue };
            let nfc = RelPath::parse(name)
                .map(|r| r.as_str().to_string())
                .unwrap_or_default();
            if nfc == *want {
                exact = true;
            } else if nfc.to_lowercase() == key {
                other = Some(name.to_string());
            }
        }
        if !exact {
            return Ok(other);
        }
        dir.push(want);
        if i + 1 < comps.len() {
            match fs::symlink_metadata(&dir) {
                Ok(md) if md.file_type().is_dir() => {}
                Ok(_) => bail!("ancestor {} of {p} is not a directory", dir.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(None)
}

/// How [`preserve_version`] keeps the old content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preserve {
    /// The file is about to be deleted: move it into the versions area.
    Move,
    /// The file is about to be replaced by an atomic rename: keep a hard link (or a copy where
    /// links are unsupported), so the target path holds the old file until the rename.
    Link,
}

/// Keep the current content of `p` in `.synth/versions/` ([S-TB-5]). Returns the version path,
/// or `None` if there is no regular file at `p`. The version is named
/// `<dirs>/<stem>~<YYYYMMDD-HHMMSS>[-n]<.ext>` (UTC); an existing name is never overwritten.
pub fn preserve_version(
    root: &Path,
    p: &RelPath,
    now_secs: u64,
    how: Preserve,
) -> Result<Option<PathBuf>> {
    let src = safe_target(root, p)?;
    match fs::symlink_metadata(&src) {
        Ok(md) if md.file_type().is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let ts = synth_core::conflict::format_utc(now_secs as i64 * 1_000_000_000);
    let mut dir = root.join(RESERVED_DIR).join(VERSIONS_DIR);
    if let Some(parent) = p.parent() {
        for c in parent.components() {
            dir.push(c);
        }
    }
    fs::create_dir_all(&dir)?;
    let name = p.file_name();
    let mut dst = dir.join(version_file_name(name, &ts));
    let mut n = 1;
    while fs::symlink_metadata(&dst).is_ok() {
        dst = dir.join(version_file_name(name, &format!("{ts}-{n}")));
        n += 1;
    }
    match how {
        Preserve::Move => {
            fs::rename(&src, &dst).with_context(|| format!("move {} to versions", src.display()))?
        }
        Preserve::Link => {
            if fs::hard_link(&src, &dst).is_err() {
                fs::copy(&src, &dst)
                    .with_context(|| format!("copy {} to versions", src.display()))?;
            }
        }
    }
    Ok(Some(dst))
}

const VERSIONS_DIR: &str = "versions";

fn version_file_name(name: &str, ts: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{}~{ts}{}", &name[..i], &name[i..]),
        _ => format!("{name}~{ts}"),
    }
}

/// The timestamp a version file name carries, in Unix seconds.
fn version_time(name: &str) -> Option<i64> {
    let i = name.rfind('~')?;
    synth_core::conflict::parse_utc(name.get(i + 1..i + 16)?)
}

/// Delete versions whose timestamp is older than `cutoff_secs` (Unix seconds) and prune empty
/// directories ([S-TB-5]). Files whose names carry no version timestamp are left alone.
pub fn sweep_versions(root: &Path, cutoff_secs: u64) -> Result<usize> {
    let base = root.join(RESERVED_DIR).join(VERSIONS_DIR);
    if !base.is_dir() {
        return Ok(0);
    }
    let mut removed = 0;
    for ent in walkdir::WalkDir::new(&base)
        .follow_links(false)
        .contents_first(true)
        .min_depth(1)
    {
        let Ok(ent) = ent else { continue };
        let ft = ent.file_type();
        if ft.is_file() {
            let old = ent
                .file_name()
                .to_str()
                .and_then(version_time)
                .is_some_and(|t| t < cutoff_secs as i64);
            if old {
                fs::remove_file(ent.path())?;
                removed += 1;
            }
        } else if ft.is_dir() {
            let _ = fs::remove_dir(ent.path()); // succeeds only when empty
        }
    }
    Ok(removed)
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
    set_file_mtime(staged, mtime_ns)?;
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
    set_file_mtime(&t, mtime_ns)?;
    Ok(())
}

/// Set a file's modification time (nanoseconds since the Unix epoch), leaving its access time
/// as it is. The file is opened only to write its attributes, so a read-only file works too.
fn set_file_mtime(path: &Path, mtime_ns: i64) -> std::io::Result<()> {
    let modified = if mtime_ns >= 0 {
        UNIX_EPOCH + std::time::Duration::from_nanos(mtime_ns as u64)
    } else {
        UNIX_EPOCH - std::time::Duration::from_nanos(mtime_ns.unsigned_abs())
    };
    open_for_times(path)?.set_times(fs::FileTimes::new().set_modified(modified))
}

#[cfg(windows)]
fn open_for_times(path: &Path) -> std::io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // Attribute access only: SetFileTime needs no more, and it is granted on read-only files.
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    // Required to open a directory handle; harmless for files.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// futimens checks ownership, not the descriptor's mode, so a read-only open is enough.
#[cfg(not(windows))]
fn open_for_times(path: &Path) -> std::io::Result<fs::File> {
    fs::File::open(path)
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

    /// A link to a directory that the walker and resolver must never follow. Unix: a symlink.
    /// Windows: a directory junction, which needs no privileges (unlike symlinks) and is what
    /// a user or another program is most likely to have created inside a share.
    fn dir_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(out.status.success(), "mklink /J failed: {out:?}");
        }
    }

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
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), b"s").unwrap();
        dir_link(outside.path(), &r.join("link"));
        let (items, skipped) = walk(r, &IgnoreSet::default()).unwrap();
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
        dir_link(outside.path(), &d.path().join("evil"));
        assert!(safe_target(d.path(), &rp("evil/x")).is_err());
        assert!(install_file(d.path(), &rp("evil/x"), &d.path().join("nope"), 0).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(safe_target(d.path(), &rp("fine/x")).is_ok());
    }

    #[test]
    fn set_mtime_keeps_sub_second_precision() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("f.txt"), b"x").unwrap();
        // A multiple of 100 ns, the finest step NTFS stores.
        let t = 1_700_000_000_987_654_300;
        set_mtime(d.path(), &rp("f.txt"), t).unwrap();
        assert_eq!(stat(d.path(), &rp("f.txt")).unwrap().unwrap().mtime_ns, t);
    }

    /// A synced file can be read-only on disk; setting its time must not need write access to it.
    #[test]
    fn set_mtime_works_on_a_read_only_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("ro.txt");
        fs::write(&p, b"x").unwrap();
        let mut perm = fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&p, perm.clone()).unwrap();
        let t = 1_650_000_000_000_000_000;
        let res = set_mtime(d.path(), &rp("ro.txt"), t);
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        fs::set_permissions(&p, perm).unwrap();
        res.unwrap();
        assert_eq!(stat(d.path(), &rp("ro.txt")).unwrap().unwrap().mtime_ns, t);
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

    // [S-PA-3] an ancestor spelled differently on disk is a collision as well.
    #[test]
    fn detects_case_collision_in_ancestor() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("Photos/2026")).unwrap();
        assert_eq!(
            disk_collision(d.path(), &rp("photos/new.jpg"))
                .unwrap()
                .as_deref(),
            Some("Photos")
        );
        assert_eq!(
            disk_collision(d.path(), &rp("Photos/2026/new.jpg")).unwrap(),
            None
        );
        assert_eq!(
            disk_collision(d.path(), &rp("Photos/2026x/new.jpg")).unwrap(),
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

    // [S-TB-5]
    #[test]
    fn preserve_version_names_and_link_survives_replace() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join(".synth")).unwrap();
        fs::create_dir_all(r.join("docs")).unwrap();
        fs::write(r.join("docs/report.txt"), b"old").unwrap();
        let now = 1_795_873_507; // 2026-11-28T13:45:07Z
        let v = preserve_version(r, &rp("docs/report.txt"), now, Preserve::Link)
            .unwrap()
            .unwrap();
        assert_eq!(v, r.join(".synth/versions/docs/report~20261128-134507.txt"));
        // The replace that follows a Link must not change the kept version.
        let staged = part_path(r, &[9; 32]).unwrap();
        fs::write(&staged, b"new").unwrap();
        install_file(r, &rp("docs/report.txt"), &staged, 0).unwrap();
        assert_eq!(fs::read(r.join("docs/report.txt")).unwrap(), b"new");
        assert_eq!(fs::read(&v).unwrap(), b"old");
        // Same second again: a distinct name, never an overwrite.
        let v2 = preserve_version(r, &rp("docs/report.txt"), now, Preserve::Move)
            .unwrap()
            .unwrap();
        assert_ne!(v2, v);
        assert_eq!(fs::read(&v2).unwrap(), b"new");
        assert!(!r.join("docs/report.txt").exists());
        assert!(
            preserve_version(r, &rp("docs/absent"), now, Preserve::Move)
                .unwrap()
                .is_none()
        );
    }

    // [S-TB-5]
    #[test]
    fn sweep_respects_retention() {
        let d = tempfile::tempdir().unwrap();
        let v = d.path().join(".synth/versions/a");
        fs::create_dir_all(&v).unwrap();
        fs::write(v.join("old~20200101-000000.txt"), b"o").unwrap();
        fs::write(v.join("new~20261128-134507.txt"), b"n").unwrap();
        fs::write(v.join("Makefile~20200101-000000"), b"o").unwrap();
        fs::write(v.join("unrelated.txt"), b"u").unwrap();
        fs::create_dir_all(d.path().join(".synth/versions/empty/old")).unwrap();
        fs::write(
            d.path().join(".synth/versions/empty/old/x~20200101-000000"),
            b"o",
        )
        .unwrap();
        let cutoff = 1_795_000_000; // 2026-11-18
        assert_eq!(sweep_versions(d.path(), cutoff).unwrap(), 3);
        let mut left: Vec<_> = fs::read_dir(&v)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, vec!["new~20261128-134507.txt", "unrelated.txt"]);
        assert!(!d.path().join(".synth/versions/empty").exists());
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
