//! What the tray shows: a level (icon colour), a tooltip and menu lines, derived from a status
//! snapshot. Pure, so it is unit-tested without a desktop.
use std::path::PathBuf;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareSnapshot {
    pub root: PathBuf,
    pub live: usize,
    pub problems: usize,
    pub blocked: usize,
    pub held: Option<String>,
    pub detached: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub peers_connected: usize,
    pub peers_configured: usize,
    pub shares: Vec<ShareSnapshot>,
    /// The node could not start (bad config, key, port in use).
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Connected to at least one peer, nothing needs attention.
    Ok,
    /// Running, but no peer is connected.
    Idle,
    /// Some paths could not be read or applied.
    Attention,
    /// Not syncing a share (start failure, detached folder, held deletions).
    Error,
}

/// Windows caps tray tooltips at 127 characters.
pub const TOOLTIP_MAX: usize = 127;

/// Longer menu text makes the tray menu very wide; the full text is in the log.
pub const MENU_MAX: usize = 80;

impl ShareSnapshot {
    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    /// One menu line: name and what, if anything, is wrong.
    pub fn line(&self) -> String {
        let name = self.name();
        if self.detached.is_some() {
            return format!("{name}: folder not available, not syncing");
        }
        if self.held.is_some() {
            return format!("{name}: deletions held, check other devices");
        }
        let mut s = format!("{name}: {} items", self.live);
        if self.problems > 0 {
            s += &format!(", {} unreadable", self.problems);
        }
        if self.blocked > 0 {
            s += &format!(", {} blocked", self.blocked);
        }
        s
    }
}

impl Snapshot {
    pub fn level(&self) -> Level {
        if self.error.is_some()
            || self
                .shares
                .iter()
                .any(|s| s.detached.is_some() || s.held.is_some())
        {
            Level::Error
        } else if self.shares.iter().any(|s| s.problems + s.blocked > 0) {
            Level::Attention
        } else if self.peers_connected == 0 {
            Level::Idle
        } else {
            Level::Ok
        }
    }

    pub fn status_line(&self) -> String {
        if let Some(e) = &self.error {
            return format!("Not syncing: {e}");
        }
        let peers = format!(
            "{}/{} peers connected",
            self.peers_connected, self.peers_configured
        );
        match self.level() {
            Level::Ok => format!("Up to date, {peers}"),
            Level::Idle => format!("Waiting for peers, {peers}"),
            Level::Attention => {
                let n: usize = self.shares.iter().map(|s| s.problems + s.blocked).sum();
                format!("{n} paths need attention, {peers}")
            }
            Level::Error => {
                let bad: Vec<String> = self
                    .shares
                    .iter()
                    .filter(|s| s.detached.is_some() || s.held.is_some())
                    .map(ShareSnapshot::name)
                    .collect();
                format!("Not syncing {}", bad.join(", "))
            }
        }
    }

    /// The status line for the menu, short enough to keep the menu narrow.
    pub fn menu_status(&self) -> String {
        truncate(&self.status_line(), MENU_MAX)
    }

    /// Menu line for share `i` of the configuration, also before (or without) a snapshot.
    pub fn share_line(&self, i: usize, root: &std::path::Path) -> String {
        match self.shares.get(i) {
            Some(s) => truncate(&s.line(), MENU_MAX),
            None => {
                let s = ShareSnapshot {
                    root: root.to_path_buf(),
                    ..Default::default()
                };
                let verb = if self.error.is_some() {
                    "not syncing"
                } else {
                    "starting..."
                };
                truncate(&format!("{}: {verb}", s.name()), MENU_MAX)
            }
        }
    }

