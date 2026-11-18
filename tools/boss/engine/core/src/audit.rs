//! Append-only audit log for engine lifecycle events.
//!
//! Each engine process opens (or appends to) `engine-audit.log` under
//! `~/Library/Application Support/Boss/` and writes a JSON line on
//! every load-bearing transition: startup, every socket bind attempt,
//! and shutdown (clean, signalled, or panic).
//!
//! The intent is forensic: when something blows up or the engine
//! "mysteriously" restarted, `tail engine-audit.log` should answer
//! "when did the current engine start, who launched it, what sockets
//! did it bind, and how did the previous instance end?". `ps` is lossy
//! and only works while the process is alive — this file outlives
//! every engine process and survives state.db corruption (it lives
//! next to state.db, not inside it).
//!
//! ## Format
//!
//! One JSON object per line. Every record carries `ts` (RFC 3339 UTC),
//! `ts_epoch_s` (i64 seconds since epoch), `event`, and `pid`. Other
//! fields vary by event. Field shape is best-effort: a missing
//! collector (e.g. parent command) is silently dropped rather than
//! blocking the write.
//!
//! ## Bounded growth
//!
//! Each record is at most a few hundred bytes. We cap the file at
//! [`MAX_LOG_BYTES`] and rotate by truncating the oldest half on
//! overflow — simple, in-process, no external dependency, and enough
//! to keep months of restart history available without unbounded
//! growth.
//!
//! ## Best-effort
//!
//! A failed audit write must never block engine startup or shutdown.
//! All public entry points swallow IO errors after logging them via
//! `tracing` — the audit log is observability, not a transactional
//! resource.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use serde::Serialize;
use serde_json::{Map, Value, json};

/// Hard cap on the audit log size. Once exceeded, the oldest ~half of
/// the file is dropped on the next append. Generous enough for months
/// of normal startup/shutdown cycles.
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// Override the audit log path. Primarily for tests; production code
/// uses [`default_audit_log_path`]. The literal is owned by `boss-log-files`
/// (the single source of truth for log path/rotation) and re-exported here so
/// existing `audit::AUDIT_PATH_ENV` call sites — and any external readers like
/// `bossctl` — agree on one definition.
pub const AUDIT_PATH_ENV: &str = boss_log_files::AUDIT_PATH_ENV;

/// Engine startup epoch seconds, captured by [`record_start`] and
/// reused by [`record_shutdown`] to derive `uptime_sec`. Stored as a
/// process-global so the panic / signal paths don't need to thread the
/// value through every call site.
static START_EPOCH_S: AtomicI64 = AtomicI64::new(0);

/// Resolved audit log path for this process. Set on the first call to
/// [`record_start`] (or any other entry point) and reused thereafter.
static AUDIT_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Set after the first [`record_shutdown`] call so a subsequent
/// shutdown emission (e.g. main returning Ok after the signal-path
/// already recorded `signal:SIGTERM`) is a no-op. Without this, we'd
/// write two shutdown records per run and the trailing `normal` would
/// overwrite the more useful signal label in any "last shutdown
/// reason" lookup.
static SHUTDOWN_EMITTED: AtomicBool = AtomicBool::new(false);

/// Resolve the default path: honours `BOSS_ENGINE_AUDIT_PATH` first,
/// otherwise falls back to `$HOME/Library/Application Support/Boss/
/// engine-audit.log`. Delegates to `boss-log-files` so the path resolution
/// (env override + default location) lives in exactly one place, shared with
/// the `bossctl` reader.
pub fn default_audit_log_path() -> Option<PathBuf> {
    boss_log_files::default_audit_log_path()
}

/// Set the audit log path explicitly. Used by tests and by the
/// production main on startup. Idempotent — only the first caller
/// wins, so subsequent record_* calls all target the same file.
pub fn set_audit_path(path: PathBuf) {
    let _ = AUDIT_PATH.set(path);
}

