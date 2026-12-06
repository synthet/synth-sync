//! A log file that starts over once it grows past a size limit, while the process keeps running.
//!
//! The tray app runs unattended for weeks. Rotating only at startup let its log grow without
//! limit, so the size is checked before every write instead.
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Appends to `path`. When a write would take the file past `max` bytes, it renames the file to
/// `<path>.1` (replacing an older `.1`) and continues in a new, empty file.
pub struct RotatingFile {
    path: PathBuf,
    max: u64,
    /// `None` only inside `rotate`, between closing the file and reopening it.
    file: Option<File>,
    len: u64,
}

impl RotatingFile {
    pub fn open(path: impl Into<PathBuf>, max: u64) -> io::Result<Self> {
        let path = path.into();
        let file = append(&path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            path,
            max,
            file: Some(file),
            len,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where the previous log goes: `<path>.1`.
    pub fn old_path(&self) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(".1");
        s.into()
    }

    fn rotate(&mut self) -> io::Result<()> {
        // Close before renaming: Windows may refuse to rename a file that is still open.
        self.file = None;
        let renamed = std::fs::rename(&self.path, self.old_path());
        // Reopen `path` whether or not the rename worked, so logging carries on.
        let file = append(&self.path)?;
        self.len = file.metadata()?.len();
        self.file = Some(file);
        renamed
    }
}

fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

impl Write for RotatingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.len > 0 && self.len + buf.len() as u64 > self.max {
            // A failed rename (another program holds the file without delete sharing) keeps
            // appending to the current file and tries again on the next write.
            let _ = self.rotate();
        }
        let file = match &mut self.file {
            Some(f) => f,
            None => self.file.insert(append(&self.path)?),
        };
        let n = file.write(buf)?;
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap_or_default()
    }

    #[test]
    fn rotates_while_running_and_keeps_one_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synth-sync.log");
        let mut f = RotatingFile::open(&path, 100).unwrap();
        let line = |c: char| format!("{}\n", c.to_string().repeat(59));
        f.write_all(line('a').as_bytes()).unwrap();
        f.write_all(line('b').as_bytes()).unwrap(); // 120 > 100: rotates first
        assert_eq!(read(&f.old_path()), line('a'));
        assert_eq!(read(&path), line('b'));
        f.write_all(line('c').as_bytes()).unwrap(); // rotates again, replacing the old file
        assert_eq!(read(&f.old_path()), line('b'));
        assert_eq!(read(&path), line('c'));
        let logs = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(logs, 2, "only the log and one old file");
    }

    #[test]
    fn existing_file_counts_towards_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synth-sync.log");
        std::fs::write(&path, "x".repeat(90)).unwrap();
        let mut f = RotatingFile::open(&path, 100).unwrap();
        f.write_all(b"0123456789").unwrap(); // exactly 100: stays
        assert_eq!(read(&path).len(), 100);
        assert!(!f.old_path().exists());
        f.write_all(b"z").unwrap(); // 101: rotates
        assert_eq!(read(&f.old_path()).len(), 100);
        assert_eq!(read(&path), "z");
    }

    #[test]
    fn a_write_larger_than_the_limit_still_lands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synth-sync.log");
        let mut f = RotatingFile::open(&path, 10).unwrap();
        f.write_all(&[b'q'; 25]).unwrap(); // empty file: written as is, no rotation
        assert_eq!(read(&path).len(), 25);
        assert!(!f.old_path().exists());
    }
}
