//! What the tray shows: a level (icon colour), a tooltip and menu lines, derived from a status
//! snapshot. Pure, so it is unit-tested without a desktop.
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use synth_engine::PeerState;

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
    /// Configured peers unconnected for longer than the tray's threshold; see [`peers_down`].
    pub peers_down: Vec<PeerDown>,
    /// The node could not start (bad config, key, port in use).
    pub error: Option<String>,
}

/// A configured peer that has been unconnected for a while.
#[derive(Clone, Debug, PartialEq)]
pub struct PeerDown {
    /// The first 8 hex digits of its device id.
    pub id: String,
    pub down_for: Duration,
    /// The last failed dial's reason.
    pub last_error: Option<String>,
}

impl PeerDown {
    /// One menu line: short id, how long, and the last dial error.
    pub fn line(&self) -> String {
        let why = self
            .last_error
            .as_deref()
            .unwrap_or("no failed dial yet")
            .replace(['\r', '\n'], " ");
        truncate(
            &format!(
                "Peer {} down {}: {why}",
                self.id,
                human_duration(self.down_for)
            ),
            MENU_MAX,
        )
    }
}

/// The peers from `states` that have been unconnected for longer than `threshold` at `now`.
/// A peer counts as unconnected since its last connection ended, or since `started` (when the
/// node started) if it has not connected since.
pub fn peers_down(
    states: &[PeerState],
    started: SystemTime,
    now: SystemTime,
    threshold: Duration,
) -> Vec<PeerDown> {
    states
        .iter()
        .filter(|s| s.connected.is_none())
        .filter_map(|s| {
            let since = s.disconnected_at.map_or(started, |t| t.max(started));
            let down_for = now.duration_since(since).unwrap_or_default();
            (down_for > threshold).then(|| PeerDown {
                id: s.id.to_string()[..8].to_string(),
                down_for,
                last_error: s.last_error.as_ref().map(|(_, e)| e.clone()),
            })
        })
        .collect()
}

/// "45 s", "12 min", "3 h 5 min", "2 d 4 h".
fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..86400 => format!("{} h {} min", s / 3600, s % 3600 / 60),
        _ => format!("{} d {} h", s / 86400, s % 86400 / 3600),
    }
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

    /// One menu line per peer in [`Snapshot::peers_down`].
    pub fn peer_lines(&self) -> Vec<String> {
        self.peers_down.iter().map(PeerDown::line).collect()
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
            peers_down: vec![],
            error: None,
        }
    }

    fn dev(n: u8) -> synth_core::DeviceId {
        synth_core::DeviceId([n; 32])
    }

    fn state(n: u8) -> PeerState {
        PeerState {
            id: dev(n),
            connected: None,
            disconnected_at: None,
            failed_dials: 0,
            last_error: None,
        }
    }

    /// [af-0i7s6] AC-3: a line only for peers unconnected for longer than the threshold.
    #[test]
    fn tray_state_lists_peers_down_longer_than_the_threshold() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let min = |m: u64| t0 + Duration::from_secs(60 * m);
        let threshold = Duration::from_secs(4);

        let up = PeerState {
            connected: Some("direct".into()),
            ..state(1)
        };
        let dropped = PeerState {
            disconnected_at: Some(min(10)),
            failed_dials: 30,
            last_error: Some((min(72), "connect: timed out".into())),
            ..state(0x3b)
        };
        let never = PeerState {
            last_error: Some((min(1), "connect: no route".into())),
            ..state(2)
        };
        let just_dropped = PeerState {
            disconnected_at: Some(min(73) - Duration::from_secs(3)),
            ..state(4)
        };
        let all = [up, dropped, never, just_dropped];

        let down = peers_down(&all, t0, min(73), threshold);
        assert_eq!(
            down,
            vec![
                PeerDown {
                    id: "3b3b3b3b".into(),
                    down_for: Duration::from_secs(63 * 60),
                    last_error: Some("connect: timed out".into()),
                },
                PeerDown {
                    id: "02020202".into(),
                    down_for: Duration::from_secs(73 * 60),
                    last_error: Some("connect: no route".into()),
                },
            ],
            "connected and just-dropped peers get no line"
        );
        let s = Snapshot {
            peers_down: down,
            ..snap(1, vec![share("Docs")])
        };
        assert_eq!(
            s.peer_lines(),
            vec![
                "Peer 3b3b3b3b down 1 h 3 min: connect: timed out",
                "Peer 02020202 down 1 h 13 min: connect: no route",
            ]
        );

        // Right after start, a peer that has not connected yet gets no line.
        assert!(peers_down(&[state(2)], t0, t0 + threshold, threshold).is_empty());
        // A connection that ended before this node started counts from the start.
        let old = PeerState {
            disconnected_at: Some(t0 - Duration::from_secs(3600)),
            ..state(2)
        };
        assert_eq!(
            peers_down(&[old], t0, min(2), threshold)[0].down_for,
            Duration::from_secs(120)
        );
    }

    #[test]
    fn tray_state_peer_lines_are_cut_and_single_line() {
        let p = PeerDown {
            id: "3bdba53a".into(),
            down_for: Duration::from_secs(2 * 86400 + 5 * 3600),
            last_error: Some(format!("first\nsecond {}", "x".repeat(200))),
        };
        let l = p.line();
        assert_eq!(l.chars().count(), MENU_MAX);
        assert!(
            l.starts_with("Peer 3bdba53a down 2 d 5 h: first second x"),
            "{l}"
        );
        let none = PeerDown {
            last_error: None,
            down_for: Duration::from_secs(45),
            ..p
        };
        assert_eq!(none.line(), "Peer 3bdba53a down 45 s: no failed dial yet");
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