    pub fn tooltip(&self) -> String {
        truncate(&format!("Synth Sync: {}", self.status_line()), TOOLTIP_MAX)
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut t: String = s.chars().take(max - 1).collect();
    t.push('\u{2026}');
    t
}

impl Level {
    /// Disc colour (sRGB).
    pub fn rgb(self) -> [u8; 3] {
        match self {
            Level::Ok => [0x2e, 0x9d, 0x5b],
            Level::Idle => [0x80, 0x86, 0x8f],
            Level::Attention => [0xe0, 0x9a, 0x1b],
            Level::Error => [0xd2, 0x3f, 0x3f],
        }
    }
}

/// The family app icon (`assets/icons`, rendered by the Synth icon renderer): BMP32 16-128 px
/// plus PNG 256 px. Written next to the programs by `synth-sync install` and embedded in them.
pub const APP_ICO: &[u8] = include_bytes!("../../../assets/icons/out/app.ico");

/// The family mark at 32 px, the tray icon's base.
const MARK_32_PNG: &[u8] = include_bytes!("../../../assets/icons/out/png/32.png");

/// Status dot colour (sRGB), or none when everything is fine.
pub fn dot_rgb(level: Level) -> Option<[u8; 3]> {
    match level {
        Level::Ok => None,
        other => Some(other.rgb()),
    }
}

/// The tray icon for `level`: the family mark with a status dot in the lower-right corner
/// (no dot when up to date). Returns 32x32 RGBA.
pub fn tray_icon_rgba(level: Level) -> (Vec<u8>, u32) {
    let mut reader = png::Decoder::new(std::io::Cursor::new(MARK_32_PNG))
        .read_info()
        .expect("bundled 32 px mark decodes");
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .expect("bundled 32 px mark frame");
    buf.truncate(info.buffer_size());
    assert!(
        info.color_type == png::ColorType::Rgba && info.bit_depth == png::BitDepth::Eight,
        "32.png must be 8-bit RGBA"
    );
    let size = info.width;
    let Some([r, g, b]) = dot_rgb(level) else {
        return (buf, size);
    };
    // Dot centred at (25.5, 25.5): radius 5.5 in the level colour, ringed to 7 px in the plate
    // colour so it reads on the silver glyph and on light or dark taskbars. 4x4 supersampled.
    let (cx, cy, r_dot, r_ring) = (25.5f32, 25.5f32, 5.5f32, 7.0f32);
    for y in 0..size {
        for x in 0..size {
            let (mut dot, mut ring) = (0u32, 0u32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let dx = x as f32 + (sx as f32 + 0.5) / 4.0 - cx;
                    let dy = y as f32 + (sy as f32 + 0.5) / 4.0 - cy;
                    let d = (dx * dx + dy * dy).sqrt();
                    if d <= r_dot {
                        dot += 1;
                    } else if d <= r_ring {
                        ring += 1;
                    }
                }
            }
            if dot + ring == 0 {
                continue;
            }
            let i = ((y * size + x) * 4) as usize;
            let (fd, fr) = (dot as f32 / 16.0, ring as f32 / 16.0);
            let cover = fd + fr;
            let base_a = buf[i + 3] as f32 / 255.0;
            for (c, dot_c, ring_c) in [(0, r, 0x10u8), (1, g, 0x10), (2, b, 0x14)] {
                let over = (dot_c as f32 * fd + ring_c as f32 * fr) / cover;
                let base = buf[i + c] as f32;
                buf[i + c] = (over * cover + base * (1.0 - cover)).round() as u8;
            }
            buf[i + 3] = ((cover + base_a * (1.0 - cover)) * 255.0).round() as u8;
        }
    }
    (buf, size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn share(name: &str) -> ShareSnapshot {
        ShareSnapshot {
            root: PathBuf::from(format!("/x/{name}")),
            live: 12,
            ..Default::default()
        }
    }

    fn snap(peers: usize, shares: Vec<ShareSnapshot>) -> Snapshot {
        Snapshot {
            peers_connected: peers,
            peers_configured: 2,
            shares,
            error: None,
        }
    }

    #[test]
    fn levels_in_priority_order() {
        assert_eq!(snap(2, vec![share("a")]).level(), Level::Ok);
        assert_eq!(snap(0, vec![share("a")]).level(), Level::Idle);
        let mut p = share("a");
        p.problems = 2;
        assert_eq!(snap(0, vec![p.clone()]).level(), Level::Attention);
        let mut d = share("b");
        d.detached = Some("gone".into());
        assert_eq!(snap(2, vec![p, d]).level(), Level::Error);
        let mut h = share("c");
        h.held = Some("15 of 20".into());
        assert_eq!(snap(2, vec![h]).level(), Level::Error);
        let mut e = snap(2, vec![share("a")]);
        e.error = Some("port in use".into());
        assert_eq!(e.level(), Level::Error);
    }

    #[test]
    fn lines_and_tooltip() {
        assert_eq!(
            snap(1, vec![share("Docs")]).tooltip(),
            "Synth Sync: Up to date, 1/2 peers connected"
        );
        let mut s = share("Docs");
        s.problems = 1;
        s.blocked = 2;
        assert_eq!(s.line(), "Docs: 12 items, 1 unreadable, 2 blocked");
        assert_eq!(
            snap(1, vec![s]).status_line(),
            "3 paths need attention, 1/2 peers connected"
        );
        let mut d = share("Photos");
        d.detached = Some("gone".into());
        assert_eq!(d.line(), "Photos: folder not available, not syncing");
        assert_eq!(snap(2, vec![d]).status_line(), "Not syncing Photos");
        let long = Snapshot {
            error: Some("x".repeat(300)),
            ..Default::default()
        };
        assert_eq!(long.tooltip().chars().count(), TOOLTIP_MAX);
    }

    #[test]
    fn menu_text_is_short_and_never_blank() {
        let e = Snapshot {
            error: Some(format!(
                "secret.key is readable by {}",
                "S-1-5-21-1".repeat(20)
            )),
            ..Default::default()
        };
        assert_eq!(e.menu_status().chars().count(), MENU_MAX);
        assert!(e.menu_status().starts_with("Not syncing: secret.key"));
        assert_eq!(e.share_line(0, Path::new("/x/Docs")), "Docs: not syncing");
        let starting = Snapshot::default();
        assert_eq!(
            starting.share_line(0, Path::new("/x/Docs")),
            "Docs: starting..."
        );
        let ok = snap(1, vec![share("Docs")]);
        assert_eq!(ok.share_line(0, Path::new("/x/Docs")), "Docs: 12 items");
    }

    #[test]
    fn app_ico_is_the_family_set() {
        let b = APP_ICO;
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        assert_eq!((u16_at(0), u16_at(2)), (0, 1));
        let sizes: Vec<u32> = (0..u16_at(4) as usize)
            .map(|i| {
                if b[6 + i * 16] == 0 {
                    256
                } else {
                    b[6 + i * 16] as u32
                }
            })
            .collect();
        for s in [16, 32, 48, 256] {
            assert!(sizes.contains(&s), "{sizes:?}");
        }
    }

    #[test]
    fn tray_icon_is_the_mark_plus_a_status_dot() {
        let px = |v: &[u8], x: u32, y: u32| {
            let i = ((y * 32 + x) * 4) as usize;
            [v[i], v[i + 1], v[i + 2], v[i + 3]]
        };
        let (ok, size) = tray_icon_rgba(Level::Ok);
        assert_eq!(size, 32);
        assert_eq!(ok.len(), 32 * 32 * 4);
        // The plate: opaque near-black at a point off the glyph, transparent corner.
        assert_eq!(px(&ok, 0, 0)[3], 0);
        let plate = px(&ok, 6, 16);
        assert!(
            plate[3] == 255 && plate[0] < 40 && plate[1] < 40 && plate[2] < 40,
            "{plate:?}"
        );
        for level in [Level::Idle, Level::Attention, Level::Error] {
            let (v, _) = tray_icon_rgba(level);
            let dot = px(&v, 25, 25);
            assert_eq!(&dot[..3], &level.rgb(), "{level:?}");
            assert_eq!(dot[3], 255);
            // Away from the dot, the mark is unchanged.
            assert_eq!(px(&v, 6, 16), plate);
        }
        assert_ne!(
            tray_icon_rgba(Level::Idle).0,
            tray_icon_rgba(Level::Error).0
        );
        assert_eq!(dot_rgb(Level::Ok), None);
    }
}
