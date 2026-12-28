//! The wire journal: every line that crossed the host, in order.
//!
//! One record per line, as one line of JSON:
//!
//! ```json
//! {"seq":7,"ts_ms":1795000000123,"dir":"from_agent","line":"{\"jsonrpc\":\"2.0\",...}"}
//! ```
//!
//! - `seq` starts at 1 and is the only ordering authority.
//! - `ts_ms` is wall-clock milliseconds since the Unix epoch, so a record can
//!   be lined up with other logs. Wall clocks step; never order by it.
//! - `dir` names the receiver's side of the stream, so the value means the
//!   same thing to whoever reads the journal.
//! - `line` is the line exactly as it was sent or received, without its line
//!   terminator, never a re-serialised copy.
//!
//! The one exception: the credential the host's child was launched with is
//! replaced by `[redacted]` before a line is written, so neither the file nor
//! the client holds it, however often it is rotated afterwards. The child
//! still receives its own lines unchanged. A credential split between two
//! lines is not found.
//!
//! The file is append-only and the host keeps an index of where each record
//! starts, so a replay is a byte-range copy of the file: a client receives
//! the same bytes a journal reader sees.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Environment variables holding a credential the child is launched with.
const CREDENTIAL_ENV: &[&str] = &["AWS_BEARER_TOKEN_BEDROCK", "BOSS_OPENROUTER_API_KEY"];
/// A shorter value is a placeholder, and replacing it would damage lines.
const MIN_CREDENTIAL_BYTES: usize = 16;

/// Which way a line travelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Client to child.
    ToAgent,
    /// Child to client.
    FromAgent,
}

/// One journalled line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRecord {
    pub seq: u64,
    pub ts_ms: u64,
    pub dir: Direction,
    pub line: String,
    /// Why the received bytes were unusable, when `line` is only a preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid: Option<String>,
}

/// A record just written: its decoded form and the exact bytes appended to
/// the file (record JSON plus the newline).
#[derive(Debug, Clone)]
pub struct Appended {
    pub record: WireRecord,
    pub encoded: Arc<[u8]>,
}

/// A byte range of the journal file holding a run of whole records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayRange {
    pub start: u64,
    pub end: u64,
}

/// The single ordered writer of a journal.
///
/// Appends from both directions go through the one owner of this value, so
/// `seq` order is the order the lines were handled in.
#[derive(Debug)]
pub struct Journal {
    path: PathBuf,
    /// Written sequentially by this one owner; readers use their own handle.
    file: File,
    written: Written,
    /// Values never written.
    credentials: Vec<String>,
    failed: bool,
}

#[derive(Debug, Default)]
struct Written {
    /// Byte offset of the start of record `seq`, at index `seq - 1`.
    offsets: Vec<u64>,
    len: u64,
}

impl Journal {
    /// Creates (or truncates) the journal file, readable by its owner only:
    /// the lines hold prompts, local paths and whatever the child printed.
    ///
    /// A journal belongs to one host. A file left by an earlier host in the
    /// same place is that host's generation and is not appended to: its
    /// sequence numbers would collide with this one's.
    pub fn create(path: &Path) -> io::Result<Self> {
        Self::create_with_env(path, |name| std::env::var(name).ok())
    }

    fn create_with_env(path: &Path, env: impl Fn(&str) -> Option<String>) -> io::Result<Self> {
        let credentials = CREDENTIAL_ENV.iter().filter_map(|name| env(name));
        Ok(Self::over_file(path, create_private_file(path)?).redacting(credentials))
    }

    /// Never writes any of `credentials`.
    fn redacting(mut self, credentials: impl IntoIterator<Item = String>) -> Self {
        self.credentials = credentials
            .into_iter()
            .filter(|credential| credential.len() >= MIN_CREDENTIAL_BYTES)
            .collect();
        self
    }

