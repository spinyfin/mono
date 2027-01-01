//! Process-wide SQL statement recorder for query-plan regression tests.
//!
//! Zero-overhead when inactive: [`record_stmt`] checks a single relaxed
//! `AtomicBool` before touching any lock or calling into SQLite.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use rusqlite::ffi;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORDED: LazyLock<Mutex<BTreeMap<String, RecordedStatement>>> = LazyLock::new(Mutex::default);
static ATTRIBUTIONS: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Mutex::default);

/// One distinct parameterized SQL statement observed during a recording window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedStatement {
    /// SQL text with collapsed whitespace, never bound parameter values.
    pub sql: String,
    /// First `file:line` connection hold caller that executed this statement.
    pub caller: String,
    /// First RPC verb or background task attribution that executed this statement.
    pub attribution: String,
}

/// Active recording guard. Stops recording when dropped.
pub struct StatementRecorder {
    _private: (),
}

impl StatementRecorder {
    /// Begin recording every SQL statement executed on any work DB connection
    /// in this process. Intended for dedicated integration test binaries.
    pub fn start() -> Self {
        RECORDED.lock().unwrap_or_else(|p| p.into_inner()).clear();
        ATTRIBUTIONS.lock().unwrap_or_else(|p| p.into_inner()).clear();
        ACTIVE.store(true, Ordering::Release);
        Self { _private: () }
    }

    /// Snapshot all distinct statements recorded so far, sorted by SQL text.
    pub fn snapshot(&self) -> Vec<RecordedStatement> {
        RECORDED
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Snapshot every distinct caller/background attribution that executed at
    /// least one statement during this recording window (including sweeps that
    /// reused SQL already recorded by another caller).
    pub fn seen_attributions(&self) -> Vec<String> {
        ATTRIBUTIONS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

impl Drop for StatementRecorder {
    fn drop(&mut self) {
        ACTIVE.store(false, Ordering::Release);
    }
}

/// Fast-path check so inactive callers allocate nothing in the trace hook.
#[inline]
pub(super) fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Called from `read_volume::statement_finished`. Returns immediately unless a
/// [`StatementRecorder`] is alive.
///
/// # Safety
///
/// `stmt` must be a live `sqlite3_stmt` on a connection owned by this thread.
pub(super) unsafe fn record_stmt(stmt: *mut ffi::sqlite3_stmt, caller: &str, attribution: &str) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: `stmt` is live for the duration of the trace callback.
    let ptr = unsafe { ffi::sqlite3_sql(stmt) };
    if ptr.is_null() {
        return;
    }
    // SAFETY: SQLite returns a NUL-terminated UTF-8 statement string.
    let raw = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    let sql = normalize_sql(&raw);
    if sql.is_empty() {
        return;
    }
    let mut map = RECORDED.lock().unwrap_or_else(|p| p.into_inner());
    map.entry(sql.clone()).or_insert_with(|| RecordedStatement {
        sql,
        caller: caller.to_owned(),
        attribution: attribution.to_owned(),
    });
    drop(map);
    let mut attrs = ATTRIBUTIONS.lock().unwrap_or_else(|p| p.into_inner());
    if !attribution.is_empty() {
        attrs.insert(attribution.to_owned());
    }
    attrs.insert(caller.to_owned());
}

fn normalize_sql(raw: &str) -> String {
    let mut stripped = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            stripped.push(b as char);
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    stripped.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
        } else if b == b'\'' {
            in_single = true;
            stripped.push('\'');
            i += 1;
        } else if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            stripped.push(' ');
        } else if b.is_ascii_whitespace() {
            if !stripped.ends_with(' ') && !stripped.is_empty() {
                stripped.push(' ');
            }
            i += 1;
        } else {
            // Preserve UTF-8 multi-byte characters verbatim.
            let ch = raw[i..].chars().next().unwrap();
            stripped.push(ch);
            i += ch.len_utf8();
        }
    }
    stripped.trim_end().to_owned()
}
