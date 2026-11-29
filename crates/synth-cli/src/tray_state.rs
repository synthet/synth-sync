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

/// A Windows `.ico` with one 32-bit image per size (PNG-free DIB entries, alpha in the pixels).
pub fn ico_bytes(level: Level, sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes
        .iter()
        .map(|&s| {
            let rgba = icon_rgba(level, s);
            let mask_row = s.div_ceil(32) * 4;
            let mut img = Vec::with_capacity(40 + (s * s * 4 + mask_row * s) as usize);
            for v in [40u32, s, 2 * s] {
                img.extend_from_slice(&v.to_le_bytes());
            }
            img.extend_from_slice(&1u16.to_le_bytes()); // planes
            img.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
            img.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
            img.extend_from_slice(&(s * s * 4 + mask_row * s).to_le_bytes());
            img.extend_from_slice(&[0u8; 16]); // resolution, palette
            for y in (0..s).rev() {
                for x in 0..s {
                    let i = ((y * s + x) * 4) as usize;
                    img.extend_from_slice(&[rgba[i + 2], rgba[i + 1], rgba[i], rgba[i + 3]]);
                }
            }
            img.resize(img.len() + (mask_row * s) as usize, 0); // AND mask: alpha decides
            img
        })
        .collect();
    let mut out = Vec::new();
    for v in [0u16, 1, sizes.len() as u16] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let mut offset = 6 + 16 * sizes.len();
    for (&s, img) in sizes.iter().zip(&images) {
        let b = if s >= 256 { 0 } else { s as u8 };
        out.extend_from_slice(&[b, b, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += img.len();
    }
    for img in images {
        out.extend_from_slice(&img);
    }
    out
}

/// A square RGBA icon: a coloured disc with a white ring of two sync arrows. Drawn in code
/// (4x supersampled) so each level gets its own colour without image assets.
pub fn icon_rgba(level: Level, size: u32) -> Vec<u8> {
    let [r, g, b] = level.rgb();
    let n = size as f32;
    let c = n / 2.0;
    let (disc, ring_out, ring_in) = (n * 0.48, n * 0.34, n * 0.23);
    let mut out = vec![0u8; (size * size * 4) as usize];
    const SS: u32 = 4;
    for y in 0..size {
        for x in 0..size {
            let (mut cover, mut white) = (0u32, 0u32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = x as f32 + (sx as f32 + 0.5) / SS as f32 - c;
                    let py = y as f32 + (sy as f32 + 0.5) / SS as f32 - c;
                    let d = (px * px + py * py).sqrt();
                    if d > disc {
                        continue;
                    }
                    cover += 1;
                    if is_arrow(px, py, d, ring_in, ring_out) {
                        white += 1;
                    }
                }
            }
            let i = ((y * size + x) * 4) as usize;
            let total = SS * SS;
            if cover == 0 {
                continue;
            }
            let w = white as f32 / cover as f32;
            let mix = |base: u8| (base as f32 * (1.0 - w) + 255.0 * w).round() as u8;
            out[i] = mix(r);
            out[i + 1] = mix(g);
            out[i + 2] = mix(b);
            out[i + 3] = (255 * cover / total) as u8;
        }
    }
    out
}

/// Two arcs of the ring with a gap at each end of a diagonal, each ending in an arrow head.
fn is_arrow(px: f32, py: f32, d: f32, r_in: f32, r_out: f32) -> bool {
    use std::f32::consts::PI;
    let a = py.atan2(px); // -PI..PI
    // Arc bodies: leave gaps around 45 and 225 degrees.
    let gap = 0.35;
    let near = |t: f32| {
        let mut x = (a - t).abs() % (2.0 * PI);
        if x > PI {
            x = 2.0 * PI - x;
        }
        x
    };
    let on_ring = d >= r_in && d <= r_out;
    if on_ring && near(PI / 4.0) > gap && near(-3.0 * PI / 4.0) > gap {
        return true;
    }
    // Arrow heads: triangles just past each arc end, pointing along the ring.
    let mid = (r_in + r_out) / 2.0;
    let half = (r_out - r_in) * 1.05;
    for (end, dir) in [(PI / 4.0 - gap, 1.0f32), (-3.0 * PI / 4.0 - gap, 1.0)] {
        // Local frame at the arc end: t along the ring (in radians * mid), s radial.
        let mut da = a - end;
        while da > PI {
            da -= 2.0 * PI;
        }
        while da < -PI {
            da += 2.0 * PI;
        }
        let t = da * mid * dir;
        let s = d - mid;
        let len = half * 1.6;
        if t >= 0.0 && t <= len && s.abs() <= half * (1.0 - t / len) {
            return true;
        }
    }
    false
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
    fn ico_file_has_one_valid_entry_per_size() {
        let sizes = [16u32, 32, 48, 256];
        let b = ico_bytes(Level::Ok, &sizes);
        let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        let u32_at = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        assert!(b.len() > 6);
        assert_eq!(
            (u16_at(0), u16_at(2), u16_at(4)),
            (0, 1, sizes.len() as u16)
        );
        for (i, &s) in sizes.iter().enumerate() {
            let e = 6 + i * 16;
            let w = if b[e] == 0 { 256 } else { b[e] as u32 };
            assert_eq!(w, s);
            assert_eq!(u16_at(e + 6), 32, "bits per pixel");
            let (len, off) = (u32_at(e + 8) as usize, u32_at(e + 12) as usize);
            assert!(off + len <= b.len());
            // BITMAPINFOHEADER: size 40, width s, height 2s (XOR + AND masks).
            assert_eq!(u32_at(off), 40);
            assert_eq!(u32_at(off + 4), s);
            assert_eq!(u32_at(off + 8), 2 * s);
            // Centre pixel (rows are bottom-up, BGRA) is the level colour, opaque.
            let row = s / 2;
            let p = off + 40 + ((row * s + s / 2) * 4) as usize;
            let [r, g, bl] = Level::Ok.rgb();
            assert_eq!(&b[p..p + 4], &[bl, g, r, 255]);
        }
    }

    #[test]
    fn icon_shape_and_colours() {
        let px = |v: &[u8], size: u32, x: u32, y: u32| {
            let i = ((y * size + x) * 4) as usize;
            [v[i], v[i + 1], v[i + 2], v[i + 3]]
        };
        for level in [Level::Ok, Level::Idle, Level::Attention, Level::Error] {
            let v = icon_rgba(level, 32);
            assert_eq!(v.len(), 32 * 32 * 4);
            assert_eq!(px(&v, 32, 0, 0)[3], 0, "corner is transparent");
            let centre = px(&v, 32, 16, 16);
            assert_eq!(centre[3], 255);
            assert_eq!(&centre[..3], &level.rgb(), "centre shows the level colour");
            // Somewhere on the ring is white.
            assert!((0..32).any(|x| px(&v, 32, x, 16)[..3] == [255, 255, 255]));
        }
        assert_ne!(icon_rgba(Level::Ok, 16), icon_rgba(Level::Error, 16));
    }
}
