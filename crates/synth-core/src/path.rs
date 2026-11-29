//! Wire paths ([S-PA-1], [S-PA-3], [S-PA-4]).
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// Name of the reserved per-share directory ([S-CT-6]).
pub const RESERVED_DIR: &str = ".synth";

/// A validated, NFC-normalised, `/`-separated path relative to a share root.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct RelPath(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("empty path")]
    Empty,
    #[error("absolute path")]
    Absolute,
    #[error("invalid component {0:?}")]
    BadComponent(String),
    #[error("NUL byte in path")]
    Nul,
    #[error("reserved path")]
    Reserved,
    #[error("non-UTF-8 path")]
    NotUtf8,
}

impl RelPath {
    /// [S-PA-1]
    pub fn parse(s: &str) -> Result<Self, PathError> {
        if s.is_empty() {
            return Err(PathError::Empty);
        }
        if s.starts_with('/') {
            return Err(PathError::Absolute);
        }
        if s.contains('\0') {
            return Err(PathError::Nul);
        }
        let nfc: String = s.nfc().collect();
        for c in nfc.split('/') {
            if c.is_empty() || c == "." || c == ".." {
                return Err(PathError::BadComponent(c.to_string()));
            }
        }
        if nfc.split('/').next() == Some(RESERVED_DIR) {
            return Err(PathError::Reserved);
        }
        Ok(RelPath(nfc))
    }

    /// Build from a filesystem path relative to the share root (local scan side).
    pub fn from_fs_relative(p: &Path) -> Result<Self, PathError> {
        let mut parts = Vec::new();
        for c in p.components() {
            match c {
                std::path::Component::Normal(os) => {
                    parts.push(os.to_str().ok_or(PathError::NotUtf8)?.to_string())
                }
                _ => return Err(PathError::BadComponent(format!("{c:?}"))),
            }
        }
        Self::parse(&parts.join("/"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    pub fn depth(&self) -> usize {
        self.components().count()
    }

    pub fn file_name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    pub fn parent(&self) -> Option<RelPath> {
        self.0.rsplit_once('/').map(|(p, _)| RelPath(p.to_string()))
    }

    pub fn with_file_name(&self, name: &str) -> Result<RelPath, PathError> {
        match self.parent() {
            Some(p) => RelPath::parse(&format!("{}/{}", p.0, name)),
            None => RelPath::parse(name),
        }
    }

    /// [S-PA-3]: NFC then Unicode lowercase.
    pub fn collision_key(&self) -> String {
        self.0.to_lowercase()
    }

    /// Join onto a share root. Fails for names the local platform cannot represent
    /// ([S-PA-4]); on Windows that also excludes `:` and `\\`, so no component can act as a
    /// drive prefix or separator and escape `root`.
    pub fn to_fs_path(&self, root: &Path) -> Result<PathBuf, String> {
        if let Some(problem) = self.local_platform_problem() {
            return Err(problem);
        }
        let mut p = root.to_path_buf();
        for c in self.components() {
            p.push(c);
        }
        Ok(p)
    }

    /// [S-PA-4]: is this name representable on Windows filesystems?
    pub fn windows_problem(&self) -> Option<String> {
        const RESERVED: &[&str] = &[
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ];
        for c in self.components() {
            let stem = c.split('.').next().unwrap_or(c).to_ascii_uppercase();
            if RESERVED.contains(&stem.as_str()) {
                return Some(format!("reserved name {c:?}"));
            }
            if c.ends_with('.') || c.ends_with(' ') {
                return Some(format!("trailing dot/space in {c:?}"));
            }
            if c.chars()
                .any(|ch| "<>:\"|?*\\".contains(ch) || (ch as u32) < 32)
            {
                return Some(format!("forbidden character in {c:?}"));
            }
        }
        None
    }

    /// Problems representing this path on the platform we are compiled for.
    pub fn local_platform_problem(&self) -> Option<String> {
        if cfg!(windows) {
            self.windows_problem()
        } else {
            None
        }
    }
}

impl<'de> Deserialize<'de> for RelPath {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        RelPath::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl fmt::Debug for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // [S-PA-1]
    #[test]
    fn rejects_traversal_and_absolute() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a//b",
            "./a",
            "a/.",
            "a\0b",
            ".synth/tmp/x",
            ".synth",
        ] {
            assert!(RelPath::parse(bad).is_err(), "accepted {bad:?}");
        }
        for ok in [
            "a",
            "a/b.txt",
            ".hidden",
            "a/.synth",
            "dir/IMG_001.NEF",
            "a..b",
        ] {
            assert!(RelPath::parse(ok).is_ok(), "rejected {ok:?}");
        }
    }

    // [S-PA-1] serde path also validates
    #[test]
    fn deserialize_validates() {
        let bytes = postcard::to_stdvec(&"../../etc/shadow".to_string()).unwrap();
        assert!(postcard::from_bytes::<RelPath>(&bytes).is_err());
    }

    // [S-PA-1] NFC normalisation; [S-PA-3] collision key
    #[test]
    fn nfc_and_collision_key() {
        let nfd = "Cafe\u{301}.jpg"; // e + combining acute
        let nfc = "Caf\u{e9}.jpg";
        assert_eq!(RelPath::parse(nfd).unwrap(), RelPath::parse(nfc).unwrap());
        let a = RelPath::parse("Photos/IMG_001.NEF").unwrap();
        let b = RelPath::parse("photos/img_001.nef").unwrap();
        assert_ne!(a, b);
        assert_eq!(a.collision_key(), b.collision_key());
    }

    // [S-PA-4]
    #[test]
    fn windows_names() {
        for bad in ["CON", "dir/aux.txt", "a.", "b ", "x:y", "q?", "back\\slash"] {
            assert!(
                RelPath::parse(bad).unwrap().windows_problem().is_some(),
                "{bad}"
            );
        }
        for ok in ["CONSOLE.txt", "normal.nef", "dir/sub"] {
            assert!(
                RelPath::parse(ok).unwrap().windows_problem().is_none(),
                "{ok}"
            );
        }
    }

    #[test]
    fn helpers() {
        let p = RelPath::parse("a/b/c.txt").unwrap();
        assert_eq!(p.depth(), 3);
        assert_eq!(p.file_name(), "c.txt");
        assert_eq!(p.parent().unwrap().as_str(), "a/b");
        assert_eq!(p.with_file_name("d").unwrap().as_str(), "a/b/d");
        assert_eq!(
            p.to_fs_path(Path::new("/r")).unwrap(),
            PathBuf::from("/r/a/b/c.txt")
        );
    }
}