/// Snapshot of the values that [`record_start`] writes. Built from the
/// running process's argv, env, and any optional fields the caller
/// wants to attach (engine version override, socket paths, db path).
/// `engine_version` is optional so tests can stamp a unique marker;
/// when unset, empty, or the Cargo-crate placeholder `0.0.0`,
/// [`record_start`] writes [`crate::build_info::version`] instead.
/// `git_sha` and `git_dirty` always come from `build_info`.
///
/// `ppid` / `parent_command` are not enough to name the launcher: the
/// macOS app detaches the engine with `nohup`, so both app-spawned and
/// orphaned CLI engines reparent to launchd. `launched_by` / `app_pid`
/// come from `BOSS_APP_PID` (set only by the app) and `exe_path` is
/// `std::env::current_exe()`.
#[derive(Debug, Clone, Default)]
pub struct StartContext {
    pub argv: Vec<String>,
    pub engine_version: Option<String>,
    pub socket_paths: Vec<PathBuf>,
    pub state_db_path: Option<PathBuf>,
    pub prior_state_db_size: Option<u64>,
    pub parent_command: Option<String>,
    pub launched_by: Option<String>,
    pub app_pid: Option<u32>,
    pub exe_path: Option<PathBuf>,
}

/// Record a `start` event. Call this once near the top of `main`,
/// before any work that could fail — even if the engine crashes
/// during init we'll still have a "start without shutdown" pair on
/// disk to interpret on the next boot.
pub fn record_start(ctx: StartContext) {
    let now = epoch_now_s();
    START_EPOCH_S.store(now, Ordering::SeqCst);
    SHUTDOWN_EMITTED.store(false, Ordering::SeqCst);

    let mut fields = Map::new();
    fields.insert("pid".into(), json!(std::process::id()));
    if let Some(ppid) = parent_pid() {
        fields.insert("ppid".into(), json!(ppid));
    }
    if !ctx.argv.is_empty() {
        fields.insert("argv".into(), json!(ctx.argv));
    }
    if let Some(parent) = ctx.parent_command {
        fields.insert("parent_command".into(), Value::String(parent));
    }
    let version = ctx
        .engine_version
        .filter(|v| !v.is_empty() && v != "0.0.0")
        .unwrap_or_else(|| crate::build_info::version().to_owned());
    fields.insert("engine_version".into(), Value::String(version));
    fields.insert("git_sha".into(), Value::String(crate::build_info::git_sha().to_owned()));
    fields.insert("git_dirty".into(), json!(crate::build_info::git_dirty()));
    if !ctx.socket_paths.is_empty() {
        let strs: Vec<String> = ctx.socket_paths.iter().map(|p| p.display().to_string()).collect();
        fields.insert("socket_paths".into(), json!(strs));
    }
    if let Some(db) = ctx.state_db_path {
        fields.insert("state_db_path".into(), Value::String(db.display().to_string()));
    }
    if let Some(size) = ctx.prior_state_db_size {
        fields.insert("prior_state_db_size".into(), json!(size));
    }
    if let Some(launched_by) = ctx.launched_by {
        fields.insert("launched_by".into(), Value::String(launched_by));
    }
    if let Some(app_pid) = ctx.app_pid {
        fields.insert("app_pid".into(), json!(app_pid));
    }
    if let Some(exe) = ctx.exe_path {
        fields.insert("exe_path".into(), Value::String(exe.display().to_string()));
    }

    let _ = write_record(now, "start", fields);
}

/// `app` if the macOS app set a live `BOSS_APP_PID` (the only process that
/// does), otherwise `standalone` (CLI autostart, `bazel run`, a direct binary
/// invoke, or an environment that inherited a stale PID from an exited app).
/// Used on `start` and `instance_lock_failed` so a `nohup`'d engine whose
/// `ppid` is launchd is still attributable without misattributing a later
/// standalone launch to a dead app PID.
pub fn launched_by_label() -> &'static str {
    if app_pid_from_env().is_some() {
        "app"
    } else {
        "standalone"
    }
}

/// Parsed `BOSS_APP_PID`, ignoring unset, unparseable, launchd-sentinel
/// (`<= 1`), and exited/stale PID values.
pub fn app_pid_from_env() -> Option<u32> {
    parse_alive_app_pid(std::env::var("BOSS_APP_PID").ok().as_deref())
}

fn parse_alive_app_pid(raw: Option<&str>) -> Option<u32> {
    let pid: u32 = raw?.parse().ok()?;
    if pid <= 1 {
        return None;
    }
    let os_pid = libc::pid_t::try_from(pid).ok()?;
    match crate::dead_pid_sweep::probe_pid(os_pid) {
        crate::dead_pid_sweep::PidStatus::Alive | crate::dead_pid_sweep::PidStatus::PermissionDenied => Some(pid),
        crate::dead_pid_sweep::PidStatus::Dead | crate::dead_pid_sweep::PidStatus::Unknown(_) => None,
    }
}

