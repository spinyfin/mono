//! UTC calendar days for day-rotated file names.

use std::path::{Path, PathBuf};

/// `YYYY-MM-DD` (UTC) for an epoch-millisecond timestamp.
pub(crate) fn utc_day(ts_ms: i64) -> String {
    match boss_engine_utils::iso8601::try_format_epoch_iso8601(ts_ms.div_euclid(1000)) {
        Some(iso) => iso.chars().take(10).collect(),
        None => "1970-01-01".to_owned(),
    }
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
