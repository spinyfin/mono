//! Sweep occupants before release and removal; refuse removal when verification fails.
//! Working-directory ownership catches detached tools after re-parenting.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use workspace_procs::{ReapReport, Scope, SpareReason, WorkspaceProcessTable, reap};

use crate::app::errors::{CubeError, Result};
use crate::audit;

/// How long a release or removal waits for `SIGTERM` to take effect before
/// escalating to `SIGKILL`. Short: everything a run leaves behind is a tool
/// subprocess or a test binary, not a service with state to flush, and a
/// release is on the engine's completion path.
pub(super) const TEARDOWN_GRACE: Duration = Duration::from_secs(2);

/// Which cube operation asked for the sweep, for the log and audit lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SweepPhase {
    Release,
    Expire,
    Lease,
    SetupFailed,
    Remove,
}

impl SweepPhase {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Expire => "expire",
            Self::Lease => "lease",
            Self::SetupFailed => "setup_failed",
            Self::Remove => "remove",
        }
    }
}

/// Kill every process a run left inside `workspace_path` and report what
/// happened, retaining verification failures and partial signal reports.
pub(super) fn sweep_workspace_processes(
    table: &dyn WorkspaceProcessTable,
    workspace_id: &str,
    workspace_path: &Path,
    phase: SweepPhase,
) -> ReapReport {
    sweep_scope(table, workspace_id, &Scope::for_workspace(workspace_path), phase)
}

fn sweep_scope(table: &dyn WorkspaceProcessTable, workspace_id: &str, scope: &Scope, phase: SweepPhase) -> ReapReport {
    let report = match reap(table, scope, TEARDOWN_GRACE) {
        Ok(report) => report,
        Err(err) => {
            eprintln!(
                "warning: cube {}: {workspace_id}: could not read the process table to sweep {:?}: {err}",
                phase.as_str(),
                scope.paths,
            );
            ReapReport {
                error: Some(err.to_string()),
                ..ReapReport::default()
            }
        }
    };
    for sent in &report.signalled {
        eprintln!(
            "cube {}: {workspace_id}: killed leftover process {}",
            phase.as_str(),
            sent.describe(),
        );
    }
    for survivor in &report.survivors {
        eprintln!(
            "warning: cube {}: {workspace_id}: pid {} ({}) survived SIGKILL; {}",
            phase.as_str(),
            survivor.process.pid,
            survivor.process.command,
            survivor.ownership.describe(),
        );
    }
    for spared in report.spared.iter().filter(|_| phase == SweepPhase::Remove) {
        eprintln!(
            "cube {}: {workspace_id}: left pid {} ({}) alone: {}",
            phase.as_str(),
            spared.process.pid,
            spared.process.command,
            spared.reason.describe(),
        );
    }
    report
}

/// A refused removal retains its complete sweep for auditing and diagnostics.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub(super) struct RemovalRefusal {
    pub(super) error: CubeError,
    pub(super) report: ReapReport,
}

/// Sweep before a directory removal, and refuse the removal when anything
/// owned is still alive afterwards.
pub(super) fn ensure_no_live_processes(
    table: &dyn WorkspaceProcessTable,
    workspace_id: &str,
    workspace_path: &Path,
) -> std::result::Result<ReapReport, Box<RemovalRefusal>> {
    ensure_scope(
        table,
        workspace_id,
        workspace_path,
        &Scope::for_workspace(workspace_path),
    )
}

fn ensure_scope(
    table: &dyn WorkspaceProcessTable,
    workspace_id: &str,
    workspace_path: &Path,
    scope: &Scope,
) -> std::result::Result<ReapReport, Box<RemovalRefusal>> {
    let report = sweep_scope(table, workspace_id, scope, SweepPhase::Remove);
    let siblings = sibling_summary(&report);
    if report.is_clean() && siblings.is_empty() {
        return Ok(report);
    }
    // Named survivors are a known hazard; an inspection failure with none is
    // an unverified directory, which reads differently and is retried.
    let verification_error = report.verification_error();
    let error = match &verification_error {
        Some(error) if report.survivors.is_empty() && siblings.is_empty() => CubeError::WorkspaceUnverified {
            path: workspace_path.to_path_buf(),
            error: error.clone(),
        },
        _ => CubeError::WorkspaceBusy {
            path: workspace_path.to_path_buf(),
            processes: [report.survivor_summary(), siblings]
                .into_iter()
                .filter(|summary| !summary.is_empty())
                .collect::<Vec<_>>()
                .join(", "),
        },
    };
    Err(Box::new(RemovalRefusal { error, report }))
}