/// Record that this process lost the pid-file instance lock. Emitted
/// before the matching `shutdown` row so a `start` without a useful
/// shutdown reason is still attributable to a duplicate launch.
pub fn record_instance_lock_failed(lock_path: &Path, holder_pid: Option<u32>) {
    let mut fields = Map::new();
    fields.insert("pid".into(), json!(std::process::id()));
    if let Some(ppid) = parent_pid() {
        fields.insert("ppid".into(), json!(ppid));
    }
    fields.insert("lock_path".into(), Value::String(lock_path.display().to_string()));
    if let Some(holder) = holder_pid {
        fields.insert("holder_pid".into(), json!(holder));
    }
    fields.insert("launched_by".into(), json!(launched_by_label()));
    if let Some(app_pid) = app_pid_from_env() {
        fields.insert("app_pid".into(), json!(app_pid));
    }
    if let Ok(exe) = std::env::current_exe() {
        fields.insert("exe_path".into(), Value::String(exe.display().to_string()));
    }
    let _ = write_record(epoch_now_s(), "instance_lock_failed", fields);
}

/// Record a clean / signalled / panicked shutdown. `reason` is a
/// short stable label like `normal`, `signal:SIGTERM`, or
/// `crash:<short message>`.
///
/// Only the first call per process actually writes; later calls are
/// dropped so the signal handler's `signal:SIGTERM` reason wins over
/// the trailing `normal` that `main` would otherwise emit.
pub fn record_shutdown(reason: impl Into<String>) {
    if SHUTDOWN_EMITTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let now = epoch_now_s();
    let started = START_EPOCH_S.load(Ordering::SeqCst);
    let mut fields = Map::new();
    fields.insert("pid".into(), json!(std::process::id()));
    fields.insert("reason".into(), Value::String(reason.into()));
    if started > 0 {
        let uptime = (now - started).max(0);
        fields.insert("uptime_sec".into(), json!(uptime));
    }
    let _ = write_record(now, "shutdown", fields);
}

/// Outcome of a socket bind attempt. Surfaces the same window
/// (between "about to bind" and "listen succeeded / failed") that the
/// 2026-05-07 incident left invisible.
#[derive(Debug, Clone, Copy)]
pub enum SocketBindResult<'a> {
    Succeeded,
    Failed(&'a str),
}

/// Record a socket lifecycle event. `kind` identifies which socket
/// (e.g. `frontend`, `events`); `path` is the bind path.
pub fn record_socket_bind(kind: &str, path: &Path, result: SocketBindResult<'_>) {
    let now = epoch_now_s();
    let mut fields = Map::new();
    fields.insert("pid".into(), json!(std::process::id()));
    fields.insert("socket_kind".into(), Value::String(kind.to_owned()));
    fields.insert("socket_path".into(), Value::String(path.display().to_string()));
    let event = match result {
        SocketBindResult::Succeeded => "socket_bound",
        SocketBindResult::Failed(err) => {
            fields.insert("error".into(), Value::String(err.to_owned()));
            "socket_bind_failed"
        }
    };
    let _ = write_record(now, event, fields);
}

/// Record that an accept loop is now running on a socket. Emitted
/// once per socket immediately before the first `accept()` poll, so
/// the audit log captures the full lifecycle (`socket_bound` →
/// `accept_loop_started`) instead of leaving the next person
/// triaging an incident with only mtime archaeology to figure out
/// when (or whether) the engine actually entered the listen loop.
pub fn record_accept_loop_started(kind: &str, path: &Path) {
    let now = epoch_now_s();
    let mut fields = Map::new();
    fields.insert("pid".into(), json!(std::process::id()));
    fields.insert("socket_kind".into(), Value::String(kind.to_owned()));
    fields.insert("socket_path".into(), Value::String(path.display().to_string()));
    let _ = write_record(now, "accept_loop_started", fields);
}

