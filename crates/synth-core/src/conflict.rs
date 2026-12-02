//! Conflict-copy naming ([S-RC-4]).
use crate::{FileEntry, PathError, RelPath};

/// UTC `YYYYMMDD-HHMMSS` from nanoseconds since the epoch.
pub fn format_utc(mtime_ns: i64) -> String {
    let secs = mtime_ns.div_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Inverse of [`format_utc`]: Unix seconds from `YYYYMMDD-HHMMSS` (UTC).
pub fn parse_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 15
        || b[8] != b'-'
        || !s[..8]
            .bytes()
            .chain(s[9..].bytes())
            .all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s[r].parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(4..6)?, n(6..8)?);
    let (hh, mm, ss) = (n(9..11)?, n(11..13)?, n(13..15)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    Some(days_from_civil(y, m as u32, d as u32) * 86_400 + hh * 3600 + mm * 60 + ss)
}

// Howard Hinnant's civil-to-days algorithm.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Deterministic conflict-copy path for a losing entry.
pub fn conflict_path(loser: &FileEntry) -> Result<RelPath, PathError> {
    let name = loser.path.file_name();
    let tag = format!(
        "sync-conflict-{}-{}",
        format_utc(loser.mtime_ns),
        loser.modified_by.base32_short()
    );
    let new_name = match name.rfind('.') {
        Some(i) if i > 0 => format!("{}.{}{}", &name[..i], tag, &name[i..]),
        _ => format!("{name}.{tag}"),
    };
    loser.path.with_file_name(&new_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeviceId, EntryKind, VersionVector};

    #[test]
    fn utc_format() {
        assert_eq!(format_utc(0), "19700101-000000");
        // 2026-11-28T13:45:07Z
        assert_eq!(format_utc(1_795_873_507 * 1_000_000_000), "20261128-134507");
        for secs in [0i64, 951_782_400, 1_795_873_507, 4_102_444_799] {
            assert_eq!(parse_utc(&format_utc(secs * 1_000_000_000)), Some(secs));
        }
        assert_eq!(parse_utc("2026112-134507x"), None);
        assert_eq!(parse_utc("20261328-134507"), None);
    }

    // [S-RC-4]
    #[test]
    fn conflict_names() {
        let mk = |p: &str| FileEntry {
            path: RelPath::parse(p).unwrap(),
            kind: EntryKind::File,
            version: VersionVector::new(),
            deleted: false,
            size: 1,
            mtime_ns: 0,
            hash: [1; 32],
            blocks: vec![],
            modified_by: DeviceId([0; 32]),
        };
        assert_eq!(
            conflict_path(&mk("d/photo.nef")).unwrap().as_str(),
            "d/photo.sync-conflict-19700101-000000-AAAAAAA.nef"
        );
        assert_eq!(
            conflict_path(&mk("Makefile")).unwrap().as_str(),
            "Makefile.sync-conflict-19700101-000000-AAAAAAA"
        );
        assert_eq!(
            conflict_path(&mk(".bashrc")).unwrap().as_str(),
            ".bashrc.sync-conflict-19700101-000000-AAAAAAA"
        );
    }
}
