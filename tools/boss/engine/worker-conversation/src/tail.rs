//! Incremental reads of an append-only JSONL file another process writes.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

/// Bytes read at once; grows only for a single line longer than this.
const CHUNK_BYTES: u64 = 4 << 20;
/// Leading bytes remembered to notice a truncated and rewritten file. They
/// hold the first record's timestamp.
const HEAD_BYTES: usize = 96;

pub(crate) struct LineTail {
    path: PathBuf,
    offset: u64,
    head: Vec<u8>,
}

pub(crate) enum Chunk {
    /// Whole lines not returned before.
    Lines(Vec<u8>),
    /// The file was rewritten; the next read starts from its beginning.
    Replaced,
    /// Nothing new, or no file.
    Idle,
}

impl LineTail {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            head: Vec::new(),
        }
    }

    pub(crate) fn read(&mut self) -> io::Result<Chunk> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Chunk::Idle),
            Err(err) => return Err(err),
        };
        let len = file.metadata()?.len();
        let mut head = vec![0; self.head.len()];
        if len < self.offset || file.read_exact(&mut head).is_err() || head != self.head {
            self.offset = 0;
            self.head.clear();
            return Ok(Chunk::Replaced);
        }
        if len == self.offset {
            return Ok(Chunk::Idle);
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = Vec::new();
        let mut size = CHUNK_BYTES;
        loop {
            let wanted = size - bytes.len() as u64;
            file.by_ref().take(wanted).read_to_end(&mut bytes)?;
            if let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') {
                bytes.truncate(end + 1);
                break;
            }
            if (bytes.len() as u64) < size {
                // The final line is still being written.
                return Ok(Chunk::Idle);
            }
            size *= 2;
        }
        if self.offset == 0 {
            self.head = bytes[..bytes.len().min(HEAD_BYTES)].to_vec();
        }
        self.offset += bytes.len() as u64;
        Ok(Chunk::Lines(bytes))
    }
}
