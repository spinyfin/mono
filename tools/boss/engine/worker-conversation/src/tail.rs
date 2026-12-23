//! Incremental reads of an append-only JSONL file another process writes.

use std::io;
use std::path::PathBuf;

use boss_transcript_tail::TailError;
use boss_transcript_tail::raw::{self, Cursor};

/// Bytes read from the file at once.
const CHUNK_BYTES: usize = 4 << 20;
/// Longest line returned. A longer one is skipped, so one record cannot make
/// the engine hold the file.
const MAX_LINE_BYTES: usize = 16 << 20;

pub(crate) struct LineTail {
    path: PathBuf,
    /// Directory the file must resolve inside.
    root: Option<PathBuf>,
    cursor: Cursor,
    /// The start of a line not yet terminated.
    partial: Vec<u8>,
    /// The rest of an over-long line is still to be passed over.
    skipping: bool,
}

pub(crate) enum Chunk {
    /// Whole lines not returned before.
    Lines(Vec<u8>),
    /// A line longer than [`MAX_LINE_BYTES`] was left out.
    TooLong,
    /// The file was rewritten; the next read starts from its beginning.
    Replaced,
    /// Nothing new, or no file.
    Idle,
}

impl LineTail {
    pub(crate) fn new(path: PathBuf, root: Option<PathBuf>) -> Self {
        Self {
            path,
            root,
            cursor: Cursor::default(),
            partial: Vec::new(),
            skipping: false,
        }
    }

    pub(crate) fn read(&mut self) -> io::Result<Chunk> {
        loop {
            let chunk = match raw::read_contained_sync(&self.path, self.root.as_deref(), &self.cursor, CHUNK_BYTES) {
                Ok(chunk) => chunk,
                Err(TailError::Io(err)) if err.kind() == io::ErrorKind::NotFound => return Ok(Chunk::Idle),
                Err(err) => return Err(io::Error::other(err)),
            };
            if chunk.replaced {
                self.cursor = Cursor::default();
                self.partial.clear();
                self.skipping = false;
                return Ok(Chunk::Replaced);
            }
            self.cursor = chunk.cursor;
            let mut data = chunk.data;
            if data.is_empty() {
                return Ok(Chunk::Idle);
            }
            if self.skipping {
                let Some(end) = data.iter().position(|byte| *byte == b'\n') else {
                    continue;
                };
                data.drain(..=end);
                self.skipping = false;
            }
            self.partial.append(&mut data);
            if let Some(end) = self.partial.iter().rposition(|byte| *byte == b'\n') {
                let rest = self.partial.split_off(end + 1);
                return Ok(Chunk::Lines(std::mem::replace(&mut self.partial, rest)));
            }
            if self.partial.len() > MAX_LINE_BYTES {
                self.partial = Vec::new();
                self.skipping = true;
                return Ok(Chunk::TooLong);
            }
        }
    }
}
