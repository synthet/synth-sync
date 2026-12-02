//! Ignore patterns ([S-IG-*]). Pure matching; the engine decides what "ignored" means for
//! scanning and pulling.
//!
//! Syntax, one pattern per line (blank lines and `#` comments allowed):
//! - `name` matches a path component equal to `name` at any depth;
//! - `/a/b` is anchored at the share root;
//! - `a/b` without a leading `/` matches those consecutive components at any depth;
//! - `*` matches any run of characters and `?` one character, never across `/`;
//! - a match on a directory ignores everything below it;
//! - matching is case-insensitive, so a list behaves the same on every platform.
use crate::RelPath;

/// Always applied in addition to per-share patterns ([S-IG-1]).
pub const DEFAULT_PATTERNS: &[&str] = &[
    // Resilio Sync metadata, archive and partial downloads (left behind after migrating).
    "/.sync",
    "*.!sync",
    // Per-machine OS clutter.
    "desktop.ini",
    "Thumbs.db",
    "ehthumbs.db",
    ".DS_Store",
    // Microsoft Office owner/lock files.
    "~$*",
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Pattern {
    anchored: bool,
    comps: Vec<Vec<char>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IgnoreSet {
    patterns: Vec<Pattern>,
}

impl IgnoreSet {
    pub fn new<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        let mut out = Vec::new();
        for p in patterns {
            out.push(parse(p)?);
        }
        Ok(IgnoreSet { patterns: out })
    }

    /// Per-share patterns plus [`DEFAULT_PATTERNS`].
    pub fn with_defaults<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Result<Self, String> {
        Self::new(DEFAULT_PATTERNS.iter().copied().chain(patterns))
    }

    pub fn from_lines(s: &str) -> Result<Self, String> {
        Self::new(
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#')),
        )
    }

    /// Is `p`, or one of its ancestors, ignored?
    pub fn is_ignored(&self, p: &RelPath) -> bool {
        let comps: Vec<Vec<char>> = p.components().map(lower).collect();
        self.patterns.iter().any(|pat| {
            let n = pat.comps.len();
            if n > comps.len() {
                return false;
            }
            let starts = if pat.anchored {
                0..1
            } else {
                0..comps.len() - n + 1
            };
            starts.into_iter().any(|s| {
                pat.comps
                    .iter()
                    .zip(&comps[s..s + n])
                    .all(|(g, c)| glob(g, c))
            })
        })
    }
}

fn lower(s: &str) -> Vec<char> {
    s.to_lowercase().chars().collect()
}

fn parse(p: &str) -> Result<Pattern, String> {
    let p = p.trim().trim_end_matches('/');
    let (anchored, body) = match p.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, p),
    };
    if body.is_empty() {
        return Err(format!("empty ignore pattern {p:?}"));
    }
    let mut comps = Vec::new();
    for c in body.split('/') {
        if c.is_empty() || c == "." || c == ".." {
            return Err(format!("invalid component {c:?} in ignore pattern {p:?}"));
        }
        comps.push(lower(c));
    }
    Ok(Pattern { anchored, comps })
}

/// Glob match of one component: `*` any run, `?` one character.
fn glob(pat: &[char], s: &[char]) -> bool {
    let (mut p, mut i) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while i < s.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == s[i]) {
            p += 1;
            i += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star = Some(p);
            mark = i;
            p += 1;
        } else if let Some(sp) = star {
            p = sp + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(p: &[&str]) -> IgnoreSet {
        IgnoreSet::new(p.iter().copied()).unwrap()
    }
    fn rp(s: &str) -> RelPath {
        RelPath::parse(s).unwrap()
    }

    // [S-IG-2] a bare name matches that component at any depth, and everything below it.
    #[test]
    fn bare_name_matches_any_depth_and_contents() {
        let s = set(&["node_modules"]);
        assert!(s.is_ignored(&rp("node_modules")));
        assert!(s.is_ignored(&rp("a/b/node_modules")));
        assert!(s.is_ignored(&rp("a/node_modules/x/y.js")));
        assert!(!s.is_ignored(&rp("a/node_modules_x")));
        assert!(!s.is_ignored(&rp("a/my_node_modules")));
    }

    // [S-IG-2] a leading `/` anchors the pattern at the share root.
    #[test]
    fn anchored_pattern_matches_only_at_root() {
        let s = set(&["/.sync"]);
        assert!(s.is_ignored(&rp(".sync")));
        assert!(s.is_ignored(&rp(".sync/IgnoreList")));
        assert!(!s.is_ignored(&rp("sub/.sync")));
        let s = set(&["/build/out"]);
        assert!(s.is_ignored(&rp("build/out/x.o")));
        assert!(!s.is_ignored(&rp("build/other")));
        assert!(!s.is_ignored(&rp("x/build/out")));
    }

    // [S-IG-2] `*` and `?` stay inside one component.
    #[test]
    fn wildcards_within_a_component() {
        let s = set(&["*.!sync", "~$*", "a?c"]);
        assert!(s.is_ignored(&rp("big.iso.!sync")));
        assert!(s.is_ignored(&rp("docs/~$report.docx")));
        assert!(s.is_ignored(&rp("abc")));
        assert!(!s.is_ignored(&rp("abbc")));
        assert!(!s.is_ignored(&rp("report.docx")));
        let s = set(&["/a*/x"]);
        assert!(s.is_ignored(&rp("abc/x")));
        assert!(!s.is_ignored(&rp("abc/d/x")));
    }

    // [S-IG-2] matching is case-insensitive, so one list behaves the same on every OS.
    #[test]
    fn case_insensitive() {
        let s = set(&["thumbs.db"]);
        assert!(s.is_ignored(&rp("Photos/Thumbs.db")));
        assert!(s.is_ignored(&rp("THUMBS.DB")));
    }

    // [S-IG-1] defaults cover OS clutter and Resilio leftovers.
    #[test]
    fn defaults() {
        let s = IgnoreSet::with_defaults(std::iter::empty::<&str>()).unwrap();
        for p in [
            ".sync",
            ".sync/Archive/x",
            "desktop.ini",
            "a/Thumbs.db",
            "a/.DS_Store",
            "f.!sync",
            "d/~$x.xlsx",
        ] {
            assert!(s.is_ignored(&rp(p)), "{p}");
        }
        for p in ["a/.sync", "notes.md", "private/x.txt"] {
            assert!(!s.is_ignored(&rp(p)), "{p}");
        }
    }

    #[test]
    fn rejects_bad_patterns() {
        for bad in ["", "/", "a//b", "../x", "a/./b"] {
            assert!(IgnoreSet::new([bad]).is_err(), "accepted {bad:?}");
        }
        // Comments and blank lines are allowed in lists read from a file.
        assert!(
            IgnoreSet::from_lines("# comment\n\n*.tmp\n")
                .unwrap()
                .is_ignored(&rp("x.tmp"))
        );
    }
}