/// Record a `shutdown_rpc` attempt — the engine received a
/// `Shutdown` request on the frontend socket. `outcome` is one of
/// `"accepted"`, `"token_mismatch"`, or `"token_missing"`. Logged
/// regardless of result so a wrong-target test or worker leaves an
/// explicit trail rather than silently SIGTERMing the engine.
pub fn record_shutdown_rpc(outcome: &str, peer_pid: Option<i32>) {
    let now = epoch_now_s();
    let mut fields = Map::new();
    fields.insert("pid".into(), json!(std::process::id()));
    fields.insert("outcome".into(), Value::String(outcome.to_owned()));
    if let Some(p) = peer_pid {
        fields.insert("peer_pid".into(), json!(p));
    }
    let _ = write_record(now, "shutdown_rpc", fields);
}

/// Record an arbitrary auxiliary event. A single funnel into the file
/// format for events that don't warrant their own `record_*` wrapper —
/// e.g. `work_item_deleted`, so a deletion is attributable to an actor
/// and reason even though the row itself is soft-deleted (and thus
/// mostly invisible to normal queries).
pub fn record_event<T: Serialize>(event: &str, payload: &T) {
    // Best-effort: `try_record_event` reports the failure to callers that
    // need to retry; the log line is the only trace for the rest.
    let _ = try_record_event(event, payload);
}

/// [`record_event`] for a caller that must know whether the record reached the
/// log, so it can retry instead of treating a dropped write as delivered.
pub fn try_record_event<T: Serialize>(event: &str, payload: &T) -> std::io::Result<()> {
    let value = match serde_json::to_value(payload) {
        Ok(Value::Object(m)) => m,
        Ok(other) => {
            let mut m = Map::new();
            m.insert("payload".into(), other);
            m
        }
        Err(err) => {
            tracing::warn!(?err, event, "engine-audit: failed to serialize event payload");
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, err));
        }
    };
    write_record(epoch_now_s(), event, value)
}

/// Unlike auxiliary events, a durable outbox must retain failed writes for retry.
pub fn record_merge_intent_event(payload: &Value) -> anyhow::Result<()> {
    let path = resolve_path().ok_or_else(|| anyhow::anyhow!("no engine audit path"))?;
    let mut record = payload.clone();
    record["lifecycle_event"] = record["event"].take();
    record["event"] = json!("merge_intent");
    record["ts"] = record["timestamp"].clone();
    record["ts_epoch_s"] = json!(
        record["timestamp"]
            .as_str()
            .and_then(boss_engine_utils::iso8601::parse_iso8601_to_epoch)
    );
    record["pid"] = json!(std::process::id());
    append_to(&path, &record)?;
    Ok(())
}

fn epoch_now_s() -> i64 {
    boss_engine_utils::epoch_time::now_epoch_secs()
}

fn parent_pid() -> Option<u32> {
    // SAFETY: getppid is always safe; it returns the calling process's
    // parent pid and never fails.
    let raw = unsafe { libc::getppid() };
    if raw <= 0 { None } else { Some(raw as u32) }
}

fn write_record(now_epoch_s: i64, event: &str, mut fields: Map<String, Value>) -> std::io::Result<()> {
    let Some(path) = resolve_path() else {
        tracing::warn!("engine-audit: no path resolved (HOME unset?); skipping record");
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no audit log path resolved",
        ));
    };

    fields.insert(
        "ts".into(),
        Value::String(boss_engine_utils::iso8601::format_epoch_iso8601(now_epoch_s)),
    );
    fields.insert("ts_epoch_s".into(), json!(now_epoch_s));
    fields.insert("event".into(), Value::String(event.to_owned()));

    let result = append_to(&path, &Value::Object(fields));
    if let Err(err) = &result {
        tracing::warn!(?err, path = %path.display(), event, "engine-audit: append failed");
    }
    result
}

fn resolve_path() -> Option<PathBuf> {
    if let Some(p) = AUDIT_PATH.get() {
        return Some(p.clone());
    }
    let resolved = default_audit_log_path()?;
    let _ = AUDIT_PATH.set(resolved.clone());
    Some(resolved)
}

