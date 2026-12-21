//! Process-wide captured-log buffer.
//!
//! Exactly one module per test binary may own the global tracing subscriber
//! (`set_global_default` is once-only), so every test that reads captured logs
//! goes through this one.

use std::io;
use std::sync::{Arc, Mutex, OnceLock};

use tracing_subscriber::fmt::MakeWriter;

/// Bytes written by the process-wide tracing subscriber after [`install`].
#[derive(Clone)]
pub struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    /// Lock the captured byte buffer.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.0.lock().expect("shared log buffer poisoned")
    }
}

struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl io::Write for SharedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("shared log buffer poisoned")
            .extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct SharedMakeWriter(Arc<Mutex<Vec<u8>>>);

impl<'a> MakeWriter<'a> for SharedMakeWriter {
    type Writer = SharedWriter;
    fn make_writer(&'a self) -> Self::Writer {
        SharedWriter(self.0.clone())
    }
}

/// Install the process-wide tracing subscriber and return the shared buffer.
///
/// Later calls return the same buffer; `set_global_default` is attempted once.
pub fn install() -> SharedBuffer {
    static BUFFER: OnceLock<SharedBuffer> = OnceLock::new();
    BUFFER
        .get_or_init(|| {
            let buffer = SharedBuffer(Arc::new(Mutex::new(Vec::new())));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(SharedMakeWriter(buffer.0.clone()))
                .with_ansi(false)
                .with_target(false)
                .with_max_level(tracing::Level::TRACE)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            buffer
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_captures_a_trace_line() {
        let buffer = install();
        let start = buffer.lock().len();
        tracing::info!(run_id = "run-capture", "fixture log line");
        let captured = String::from_utf8(buffer.lock()[start..].to_vec()).expect("utf8 log capture");
        assert!(
            captured.contains("fixture log line"),
            "captured logs must include the emitted line: {captured:?}"
        );
        assert!(
            captured.contains("run-capture"),
            "captured logs must include the run_id field: {captured:?}"
        );
    }
}
