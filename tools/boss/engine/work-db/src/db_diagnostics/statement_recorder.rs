//! Process-wide SQL statement recorder for query-plan regression tests.
//!
//! Zero-overhead when inactive: [`record_stmt`] checks a single relaxed
//! `AtomicBool` before touching any lock or calling into SQLite.
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use rusqlite::ffi;

static ACTIVE: AtomicBool = AtomicBool::new(false);
static RECORDED: LazyLock<Mutex<BTreeMap<String, RecordedStatement>>> = LazyLock::new(Mutex::default);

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
}

fn normalize_sql(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}
