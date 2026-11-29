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