    /// A journal that writes to `file`, which must be empty and is reported
    /// as living at `path`.
    pub(crate) fn over_file(path: &Path, file: File) -> Self {
        Self {
            path: path.to_path_buf(),
            file,
            written: Written::default(),
            credentials: Vec::new(),
            failed: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The sequence number the next record will get.
    pub fn next_seq(&self) -> u64 {
        self.written.offsets.len() as u64 + 1
    }

    /// Appends one line. Once an append has failed the file may end in a
    /// partial record, so every later append fails too rather than writing
    /// after it.
    pub fn append(&mut self, dir: Direction, line: &str) -> io::Result<Appended> {
        if self.failed {
            return Err(io::Error::other("journal is unusable after an earlier write failure"));
        }
        let record = WireRecord {
            seq: self.next_seq(),
            ts_ms: now_ms(),
            dir,
            line: self.credentials.iter().fold(line.to_owned(), |line, credential| {
                line.replace(credential, "[redacted]")
            }),
            invalid: None,
        };
        let mut encoded = serde_json::to_vec(&record).map_err(io::Error::other)?;
        encoded.push(b'\n');
        if let Err(err) = self.file.write_all(&encoded) {
            self.failed = true;
            return Err(err);
        }
        self.written.offsets.push(self.written.len);
        self.written.len += encoded.len() as u64;
        Ok(Appended {
            record,
            encoded: encoded.into(),
        })
    }

    /// The bytes holding every record with `seq >= from_seq` written so far.
    /// A `from_seq` of 0 or 1 is the whole journal; one past the last record
    /// is empty.
    pub fn replay_range(&self, from_seq: u64) -> ReplayRange {
        let index = from_seq.max(1) - 1;
        match self.written.offsets.get(usize::try_from(index).unwrap_or(usize::MAX)) {
            Some(start) => ReplayRange {
                start: *start,
                end: self.written.len,
            },
            None => ReplayRange {
                start: self.written.len,
                end: self.written.len,
            },
        }
    }
}

/// Creates (or truncates) a journal file, readable by its owner only.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

/// Wall-clock milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Reads a journal back. A final line that was cut off mid-write (including
/// mid-UTF-8 sequence) is ignored; any other unreadable line is an error.
pub fn read_records(reader: impl BufRead) -> io::Result<Vec<WireRecord>> {
    Ok(scan_jsonl::<WireRecord>(reader, "journal")?.records)
}

// Byte-delimited, torn-tail-tolerant JSONL scanning. A crash or power loss can
// cut the final record off anywhere, including in the middle of a multi-byte
// UTF-8 character, so lines are read as raw bytes and validated afterwards. A
// damaged *final* record is dropped; damage anywhere else is a hard error.
/// Records parsed from a JSONL stream plus where the valid prefix ends.
#[derive(Debug)]
pub struct JsonlScan<T> {
    /// Successfully parsed records, in file order.
    pub records: Vec<T>,
    /// Byte offset immediately after the last valid record (including its
    /// newline when it has one). Anything past this is a torn tail.
    pub valid_end: u64,
    /// True when the final valid record parsed but lacks its trailing newline,
    /// so a writer must append `\n` at `valid_end` before the next record.
    pub missing_final_newline: bool,
}

/// Scans `reader` as JSONL of `T`, tolerating a torn final record.
///
/// `label` names the stream in error messages (for example `"intent log"`).
pub fn scan_jsonl<T: DeserializeOwned>(mut reader: impl BufRead, label: &str) -> io::Result<JsonlScan<T>> {
    let mut records = Vec::new();
    let mut buf = Vec::new();
    let mut offset: u64 = 0;
    let mut valid_end: u64 = 0;

    loop {
        buf.clear();
        let read = reader.read_until(b'\n', &mut buf)?;
        if read == 0 {
            break;
        }
        let line_start = offset;
        offset += read as u64;
        let has_newline = buf.ends_with(b"\n");

        let Ok(line) = std::str::from_utf8(&buf) else {
            if !has_newline || reader_at_eof(&mut reader)? {
                // Torn final record (cut off mid-UTF-8 sequence).
                break;
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{label} contains invalid UTF-8 at byte offset {line_start}"),
            ));
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            if has_newline {
                valid_end = offset;
            }
            continue;
        }

        match serde_json::from_str::<T>(trimmed) {
            Ok(record) => {
                records.push(record);
                valid_end = offset;
                if !has_newline {
                    return Ok(JsonlScan {
                        records,
                        valid_end,
                        missing_final_newline: true,
                    });
                }
            }
            Err(_) if !has_newline || reader_at_eof(&mut reader)? => break,
            Err(err) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{label} record after seq {}: {err}", records.len()),
                ));
            }
        }
    }

    Ok(JsonlScan {
        records,
        valid_end,
        missing_final_newline: false,
    })
}