/// [`ensure_no_live_processes`] for callers that only propagate the error. A
/// refusal still carries the partial signal report, so `on_refusal` receives
/// it first (to audit the signals that were sent before verification failed).
pub(super) fn ensure_no_live_processes_or(
    table: &dyn WorkspaceProcessTable,
    workspace_id: &str,
    workspace_path: &Path,
    on_refusal: impl FnOnce(&ReapReport),
) -> Result<ReapReport> {
    ensure_no_live_processes(table, workspace_id, workspace_path).map_err(|refusal| {
        on_refusal(&refusal.report);
        refusal.error
    })
}

/// Sweep a staged leftover whose original path has since been re-minted for a
/// new workspace. Only the staged tree is swept: the Bazel output base derived
/// from the original path now belongs to the new checkout, so it must not be
/// followed or signalled.
pub(super) fn ensure_reused_leftover_removal(
    table: &dyn WorkspaceProcessTable,
    workspace_id: &str,
    staged: &Path,
    on_refusal: impl FnOnce(&ReapReport),
) -> Result<ReapReport> {
    let mut scope = Scope::for_workspace(staged);
    scope.include_bazel_output_bases = false;
    ensure_scope(table, workspace_id, staged, &scope).map_err(|refusal| {
        on_refusal(&refusal.report);
        refusal.error
    })
}

/// Keep the original Bazel identity while matching cwd only against the staged tree.
pub(super) fn ensure_staged_removal(
    table: &dyn WorkspaceProcessTable,
    workspace_id: &str,
    staged: &Path,
    original: &Path,
    on_refusal: impl FnOnce(&ReapReport),
) -> Result<ReapReport> {
    let mut scope = Scope::for_workspace(staged);
    scope.bazel_workspace_paths.push(original.to_path_buf());
    ensure_scope(table, workspace_id, staged, &scope).map_err(|refusal| {
        on_refusal(&refusal.report);
        refusal.error
    })
}

/// Read-only occupancy verification for expired leases and prospective claims.
/// Expiry alone does not prove that a holder has stopped working.
pub(super) fn inspect_workspace_processes(table: &dyn WorkspaceProcessTable, workspace_path: &Path) -> ReapReport {
    match workspace_procs::scan(table, &Scope::for_workspace(workspace_path)) {
        Ok(scan) => ReapReport {
            unknown_cwd: scan.unknown_cwd,
            survivors: scan.owned,
            spared: scan.spared,
            passes: 1,
            ..ReapReport::default()
        },
        Err(error) => ReapReport {
            error: Some(error.to_string()),
            ..ReapReport::default()
        },
    }
}

/// One read of the process table, classified against any number of
/// workspaces. A lease checks every free workspace of a repo while holding the
/// repo lock; listing the table once keeps that cost independent of the pool
/// size.
pub(super) struct ProcessSnapshot<'a> {
    table: &'a dyn WorkspaceProcessTable,
    processes: std::result::Result<Vec<workspace_procs::LiveProcess>, String>,
}

impl<'a> ProcessSnapshot<'a> {
    pub(super) fn capture(table: &'a dyn WorkspaceProcessTable) -> Self {
        Self {
            table,
            processes: table.list().map_err(|error| error.to_string()),
        }
    }

    pub(super) fn warn_verification(&self) {
        match &self.processes {
            Err(error) => eprintln!(
                "warning: cube lease: could not list running processes; occupancy gating unavailable: {error}"
            ),
            Ok(processes) if processes.iter().any(|p| p.cwd.is_none()) => eprintln!(
                "warning: cube lease: unknown working directories block removal verification; lease gating uses readable processes"
            ),
            _ => {}
        }
    }

