//! Incremental native background-task scan cache for hang detection.
//!
//! Feeds `boss_engine_driver::background_tasks::BackgroundTaskCorrelation` from
//! `boss_transcript_tail::raw::read_contained_sync`, preserving the shared
//! crate's descriptor-verified containment, partial-line framing, and
//! same-inode truncate-and-regrow detection.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use boss_engine_driver::background_tasks::{BackgroundTaskCorrelation, BackgroundTaskHarness};
use boss_transcript_tail::raw;

use crate::build_wait_tracker::DEFAULT_BUILD_WAIT_HORIZON_SECS;

/// Bound on a single `read_contained_sync` chunk. Later chunks in the same
/// poll continue from the updated cursor until EOF.
const MAX_TRANSCRIPT_SCAN_BATCH_BYTES: usize = 64 * 1024 * 1024;

/// Whether the worker process is still alive.
///
/// Silence from a background task (an unwritten log, buffered output) is not
/// evidence that it exited, so only a positive signal produces `Exited`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundTaskLiveness {
    /// The worker process is confirmed alive.
    Alive,
    /// The worker process is confirmed dead.
    Exited,
    /// No pid was recorded; the per-task horizon alone bounds suppression.
    Unknown,
}

/// Retained correlation and `boss_transcript_tail` cursor for one execution.
#[derive(Debug, Default)]
struct BackgroundTaskScan {
    path: PathBuf,
    cursor: raw::Cursor,
    partial: Vec<u8>,
    correlation: BackgroundTaskCorrelation,
}

impl BackgroundTaskScan {
    fn reset(&mut self) {
        self.cursor = raw::Cursor::default();
        self.partial.clear();
        self.correlation.reset();
    }
}

/// Per-execution incremental scans so hang snapshots do not re-parse the
/// whole transcript on every call.
#[derive(Debug, Default)]
pub struct BackgroundTaskScanCache {
    /// One lock per execution, so one execution's first full transcript scan
    /// does not block every other execution's snapshot.
    scans: Mutex<HashMap<String, Arc<Mutex<BackgroundTaskScan>>>>,
    /// Verdicts the periodic hang sweep publishes for probe-free readers.
    verdicts: Mutex<Verdicts>,
}

#[derive(Debug, Default)]
struct Verdicts {
    live: HashSet<String>,
    agy_live: HashSet<String>,
    warned: HashSet<String>,
    observed: HashMap<String, (i64, bool)>,
}