fn reader_at_eof(reader: &mut impl BufRead) -> io::Result<bool> {
    Ok(reader.fill_buf()?.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_final_line_cut_off_mid_utf8_is_dropped_but_an_earlier_one_is_an_error() {
        let good = b"{\"seq\":1,\"ts_ms\":1,\"dir\":\"to_agent\",\"line\":\"a\"}\n";
        let mut torn = good.to_vec();
        torn.extend_from_slice(b"{\"seq\":2,\"ts_ms\":1,\"dir\":\"to_agent\",\"line\":\"\xe2\x82");
        assert_eq!(read_records(torn.as_slice()).unwrap().len(), 1);

        let mut damaged = b"{\"seq\":1,\"line\":\"\xe2\x82\n".to_vec();
        damaged.extend_from_slice(good);
        assert!(read_records(damaged.as_slice()).is_err());
    }

    fn journal() -> (tempfile::TempDir, Journal) {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::create(&dir.path().join("wire.jsonl")).unwrap();
        (dir, journal)
    }

    #[test]
    fn the_launch_credential_is_never_written() {
        let (_dir, journal) = journal();
        let mut journal = journal.redacting(["launch-token-0123456789".to_owned(), "short".to_owned()]);
        let appended = journal
            .append(Direction::FromAgent, "echo launch-token-0123456789 short")
            .unwrap();
        assert_eq!(appended.record.line, "echo [redacted] short");
        let on_disk = std::fs::read_to_string(journal.path()).unwrap();
        assert!(!on_disk.contains("launch-token"), "{on_disk}");
    }

    #[test]
    fn openrouter_key_is_redacted_before_journaling_or_replay() {
        let dir = tempfile::tempdir().unwrap();
        let key = "openrouter-launch-key-canary";
        let mut journal = Journal::create_with_env(&dir.path().join("wire.jsonl"), |name| {
            (name == "BOSS_OPENROUTER_API_KEY").then(|| key.to_owned())
        })
        .unwrap();
        let appended = journal.append(Direction::FromAgent, &format!("error: {key}")).unwrap();
        assert_eq!(appended.record.line, "error: [redacted]");
        assert!(!String::from_utf8_lossy(&appended.encoded).contains(key));
        assert!(!std::fs::read_to_string(journal.path()).unwrap().contains(key));
    }

    #[test]
    fn sequence_numbers_start_at_one_and_follow_append_order() {
        let (_dir, mut journal) = journal();
        let a = journal.append(Direction::ToAgent, "a").unwrap();
        let b = journal.append(Direction::FromAgent, "b").unwrap();
        assert_eq!((a.record.seq, b.record.seq), (1, 2));
        assert_eq!(journal.next_seq(), 3);
    }

    #[test]
    fn the_file_holds_the_appended_bytes_and_reads_back() {
        let (_dir, mut journal) = journal();
        let a = journal.append(Direction::ToAgent, "{\"id\":1}").unwrap();
        let b = journal.append(Direction::FromAgent, "tab\there \"quoted\"").unwrap();
        let on_disk = std::fs::read(journal.path()).unwrap();
        let mut expected = a.encoded.to_vec();
        expected.extend_from_slice(&b.encoded);
        assert_eq!(on_disk, expected);
        let records = read_records(on_disk.as_slice()).unwrap();
        assert_eq!(records, vec![a.record, b.record]);
    }

    #[test]
    fn replay_range_starts_at_the_requested_record() {
        let (_dir, mut journal) = journal();
        let mut appended = Vec::new();
        for n in 0..4 {
            appended.push(journal.append(Direction::FromAgent, &format!("line {n}")).unwrap());
        }
        let on_disk = std::fs::read(journal.path()).unwrap();
        let slice = |range: ReplayRange| on_disk[range.start as usize..range.end as usize].to_vec();

        let from_third = slice(journal.replay_range(3));
        let mut expected = appended[2].encoded.to_vec();
        expected.extend_from_slice(&appended[3].encoded);
        assert_eq!(from_third, expected);

        assert_eq!(slice(journal.replay_range(0)), on_disk);
        assert_eq!(slice(journal.replay_range(1)), on_disk);
        assert!(slice(journal.replay_range(5)).is_empty());
        assert!(slice(journal.replay_range(u64::MAX)).is_empty());
    }

    #[test]
    fn a_truncated_final_record_is_ignored_on_read() {
        let (_dir, mut journal) = journal();
        let a = journal.append(Direction::ToAgent, "a").unwrap();
        let mut bytes = a.encoded.to_vec();
        bytes.extend_from_slice(b"{\"seq\":2,\"ts_ms\":1,\"dir\":\"to_a");
        assert_eq!(read_records(bytes.as_slice()).unwrap(), vec![a.record]);
    }

    #[test]
    fn a_corrupt_record_before_the_end_is_an_error() {
        let bytes = b"not json\n{\"seq\":1,\"ts_ms\":1,\"dir\":\"to_agent\",\"line\":\"x\"}\n";
        assert!(read_records(bytes.as_slice()).is_err());
    }

    #[test]
    fn whitespace_only_lines_are_skipped_on_read() {
        let bytes = b"  \n{\"seq\":1,\"ts_ms\":1,\"dir\":\"to_agent\",\"line\":\"x\"}\n\t\n";
        assert_eq!(read_records(bytes.as_slice()).unwrap().len(), 1);
    }

    #[test]
    fn the_file_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, journal) = journal();
        let mode = std::fs::metadata(journal.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn creating_over_an_old_journal_starts_a_new_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wire.jsonl");
        let mut first = Journal::create(&path).unwrap();
        first.append(Direction::ToAgent, "old").unwrap();
        let mut second = Journal::create(&path).unwrap();
        let appended = second.append(Direction::ToAgent, "new").unwrap();
        assert_eq!(appended.record.seq, 1);
        assert_eq!(std::fs::read(&path).unwrap(), appended.encoded.to_vec());
    }
}