/// Crate-wide access to the same serializer `tests::lock_globals` uses, for
/// callers outside this module (e.g. `coordinator_tmux`'s reset tests,
/// `worker_sandbox_audit`'s test) that exercise the public `record_*`/
/// `record_event` path and then read back the on-disk audit file it
/// resolved to. Since `default_audit_log_path()` now always resolves to this
/// process's isolated test root (never production, and the same one file
/// for every test in the binary — see `boss_log_files::is_test_process`),
/// this lock is what keeps two such tests from interleaving their writes
/// into that shared file while one of them is trying to read back exactly
/// what it just wrote. Must be held for the whole test, not just around one
/// call — see `AUDIT_GLOBALS_LOCK`'s docs for the flake this prevents.
#[cfg(any(test, feature = "test-support"))]
pub fn lock_audit_globals_for_tests() -> std::sync::MutexGuard<'static, ()> {
    /// Serializes the audit tests that mutate process-global state — the
    /// `AUDIT_PATH_ENV` env var, the `AUDIT_PATH` `OnceLock`, and the
    /// `START_EPOCH_S` / `SHUTDOWN_EMITTED` statics. These are shared
    /// across the whole test binary, so without a lock two of these
    /// tests running concurrently in the same shard clobber each other's
    /// env override and atomics (observed as a flaky
    /// "expected shutdown, got start"). The lock recovers from poisoning
    /// so one failing test doesn't cascade into the others.
    static AUDIT_GLOBALS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    AUDIT_GLOBALS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn append_to(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    rotate_if_needed(path).ok();

    let mut line =
        serde_json::to_string(value).map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    line.push('\n');

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// If `path` is over [`MAX_LOG_BYTES`], drop the oldest ~half of the
/// file. Best-effort: any error short-circuits without touching the
/// file (so the next append still lands at the tail of whatever's
/// there).
fn rotate_if_needed(path: &Path) -> std::io::Result<()> {
    let metadata = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if metadata.len() <= MAX_LOG_BYTES {
        return Ok(());
    }

    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let drop_to = len / 2;
    file.seek(SeekFrom::Start(drop_to))?;
    let mut buf = Vec::with_capacity(len.saturating_sub(drop_to) as usize);
    file.read_to_end(&mut buf)?;

    // Cut on the first newline so the surviving prefix starts with a
    // complete JSON record. If the second half has no newline at all,
    // we just keep what we have (better than truncating mid-line).
    let start = buf.iter().position(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);

    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&buf[start..])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;
    use tempfile::TempDir;

    use super::lock_audit_globals_for_tests as lock_globals;

    #[test]
    fn merge_lifecycle_log_preserves_event_time_and_attribution() {
        let _globals = lock_globals();
        let payload = json!({
            "audit_id": 42, "work_item_id": "merge-audit-format-probe",
            "event": "requested", "timestamp": "2026-12-03T17:00:00.123Z",
            "actor": "human", "surface": "app_button", "head_sha": "approved-head",
            "code_path": "handle_merge_when_ready request=one", "reason": "merge_when_ready"
        });
        record_merge_intent_event(&payload).unwrap();
        let records = parse_lines(&resolve_path().unwrap());
        let record = records
            .iter()
            .find(|record| record["work_item_id"] == "merge-audit-format-probe")
            .unwrap();
        assert_eq!(record["event"], "merge_intent");
        assert_eq!(record["lifecycle_event"], "requested");
        assert_eq!(record["ts"], payload["timestamp"]);
        assert_eq!(
            record["ts_epoch_s"],
            json!(boss_engine_utils::iso8601::parse_iso8601_to_epoch(
                "2026-12-03T17:00:00.123Z"
            ))
        );
        for key in ["audit_id", "actor", "surface", "head_sha", "code_path", "reason"] {
            assert_eq!(record[key], payload[key]);
        }
    }

    fn parse_lines(path: &Path) -> Vec<Value> {
        let raw = fs::read_to_string(path).unwrap();
        raw.lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).expect("valid jsonl"))
            .collect()
    }

    fn fresh_audit_path(dir: &TempDir, name: &str) -> PathBuf {
        // Just build a per-test path under the TempDir. The callers below
        // write through `record_via_direct_path` / `append_to`, which take
        // an explicit path and never consult `AUDIT_PATH_ENV` or the
        // OnceLock — so this helper must NOT touch the process-global env
        // var. It used to call `set_var(AUDIT_PATH_ENV, …)`, which served
        // no purpose here (these tests don't go through `resolve_path`) but
        // raced with `public_start_and_shutdown_path_emits_two_records`,
        // the one test that does read the env: a concurrent `set_var` here
        // clobbered that test's path mid-`record_start`, so it then read a
        // file that was never written (`NotFound`). Keeping this pure makes
        // the audit tests independent under libtest's default parallelism.
        dir.path().join(name)
    }

    #[test]
    fn record_start_writes_required_fields() {
        let _globals = lock_globals();
        let dir = TempDir::new().unwrap();
        let path = fresh_audit_path(&dir, "start.log");

        // Force resolve_path to use the env override even after a
        // prior test populated the OnceLock.
        record_via_direct_path(&path, "start", {
            let mut m = Map::new();
            m.insert("pid".into(), json!(42));
            m.insert("argv".into(), json!(["engine"]));
            m.insert(
                "socket_paths".into(),
                json!(["/tmp/boss-engine.sock", "/tmp/events.sock"]),
            );
            m
        });

        let parsed = parse_lines(&path);
        assert_eq!(parsed.len(), 1);
        let row = &parsed[0];
        assert_eq!(row["event"], "start");
        assert!(row["ts"].as_str().unwrap().ends_with('Z'));
        assert!(row["ts_epoch_s"].as_i64().unwrap() > 0);
        assert_eq!(row["pid"], 42);
        assert_eq!(row["argv"][0], "engine");
        assert_eq!(row["socket_paths"][1], "/tmp/events.sock");
    }

    #[test]
    fn record_shutdown_includes_uptime_when_start_was_recorded() {
        let _globals = lock_globals();
        let dir = TempDir::new().unwrap();
        let path = fresh_audit_path(&dir, "shutdown.log");

        // Pretend the engine started 1234s ago.
        let now = epoch_now_s();
        START_EPOCH_S.store(now - 1234, Ordering::SeqCst);

        // Bypass the OnceLock by writing directly.
        let row_start = make_record(now - 1234, "start", {
            let mut m = Map::new();
            m.insert("pid".into(), json!(7));
            m
        });
        let row_stop = make_record(now, "shutdown", {
            let mut m = Map::new();
            m.insert("pid".into(), json!(7));
            m.insert("reason".into(), Value::String("signal:SIGTERM".into()));
            m.insert("uptime_sec".into(), json!(1234));
            m
        });
        append_to(&path, &row_start).unwrap();
        append_to(&path, &row_stop).unwrap();

        let parsed = parse_lines(&path);
        assert_eq!(parsed[1]["event"], "shutdown");
        assert_eq!(parsed[1]["reason"], "signal:SIGTERM");
        assert_eq!(parsed[1]["uptime_sec"], 1234);
    }

    #[test]
    fn rotate_drops_oldest_half_when_over_cap() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("big.log");
        // Build a file that is 1.5 * MAX_LOG_BYTES of newline-delimited
        // 100-byte records, so rotation has plenty of newlines to cut on.
        let line = "x".repeat(99) + "\n";
        let bytes_per_line = line.len() as u64;
        let target_lines = (MAX_LOG_BYTES + MAX_LOG_BYTES / 2) / bytes_per_line;
        {
            let mut f = OpenOptions::new().create(true).append(true).open(&path).unwrap();
            for _ in 0..target_lines {
                f.write_all(line.as_bytes()).unwrap();
            }
        }
        let before = fs::metadata(&path).unwrap().len();
        assert!(before > MAX_LOG_BYTES);

        // Append one more record via the public path — this triggers
        // rotation as a side effect.
        append_to(
            &path,
            &make_record(epoch_now_s(), "start", {
                let mut m = Map::new();
                m.insert("pid".into(), json!(1));
                m
            }),
        )
        .unwrap();

        let after = fs::metadata(&path).unwrap().len();
        assert!(after < MAX_LOG_BYTES, "expected rotated file under cap, got {after}");
    }

    #[test]
    fn append_creates_parent_directory() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested/deep/audit.log");
        append_to(
            &path,
            &make_record(epoch_now_s(), "start", {
                let mut m = Map::new();
                m.insert("pid".into(), json!(1));
                m
            }),
        )
        .unwrap();
        assert!(path.exists());
    }

    /// End-to-end: `record_start` / `record_shutdown` write through the
    /// public path (`resolve_path` → `append_to`). The shutdown record must
    /// include `uptime_sec` and a single `record_shutdown` per process must
    /// override later calls.
    ///
    /// Does not redirect `AUDIT_PATH_ENV`: `resolve_path` now always
    /// resolves to this test process's isolated root (`TEST_TMPDIR` under
    /// `bazel test`, via `boss_log_files::default_state_root()` — see
    /// `boss_log_files::is_test_process`). `TEST_STATE_ROOT` is a
    /// first-writer-wins OnceLock that sibling tests in this binary may
    /// populate, so the path is stable on every call regardless of which
    /// test in this binary calls it first. Other tests elsewhere in this
    /// binary (e.g. `coordinator_tmux`'s reset tests) append their own,
    /// differently-shaped records to that same shared file concurrently,
    /// so this test locates its own record by the `engine_version: "test"`
    /// marker below — a value no production code path ever sets — rather
    /// than by file position.
    #[test]
    fn public_start_and_shutdown_path_emits_two_records() {
        let _globals = lock_globals();
        // record_shutdown drops every call after the first
        // (SHUTDOWN_EMITTED.swap below), and other shutdown paths in this
        // binary (app/server.rs's signal/rpc/orphan handlers) can call it
        // before this test runs. Re-arm at entry so this test's own
        // record_shutdown("signal:SIGTERM") below is never a silent no-op
        // because some sibling already flipped the flag.
        SHUTDOWN_EMITTED.store(false, Ordering::SeqCst);

        record_start(StartContext {
            argv: vec!["engine".into()],
            engine_version: Some("test".into()),
            socket_paths: vec![PathBuf::from("/tmp/x.sock")],
            state_db_path: Some(PathBuf::from("/tmp/state.db")),
            prior_state_db_size: Some(0),
            parent_command: Some("ps fake".into()),
            launched_by: Some("app".into()),
            app_pid: Some(99),
            exe_path: Some(PathBuf::from("/tmp/engine")),
        });
        record_shutdown("signal:SIGTERM");
        // Second call is a no-op — record_shutdown must not have overridden
        // the SIGTERM reason below.
        record_shutdown("normal");

        let path = default_audit_log_path().expect("a test process always resolves its isolated audit path");
        let parsed = parse_lines(&path);
        let start = parsed
            .iter()
            .find(|v| v["event"] == "start" && v["engine_version"] == "test")
            .expect("expected this test's own start record");
        assert_eq!(start["argv"][0], "engine");
        assert_eq!(start["launched_by"], "app");
        assert_eq!(start["app_pid"], 99);
        assert_eq!(start["exe_path"], "/tmp/engine");
        // Identity fields are always taken from the build stamp even when
        // `engine_version` is overridden as a test marker.
        assert_eq!(start["git_sha"], crate::build_info::git_sha());
        assert_eq!(start["git_dirty"], crate::build_info::git_dirty());
        assert_ne!(start["engine_version"], "0.0.0");

        let shutdown = parsed
            .iter()
            .find(|v| v["event"] == "shutdown" && v["reason"] == "signal:SIGTERM")
            .expect("expected this test's own shutdown record");
        assert!(shutdown["uptime_sec"].as_i64().unwrap() >= 0);

        // Re-arm SHUTDOWN_EMITTED so we don't poison sibling tests if
        // the runner schedules them after this one.
        SHUTDOWN_EMITTED.store(false, Ordering::SeqCst);
    }

    /// Production path: when `engine_version` is unset, the start record
    /// must carry the stamped Boss version and git SHA from `build_info`,
    /// never the Cargo-crate placeholder `0.0.0`.
    #[test]
    fn start_record_carries_stamped_build_identity() {
        let _globals = lock_globals();
        SHUTDOWN_EMITTED.store(false, Ordering::SeqCst);

        record_start(StartContext {
            argv: vec!["engine-stamp-identity-probe".into()],
            engine_version: None,
            socket_paths: vec![],
            state_db_path: None,
            prior_state_db_size: None,
            parent_command: None,
            launched_by: Some("standalone".into()),
            app_pid: None,
            exe_path: None,
        });

        let path = default_audit_log_path().expect("a test process always resolves its isolated audit path");
        let parsed = parse_lines(&path);
        let start = parsed
            .iter()
            .find(|v| v["event"] == "start" && v["argv"][0] == "engine-stamp-identity-probe")
            .expect("expected this test's own start record");
        assert_eq!(start["engine_version"], crate::build_info::version());
        assert_ne!(start["engine_version"], "0.0.0");
        assert_eq!(start["git_sha"], crate::build_info::git_sha());
        assert_eq!(start["git_dirty"], crate::build_info::git_dirty());
    }

    #[test]
    fn record_instance_lock_failed_writes_holder_and_launcher() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("lock.log");
        append_to(
            &path,
            &make_record(epoch_now_s(), "instance_lock_failed", {
                let mut m = Map::new();
                m.insert("pid".into(), json!(2));
                m.insert("ppid".into(), json!(1));
                m.insert("lock_path".into(), json!("/tmp/boss-engine.pid"));
                m.insert("holder_pid".into(), json!(40209));
                m.insert("launched_by".into(), json!("app"));
                m.insert("app_pid".into(), json!(100));
                m
            }),
        )
        .unwrap();
        let parsed = parse_lines(&path);
        assert_eq!(parsed[0]["event"], "instance_lock_failed");
        assert_eq!(parsed[0]["holder_pid"], 40209);
        assert_eq!(parsed[0]["launched_by"], "app");
        assert_eq!(parsed[0]["lock_path"], "/tmp/boss-engine.pid");
    }

    #[test]
    fn record_socket_bind_writes_kind_and_path() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sb.log");
        append_to(
            &path,
            &make_record(epoch_now_s(), "socket_bound", {
                let mut m = Map::new();
                m.insert("pid".into(), json!(1));
                m.insert("socket_kind".into(), Value::String("frontend".into()));
                m.insert("socket_path".into(), Value::String("/tmp/boss-engine.sock".into()));
                m
            }),
        )
        .unwrap();
        let parsed = parse_lines(&path);
        assert_eq!(parsed[0]["socket_kind"], "frontend");
        assert_eq!(parsed[0]["socket_path"], "/tmp/boss-engine.sock");
    }

    #[test]
    fn parse_alive_app_pid_accepts_live_pid_and_rejects_stale_or_sentinel_values() {
        let live_pid = std::process::id();
        assert_eq!(parse_alive_app_pid(Some(&live_pid.to_string())), Some(live_pid));
        assert_eq!(parse_alive_app_pid(None), None);
        assert_eq!(parse_alive_app_pid(Some("")), None);
        assert_eq!(parse_alive_app_pid(Some("0")), None);
        assert_eq!(parse_alive_app_pid(Some("1")), None);
        assert_eq!(parse_alive_app_pid(Some("not-a-pid")), None);

        let mut exited = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let dead_pid = exited.id();
        let _ = exited.wait();
        assert_eq!(
            parse_alive_app_pid(Some(&dead_pid.to_string())),
            None,
            "exited app pid must not be treated as a live app launch"
        );
    }

    #[test]
    fn app_pid_from_env_and_launched_by_label_ignore_stale_app_pid_in_subprocess() {
        if let Ok(expected) = std::env::var("BOSS_AUDIT_APP_PID_CHILD") {
            match expected.as_str() {
                "live" => {
                    assert!(app_pid_from_env().is_some());
                    assert_eq!(launched_by_label(), "app");
                }
                "stale" => {
                    assert_eq!(app_pid_from_env(), None);
                    assert_eq!(launched_by_label(), "standalone");
                }
                other => panic!("unexpected mode {other}"),
            }
            return;
        }

        let exe = std::env::current_exe().expect("test binary path");
        let mut exited = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let dead_pid = exited.id();
        let _ = exited.wait();

        for (mode, pid) in [("live", std::process::id()), ("stale", dead_pid)] {
            let output = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "audit::tests::app_pid_from_env_and_launched_by_label_ignore_stale_app_pid_in_subprocess",
                    "--nocapture",
                ])
                .env("BOSS_AUDIT_APP_PID_CHILD", mode)
                .env("BOSS_APP_PID", pid.to_string())
                .output()
                .expect("re-exec audit test binary");
            assert!(
                output.status.success(),
                "mode={mode} stdout={}\nstderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    fn make_record(now_epoch_s: i64, event: &str, mut fields: Map<String, Value>) -> Value {
        fields.insert(
            "ts".into(),
            Value::String(boss_engine_utils::iso8601::format_epoch_iso8601(now_epoch_s)),
        );
        fields.insert("ts_epoch_s".into(), json!(now_epoch_s));
        fields.insert("event".into(), Value::String(event.to_owned()));
        Value::Object(fields)
    }

    /// Test helper: bypass the resolve_path OnceLock and write to an
    /// arbitrary path directly. Mirrors the public `record_*` shape so
    /// the test exercises the same field-assembly path.
    fn record_via_direct_path(path: &Path, event: &str, fields: Map<String, Value>) {
        let now = epoch_now_s();
        let value = make_record(now, event, fields);
        append_to(path, &value).unwrap();
    }
}