impl BackgroundTaskScanCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn poll_with_probe<F>(
        &self,
        execution_id: &str,
        harness: BackgroundTaskHarness,
        path: &Path,
        containment_root: Option<&Path>,
        now_epoch: i64,
        probe: F,
    ) -> bool
    where
        F: FnOnce() -> BackgroundTaskLiveness,
    {
        let scan = Arc::clone(
            self.scans
                .lock()
                .expect("native background-task scan cache poisoned")
                .entry(execution_id.to_owned())
                .or_default(),
        );
        let mut scan = scan.lock().expect("native background-task scan poisoned");
        if scan.correlation.harness() != harness {
            scan.reset();
            scan.correlation = BackgroundTaskCorrelation::new(harness);
        }
        match poll_scan(
            &mut scan,
            path,
            containment_root,
            now_epoch,
            MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
            probe,
        ) {
            Some(live) => {
                self.verdicts
                    .lock()
                    .expect("background verdicts poisoned")
                    .observed
                    .insert(execution_id.to_owned(), (now_epoch, live));
                live
            }
            // Unreadable transcript, path outside the containment root, or an
            // untracked Claude background launch is not a fresh negative:
            // clear any prior observation so recovery stays indeterminate.
            None => {
                self.verdicts
                    .lock()
                    .expect("background verdicts poisoned")
                    .observed
                    .remove(execution_id);
                false
            }
        }
    }

    /// Fresh native evidence only: a stopped or failed scanner cannot hide a
    /// parked worker forever. The ordinary poll interval is ten seconds.
    pub fn has_live_run(&self, execution_id: &str, now: i64) -> bool {
        self.fresh_live_run(execution_id, now).unwrap_or(false)
    }

    /// Fresh native background-task verdict when a recent observation exists.
    /// Returns `None` when the run has never been scanned or the last
    /// observation is stale, so completion recovery treats missing evidence
    /// as indeterminate rather than zero descendants.
    pub fn fresh_live_run(&self, execution_id: &str, now: i64) -> Option<bool> {
        self.verdicts
            .lock()
            .expect("background verdicts poisoned")
            .observed
            .get(execution_id)
            .filter(|(observed, _)| now.saturating_sub(*observed) < 60)
            .map(|(_, live)| *live)
    }

    pub fn has_scanned_run(&self, execution_id: &str) -> bool {
        self.scans
            .lock()
            .expect("native background-task scan cache poisoned")
            .contains_key(execution_id)
    }

    /// Unfinished Antigravity launches seen by the last poll of `execution_id`,
    /// oldest first, as (key, launch time, daemon). Includes daemons and tasks
    /// past the hang horizon.
    pub fn running_launches(&self, execution_id: &str) -> Vec<(String, i64, bool)> {
        let scan = self
            .scans
            .lock()
            .expect("native background-task scan cache poisoned")
            .get(execution_id)
            .cloned();
        let Some(scan) = scan else {
            return Vec::new();
        };
        let scan = scan.lock().expect("native background-task scan poisoned");
        let mut launches: Vec<_> = scan.correlation.agy_running_launches().collect();
        launches.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        launches
    }

    /// Executions the last sweep found covered by a live background task.
    pub fn live_runs(&self) -> HashSet<String> {
        self.verdicts.lock().expect("background verdicts poisoned").live.clone()
    }

    /// Antigravity executions the last sweep found covered by a live
    /// background task. Only Antigravity uses this for `has_blocking_tool_poll`
    /// hang suppression on working runs.
    pub fn agy_live_runs(&self) -> HashSet<String> {
        self.verdicts
            .lock()
            .expect("background verdicts poisoned")
            .agy_live
            .clone()
    }

    pub fn replace_live_runs(&self, live: HashSet<String>) {
        self.verdicts.lock().expect("background verdicts poisoned").live = live;
    }

    pub fn replace_agy_live_runs(&self, agy_live: HashSet<String>) {
        self.verdicts.lock().expect("background verdicts poisoned").agy_live = agy_live;
    }

    /// True the first time `execution_id` is reported, so a persistent
    /// failure logs once instead of on every sweep.
    pub fn first_warning(&self, execution_id: &str) -> bool {
        self.verdicts
            .lock()
            .expect("background verdicts poisoned")
            .warned
            .insert(execution_id.to_owned())
    }

    pub fn forget(&self, execution_id: &str) {
        self.scans
            .lock()
            .expect("native background-task scan cache poisoned")
            .remove(execution_id);
        let mut verdicts = self.verdicts.lock().expect("background verdicts poisoned");
        verdicts.live.remove(execution_id);
        verdicts.agy_live.remove(execution_id);
        verdicts.observed.remove(execution_id);
        verdicts.warned.remove(execution_id);
    }
}

/// `None` when transcript ingest failed. `Some(false)` is a successful scan
/// that found no blocking task; `Some(true)` is a live blocking task.
fn poll_scan<F>(
    scan: &mut BackgroundTaskScan,
    path: &Path,
    containment_root: Option<&Path>,
    now_epoch: i64,
    max_batch_bytes: usize,
    probe: F,
) -> Option<bool>
where
    F: FnOnce() -> BackgroundTaskLiveness,
{
    if !ingest_transcript(scan, path, containment_root, max_batch_bytes, now_epoch) {
        return None;
    }
    // Each task is aged out on its own: an orphaned old task (a daemon, or a
    // completion in a shape the parser does not know) neither extends nor
    // revokes the suppression owed to a task launched since.
    let cutoff = now_epoch.saturating_sub(DEFAULT_BUILD_WAIT_HORIZON_SECS);
    if !scan.correlation.has_blocking_task_since(cutoff) {
        if scan.correlation.has_untracked_launch() {
            return None;
        }
        return Some(false);
    }
    match probe() {
        BackgroundTaskLiveness::Exited => Some(false),
        BackgroundTaskLiveness::Alive | BackgroundTaskLiveness::Unknown => Some(true),
    }
}