    /// Read-only occupancy of one workspace, as of the capture.
    pub(super) fn inspect(&self, workspace_path: &Path) -> ReapReport {
        match &self.processes {
            Ok(processes) => {
                match workspace_procs::scan_processes(self.table, processes, &Scope::for_workspace(workspace_path)) {
                    Ok(scan) => ReapReport {
                        unknown_cwd: scan.unknown_cwd,
                        survivors: scan.owned,
                        spared: scan.spared,
                        passes: 1,
                        ..ReapReport::default()
                    },
                    Err(error) => ReapReport {
                        error: Some(error.to_string()),
                        ..ReapReport::default()
                    },
                }
            }
            Err(error) => ReapReport {
                error: Some(error.clone()),
                ..ReapReport::default()
            },
        }
    }
}

/// Whether a read-only inspection found a live holder. An unreadable process
/// table is a fact about the host, not about this workspace: it is reported
/// but never treated as occupancy, so one unreadable process cannot take every
/// workspace out of circulation.
pub(super) fn is_occupied(report: &ReapReport) -> bool {
    !report.survivors.is_empty()
}

/// Caller siblings remain alive deliberately, but still prevent directory removal.
fn sibling_summary(report: &ReapReport) -> String {
    report
        .spared
        .iter()
        .filter(|spared| spared.reason == SpareReason::SweeperSibling)
        .map(|spared| format!("{} ({})", spared.process.pid, spared.process.command))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether the sweep did anything worth an audit line.
pub(super) fn sweep_is_noteworthy(report: &ReapReport, phase: SweepPhase) -> bool {
    !report.signalled.is_empty()
        || !report.survivors.is_empty()
        || !sibling_summary(report).is_empty()
        || (phase == SweepPhase::Remove && !report.spared.is_empty())
        || report.error.is_some()
        || (phase == SweepPhase::Remove && !report.unknown_cwd.is_empty())
}

/// The sweep as audit-log / `--json` fields.
pub(super) fn sweep_json(report: &ReapReport) -> Value {
    json!({
        "error": report.error,
        "unknown_cwd": report.unknown_cwd,
        "killed": report
            .signalled
            .iter()
            .map(|s| json!({
                "pid": s.pid,
                "command": s.command,
                "argv": s.argv,
                "age_secs": s.age_secs,
                "signal": s.signal.as_str(),
                "owned_by": s.ownership.describe(),
            }))
            .collect::<Vec<_>>(),
        "survivors": report
            .survivors
            .iter()
            .map(|s| json!({
                "pid": s.process.pid,
                "command": s.process.command,
                "argv": s.process.argv_summary(),
                "owned_by": s.ownership.describe(),
            }))
            .collect::<Vec<_>>(),
        "spared": report
            .spared
            .iter()
            .map(|s| json!({
                "pid": s.process.pid,
                "command": s.process.command,
                "reason": s.reason.describe(),
            }))
            .collect::<Vec<_>>(),
    })
}

/// Audit a removal- or retention-time sweep that killed something or left a
/// survivor; a quiet sweep is the normal case and not worth a line. `refused`
/// is always derived from the sweep so every phase reports it identically.
pub(super) fn audit_sweep(
    database_path: Option<&Path>,
    repo: &str,
    workspace_id: &str,
    phase: &str,
    sweep: &ReapReport,
) {
    if !sweep_is_noteworthy(sweep, SweepPhase::Remove) {
        return;
    }
    audit!(
        database_path,
        "workspace.processes_reaped",
        repo = repo,
        workspace_id = workspace_id,
        phase = phase,
        refused = !sweep.is_clean() || !sibling_summary(sweep).is_empty(),
        processes = sweep_json(sweep),
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use workspace_procs::Signal;
    use workspace_procs_testing::{StaticProcessTable, fake_process};

    use super::*;

    const WS: &str = "/pool/mono-agent-007";

    fn table() -> StaticProcessTable {
        let mut server = fake_process(60, 1, "java", Some(WS));
        server.argv = vec!["bazel(mono-agent-007)".into()];
        StaticProcessTable::new(
            vec![
                fake_process(40, 1, "zsh", Some(WS)),
                fake_process(41, 40, "sh", Some(WS)),
                server,
                fake_process(80, 1, "other", Some("/elsewhere")),
            ],
            900,
        )
    }

    #[test]
    fn release_sweep_kills_occupants_spares_the_bazel_server_and_reports_them() {
        let table = table();
        let report = sweep_workspace_processes(&table, "mono-agent-007", Path::new(WS), SweepPhase::Release);
        assert_eq!(report.killed_pids(), vec![40, 41]);
        assert!(report.is_clean());
        assert!(table.is_alive(60));
        assert!(table.is_alive(80));
        assert!(sweep_is_noteworthy(&report, SweepPhase::Remove));
        let json = sweep_json(&report);
        assert_eq!(json["killed"].as_array().unwrap().len(), 2);
        assert_eq!(json["killed"][0]["pid"], 40);
        assert_eq!(json["killed"][0]["signal"], "SIGTERM");
        assert_eq!(json["spared"][0]["pid"], 60);
        assert!(json["survivors"].as_array().unwrap().is_empty());
    }

    #[test]
    fn removal_proceeds_once_a_term_resistant_occupant_is_killed() {
        let table = table();
        table.ignore_term(40);
        let report = ensure_no_live_processes(&table, "mono-agent-007", Path::new(WS)).unwrap();
        assert_eq!(
            table.signals(),
            vec![(40, Signal::Term), (41, Signal::Term), (40, Signal::Kill)]
        );
        assert!(report.is_clean());
        assert_eq!(report.killed_pids(), vec![40, 41]);
    }

    #[test]
    fn removal_is_refused_while_an_occupant_survives_sigkill() {
        let table = table();
        table.immortal(40);
        let err = ensure_no_live_processes(&table, "mono-agent-007", Path::new(WS)).unwrap_err();
        match &err.error {
            CubeError::WorkspaceBusy { path, processes } => {
                assert_eq!(path, Path::new(WS));
                assert_eq!(processes, "40 (zsh)");
            }
            other => panic!("unexpected error {other:?}"),
        }
        assert!(table.is_alive(40), "cube does not pretend a survivor is gone");
        assert!(!table.is_alive(41));
        assert!(table.signals().contains(&(40, Signal::Kill)));
    }

    #[test]
    fn removal_error_names_the_survivors() {
        let report = ReapReport {
            survivors: vec![workspace_procs::OwnedProcess {
                process: fake_process(40, 1, "zsh", Some(WS)),
                ownership: workspace_procs::Ownership::WorkingDirectory {
                    inside: PathBuf::from(WS),
                },
            }],
            ..ReapReport::default()
        };
        let err = CubeError::WorkspaceBusy {
            path: PathBuf::from(WS),
            processes: report.survivor_summary(),
        };
        let text = err.to_string();
        assert!(text.contains("40 (zsh)"), "{text}");
        assert!(text.contains(WS), "{text}");
    }

    #[test]
    fn lease_inspection_never_signals_an_active_holder() {
        let table = table();
        let report = inspect_workspace_processes(&table, Path::new(WS));
        assert!(!report.is_clean());
        assert_eq!(report.survivor_summary(), "40 (zsh), 41 (sh)");
        assert!(table.signals().is_empty());
        assert!(table.is_alive(40));
    }

    #[test]
    fn warm_server_is_quiet_except_on_removal() {
        let mut server = fake_process(60, 1, "java", Some(WS));
        server.argv = vec!["bazel(test)".into()];
        let table = StaticProcessTable::new(vec![server], 900);
        let report = inspect_workspace_processes(&table, Path::new(WS));
        assert!(report.is_clean());
        for phase in [
            SweepPhase::Lease,
            SweepPhase::Expire,
            SweepPhase::Release,
            SweepPhase::SetupFailed,
        ] {
            assert!(!sweep_is_noteworthy(&report, phase));
        }
        assert!(sweep_is_noteworthy(&report, SweepPhase::Remove));
    }

    #[test]
    fn a_quiet_workspace_is_not_noteworthy() {
        let table = table();
        let report = sweep_workspace_processes(
            &table,
            "mono-agent-008",
            Path::new("/pool/mono-agent-008"),
            SweepPhase::Remove,
        );
        assert!(!sweep_is_noteworthy(&report, SweepPhase::Remove));
        assert!(table.signals().is_empty());
        ensure_no_live_processes(&table, "mono-agent-008", Path::new("/pool/mono-agent-008")).unwrap();
    }
}

#[cfg(test)]
mod verification_tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use workspace_procs::{LiveProcess, Signal};
    use workspace_procs_testing::{StaticProcessTable, fake_process};

    struct FailingTable {
        inner: StaticProcessTable,
        calls: AtomicUsize,
        fail_at: usize,
    }
    impl WorkspaceProcessTable for FailingTable {
        fn list(&self) -> io::Result<Vec<LiveProcess>> {
            if self.calls.fetch_add(1, Ordering::SeqCst) >= self.fail_at {
                Err(io::Error::other("process list unavailable"))
            } else {
                self.inner.list()
            }
        }
        fn snapshot(&self, pid: i32) -> io::Result<LiveProcess> {
            self.inner.snapshot(pid)
        }
        fn signal(&self, pid: i32, signal: Signal) -> io::Result<()> {
            self.inner.signal(pid, signal)
        }
        fn own_pid(&self) -> i32 {
            900
        }
    }
    fn failing(fail_at: usize) -> FailingTable {
        FailingTable {
            inner: StaticProcessTable::new(vec![fake_process(40, 1, "tool", Some("/pool/test"))], 900),
            calls: AtomicUsize::new(0),
            fail_at,
        }
    }
    #[test]
    fn removal_refuses_initial_and_post_term_scan_failures() {
        for fail_at in [0, 1, 2] {
            let error = ensure_no_live_processes(&failing(fail_at), "test", Path::new("/pool/test")).unwrap_err();
            assert!(error.to_string().contains("process list unavailable"), "{error}");
            assert!(
                matches!(error.error, CubeError::WorkspaceUnverified { .. }),
                "an inspection failure is not a survivor: {error}"
            );
            assert!(!error.to_string().contains("after SIGTERM and SIGKILL"), "{error}");
        }
    }
    #[test]
    fn one_listing_classifies_every_workspace_and_never_signals() {
        let mut other = fake_process(50, 1, "tool", Some("/pool/b"));
        other.argv = vec!["tool".into()];
        let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", Some("/pool/a")), other], 900);
        let snapshot = ProcessSnapshot::capture(&table);
        assert_eq!(snapshot.inspect(Path::new("/pool/a")).survivor_summary(), "40 (tool)");
        assert_eq!(snapshot.inspect(Path::new("/pool/b")).survivor_summary(), "50 (tool)");
        assert!(snapshot.inspect(Path::new("/pool/c")).is_clean());
        assert!(table.signals().is_empty());
    }
    #[test]
    fn unknown_cwd_preserves_named_occupancy_and_only_blocks_removal() {
        let table = StaticProcessTable::new(
            vec![
                fake_process(40, 1, "holder", Some("/pool/a")),
                fake_process(50, 1, "unreadable", None),
            ],
            900,
        );
        let snapshot = ProcessSnapshot::capture(&table);
        let occupied = snapshot.inspect(Path::new("/pool/a"));
        assert!(is_occupied(&occupied));
        assert_eq!(occupied.survivor_summary(), "40 (holder)");
        let free = snapshot.inspect(Path::new("/pool/b"));
        assert!(!is_occupied(&free));
        assert_eq!(free.unknown_cwd, vec![50]);
        assert!(free.error.is_none());
        assert!(!sweep_is_noteworthy(&free, SweepPhase::Release));
        let released = sweep_workspace_processes(&table, "b", Path::new("/pool/b"), SweepPhase::Release);
        assert_eq!(released.unknown_cwd, vec![50]);
        assert!(!sweep_is_noteworthy(&released, SweepPhase::Release));
        assert!(sweep_is_noteworthy(&released, SweepPhase::Remove));
        assert_eq!(sweep_json(&released)["unknown_cwd"], json!([50]));
        assert!(table.signals().is_empty());
        let refusal = ensure_no_live_processes(&table, "b", Path::new("/pool/b")).unwrap_err();
        assert!(matches!(refusal.error, CubeError::WorkspaceUnverified { .. }));
        assert!(table.signals().is_empty());
    }

    #[test]
    fn an_unreadable_table_is_reported_but_is_not_occupancy() {
        let table = failing(0);
        let snapshot = ProcessSnapshot::capture(&table);
        let report = snapshot.inspect(Path::new("/pool/test"));
        assert!(!report.is_clean());
        assert!(!is_occupied(&report));
        assert_eq!(report.error.as_deref(), Some("process list unavailable"));
    }
    #[test]
    fn post_term_failure_retains_signal_audit() {
        let report = ensure_no_live_processes(&failing(1), "test", Path::new("/pool/test"))
            .unwrap_err()
            .report;
        assert_eq!(report.killed_pids(), vec![40]);
        assert!(report.error.is_some());
        assert!(sweep_is_noteworthy(&report, SweepPhase::Remove));
        assert_eq!(sweep_json(&report)["error"], "process list unavailable");
    }
    #[test]
    fn reused_leftover_sweep_ignores_the_reused_workspaces_bazel_output_base() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let staged = root.join(".removing-ws");
        let base = root.join("cache/base");
        std::fs::create_dir_all(&staged).unwrap();
        std::os::unix::fs::symlink(base.join("execroot/_main/bazel-out"), staged.join("bazel-out")).unwrap();
        let original = root.join("ws");
        let table = StaticProcessTable::new(
            vec![
                fake_process(40, 1, "output-base-occupant", base.join("sandbox").to_str()),
                fake_process(50, 1, "new-holder", original.to_str()),
                fake_process(70, 1, "staged-holder", staged.to_str()),
            ],
            900,
        );
        let report = ensure_reused_leftover_removal(&table, "ws", &staged, |_| {}).unwrap();
        assert_eq!(report.killed_pids(), vec![70]);
        assert!(table.is_alive(40), "the reused workspace owns the output base now");
        assert!(table.is_alive(50));

        // Control: the non-reused staged removal still follows the output base.
        let table = StaticProcessTable::new(
            vec![fake_process(
                40,
                1,
                "output-base-occupant",
                base.join("sandbox").to_str(),
            )],
            900,
        );
        let report = ensure_staged_removal(&table, "ws", &staged, &original, |_| {}).unwrap();
        assert_eq!(report.killed_pids(), vec![40]);
    }
    #[test]
    fn caller_sibling_is_audited_and_blocks_removal_without_being_signalled() {
        let table = StaticProcessTable::new(
            vec![
                fake_process(900, 901, "cube", Some("/elsewhere")),
                fake_process(901, 1, "shell", Some("/elsewhere")),
                fake_process(902, 901, "loop", Some("/pool/test")),
                fake_process(903, 901, "helper", Some("/elsewhere")),
            ],
            900,
        );
        let released = sweep_workspace_processes(&table, "test", Path::new("/pool/test"), SweepPhase::Release);
        assert!(released.is_clean());
        assert!(sweep_is_noteworthy(&released, SweepPhase::Release));
        assert_eq!(sweep_json(&released)["spared"][0]["pid"], 902);
        let refusal = ensure_no_live_processes(&table, "test", Path::new("/pool/test")).unwrap_err();
        assert!(matches!(refusal.error, CubeError::WorkspaceBusy { .. }));
        assert!(refusal.to_string().contains("902 (loop)"));
        assert!(!refusal.to_string().contains("903"));
        assert!(table.is_alive(902));
        assert!(table.signals().is_empty());
    }

    #[test]
    fn spared_server_is_noteworthy_on_removal() {
        let mut server = fake_process(60, 1, "java", Some("/pool/test"));
        server.argv = vec!["bazel(test)".into()];
        let table = StaticProcessTable::new(vec![server], 900);
        let report = ensure_no_live_processes(&table, "test", Path::new("/pool/test")).unwrap();
        assert!(sweep_is_noteworthy(&report, SweepPhase::Remove));
        assert_eq!(sweep_json(&report)["spared"][0]["pid"], 60);
    }
}
