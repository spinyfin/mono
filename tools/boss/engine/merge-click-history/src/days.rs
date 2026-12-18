//! UTC calendar days for day-rotated file names, without a date crate.

use std::path::{Path, PathBuf};

const MS_PER_DAY: i64 = 86_400_000;

/// `YYYY-MM-DD` (UTC) for an epoch-millisecond timestamp.
pub(crate) fn utc_day(ts_ms: i64) -> String {
    let (year, month, day) = civil_from_days(ts_ms.div_euclid(MS_PER_DAY));
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `(day, path)` for every `<prefix>YYYY-MM-DD.jsonl` in `dir`, oldest first.
/// A missing directory yields no files; any other listing error is returned.
pub(crate) fn day_files(dir: &Path, prefix: &str) -> std::io::Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(day) = name.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(".jsonl")) else {
            continue;
        };
        if is_day(day) {
            files.push((day.to_owned(), entry.path()));
        }
    }
    files.sort();
    Ok(files)
}

fn is_day(day: &str) -> bool {
    let bytes = day.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
}