fn ingest_transcript(
    scan: &mut BackgroundTaskScan,
    path: &Path,
    containment_root: Option<&Path>,
    max_batch_bytes: usize,
    now_epoch: i64,
) -> bool {
    if scan.path != path {
        scan.reset();
        scan.path = path.to_path_buf();
    }
    let batch_bytes = max_batch_bytes.max(1);
    loop {
        let chunk = match raw::read_contained_sync(path, containment_root, &scan.cursor, batch_bytes) {
            Ok(chunk) => chunk,
            Err(_) => {
                scan.reset();
                return false;
            }
        };
        if chunk.replaced {
            scan.correlation.reset();
            scan.partial.clear();
        }
        scan.cursor = chunk.cursor;
        if !chunk.data.is_empty() {
            apply_bytes(scan, &chunk.data, now_epoch);
        }
        if chunk.eof {
            break;
        }
    }
    true
}

fn apply_bytes(scan: &mut BackgroundTaskScan, data: &[u8], now_epoch: i64) {
    scan.partial.extend_from_slice(data);
    let mut start = 0usize;
    for i in 0..scan.partial.len() {
        if scan.partial[i] == b'\n' {
            let line = String::from_utf8_lossy(&scan.partial[start..i]);
            scan.correlation.apply_line(&line, now_epoch);
            start = i + 1;
        }
    }
    if start > 0 {
        scan.partial.drain(..start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn unmatched_running_is_live_only_while_the_process_is_alive() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#,
                "\n",
            ),
        )
        .unwrap();
        let now = 1_700_000_000;
        let mut live_scan = BackgroundTaskScan::default();
        assert_eq!(
            poll_scan(
                &mut live_scan,
                &path,
                None,
                now,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            Some(true)
        );
        let mut exited_scan = BackgroundTaskScan::default();
        assert_eq!(
            poll_scan(
                &mut exited_scan,
                &path,
                None,
                now,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Exited,
            ),
            Some(false)
        );
    }

    #[test]
    fn unmatched_running_stops_suppressing_after_the_horizon() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":"2024-01-01T00:00:00Z","content":"Tool is running as a background task with task id: conv/task-1\n"}"#,
                "\n",
            ),
        )
        .unwrap();
        let mut scan = BackgroundTaskScan::default();
        let start = boss_engine_utils::iso8601::parse_iso8601_to_epoch("2024-01-01T00:00:00Z").unwrap();
        assert_eq!(
            poll_scan(&mut scan, &path, None, start, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(true)
        );
        assert_eq!(
            poll_scan(
                &mut scan,
                &path,
                None,
                start + DEFAULT_BUILD_WAIT_HORIZON_SECS,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            Some(false)
        );
    }

    #[test]
    fn incremental_scan_sees_launch_and_completion_on_opposite_sides_of_a_batch() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let padding = format!("{}\n", r#"{"type":"USER_INPUT","status":"DONE","content":"pad"}"#);
        let running = format!(
            "{}\n",
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#
        );
        let completion = format!(
            "{}\n",
            r#"{"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"[Message] sender=conv/task-1 content=Task id \"conv/task-1\" finished with result:\nok"}"#
        );
        let batch = 48usize;
        assert!(padding.len() > batch, "padding must straddle the batch");
        std::fs::write(&path, format!("{running}{padding}")).unwrap();
        let mut scan = BackgroundTaskScan::default();
        let now = 1_700_000_000;
        assert_eq!(
            poll_scan(&mut scan, &path, None, now, batch, || { BackgroundTaskLiveness::Alive }),
            Some(true)
        );
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(completion.as_bytes()).unwrap();
        drop(file);
        assert_eq!(
            poll_scan(&mut scan, &path, None, now, batch, || { BackgroundTaskLiveness::Alive }),
            Some(false)
        );
    }

    #[test]
    fn incremental_scan_sees_a_launch_past_the_first_batch() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let padding = format!("{}\n", r#"{"type":"USER_INPUT","status":"DONE","content":"pad"}"#);
        let running = format!(
            "{}\n",
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#
        );
        let batch = 48usize;
        assert!(padding.len() > batch);
        std::fs::write(&path, format!("{padding}{running}")).unwrap();
        let mut scan = BackgroundTaskScan::default();
        assert_eq!(
            poll_scan(&mut scan, &path, None, 1_700_000_000, batch, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(true)
        );
    }

    #[test]
    fn transcript_outside_containment_root_is_not_live() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside.jsonl");
        std::fs::write(
            &outside,
            concat!(
                r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#,
                "\n",
            ),
        )
        .unwrap();
        let cache = BackgroundTaskScanCache::new();
        assert!(!cache.poll_with_probe(
            "exec-out",
            BackgroundTaskHarness::Antigravity,
            &outside,
            Some(&root),
            1_700_000_000,
            || { BackgroundTaskLiveness::Alive }
        ));
        assert_eq!(
            cache.fresh_live_run("exec-out", 1_700_000_000),
            None,
            "failed ingest must not publish a negative observation"
        );
        let inside = root.join("inside.jsonl");
        std::fs::copy(&outside, &inside).unwrap();
        assert!(cache.poll_with_probe(
            "exec-in",
            BackgroundTaskHarness::Antigravity,
            &inside,
            Some(&root),
            1_700_000_000,
            || { BackgroundTaskLiveness::Alive }
        ));
        assert_eq!(cache.fresh_live_run("exec-in", 1_700_000_000), Some(true));
    }

    #[test]
    fn same_inode_truncate_and_regrow_resets_correlation() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let running = concat!(
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#,
            "\n",
        );
        std::fs::write(&path, running).unwrap();
        let mut scan = BackgroundTaskScan::default();
        let now = 1_700_000_000;
        assert_eq!(
            poll_scan(&mut scan, &path, None, now, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(true)
        );

        // Rewrite in place (same inode) to a larger file with no RUNNING row.
        let replacement = concat!(
            r#"{"type":"USER_INPUT","status":"DONE","content":"fresh session after truncate and regrow"}"#,
            "\n",
            r#"{"type":"PLANNER_RESPONSE","status":"DONE","content":"no background tasks here at all, longer than before"}"#,
            "\n",
        );
        assert!(replacement.len() >= running.len());
        std::fs::write(&path, replacement).unwrap();

        assert_eq!(
            poll_scan(&mut scan, &path, None, now, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(false)
        );
    }

    #[test]
    fn two_poll_partial_running_row_is_applied_once_when_completed() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let full_running = concat!(
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#,
            "\n",
        );
        let split = full_running.len() / 2;
        std::fs::write(&path, &full_running[..split]).unwrap();

        let mut scan = BackgroundTaskScan::default();
        let now = 1_700_000_000;
        assert_eq!(
            poll_scan(&mut scan, &path, None, now, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(false)
        );

        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&full_running.as_bytes()[split..]).unwrap();
        drop(file);

        assert_eq!(
            poll_scan(&mut scan, &path, None, now, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(true)
        );
    }

    #[test]
    fn two_poll_partial_completion_row_is_applied_once_when_completed() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let running = concat!(
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\n"}"#,
            "\n",
        );
        let completion = concat!(
            r#"{"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"[Message] sender=conv/task-1 content=Task id \"conv/task-1\" finished with result:\nok"}"#,
            "\n",
        );
        let split = completion.len() / 2;
        std::fs::write(&path, format!("{running}{}", &completion[..split])).unwrap();

        let mut scan = BackgroundTaskScan::default();
        let now = 1_700_000_000;
        assert_eq!(
            poll_scan(&mut scan, &path, None, now, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(true)
        );

        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&completion.as_bytes()[split..]).unwrap();
        drop(file);

        assert_eq!(
            poll_scan(&mut scan, &path, None, now, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(false)
        );
    }

    #[test]
    fn old_completed_task_followed_by_fresh_live_task_uses_fresh_horizon() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let t0 = "2024-01-01T00:00:00Z";
        let t_fresh = "2024-01-01T00:40:00Z";
        let t0_epoch = boss_engine_utils::iso8601::parse_iso8601_to_epoch(t0).unwrap();
        let t_fresh_epoch = boss_engine_utils::iso8601::parse_iso8601_to_epoch(t_fresh).unwrap();
        let transcript = format!(
            "{}\n{}\n{}\n",
            format_args!(
                r#"{{"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":"{t0}","content":"Tool is running as a background task with task id: conv/task-old\n"}}"#
            ),
            r#"{"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"[Message] sender=conv/task-old content=Task id \"conv/task-old\" finished with result:\nok"}"#,
            format_args!(
                r#"{{"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":"{t_fresh}","content":"Tool is running as a background task with task id: conv/task-new\n"}}"#
            ),
        );
        std::fs::write(&path, transcript).unwrap();

        let mut scan = BackgroundTaskScan::default();
        // Past old task's horizon (t0 + 2700), well within fresh task's horizon.
        let now = t0_epoch + DEFAULT_BUILD_WAIT_HORIZON_SECS + 60;
        assert!(now < t_fresh_epoch + DEFAULT_BUILD_WAIT_HORIZON_SECS);
        assert_eq!(
            poll_scan(&mut scan, &path, None, now, MAX_TRANSCRIPT_SCAN_BATCH_BYTES, || {
                BackgroundTaskLiveness::Alive
            },),
            Some(true)
        );
    }

    #[test]
    fn overlapping_tasks_age_out_individually() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let t0 = "2024-01-01T00:00:00Z";
        let t_second = "2024-01-01T00:40:00Z";
        let t0_epoch = boss_engine_utils::iso8601::parse_iso8601_to_epoch(t0).unwrap();
        let t_second_epoch = boss_engine_utils::iso8601::parse_iso8601_to_epoch(t_second).unwrap();
        let transcript = format!(
            "{}\n{}\n{}\n",
            format_args!(
                r#"{{"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":"{t0}","content":"Tool is running as a background task with task id: conv/task-1\n"}}"#
            ),
            format_args!(
                r#"{{"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":"{t_second}","content":"Tool is running as a background task with task id: conv/task-2\n"}}"#
            ),
            r#"{"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","content":"[Message] sender=conv/task-1 content=Task id \"conv/task-1\" finished with result:\nok"}"#,
        );
        std::fs::write(&path, transcript).unwrap();

        let mut scan = BackgroundTaskScan::default();
        let still_within_second = t0_epoch + DEFAULT_BUILD_WAIT_HORIZON_SECS + 60;
        assert!(still_within_second < t_second_epoch + DEFAULT_BUILD_WAIT_HORIZON_SECS);
        assert_eq!(
            poll_scan(
                &mut scan,
                &path,
                None,
                still_within_second,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            Some(true)
        );
        assert_eq!(
            poll_scan(
                &mut scan,
                &path,
                None,
                t_second_epoch + DEFAULT_BUILD_WAIT_HORIZON_SECS,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            Some(false)
        );
    }

    #[test]
    fn orphaned_old_task_does_not_disable_suppression_for_a_fresh_task() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        // task-old never completes; task-new is launched hours later.
        let transcript = format!(
            "{}\n{}\n",
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":"2024-01-01T00:00:00Z","content":"Tool is running as a background task with task id: conv/task-old\n"}"#,
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":"2024-01-01T03:00:00Z","content":"Tool is running as a background task with task id: conv/task-new\n"}"#,
        );
        std::fs::write(&path, transcript).unwrap();
        let fresh = boss_engine_utils::iso8601::parse_iso8601_to_epoch("2024-01-01T03:00:00Z").unwrap();
        let mut scan = BackgroundTaskScan::default();
        assert_eq!(
            poll_scan(
                &mut scan,
                &path,
                None,
                fresh + 60,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            Some(true)
        );
        // Once the fresh task also ages out, nothing is suppressed.
        assert_eq!(
            poll_scan(
                &mut scan,
                &path,
                None,
                fresh + DEFAULT_BUILD_WAIT_HORIZON_SECS,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            Some(false)
        );
    }

    #[test]
    fn daemon_running_row_does_not_hide_a_silent_model() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let transcript = format!(
            "{}\n{}\n",
            r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"engine","IsDaemon":true}}]}"#,
            r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: conv/task-1\nTask logs are available at: file:///tmp/daemon.log\n"}"#,
        );
        std::fs::write(&path, transcript).unwrap();
        let mut scan = BackgroundTaskScan::default();
        assert_eq!(
            poll_scan(
                &mut scan,
                &path,
                None,
                1_700_000_000,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            Some(false)
        );
    }

    #[test]
    fn failed_ingest_is_not_recorded_as_a_fresh_negative() {
        let dir = tempfile::TempDir::new().unwrap();
        let missing = dir.path().join("missing.jsonl");
        let mut scan = BackgroundTaskScan::default();
        assert_eq!(
            poll_scan(
                &mut scan,
                &missing,
                None,
                1_700_000_000,
                MAX_TRANSCRIPT_SCAN_BATCH_BYTES,
                || BackgroundTaskLiveness::Alive,
            ),
            None
        );
        let cache = BackgroundTaskScanCache::new();
        assert!(!cache.poll_with_probe(
            "exec-missing",
            BackgroundTaskHarness::Claude,
            &missing,
            None,
            1_700_000_000,
            || { BackgroundTaskLiveness::Alive }
        ));
        assert_eq!(cache.fresh_live_run("exec-missing", 1_700_000_000), None);
    }
}
