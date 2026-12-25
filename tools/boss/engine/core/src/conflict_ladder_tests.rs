use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use boss_protocol::{ConflictRulesView, FrontendEvent};
use tempfile::tempdir;
use tokio::sync::Mutex;

use super::*;
use crate::test_support::*;
use crate::work::{
    ConflictResolution, ConflictResolutionInsertInput, PendingMergeCheck, WorkDb, WorkItem, WorkItemPatch,
};
use boss_execution_contracts::RebaseOutcome;
use boss_host_execution::types::{CubeRepoHandle, CubeWorkspaceLease};

#[path = "conflict_workspace_tests.rs"]
mod workspace_tests;

#[path = "conflict_ladder_freshness_tests.rs"]
mod freshness;

/// What the scripted cube double's `rebase_workspace` returns.
#[derive(Clone)]
enum Script {
    CleanPushed,
    CleanUnpushed,
    Conflicts(Vec<String>),
    EnsureRepoErrors,
    RebaseErrors,
    GotoDivergence,
    GotoRetryable,
    GotoUnclassified,
}

/// Configurable [`CubeClient`] double for the rung-1 harness. Records the
/// gotos it was asked for and the leases it released so tests can assert the
/// workspace is always cleaned up.
///
/// Constructed via the `new`/`with_*` associated functions below rather than
/// the generated builder — `#[derive(bon::Builder)]` is present solely to
/// satisfy the project's giant-struct convention (7 named fields).
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct ScriptCube {
    script: Script,
    /// What `verify_deletion_tripwire` should report. Empty
    /// (the default via [`Self::new`]) means "clean" — no network call is
    /// made since this is a scripted double, not `CommandCubeClient`.
    tripwire_findings: Vec<String>,
    tripwire_gate: Option<Arc<tokio::sync::Notify>>,
    /// What `pr_head_sha` reports: the head on GitHub after the push.
    pushed_head: Option<String>,
    /// Workspace path handed back by `lease_workspace`. Defaults to a
    /// non-existent fixed path (fine for tests that never reach rung 0's
    /// real resolvers); tests exercising a *live* rung 0 through
    /// `try_mechanical_rungs` point this at a real fixture directory via
    /// [`Self::with_workspace_path`].
    workspace_path: PathBuf,
    /// Number of leading `lease_workspace` calls to fail before succeeding —
    /// drives the rung-1 lease-retry tests (`lease_workspace_with_one_retry`).
    /// Defaults to 0 (never fails).
    lease_failures: u32,
    /// When `Some((db_path, attempt_id))`, `rebase_workspace` opens a fresh
    /// `WorkDb` at `db_path` and snapshots the attempt's live
    /// `mechanical_rung_in_flight` marker into
    /// [`Self::marker_seen_during_rebase`] — used to prove the in-flight
    /// marker is durably persisted *while* a mechanical rung is executing.
    peek: Option<(PathBuf, String)>,
    lease_calls: Mutex<u32>,
    released: Mutex<Vec<String>>,
    gotos: Mutex<Vec<u64>>,
    rebases: Mutex<Vec<u64>>,
    pushes: Mutex<Vec<u64>>,
    marker_seen_during_rebase: Mutex<Option<Option<i64>>>,
}

impl ScriptCube {
    fn new(script: Script) -> Self {
        Self {
            script,
            tripwire_findings: Vec::new(),
            tripwire_gate: None,
            pushed_head: None,
            workspace_path: PathBuf::from("/tmp/ladder-ws"),
            lease_failures: 0,
            peek: None,
            lease_calls: Mutex::new(0),
            released: Mutex::new(Vec::new()),
            gotos: Mutex::new(Vec::new()),
            rebases: Mutex::new(Vec::new()),
            pushes: Mutex::new(Vec::new()),
            marker_seen_during_rebase: Mutex::new(None),
        }
    }

    /// A `CleanPushed` double that snapshots the attempt's
    /// `mechanical_rung_in_flight` marker mid-rebase (i.e. while rung 1 is
    /// in flight) into [`Self::marker_seen_during_rebase`].
    fn with_peek(db_path: PathBuf, attempt_id: String) -> Self {
        Self {
            peek: Some((db_path, attempt_id)),
            ..Self::new(Script::CleanPushed)
        }
    }

    fn with_tripwire_findings(script: Script, findings: Vec<String>) -> Self {
        Self {
            tripwire_findings: findings,
            ..Self::new(script)
        }
    }

    fn with_workspace_path(script: Script, workspace_path: PathBuf) -> Self {
        Self {
            workspace_path,
            ..Self::new(script)
        }
    }

    fn with_lease_failures(script: Script, lease_failures: u32) -> Self {
        Self {
            lease_failures,
            ..Self::new(script)
        }
    }
}

crate::stub_cube_client! { ScriptCube {
    async fn ensure_repo(&self, _origin: &str) -> Result<CubeRepoHandle> {
        if matches!(self.script, Script::EnsureRepoErrors) {
            anyhow::bail!("ensure_repo boom");
        }
        Ok(CubeRepoHandle { repo_id: "repo-1".to_owned() })
    }
    async fn lease_workspace(
        &self,
        _repo_id: &str,
        _task: &str,
        _prefer: Option<&str>,
        _allow_dirty: bool,
        _exclude: &[&str],
    ) -> Result<CubeWorkspaceLease> {
        let mut calls = self.lease_calls.lock().await;
        *calls += 1;
        if *calls <= self.lease_failures {
            anyhow::bail!("lease boom (call {calls})");
        }
        Ok(CubeWorkspaceLease {
            lease_id: "lease-1".to_owned(),
            workspace_id: "ws-1".to_owned(),
            workspace_path: self.workspace_path.clone(),
            dirty_verified: None,
        })
    }
    async fn goto_workspace(&self, _workspace_path: &std::path::Path, pr: u64) -> Result<()> {
        self.gotos.lock().await.push(pr);
        if matches!(self.script, Script::GotoRetryable) {
            return Err(boss_host_execution::cube::CubeCliError {
                host: "local".into(), exit_code: Some(75), stdout: String::new(),
                stderr: r#"{"error":"maintenance busy","error_kind":"maintenance_busy","retryable":true}"#.into(),
            }.into());
        }
        if matches!(self.script, Script::GotoUnclassified) {
            return Err(boss_host_execution::cube::CubeCliError {
                host: "local".into(), exit_code: Some(2), stdout: String::new(),
                stderr: r#"{"error":"failed to resolve PR 42 in owner/repo: gh: connection reset"}"#.into(),
            }.into());
        }
        if matches!(self.script, Script::GotoDivergence) {
            return Err(boss_host_execution::cube::CubeCliError {
                host: "local".into(), exit_code: Some(2), stdout: String::new(),
                stderr: r#"{"error":"cube will not pick a side with unique content; inspect with jj log; resolve with jj bookmark set pr/42 -r head --allow-backwards","error_kind":"workspace_positioning_refused","retryable":false}"#.into(),
            }.into());
        }
        Ok(())
    }
    async fn rebase_workspace(&self, _workspace_path: &std::path::Path, pr: u64) -> Result<RebaseOutcome> {
        self.rebases.lock().await.push(pr);
        if let Some((db_path, attempt_id)) = &self.peek {
            // Rung 1 stamped the in-flight marker before calling us; snapshot
            // it through a fresh handle to prove it is durably on disk while
            // the rung is executing.
            let peek_db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
            let marker = peek_db.get_conflict_resolution(attempt_id).unwrap().unwrap().mechanical_rung_in_flight;
            *self.marker_seen_during_rebase.lock().await = Some(marker);
        }
        match &self.script {
            Script::CleanPushed => Ok(RebaseOutcome::builder().clean(true).pushed(true).conflicted_files(Vec::new()).build()),
            Script::CleanUnpushed => Ok(RebaseOutcome::builder().clean(true).pushed(false).conflicted_files(Vec::new()).build()),
            Script::Conflicts(files) => {
                Ok(RebaseOutcome::builder().clean(false).pushed(false).conflicted_files(files.clone()).build())
            }
            Script::RebaseErrors => anyhow::bail!("rebase boom"),
            Script::GotoDivergence | Script::GotoRetryable | Script::GotoUnclassified => unreachable!("goto must refuse before rebase"),
            Script::EnsureRepoErrors => unreachable!("ensure_repo already errored"),
        }
    }
    async fn push_resolution(&self, _workspace_path: &std::path::Path, pr: u64) -> Result<()> {
        self.pushes.lock().await.push(pr);
        Ok(())
    }
    async fn verify_deletion_tripwire(
        &self,
        _repo_slug: &str,
        _head_before: &str,
        _base_sha: &str,
        _pr_number: u64,
    ) -> Vec<String> {
        if let Some(gate) = &self.tripwire_gate {
            gate.notified().await;
        }
        self.tripwire_findings.clone()
    }
    async fn pr_head_sha(&self, _repo_slug: &str, _pr_number: u64) -> Option<String> {
        self.pushed_head.clone()
    }
    async fn release_workspace(&self, lease_id: &str) -> Result<()> {
        self.released.lock().await.push(lease_id.to_owned());
        Ok(())
    }
} }

const PR: &str = "https://github.com/foo/bar/pull/42";

/// Build an in-review chore blocked on merge_conflict (mirroring the upfront
/// flip `on_conflict_detected` performs) plus a fresh pending
/// `conflict_resolutions` attempt, and return the pieces the harness needs.
fn blocked_with_attempt(db: &WorkDb) -> (PendingMergeCheck, ConflictResolution, String) {
    let product = create_test_product_with_repo(db, "LadderProd", Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), "ladder-chore");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(PR.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    // Sanity: the fixture must resolve a repo, or rung 1 can't lease.
    assert!(
        db.resolve_repo_for_task(&chore.id).unwrap().is_some(),
        "test fixture chore must resolve a repo_remote_url"
    );
    // Upfront flip to blocked, as `on_conflict_detected` does before the harness.
    db.mark_chore_blocked_merge_conflict(&chore.id, PR).unwrap();
    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product.id.clone(),
            work_item_id: chore.id.clone(),
            pr_url: PR.to_owned(),
            pr_number: 42,
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base111".to_owned()),
            head_sha_before: Some("head222".to_owned()),
        })
        .unwrap()
        .expect("fresh attempt row");
    let candidate = PendingMergeCheck {
        work_item_id: chore.id.clone(),
        product_id: product.id.clone(),
        pr_url: PR.to_owned(),
    };
    (candidate, attempt, chore.id)
}

fn chore_state(db: &WorkDb, id: &str) -> (String, Option<String>) {
    match db.get_work_item(id).unwrap() {
        WorkItem::Chore(t) => (format!("{:?}", t.status), t.blocked_reason),
        other => panic!("expected chore, got {other:?}"),
    }
}

fn chore_merge_queue_detail(db: &WorkDb, id: &str) -> Option<String> {
    match db.get_work_item(id).unwrap() {
        WorkItem::Chore(t) => t.merge_queue_detail,
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn rung1_clean_rebase_retires_attempt_at_rung_1_with_no_worker() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::new(Script::CleanPushed);

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(
        pub_.pr_reconcile_requests.lock().await.as_slice(),
        std::slice::from_ref(&candidate.pr_url)
    );
    assert_eq!(outcome, LadderOutcome::Retired);
    // Attempt retired at rung 1.
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(1));
    // Parent back in Review, unblocked.
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(reason.is_none(), "block should be cleared, got {reason:?}");
    // Workspace positioned on the PR, rebased, and released.
    assert_eq!(*cube.gotos.lock().await, vec![42]);
    assert_eq!(*cube.rebases.lock().await, vec![42]);
    assert_eq!(*cube.released.lock().await, vec!["lease-1".to_owned()]);
    // Success event published.
    let typed = pub_.typed_events.lock().await;
    assert!(
        typed
            .iter()
            .any(|(_, e)| matches!(e, FrontendEvent::ConflictResolutionSucceeded { .. })),
        "expected ConflictResolutionSucceeded"
    );
    drop(typed);
    assert!(
        pub_.lifecycle_reasons()
            .await
            .contains(&"merge_conflict_resolved".to_owned())
    );
}

#[tokio::test]
async fn rung1_deletion_tripwire_hit_halts_for_signoff_instead_of_retiring() {
    // A clean, pushed rung-1 rebase whose result the deletion
    // tripwire flags must NOT auto-retire as a success — it must halt
    // identically to how a worker-driven (rung 2/3) resolution halts on
    // the same tripwire: blocked:deletion_signoff + an attention item, no
    // ConflictResolutionSucceeded event, and no worker spawn (the caller
    // sees `HaltedForSignoff`, not `FellThrough`, so it never dispatches).
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::with_tripwire_findings(
        Script::CleanPushed,
        vec!["`components/RecommendationBadge.tsx` — added by a merged parent, removed by this resolution".to_owned()],
    );

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(outcome, LadderOutcome::HaltedForSignoff { had_conflicts: false });
    // The attempt still gets stamped rung 1 / succeeded — it did push a
    // mechanical resolution; the safety gate is orthogonal telemetry.
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert!(row.ladder_reason.as_deref().unwrap().contains("deletion tripwire"));
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(1));
    // Parent halted in blocked:deletion_signoff, NOT back in Review.
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "Blocked");
    assert_eq!(reason.as_deref(), Some("deletion_signoff"));
    // An operator sign-off attention item was filed.
    let items = db.list_attention_items_for_work_item(&chore_id).unwrap();
    assert!(
        items
            .iter()
            .any(|i| i.kind == crate::merge_parent_deletion::SIGNOFF_ATTENTION_KIND),
        "expected a merged_parent_deletion_signoff attention item, got {items:?}"
    );
    // Must NOT be reported as a success.
    let typed = pub_.typed_events.lock().await;
    assert!(
        !typed
            .iter()
            .any(|(_, e)| matches!(e, FrontendEvent::ConflictResolutionSucceeded { .. })),
        "a tripwire-halted attempt must not publish ConflictResolutionSucceeded"
    );
    drop(typed);
    assert!(
        !pub_
            .lifecycle_reasons()
            .await
            .contains(&"merge_conflict_resolved".to_owned()),
        "a tripwire-halted attempt must not report merge_conflict_resolved"
    );
}

#[tokio::test]
async fn rung1_residual_conflicts_falls_through_and_releases() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::new(Script::Conflicts(vec!["src/lib.rs 2-sided conflict".to_owned()]));

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(
        outcome,
        LadderOutcome::FellThrough {
            residual_conflict_files: Some(1),
            reason: "rung 0 declined: one or more residual files have no applicable deterministic \
                     resolver, or a matched resolver declined",
        }
    );
    assert!(
        rung2_eligible(Some(1)),
        "a single residual file must be rung-2 eligible"
    );
    // Attempt untouched (still pending) — the worker path will drive it.
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
    assert_eq!(row.resolved_by_rung, None);
    // Parent still blocked (harness did not retire).
    let (_status, reason) = chore_state(&db, &chore_id);
    assert_eq!(reason.as_deref(), Some("merge_conflict"));
    // Lease still released.
    assert_eq!(*cube.released.lock().await, vec!["lease-1".to_owned()]);
}

#[tokio::test]
async fn rung1_residual_conflicts_beyond_rung2_bound_declines_rung2() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::new(Script::Conflicts(vec![
        "src/a.rs 2-sided conflict".to_owned(),
        "src/b.rs 2-sided conflict".to_owned(),
    ]));

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(
        outcome,
        LadderOutcome::FellThrough {
            residual_conflict_files: Some(2),
            reason: "rung 0 declined: one or more residual files have no applicable deterministic \
                     resolver, or a matched resolver declined",
        }
    );
    assert!(
        !rung2_eligible(Some(2)),
        "two residual files must exceed the (conservative, single-file) rung-2 bound and decline to rung 3"
    );
}

#[tokio::test]
async fn rung1_rebase_error_falls_through_and_releases() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::new(Script::RebaseErrors);

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(
        outcome,
        LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason: "engine-direct rebase (rung 1) failed; mechanical rungs unavailable",
        }
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
    // Leased then released even though the rebase blew up.
    assert_eq!(*cube.released.lock().await, vec!["lease-1".to_owned()]);
}

#[tokio::test]
async fn rung1_clean_but_unpushed_falls_through() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::new(Script::CleanUnpushed);

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    // Never retire on an unpushed branch — the PR wasn't updated.
    assert_eq!(
        outcome,
        LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason: "rung 1 rebased clean but the push was skipped upstream; mechanical resolution not landed",
        }
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
    let (_status, reason) = chore_state(&db, &chore_id);
    assert_eq!(reason.as_deref(), Some("merge_conflict"));
    assert_eq!(*cube.released.lock().await, vec!["lease-1".to_owned()]);
}

#[tokio::test]
async fn rung1_ensure_repo_error_falls_through_without_lease() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::new(Script::EnsureRepoErrors);

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(
        outcome,
        LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason: "ensure_repo failed; mechanical rungs skipped",
        }
    );
    // Never leased (ensure_repo failed first), so nothing to release, no goto.
    assert!(cube.gotos.lock().await.is_empty());
    assert!(cube.released.lock().await.is_empty());
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
}

/// Incident defense-in-depth (flunge PR #917): a rung-1 lease failure
/// that clears on retry must NOT fall through — the ladder proceeds exactly
/// as if the first attempt had never failed.
#[tokio::test]
async fn rung1_lease_fails_once_then_retry_succeeds_and_proceeds() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::with_lease_failures(Script::CleanPushed, 1);

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(outcome, LadderOutcome::Retired);
    assert_eq!(*cube.lease_calls.lock().await, 2, "one failure, then one retry");
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(1));
}

/// Incident defense-in-depth (flunge PR #917): a rung-1 lease that
/// fails on both the initial attempt and the retry must NOT escalate
/// straight to a full worker — it reports
/// [`LadderOutcome::MechanicalRungsUnavailable`] so the caller
/// (`conflict_watch::on_conflict_detected`) spawns nothing this tick and
/// retries the ladder on the next `conflict_watch` tick instead.
#[tokio::test]
async fn rung1_lease_fails_twice_reports_mechanical_rungs_unavailable() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::with_lease_failures(Script::CleanPushed, 2);

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(outcome, LadderOutcome::MechanicalRungsUnavailable);
    assert_eq!(
        *cube.lease_calls.lock().await,
        2,
        "exactly one retry, not an unbounded loop"
    );
    // Never actually leased, so nothing was ever released, and no goto/rebase
    // was attempted.
    assert!(cube.gotos.lock().await.is_empty());
    assert!(cube.released.lock().await.is_empty());
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert!(
        row.ladder_reason
            .as_deref()
            .unwrap()
            .contains("workspace lease failed after retry")
    );
    assert_eq!(row.status, "pending");
}

/// Re-block a chore already retired by a prior mechanical-rung attempt and
/// insert a fresh `conflict_resolutions` row for it, mirroring the
/// stale-base re-arm path `on_conflict_detected` drives when `main` moves
/// again and the PR re-conflicts after an earlier resolution succeeded.
/// The UNIQUE key is `(work_item_id, base_sha_at_trigger, head_sha_before)`,
/// so the second row needs a distinct `head_sha_before` to avoid colliding
/// with the first attempt's (already-succeeded) row.
fn second_conflict_attempt(db: &WorkDb, product_id: &str, chore_id: &str) -> (PendingMergeCheck, ConflictResolution) {
    db.mark_chore_blocked_merge_conflict(chore_id, PR).unwrap();
    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: product_id.to_owned(),
            work_item_id: chore_id.to_owned(),
            pr_url: PR.to_owned(),
            pr_number: 42,
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base111".to_owned()),
            head_sha_before: Some("head333".to_owned()),
        })
        .unwrap()
        .expect("fresh second-conflict attempt row");
    let candidate = PendingMergeCheck {
        work_item_id: chore_id.to_owned(),
        product_id: product_id.to_owned(),
        pr_url: PR.to_owned(),
    };
    (candidate, attempt)
}

#[tokio::test]
async fn rung0_live_resolves_a_lockfile_only_residue_including_on_a_second_conflict() {
    // Regression test for spinyfin/mono#2032: with
    // RUNG0_APPLY_LIVE now true, a residual conflict whose files are ones
    // the deterministic-resolver registry recognizes (here: Cargo.lock —
    // see `registry.rs`'s
    // `cargo_lock_and_bazel_module_lock_both_resolve_deterministically_together`
    // for the equivalent proof covering MODULE.bazel.lock, which needs a
    // fake command runner rather than a real bazel toolchain to stay
    // hermetic) must retire at rung 0 through the *live* `try_mechanical_rungs`
    // call chain, with no worker spawned — and must do so again on a
    // SECOND, independent conflict for the same PR (the "main churns fast,
    // PR re-conflicts after a prior resolution" case from the operator
    // report), not just the first time.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());

    let ws = tempdir().unwrap();
    write_conflicted_lock_workspace(ws.path());
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["Cargo.lock".to_owned(), "MODULE.bazel.lock".to_owned()]),
        ws.path().to_path_buf(),
    );

    // First conflict.
    let outcome = try_mechanical_rungs_with(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate,
        &attempt,
        &hermetic_resolvers,
        Default::default(),
    )
    .await;
    assert_eq!(
        outcome,
        LadderOutcome::Retired,
        "rung 0 must resolve live now that RUNG0_APPLY_LIVE is true"
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    assert!(
        row.revision_task_id.is_none(),
        "a lockfile-only conflict must not spawn a worker revision"
    );
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(reason.is_none(), "block should be cleared, got {reason:?}");
    assert_eq!(
        *cube.pushes.lock().await,
        vec![42],
        "rung 0 must land via push_resolution"
    );
    assert_eq!(*cube.rebases.lock().await, vec![42]);
    for lock in ["Cargo.lock", "MODULE.bazel.lock"] {
        let content = std::fs::read_to_string(ws.path().join(lock)).unwrap();
        assert!(
            !content.contains("<<<<<<<"),
            "{lock} must be regenerated, got {content:?}"
        );
    }

    // main churns again: a SECOND, independent conflict on the same PR.
    // The re-arm path re-blocks the chore and inserts a fresh attempt row
    // rather than ever reusing the first (already-succeeded) one.
    let (candidate2, attempt2) = second_conflict_attempt(&db, &candidate.product_id, &chore_id);

    let outcome2 = try_mechanical_rungs_with(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate2,
        &attempt2,
        &hermetic_resolvers,
        Default::default(),
    )
    .await;
    assert_eq!(
        outcome2,
        LadderOutcome::Retired,
        "rung 0 must also resolve deterministically on a re-conflict, not just the first time"
    );
    let row2 = db.get_conflict_resolution(&attempt2.id).unwrap().unwrap();
    assert_eq!(row2.status, "succeeded");
    assert_eq!(row2.resolved_by_rung, Some(0));
    let (status2, reason2) = chore_state(&db, &chore_id);
    assert_eq!(status2, "InReview");
    assert!(reason2.is_none(), "block should be cleared again, got {reason2:?}");
    assert_eq!(
        *cube.pushes.lock().await,
        vec![42, 42],
        "second conflict must also land via push_resolution"
    );
}

// ─────────────────────────── attempt_rung0 ────────────────────────────
//
// `attempt_rung0` is called directly here, bypassing the RUNG0_APPLY_LIVE
// gate proven off above, so these tests exercise the rung's actual
// mechanics: feeding residual files to the deterministic-resolver
// registry, landing an all-resolved result via `push_resolution`, and
// declining (leaving the attempt untouched) when any file can't be
// resolved or the push fails.

/// [`CubeClient`] double for direct `attempt_rung0` tests. Only
/// `push_resolution` is exercised — `attempt_rung0` never calls any other
/// method, so everything else stays `unimplemented!()` via the macro
/// default.
struct Rung0Cube {
    push_ok: bool,
    /// What `verify_deletion_tripwire` should report; empty (the
    /// default via [`Self::new`]) means "clean".
    tripwire_findings: Vec<String>,
    pushes: Mutex<Vec<(PathBuf, u64)>>,
}

impl Rung0Cube {
    fn new(push_ok: bool) -> Self {
        Self {
            push_ok,
            tripwire_findings: Vec::new(),
            pushes: Mutex::new(Vec::new()),
        }
    }

    fn with_tripwire_findings(push_ok: bool, findings: Vec<String>) -> Self {
        Self {
            tripwire_findings: findings,
            ..Self::new(push_ok)
        }
    }
}

crate::stub_cube_client! { Rung0Cube {
    async fn push_resolution(&self, workspace_path: &std::path::Path, pr: u64) -> Result<()> {
        self.pushes.lock().await.push((workspace_path.to_path_buf(), pr));
        if self.push_ok {
            Ok(())
        } else {
            anyhow::bail!("push boom");
        }
    }
    async fn verify_deletion_tripwire(
        &self,
        _repo_slug: &str,
        _head_before: &str,
        _base_sha: &str,
        _pr_number: u64,
    ) -> Vec<String> {
        self.tripwire_findings.clone()
    }
} }

/// Hermetic stand-in for the lockfile regeneration tools: claims the
/// lockfiles a test conflicts on and rewrites them with fresh content,
/// without shelling out to `cargo`/`bazel`.
struct RegeneratingLockResolver {
    fail_with: Option<&'static str>,
}

#[async_trait::async_trait]
impl boss_deterministic_resolvers::DeterministicResolver for RegeneratingLockResolver {
    fn class(&self) -> boss_deterministic_resolvers::ConflictClass {
        boss_deterministic_resolvers::ConflictClass::CargoLock
    }

    fn applies_to(&self, file: &ConflictedFile) -> bool {
        boss_deterministic_resolvers::is_generated_lockfile(&file.path)
    }

    async fn resolve(
        &self,
        workspace_path: &std::path::Path,
        file: &ConflictedFile,
    ) -> boss_deterministic_resolvers::ResolveOutcome {
        if let Some(reason) = self.fail_with {
            return boss_deterministic_resolvers::ResolveOutcome::Failed {
                reason: reason.to_owned(),
            };
        }
        std::fs::write(workspace_path.join(&file.path), "# regenerated\n").unwrap();
        boss_deterministic_resolvers::ResolveOutcome::Resolved {
            summary: "regenerated".to_owned(),
        }
    }
}

async fn attempt_rung0_hermetic(
    work_db: &WorkDb,
    publisher: &dyn ExecutionPublisher,
    cube_client: &dyn CubeClient,
    candidate: &PendingMergeCheck,
    attempt: &ConflictResolution,
    lease: &CubeWorkspaceLease,
    residual_paths: &[String],
) -> LadderOutcome {
    let workspace = RungWorkspace {
        lease,
        resolvers: &hermetic_resolvers,
        base_ref: None,
        refusal: WorkspaceRefusal::StopRemediation,
        carry_policy: DraftCarryForwardPolicy::default(),
    };
    attempt_rung0_with(
        work_db,
        publisher,
        cube_client,
        candidate,
        attempt,
        &workspace,
        residual_paths,
    )
    .await
}

fn hermetic_resolvers(_base_revision: &str) -> ResolverRegistry {
    let mut registry = ResolverRegistry::empty();
    registry.register(Box::new(RegeneratingLockResolver { fail_with: None }));
    registry
}

/// A base that deleted its lockfile while the PR modified it. The merged
/// manifest remains valid, so absence of a seed must not prevent regeneration.
struct MissingBaseLock;

#[async_trait::async_trait]
impl boss_command_runner::CommandRunner for MissingBaseLock {
    async fn run(
        &self,
        program: &std::path::Path,
        args: &[std::ffi::OsString],
        cwd: Option<&std::path::Path>,
    ) -> std::io::Result<boss_command_runner::CommandOutput> {
        use boss_command_runner::CommandOutput;
        let args: Vec<_> = args.iter().map(|s| s.to_str().unwrap()).collect();
        if args.first() == Some(&"file") {
            assert_eq!(args[2..], ["-r", "main@origin", "--", "MODULE.bazel.lock"]);
            let success = match args[1] {
                "show" => false,
                "list" => true,
                other => panic!("unexpected jj command: {other}"),
            };
            return Ok(CommandOutput {
                success,
                code: Some(if success { 0 } else { 1 }),
                stdout: String::new(),
                stderr: if success {
                    String::new()
                } else {
                    "No such path: MODULE.bazel.lock".into()
                },
            });
        }
        assert_eq!(program, std::path::Path::new("bazel"));
        assert_eq!(args, ["mod", "deps", "--lockfile_mode=update"]);
        let cwd = cwd.unwrap();
        assert!(!cwd.join("MODULE.bazel.lock").exists());
        assert_eq!(std::fs::read_to_string(cwd.join("MODULE.bazel"))?, "merged manifest\n");
        std::fs::write(cwd.join("MODULE.bazel.lock"), "regenerated from merged manifest\n")?;
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

#[tokio::test]
async fn module_lock_absent_on_base_regenerates_and_retires_without_an_agent() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let publisher = RecordingPublisher::default();
    let ws = tempdir().unwrap();
    std::fs::write(ws.path().join("MODULE.bazel"), "merged manifest\n").unwrap();
    std::fs::write(ws.path().join("MODULE.bazel.lock"), "<<<<<<< conflicted\n").unwrap();
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["MODULE.bazel.lock".into()]),
        ws.path().to_path_buf(),
    );
    let factory = |base: &str| {
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(
            boss_deterministic_resolvers::inject::bazel_module_lock(Arc::new(MissingBaseLock))
                .with_base_revision(base.into()),
        ));
        registry
    };
    let outcome = try_mechanical_rungs_with(
        &db,
        &publisher,
        &cube,
        &candidate,
        &attempt,
        &factory,
        Default::default(),
    )
    .await;
    assert_eq!(outcome, LadderOutcome::Retired);
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    assert!(row.revision_task_id.is_none());
    assert_eq!(*cube.pushes.lock().await, vec![42]);
    assert_eq!(chore_state(&db, &chore_id).0, "InReview");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("MODULE.bazel.lock")).unwrap(),
        "regenerated from merged manifest\n"
    );
    let decisions = row.ladder_outcomes.as_ref().unwrap();
    assert_eq!(decisions[0].tier, "engine_rebase");
    assert_eq!(decisions[0].outcome, "residual_conflicts");
    assert_eq!(decisions[1].tier, "deterministic");
    assert_eq!(decisions[1].outcome, "retired");
    assert!(row.ladder_reason.as_deref().is_some_and(|r| !r.is_empty()));
    assert_eq!(
        db.metrics_registry()
            .counter_value("conflict_ladder.deterministic.retired"),
        Some(1)
    );
}

/// Seeds regeneration from a base that already has the lockfile (the
/// production shape: `MODULE.bazel.lock` / `Cargo.lock` are checked in on
/// main), then regenerates and retires without an agent.
///
/// These tests prove the resolver's present-base seed path: a successful
/// `jj file show` of the lockfile, the owner command seeing that seed, and
/// the ladder retiring at rung 0. They use a fake `CommandRunner` and
/// `ScriptCube`, so they do not exercise a real-jj push or the cube
/// bookmark gate.
#[derive(Clone, Copy)]
struct PresentBaseLock {
    lock_path: &'static str,
    tool: &'static str,
    tool_args: &'static [&'static str],
}

#[async_trait::async_trait]
impl boss_command_runner::CommandRunner for PresentBaseLock {
    async fn run(
        &self,
        program: &std::path::Path,
        args: &[std::ffi::OsString],
        cwd: Option<&std::path::Path>,
    ) -> std::io::Result<boss_command_runner::CommandOutput> {
        use boss_command_runner::CommandOutput;
        let args: Vec<_> = args.iter().map(|s| s.to_str().unwrap()).collect();
        if args.first() == Some(&"file") {
            assert_eq!(args[2..], ["-r", "main@origin", "--", self.lock_path]);
            assert_eq!(args[1], "show");
            return Ok(CommandOutput {
                success: true,
                code: Some(0),
                stdout: "base lockfile\n".into(),
                stderr: String::new(),
            });
        }
        assert_eq!(program, std::path::Path::new(self.tool));
        assert_eq!(args, self.tool_args);
        let cwd = cwd.unwrap();
        assert_eq!(std::fs::read_to_string(cwd.join(self.lock_path))?, "base lockfile\n");
        std::fs::write(cwd.join(self.lock_path), "regenerated from seeded base\n")?;
        Ok(CommandOutput {
            success: true,
            code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

#[tokio::test]
async fn module_lock_present_on_base_regenerates_and_retires_without_an_agent() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let publisher = RecordingPublisher::default();
    let ws = tempdir().unwrap();
    std::fs::write(ws.path().join("MODULE.bazel"), "merged manifest\n").unwrap();
    std::fs::write(ws.path().join("MODULE.bazel.lock"), "<<<<<<< conflicted\n").unwrap();
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["MODULE.bazel.lock".into()]),
        ws.path().to_path_buf(),
    );
    let factory = |base: &str| {
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(
            boss_deterministic_resolvers::inject::bazel_module_lock(Arc::new(PresentBaseLock {
                lock_path: "MODULE.bazel.lock",
                tool: "bazel",
                tool_args: &["mod", "deps", "--lockfile_mode=update"],
            }))
            .with_base_revision(base.into()),
        ));
        registry
    };
    let outcome = try_mechanical_rungs_with(
        &db,
        &publisher,
        &cube,
        &candidate,
        &attempt,
        &factory,
        Default::default(),
    )
    .await;
    assert_eq!(outcome, LadderOutcome::Retired);
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    assert!(row.revision_task_id.is_none());
    assert_eq!(*cube.pushes.lock().await, vec![42]);
    assert_eq!(chore_state(&db, &chore_id).0, "InReview");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("MODULE.bazel.lock")).unwrap(),
        "regenerated from seeded base\n"
    );
    let decisions = row.ladder_outcomes.as_ref().unwrap();
    assert_eq!(decisions.last().unwrap().tier, "deterministic");
    assert_eq!(decisions.last().unwrap().outcome, "retired");
}

#[tokio::test]
async fn cargo_lock_present_on_base_regenerates_and_retires_without_an_agent() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let publisher = RecordingPublisher::default();
    let ws = tempdir().unwrap();
    std::fs::write(
        ws.path().join("Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("Cargo.lock"), "<<<<<<< conflicted\n").unwrap();
    let cube = ScriptCube::with_workspace_path(Script::Conflicts(vec!["Cargo.lock".into()]), ws.path().to_path_buf());
    let factory = |base: &str| {
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(
            boss_deterministic_resolvers::inject::cargo_lock(Arc::new(PresentBaseLock {
                lock_path: "Cargo.lock",
                tool: "cargo",
                tool_args: &["update", "--workspace"],
            }))
            .with_base_revision(base.into()),
        ));
        registry
    };
    let outcome = try_mechanical_rungs_with(
        &db,
        &publisher,
        &cube,
        &candidate,
        &attempt,
        &factory,
        Default::default(),
    )
    .await;
    assert_eq!(outcome, LadderOutcome::Retired);
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    assert!(row.revision_task_id.is_none());
    assert_eq!(*cube.pushes.lock().await, vec![42]);
    assert_eq!(chore_state(&db, &chore_id).0, "InReview");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("Cargo.lock")).unwrap(),
        "regenerated from seeded base\n"
    );
    let decisions = row.ladder_outcomes.as_ref().unwrap();
    assert_eq!(decisions.last().unwrap().tier, "deterministic");
    assert_eq!(decisions.last().unwrap().outcome, "retired");
}

#[tokio::test]
async fn ci_merge_rebase_rung0_resolved_lockfile_reclassifies_as_conflict_and_counts_once() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let product = create_test_product_with_repo(&db, "test-ci-rung0", Some("https://github.com/spinyfin/mono.git"));
    let chore = create_test_chore_manual(&db, product.id.clone(), "CI merge rebase with Cargo.lock conflict");
    let pr_url = "https://github.com/spinyfin/mono/pull/42";
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.mark_chore_blocked_ci_failure(&chore.id, pr_url, None).unwrap();
    let attempt = db
        .insert_conflict_resolution_with_source(
            ConflictResolutionInsertInput {
                product_id: product.id.clone(),
                work_item_id: chore.id.clone(),
                pr_url: pr_url.to_owned(),
                pr_number: 42,
                head_branch: "boss/ci-lock".to_owned(),
                base_branch: "main".to_owned(),
                base_sha_at_trigger: Some("base-sha".to_owned()),
                head_sha_before: Some("head-sha".to_owned()),
            },
            crate::work::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
        )
        .unwrap()
        .expect("ci_merge_rebase attempt inserted");
    let candidate = PendingMergeCheck {
        work_item_id: chore.id.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    let ws = tempdir().unwrap();
    std::fs::write(
        ws.path().join("Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("Cargo.lock"), "<<<<<<< conflicted\n").unwrap();
    let cube = ScriptCube::with_workspace_path(Script::Conflicts(vec!["Cargo.lock".into()]), ws.path().to_path_buf());
    let factory = |base: &str| {
        let mut registry = ResolverRegistry::empty();
        registry.register(Box::new(
            boss_deterministic_resolvers::inject::cargo_lock(Arc::new(PresentBaseLock {
                lock_path: "Cargo.lock",
                tool: "cargo",
                tool_args: &["update", "--workspace"],
            }))
            .with_base_revision(base.into()),
        ));
        registry
    };

    let outcome = try_mechanical_rungs_with(
        &db,
        &publisher,
        &cube,
        &candidate,
        &attempt,
        &factory,
        Default::default(),
    )
    .await;
    assert_eq!(outcome, LadderOutcome::Retired);

    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    assert_eq!(
        row.event_source, "review_watch",
        "rung-0 resolved CI-merge rebase must be promoted to a real conflict"
    );
    let visible = db.list_conflict_resolutions(None, &[], Some(&chore.id), None).unwrap();
    assert!(
        visible.iter().any(|r| r.id == attempt.id),
        "reclassified rung-0 conflict must appear in conflict remediation history"
    );

    let decisions = row.ladder_outcomes.as_ref().unwrap();
    assert_eq!(
        decisions.len(),
        2,
        "expected rung-1 residual_conflicts + rung-0 retired"
    );
    assert_eq!(decisions[0].tier, "engine_rebase");
    assert_eq!(decisions[0].outcome, "residual_conflicts");
    assert_eq!(decisions[1].tier, "deterministic");
    assert_eq!(decisions[1].outcome, "retired");

    let counter_value = |name: &str| -> u64 {
        db.metrics_registry()
            .counter_snapshots()
            .into_iter()
            .find(|m| m.name == name)
            .map(|m| m.value)
            .unwrap_or(0)
    };
    assert_eq!(
        counter_value("conflict_ladder.engine_rebase.residual_conflicts"),
        1,
        "withheld rung-1 outcome must be replayed exactly once"
    );
    assert_eq!(
        counter_value("conflict_ladder.deterministic.retired"),
        1,
        "rung-0 retired outcome must be counted exactly once"
    );

    let typed = publisher.typed_events.lock().await;
    assert!(
        typed
            .iter()
            .any(|(_, e)| matches!(e, FrontendEvent::ConflictResolutionSucceeded { attempt_id, .. } if attempt_id == &attempt.id)),
        "reclassified rung-0 resolution must publish ConflictResolutionSucceeded"
    );
}

#[tokio::test]
async fn mechanical_exits_persist_reasons_and_list_json_survives_reopen() {
    for script in [
        Script::CleanPushed,
        Script::CleanUnpushed,
        Script::EnsureRepoErrors,
        Script::RebaseErrors,
        Script::Conflicts(vec!["src/semantic.rs".into()]),
    ] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("boss.db");
        let db = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
        let (candidate, attempt, _) = blocked_with_attempt(&db);
        let publisher = RecordingPublisher::default();
        let cube = ScriptCube::new(script);
        try_mechanical_rungs(&db, &publisher, &cube, &candidate, &attempt, Default::default()).await;
        drop(db);
        let reopened = boss_work_db::test_support::open_with_cached_schema(path).unwrap();
        // This is the query and serialization used by conflicts list --json.
        let rows = reopened
            .list_conflict_resolutions(None, &[], Some(&candidate.work_item_id), None)
            .unwrap();
        let json = serde_json::to_value(&rows).unwrap();
        assert!(json[0]["ladder_reason"].as_str().is_some_and(|s| !s.is_empty()));
        let decisions = json[0]["ladder_outcomes"]
            .as_array()
            .expect("ladder_outcomes is an array of decision objects, not a nested JSON string");
        assert!(!decisions.is_empty());
        for decision in decisions {
            for field in ["tier", "outcome", "reason", "recorded_at"] {
                assert!(decision[field].as_str().is_some_and(|s| !s.is_empty()), "{decision}");
            }
        }
    }
}

#[test]
fn agent_scheduling_keeps_the_mechanical_fallthrough_reason() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (_, attempt, _) = blocked_with_attempt(&db);
    record_tier(
        &db,
        &attempt,
        "deterministic",
        "push_failed",
        "push gate rejected the regenerated tree",
    );
    record_tier(&db, &attempt, "small_agent", "spawned", "one residual file");
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(
        row.ladder_reason.as_deref(),
        Some("push gate rejected the regenerated tree")
    );
    let events = row.ladder_outcomes.as_ref().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].outcome, "push_failed");
    assert_eq!(events[1].outcome, "spawned");
}

#[test]
fn rung0_declined_with_empty_lists_still_persists_a_reason() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (_, attempt, _) = blocked_with_attempt(&db);
    record_rung0_registry_decline(
        &db,
        &attempt,
        &[],
        &[],
        "rung 0 declined: one or more residual files have no applicable deterministic resolver, or a matched resolver declined",
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert!(
        row.ladder_reason.as_deref().is_some_and(|reason| !reason.is_empty()),
        "every ladder exit must write a non-null reason, even with empty decline lists"
    );
    let events = row.ladder_outcomes.as_ref().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].tier, "deterministic");
    assert_eq!(events[0].outcome, "declined");
    assert!(!events[0].reason.is_empty());
}

#[test]
fn record_tier_falls_back_when_the_detail_string_is_empty() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (_, attempt, _) = blocked_with_attempt(&db);
    record_tier(&db, &attempt, "engine_rebase", "deferred", "   ");
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.ladder_reason.as_deref(), Some("engine_rebase deferred"));
}

fn failing_resolvers(_base_revision: &str) -> ResolverRegistry {
    let mut registry = ResolverRegistry::empty();
    registry.register(Box::new(RegeneratingLockResolver {
        fail_with: Some("regeneration tool exited 1"),
    }));
    registry
}

/// A workspace whose lockfile still carries conflict markers.
fn write_conflicted_lock_workspace(ws: &std::path::Path) {
    std::fs::write(
        ws.join("Cargo.lock"),
        "<<<<<<< ours\ngarbage\n=======\n>>>>>>> theirs\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("MODULE.bazel.lock"),
        "<<<<<<< ours\ngarbage\n=======\n>>>>>>> theirs\n",
    )
    .unwrap();
}

#[tokio::test]
async fn rung0_all_resolved_pushes_and_retires_at_rung_0() {
    // Drives rung 0 with a hermetic lockfile resolver injected through the
    // registry seam, so it needs no host `cargo` and never skips.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());

    let ws = tempdir().unwrap();
    write_conflicted_lock_workspace(ws.path());
    let lease = CubeWorkspaceLease {
        lease_id: "lease-r0".to_owned(),
        workspace_id: "ws-r0".to_owned(),
        workspace_path: ws.path().to_path_buf(),
        dirty_verified: None,
    };
    let cube = Rung0Cube::new(true);

    let outcome = attempt_rung0_hermetic(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate,
        &attempt,
        &lease,
        &["Cargo.lock".to_owned()],
    )
    .await;

    assert_eq!(outcome, LadderOutcome::Retired);
    // Attempt retired at rung 0.
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    // Parent back in Review, unblocked — same retire contract as rung 1.
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(reason.is_none(), "block should be cleared, got {reason:?}");
    // Landed via push_resolution, not any other verb.
    assert_eq!(*cube.pushes.lock().await, vec![(ws.path().to_path_buf(), 42)]);
    let regenerated = std::fs::read_to_string(ws.path().join("Cargo.lock")).unwrap();
    assert!(!regenerated.contains("<<<<<<<"), "conflict markers must be gone");
    // Success event published, same as rung 1.
    let typed = pub_.typed_events.lock().await;
    assert!(
        typed
            .iter()
            .any(|(_, e)| matches!(e, FrontendEvent::ConflictResolutionSucceeded { .. })),
        "expected ConflictResolutionSucceeded"
    );
}

#[tokio::test]
async fn rung0_deletion_tripwire_hit_halts_for_signoff_instead_of_retiring() {
    // Same halt contract as rung 1 — a rung-0 push the deletion
    // tripwire flags must not auto-retire as a success.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());

    let ws = tempdir().unwrap();
    write_conflicted_lock_workspace(ws.path());
    let lease = CubeWorkspaceLease {
        lease_id: "lease-r0d".to_owned(),
        workspace_id: "ws-r0d".to_owned(),
        workspace_path: ws.path().to_path_buf(),
        dirty_verified: None,
    };
    let cube = Rung0Cube::with_tripwire_findings(
        true,
        vec!["`components/Foo.tsx` — added by a merged parent, removed by this resolution".to_owned()],
    );

    let outcome = attempt_rung0_hermetic(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate,
        &attempt,
        &lease,
        &["Cargo.lock".to_owned()],
    )
    .await;

    assert_eq!(outcome, LadderOutcome::HaltedForSignoff { had_conflicts: true });
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert!(row.ladder_reason.as_deref().unwrap().contains("deletion tripwire"));
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "Blocked");
    assert_eq!(reason.as_deref(), Some("deletion_signoff"));
    let items = db.list_attention_items_for_work_item(&chore_id).unwrap();
    assert!(
        items
            .iter()
            .any(|i| i.kind == crate::merge_parent_deletion::SIGNOFF_ATTENTION_KIND),
        "expected a merged_parent_deletion_signoff attention item, got {items:?}"
    );
    let typed = pub_.typed_events.lock().await;
    assert!(
        !typed
            .iter()
            .any(|(_, e)| matches!(e, FrontendEvent::ConflictResolutionSucceeded { .. })),
        "a tripwire-halted attempt must not publish ConflictResolutionSucceeded"
    );
}

#[tokio::test]
async fn rung0_declined_file_falls_through_without_pushing() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let lease = CubeWorkspaceLease {
        lease_id: "lease-r0b".to_owned(),
        workspace_id: "ws-r0b".to_owned(),
        workspace_path: PathBuf::from("/tmp/rung0-declined"),
        dirty_verified: None,
    };
    let cube = Rung0Cube::new(true);

    // No registered resolver claims an ordinary source file.
    let outcome = attempt_rung0(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate,
        &attempt,
        &lease,
        &["src/lib.rs".to_owned()],
    )
    .await;

    assert_eq!(
        outcome,
        LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason: "rung 0 declined: one or more residual files have no applicable deterministic \
                     resolver, or a matched resolver declined",
        }
    );
    assert!(
        cube.pushes.lock().await.is_empty(),
        "must not push when any residual file is declined"
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
    assert_eq!(row.resolved_by_rung, None);
}

#[tokio::test]
async fn lockfile_only_tool_failure_fails_the_attempt_loudly_without_pushing_or_worker_fallback() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _) = blocked_with_attempt(&db);
    let publisher = Arc::new(RecordingPublisher::default());
    let workspace = tempdir().unwrap();
    // A cold workspace without the owning manifest cannot regenerate this file.
    // This must surface as an explicit, terminal tooling failure, never an
    // invitation to hand-merge it and never a silent per-tick retry.
    std::fs::write(workspace.path().join("MODULE.bazel.lock"), "<<<<<<< conflict\n").unwrap();
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["MODULE.bazel.lock".into()]),
        workspace.path().to_path_buf(),
    );
    let outcome = try_mechanical_rungs(&db, publisher.as_ref(), &cube, &candidate, &attempt, Default::default()).await;
    assert_eq!(outcome, LadderOutcome::LockfileRegenerationFailed);
    assert!(cube.pushes.lock().await.is_empty());
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "failed");
    assert!(
        row.failure_reason
            .as_deref()
            .is_some_and(|r| r.starts_with("lockfile_regeneration_failed: MODULE.bazel.lock")),
        "failure reason must name the lockfile and resolver failure: {:?}",
        row.failure_reason
    );
    assert!(row.revision_task_id.is_none());
    // Terminal: no pending attempt remains for the next tick to re-enter.
    assert!(
        db.active_conflict_resolution_for_work_item(&candidate.work_item_id)
            .unwrap()
            .is_none()
    );
    let items = db.list_attention_items_for_work_item(&candidate.work_item_id).unwrap();
    assert!(
        items
            .iter()
            .any(|i| i.kind == LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND),
        "expected a lockfile regeneration attention item, got {items:?}"
    );
}

#[tokio::test]
async fn rung0_declines_both_no_resolver_and_resolver_ran_files_together() {
    // Regression coverage for the decline-log mislabeling defect: a residue
    // can mix a file no resolver claims at all ("docs/readme.md") with a
    // file a resolver *does* claim (`lib.rs`, per
    // `KeepBothUnionResolver::applies_to`) but that resolver itself
    // declines (here because the workspace path doesn't exist, so its read
    // fails) — the two are genuinely different failure classes
    // (`DeclinedFile::matched_resolver`) and the ladder must fall through
    // cleanly for a batch mixing both, not just for one class in isolation.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let lease = CubeWorkspaceLease {
        lease_id: "lease-r0d".to_owned(),
        workspace_id: "ws-r0d".to_owned(),
        workspace_path: PathBuf::from("/tmp/rung0-declined-mixed-does-not-exist"),
        dirty_verified: None,
    };
    let cube = Rung0Cube::new(true);

    let outcome = attempt_rung0(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate,
        &attempt,
        &lease,
        &["docs/readme.md".to_owned(), "src/lib.rs".to_owned()],
    )
    .await;

    assert_eq!(
        outcome,
        LadderOutcome::FellThrough {
            residual_conflict_files: None,
            reason: "rung 0 declined: one or more residual files have no applicable deterministic \
                     resolver, or a matched resolver declined",
        }
    );
    assert!(
        cube.pushes.lock().await.is_empty(),
        "must not push when any residual file is declined, even a mixed-class batch"
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
    assert_eq!(row.resolved_by_rung, None);
}

#[tokio::test]
async fn rung0_lockfile_only_push_failure_halts_without_a_worker() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());

    let ws = tempdir().unwrap();
    write_conflicted_lock_workspace(ws.path());
    let lease = CubeWorkspaceLease {
        lease_id: "lease-r0c".to_owned(),
        workspace_id: "ws-r0c".to_owned(),
        workspace_path: ws.path().to_path_buf(),
        dirty_verified: None,
    };
    let cube = Rung0Cube::new(false);

    let outcome = attempt_rung0_hermetic(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate,
        &attempt,
        &lease,
        &["Cargo.lock".to_owned()],
    )
    .await;

    // A lockfile-only conflict whose push fails is terminal for this head: a
    // worker would only hit the same failure, so none may be spawned.
    assert_eq!(outcome, LadderOutcome::LockfileRegenerationFailed);
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "failed");
    assert_eq!(row.resolved_by_rung, None);
    assert!(row.revision_task_id.is_none());
    assert!(
        row.failure_reason.as_deref().is_some_and(|r| r.contains("push failed")),
        "failure reason must name the push failure: {:?}",
        row.failure_reason
    );
    let (_status, reason) = chore_state(&db, &chore_id);
    assert_eq!(reason.as_deref(), Some("merge_conflict"));
}

#[tokio::test]
async fn rung0_seeds_resolvers_from_the_remote_cube_rebased_onto() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let ws = tempdir().unwrap();
    write_conflicted_lock_workspace(ws.path());
    let lease = CubeWorkspaceLease {
        lease_id: "lease-ref".to_owned(),
        workspace_id: "ws-ref".to_owned(),
        workspace_path: ws.path().to_path_buf(),
        dirty_verified: None,
    };
    let seen = std::sync::Mutex::new(Vec::<String>::new());
    let factory = |base: &str| {
        seen.lock().unwrap().push(base.to_owned());
        hermetic_resolvers(base)
    };
    let cube = Rung0Cube::new(true);
    for base_ref in [Some("main@github".to_owned()), None] {
        let workspace = RungWorkspace {
            lease: &lease,
            resolvers: &factory,
            base_ref,
            refusal: WorkspaceRefusal::StopRemediation,
            carry_policy: DraftCarryForwardPolicy::default(),
        };
        attempt_rung0_with(
            &db,
            pub_.as_ref(),
            &cube,
            &candidate,
            &attempt,
            &workspace,
            &["Cargo.lock".to_owned()],
        )
        .await;
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], "main@github");
    assert_eq!(seen[1], format!("{}@origin", attempt.base_branch));
}

// ── Restart-recovery: persist in-flight mechanical state, reconcile at startup ──
// (2026-07-18 flunge incident: a rung-0 attempt killed mid-rung by an engine
// restart vanished with no verdict and left its parent blocked:merge_conflict
// pointing at a dead attempt forever.)

/// Read a task's `blocked_attempt_id`.
fn chore_blocked_attempt_id(db: &WorkDb, id: &str) -> Option<String> {
    match db.get_work_item(id).unwrap() {
        WorkItem::Chore(t) => t.blocked_attempt_id,
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn retire_with_already_terminal_attempt_still_clears_signal_and_broadcasts() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    // A concurrent abandon wins the race: the succeeded mark becomes a no-op.
    db.mark_conflict_resolution_abandoned(&attempt.id, "raced").unwrap();

    retire_attempt_at_rung(
        &db,
        pub_.as_ref(),
        &candidate,
        &attempt,
        RungRetirement {
            rung: 1,
            conflicted_files: &[],
            pushed_head: None,
            carry_policy: Default::default(),
        },
    )
    .await;

    assert_eq!(
        pub_.pr_reconcile_requests.lock().await.as_slice(),
        std::slice::from_ref(&candidate.pr_url)
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "abandoned");
    let (status, _) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(
        pub_.lifecycle_reasons()
            .await
            .contains(&"merge_conflict_resolved".to_owned()),
        "parent transition must still be broadcast"
    );
    let typed = pub_.typed_events.lock().await;
    assert!(
        !typed
            .iter()
            .any(|(_, e)| matches!(e, FrontendEvent::ConflictResolutionSucceeded { .. })),
        "no success push for an attempt that did not succeed"
    );
}

#[tokio::test]
async fn mechanical_retire_clears_a_label_left_by_an_earlier_stop() {
    use boss_event_bus::{EventKind, TopicFilter};
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, first, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());

    assert!(db.start_merge_conflict_resolution(&chore_id, PR, "main").unwrap());
    db.mark_conflict_resolution_failed(&first.id, "Rebase failed").unwrap();
    assert!(
        chore_merge_queue_detail(&db, &chore_id)
            .unwrap()
            .contains("Merge paused"),
        "stopping a requested merge must leave the paused label"
    );

    db.clear_chore_blocked_merge_conflict(&chore_id, PR).unwrap();
    assert!(
        db.mark_chore_blocked_merge_conflict(&chore_id, PR).unwrap().is_some(),
        "a new conflict must re-block the parent"
    );
    assert!(
        chore_merge_queue_detail(&db, &chore_id)
            .as_ref()
            .is_some_and(|d| d.contains("Merge paused")),
        "re-blocking must keep the paused label from the earlier stop"
    );

    let attempt = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: candidate.product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: PR.to_owned(),
            pr_number: 42,
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base2".to_owned()),
            head_sha_before: Some("new-head".to_owned()),
        })
        .unwrap()
        .expect("fresh attempt for the new conflict");
    let mut sub = db.event_bus().subscribe(TopicFilter::kind(EventKind::WorkItemChanged));

    retire_attempt_at_rung(
        &db,
        pub_.as_ref(),
        &candidate,
        &attempt,
        RungRetirement {
            rung: 1,
            conflicted_files: &[],
            pushed_head: None,
            carry_policy: Default::default(),
        },
    )
    .await;

    assert_eq!(
        chore_merge_queue_detail(&db, &chore_id),
        None,
        "mechanical retire must clear the paused label left by the earlier stop"
    );
    let event = tokio::time::timeout(std::time::Duration::from_secs(5), sub.recv()).await;
    assert!(event.is_ok(), "clearing the label must notify the board");
    assert!(
        pub_.lifecycle_reasons()
            .await
            .contains(&"merge_conflict_resolved".to_owned()),
        "parent transition must still be broadcast"
    );
}

#[tokio::test]
async fn mechanical_rung_marker_is_persisted_during_rung1_and_cleared_after_retire() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("boss.db");
    let db = boss_work_db::test_support::open_with_cached_schema(db_path.clone()).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    // The peek double snapshots the marker mid-rebase (rung 1 in flight).
    let cube = ScriptCube::with_peek(db_path.clone(), attempt.id.clone());

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;
    assert_eq!(outcome, LadderOutcome::Retired);

    // Requirement 1: while the mechanical rung ran, the attempt durably
    // carried `mechanical_rung_in_flight = 1` on disk.
    assert_eq!(
        *cube.marker_seen_during_rebase.lock().await,
        Some(Some(RUNG_ENGINE_DIRECT_REBASE)),
        "rung-1 in-flight marker must be persisted on disk during the rebase",
    );
    // After the rung concludes the marker (and its mechanical lease/workspace)
    // is cleared; the succeeded row carries only the terminal rung stamp.
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(1));
    assert_eq!(
        row.mechanical_rung_in_flight, None,
        "marker must be cleared once the rung concludes"
    );
    assert_eq!(
        row.cube_lease_id, None,
        "mechanical lease must be cleared once the rung concludes"
    );
    assert_eq!(row.cube_workspace_id, None);
}

#[tokio::test]
async fn mechanical_rung_marker_is_cleared_on_fall_through() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let cube = ScriptCube::new(Script::Conflicts(vec!["src/lib.rs 2-sided conflict".to_owned()]));

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;
    assert!(matches!(outcome, LadderOutcome::FellThrough { .. }));

    // The attempt is handed to the worker path still pending, and carries no
    // stale mechanical marker/lease — otherwise the startup reconciler would
    // later mistake a live revision-backed attempt for an orphan.
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "pending");
    assert_eq!(row.mechanical_rung_in_flight, None);
    assert_eq!(row.cube_lease_id, None);
    assert_eq!(row.cube_workspace_id, None);
}

#[tokio::test]
async fn reconcile_recovers_orphaned_mechanical_attempt_and_frees_its_slot() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (_candidate, attempt, chore_id) = blocked_with_attempt(&db);

    // Model the incident: the engine stamped the in-flight rung-0 marker and
    // then died mid-rung (no retire, no clear).
    db.stamp_conflict_resolution_mechanical_rung(&attempt.id, 0, "lease-dead", "ws-dead")
        .unwrap();
    // Precondition: the wedged state — parent blocked pointing at a
    // non-terminal, no-revision attempt with a live in-flight marker.
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "Blocked");
    assert_eq!(reason.as_deref(), Some("merge_conflict"));
    assert_eq!(
        chore_blocked_attempt_id(&db, &chore_id).as_deref(),
        Some(attempt.id.as_str())
    );
    assert_eq!(
        db.get_conflict_resolution(&attempt.id)
            .unwrap()
            .unwrap()
            .mechanical_rung_in_flight,
        Some(0),
    );

    let recovered = db.reconcile_orphaned_conflict_ladder_attempts().unwrap();

    // Requirement 2/3: exactly this attempt is recovered, at the rung it died on.
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].work_item_id, chore_id);
    assert_eq!(recovered[0].attempt_id.as_deref(), Some(attempt.id.as_str()));
    assert_eq!(recovered[0].rung, Some(0));

    // The orphaned attempt is abandoned with the slot freed (base SHA nulled)
    // and its marker cleared.
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "abandoned");
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("engine_restart_orphaned_ladder_attempt")
    );
    assert_eq!(
        row.base_sha_at_trigger, None,
        "UNIQUE slot must be freed for a fresh attempt"
    );
    assert_eq!(row.mechanical_rung_in_flight, None);

    // The parent is back in Review with no attempt pointer, so the watcher
    // re-detects the still-open conflict on the next sweep.
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(reason.is_none());
    assert_eq!(chore_blocked_attempt_id(&db, &chore_id), None);
    assert!(
        db.active_conflict_resolution_for_work_item(&chore_id)
            .unwrap()
            .is_none(),
        "no active attempt should remain after recovery",
    );

    // The freed slot admits a fresh attempt at the original (base, head) key.
    let fresh = db
        .insert_conflict_resolution(ConflictResolutionInsertInput {
            product_id: recovered[0].product_id.clone(),
            work_item_id: chore_id.clone(),
            pr_url: PR.to_owned(),
            pr_number: 42,
            head_branch: "feature".to_owned(),
            base_branch: "main".to_owned(),
            base_sha_at_trigger: Some("base111".to_owned()),
            head_sha_before: Some("head222".to_owned()),
        })
        .unwrap();
    assert!(
        fresh.is_some(),
        "the freed UNIQUE slot must admit a fresh attempt at the same key"
    );
}

#[tokio::test]
async fn reconcile_recovers_bare_pending_attempt_with_no_mechanical_marker() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    // A bare pending, no-marker, no-revision attempt: no rung was ever
    // stamped (e.g. the engine died before entering rung 0, or between
    // rungs with no marker live). `rung` must be reported as `None`, not
    // mistaken for "nothing to recover".
    let (_candidate, attempt, chore_id) = blocked_with_attempt(&db);
    assert_eq!(
        db.get_conflict_resolution(&attempt.id)
            .unwrap()
            .unwrap()
            .mechanical_rung_in_flight,
        None,
    );

    let recovered = db.reconcile_orphaned_conflict_ladder_attempts().unwrap();

    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].work_item_id, chore_id);
    assert_eq!(recovered[0].attempt_id.as_deref(), Some(attempt.id.as_str()));
    assert_eq!(recovered[0].rung, None);

    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "abandoned");
    assert_eq!(
        row.failure_reason.as_deref(),
        Some("engine_restart_orphaned_ladder_attempt")
    );
    assert_eq!(row.base_sha_at_trigger, None, "UNIQUE slot must be freed");

    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(reason.is_none());
    assert_eq!(chore_blocked_attempt_id(&db, &chore_id), None);
}

#[tokio::test]
async fn reconcile_recovers_parent_when_blocked_attempt_row_is_missing() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    // `blocked_attempt_id` points at a row that no longer exists (e.g.
    // hard-deleted out of band). The LEFT JOIN reports `cr.id IS NULL`, so
    // there is nothing to abandon, but the parent must still be flipped
    // back to `in_review` and the dangling pointer cleared.
    let (_candidate, attempt, chore_id) = blocked_with_attempt(&db);
    db.connect()
        .unwrap()
        .execute("DELETE FROM conflict_resolutions WHERE id = ?1", [&attempt.id])
        .unwrap();
    assert_eq!(db.get_conflict_resolution(&attempt.id).unwrap(), None);
    assert_eq!(
        chore_blocked_attempt_id(&db, &chore_id).as_deref(),
        Some(attempt.id.as_str()),
        "the dangling pointer must still be in place before reconcile runs"
    );

    let recovered = db.reconcile_orphaned_conflict_ladder_attempts().unwrap();

    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].work_item_id, chore_id);
    assert_eq!(recovered[0].attempt_id.as_deref(), Some(attempt.id.as_str()));
    assert_eq!(recovered[0].rung, None, "no row to read a rung from");

    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(reason.is_none());
    assert_eq!(chore_blocked_attempt_id(&db, &chore_id), None);
}

#[tokio::test]
async fn reconcile_leaves_revision_backed_and_terminal_attempts_alone() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();

    // (a) A revision-backed in-flight attempt is owned by a dispatched worker
    // (supersede_if_stale handles a dead revision on re-detect), not this sweep.
    let (_candidate, attempt, chore_id) = blocked_with_attempt(&db);
    db.set_conflict_resolution_revision_task_id(&attempt.id, "task_rev_1")
        .unwrap();

    let recovered = db.reconcile_orphaned_conflict_ladder_attempts().unwrap();
    assert!(
        recovered.is_empty(),
        "a revision-backed attempt must not be recovered by the ladder sweep"
    );
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "Blocked");
    assert_eq!(reason.as_deref(), Some("merge_conflict"));
    assert_eq!(
        db.get_conflict_resolution(&attempt.id).unwrap().unwrap().status,
        "pending"
    );

    // (b) A terminal (failed) attempt the parent still points at is a
    // legitimate resting state (churn/human-owned), not a wedge.
    let dir2 = tempdir().unwrap();
    let db2 = boss_work_db::test_support::open_with_cached_schema(dir2.path().join("boss.db")).unwrap();
    let (_c2, attempt2, chore2) = blocked_with_attempt(&db2);
    db2.mark_conflict_resolution_failed(&attempt2.id, "gave_up").unwrap();

    let recovered2 = db2.reconcile_orphaned_conflict_ladder_attempts().unwrap();
    assert!(recovered2.is_empty(), "a terminal attempt must not be recovered");
    let (status2, reason2) = chore_state(&db2, &chore2);
    assert_eq!(status2, "Blocked");
    assert_eq!(reason2.as_deref(), Some("merge_conflict"));
}

/// A resolver that runs and fails on a lockfile-only residue is reported as a
/// terminal regeneration failure — never a silent fall-through to a worker —
/// through the full ladder entry point.
#[tokio::test]
async fn lockfile_only_conflict_with_failing_resolver_never_falls_through_to_a_worker() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let ws = tempdir().unwrap();
    write_conflicted_lock_workspace(ws.path());
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["Cargo.lock".to_owned()]),
        ws.path().to_path_buf(),
    );

    let outcome = try_mechanical_rungs_with(
        &db,
        pub_.as_ref(),
        &cube,
        &candidate,
        &attempt,
        &failing_resolvers,
        Default::default(),
    )
    .await;

    assert_eq!(outcome, LadderOutcome::LockfileRegenerationFailed);
    assert!(cube.pushes.lock().await.is_empty());
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert!(
        row.ladder_reason
            .as_deref()
            .unwrap()
            .contains("regeneration tool exited 1")
    );
    assert_eq!(row.status, "failed");
    assert!(row.revision_task_id.is_none());
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "Blocked");
    assert_eq!(reason.as_deref(), Some("merge_conflict"));
}

// ──────────────── per-path rules and keep-both at rung 0 ────────────────
//
// These go through `try_mechanical_rungs`, the production entry point, so
// they cover the rules being read from the file beside the work database
// and reaching the registry rung 0 uses. The rule under test needs no
// formatter, which keeps the tests free of host tools; the keep-both
// logic itself is unit-tested in the resolver crate.

/// A list file in which both sides added one entry at the same spot.
const SAME_SPOT_INSERTIONS: &str = "alpha\n<<<<<<< Conflict 1 of 1\n%%%%%%% Changes from base to side #1\n+from-main\n+++++++ Contents of side #2\nfrom-pr\n>>>>>>> Conflict 1 of 1 ends\nomega\n";

const KEEP_BOTH_RULE: &str = "[[keep_both]]\nname = \"entry_list\"\nglob = \"registry.list\"\n";

/// A leased workspace holding `registry.list` with [`SAME_SPOT_INSERTIONS`].
fn conflicted_list_workspace() -> tempfile::TempDir {
    let ws = tempdir().unwrap();
    std::fs::write(ws.path().join("registry.list"), SAME_SPOT_INSERTIONS).unwrap();
    ws
}

#[tokio::test]
async fn rung0_applies_a_per_path_rule_from_the_recipes_file_beside_the_database() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    std::fs::write(dir.path().join("conflict-recipes.toml"), KEEP_BOTH_RULE).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let ws = conflicted_list_workspace();
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["registry.list".to_owned()]),
        ws.path().to_path_buf(),
    );

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(outcome, LadderOutcome::Retired);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("registry.list")).unwrap(),
        "alpha\nfrom-main\nfrom-pr\nomega\n",
        "both insertions must be kept, the base branch's first"
    );
    let row = db.get_conflict_resolution(&attempt.id).unwrap().unwrap();
    assert_eq!(row.status, "succeeded");
    assert_eq!(row.resolved_by_rung, Some(0));
    assert!(
        row.revision_task_id.is_none(),
        "no worker revision for a keep-both rule"
    );
    assert_eq!(*cube.pushes.lock().await, vec![42]);
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "InReview");
    assert!(reason.is_none(), "block should be cleared, got {reason:?}");
}

#[tokio::test]
async fn rung0_without_a_rule_leaves_the_same_conflict_to_a_worker() {
    // No recipes file: the rule mechanism is inert until a
    // `conflict-recipes.toml` exists, and nothing built in claims this path.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let ws = conflicted_list_workspace();
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["registry.list".to_owned()]),
        ws.path().to_path_buf(),
    );

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert!(
        matches!(
            outcome,
            LadderOutcome::FellThrough {
                residual_conflict_files: Some(1),
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(cube.pushes.lock().await.is_empty());
    assert_eq!(
        std::fs::read_to_string(ws.path().join("registry.list")).unwrap(),
        SAME_SPOT_INSERTIONS,
        "an unresolved file must be left exactly as it was"
    );
}

#[tokio::test]
async fn rung0_keep_both_resolution_is_still_halted_by_the_deletion_tripwire() {
    // Keeping both sides is preserving by construction, but the tripwire
    // judges the pushed result, not the resolver's intent. A flagged
    // deletion halts a keep-both resolution like any other.
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    std::fs::write(dir.path().join("conflict-recipes.toml"), KEEP_BOTH_RULE).unwrap();
    let (candidate, attempt, chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let ws = conflicted_list_workspace();
    let cube = ScriptCube {
        tripwire_findings: vec!["`registry.list` — added by a merged parent, removed by this resolution".to_owned()],
        workspace_path: ws.path().to_path_buf(),
        ..ScriptCube::new(Script::Conflicts(vec!["registry.list".to_owned()]))
    };

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert_eq!(outcome, LadderOutcome::HaltedForSignoff { had_conflicts: true });
    let (status, reason) = chore_state(&db, &chore_id);
    assert_eq!(status, "Blocked");
    assert_eq!(reason.as_deref(), Some("deletion_signoff"));
    let typed = pub_.typed_events.lock().await;
    assert!(
        !typed
            .iter()
            .any(|(_, e)| matches!(e, FrontendEvent::ConflictResolutionSucceeded { .. })),
        "a tripwire-halted attempt must not publish ConflictResolutionSucceeded"
    );
}

#[tokio::test]
async fn an_invalid_recipes_file_applies_none_of_its_rules() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    // The first rule is fine; the second has an unparsable glob.
    std::fs::write(
        dir.path().join("conflict-recipes.toml"),
        format!("{KEEP_BOTH_RULE}\n[[keep_both]]\nname = \"broken\"\nglob = \"[\"\n"),
    )
    .unwrap();
    assert!(load_conflict_rules(&db).is_empty());

    let (candidate, attempt, _chore_id) = blocked_with_attempt(&db);
    let pub_ = Arc::new(RecordingPublisher::default());
    let ws = conflicted_list_workspace();
    let cube = ScriptCube::with_workspace_path(
        Script::Conflicts(vec!["registry.list".to_owned()]),
        ws.path().to_path_buf(),
    );

    let outcome = try_mechanical_rungs(&db, pub_.as_ref(), &cube, &candidate, &attempt, Default::default()).await;

    assert!(matches!(outcome, LadderOutcome::FellThrough { .. }), "{outcome:?}");
    assert!(cube.pushes.lock().await.is_empty());
}

#[test]
fn conflict_rules_are_read_from_beside_the_work_database() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    assert!(load_conflict_rules(&db).is_empty(), "no file means no rules");

    std::fs::write(dir.path().join("conflict-recipes.toml"), KEEP_BOTH_RULE).unwrap();
    let rules = load_conflict_rules(&db);
    assert_eq!(rules.keep_both.len(), 1);
    assert_eq!(rules.keep_both[0].name, "entry_list");
    assert!(rules.recipes.is_empty());
}

#[test]
fn a_github_read_that_still_shows_the_pre_push_head_is_not_the_rung_push() {
    assert!(!super::head_is_the_rung_push("aaa", Some("aaa")));
    assert!(super::head_is_the_rung_push("bbb", Some("aaa")));
    assert!(!super::head_is_the_rung_push("", Some("aaa")));
    assert!(super::head_is_the_rung_push("bbb", None));
}

#[test]
fn conflict_rules_view_delivers_configured_recipes_and_keep_both_rules() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    assert_eq!(conflict_rules_view(&db), ConflictRulesView::default());

    std::fs::write(
        dir.path().join("conflict-recipes.toml"),
        format!(
            "{KEEP_BOTH_RULE}\n[[recipe]]\nname = \"cargo_lock\"\nglob = \"**/Cargo.lock\"\n\
             resolve_command = [\"cargo\", \"generate-lockfile\"]\nworkdir = \"tools\"\n"
        ),
    )
    .unwrap();
    let view = conflict_rules_view(&db);
    assert_eq!(view.keep_both.len(), 1);
    assert_eq!(view.keep_both[0].name, "entry_list");
    assert_eq!(view.keep_both[0].glob, "registry.list");
    assert_eq!(view.keep_both[0].format_command, None);
    assert_eq!(view.recipes.len(), 1);
    assert_eq!(view.recipes[0].name, "cargo_lock");
    assert_eq!(view.recipes[0].resolve_command, ["cargo", "generate-lockfile"]);
    assert_eq!(view.recipes[0].workdir.as_deref(), Some("tools"));

    // A broken file applies none of its rules, so none are delivered.
    std::fs::write(
        dir.path().join("conflict-recipes.toml"),
        "[[keep_both]]\nname = \"x\"\nglob = \"[\"\n",
    )
    .unwrap();
    assert_eq!(conflict_rules_view(&db), ConflictRulesView::default());
}

struct ReadyDraftGhRunner {
    head: String,
    marked_ready: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl boss_github::gh_runner::GhRunner for ReadyDraftGhRunner {
    async fn graphql(
        &self,
        query: &str,
        _vars: &[(&str, &str)],
        _repo: Option<&str>,
    ) -> std::result::Result<serde_json::Value, boss_github::gh_runner::GhRunnerError> {
        if query == boss_engine_pr_publication::PR_TARGET_QUERY {
            return Ok(serde_json::json!({
                "data": {
                    "node": {
                        "headRefOid": self.head,
                        "baseRefName": "main",
                        "baseRepository": { "nameWithOwner": "spinyfin/mono" }
                    }
                }
            }));
        }
        self.marked_ready.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(serde_json::json!({
            "data": { "markPullRequestReadyForReview": { "pullRequest": { "isDraft": false } } }
        }))
    }

    async fn rest_get(
        &self,
        path: &str,
        _repo: Option<&str>,
    ) -> std::result::Result<boss_github::gh_runner::GhResponse, boss_github::gh_runner::GhRunnerError> {
        let body = if path.contains("/rules/") {
            serde_json::json!([])
        } else {
            serde_json::json!({
                "protected": true,
                "protection": {
                    "required_status_checks": { "enforcement_level": "non_admins", "contexts": ["build"] }
                }
            })
        };
        Ok(boss_github::gh_runner::GhResponse { body })
    }

    async fn rest_patch(
        &self,
        _path: &str,
        _fields: &[(&str, &str)],
        _repo: Option<&str>,
    ) -> std::result::Result<boss_github::gh_runner::GhResponse, boss_github::gh_runner::GhRunnerError> {
        unimplemented!()
    }

    async fn rest_post(
        &self,
        _path: &str,
        _body: &serde_json::Value,
        _repo: Option<&str>,
    ) -> std::result::Result<boss_github::gh_runner::GhResponse, boss_github::gh_runner::GhRunnerError> {
        unimplemented!()
    }
}

fn green_draft_probe(pr_url: &str, head: &str) -> boss_observation_contracts::PrLifecycleProbe {
    boss_observation_contracts::PrLifecycleProbe::builder()
        .url(pr_url)
        .node_id("PR_node")
        .state(boss_observation_contracts::PrLifecycleState::Open(
            boss_observation_contracts::OpenPrStatus::clean(),
        ))
        .review(boss_observation_contracts::PrReviewState::Unknown)
        .labels(Vec::new())
        .head_ref_oid(head)
        .head_ref_name("boss/exec-1")
        .is_draft(true)
        .ci_checks(boss_observation_contracts::ci_observations::CiChecks {
            completeness: boss_observation_contracts::ci_observations::CiCompleteness::Complete,
            required_status: boss_observation_contracts::OpenPrCiStatus::Clean,
            checks: vec![boss_observation_contracts::ci_observations::CiCheck {
                name: "build".to_owned(),
                verdict: boss_github::LeafVerdict::Pass,
                details_url: None,
                required: true,
                role: boss_observation_contracts::ci_observations::CheckRole::Ci,
                status: None,
                conclusion: None,
            }],
        })
        .build()
}

#[tokio::test]
async fn engine_rebase_carries_delivered_draft_forward_to_pushed_head() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _product_id) = blocked_with_attempt(&db);
    let head_before = attempt.head_sha_before.clone().unwrap_or_else(|| "aaa".to_owned());
    let pushed_head = "bbb".to_owned();

    // Mark the PR as an engine-owned draft already delivered at `head_before`.
    db.record_draft_pr_created(&candidate.pr_url, &candidate.work_item_id, false)
        .unwrap();
    db.accept_draft_pr_delivery(&candidate.pr_url, &head_before, Some("exec-1"))
        .unwrap();
    db.record_draft_pr_published_head(&candidate.pr_url, "exec-1", &head_before)
        .unwrap();

    let mut cube = ScriptCube::new(Script::CleanPushed);
    cube.pushed_head = Some(pushed_head.clone());
    let publisher = RecordingPublisher::default();

    let outcome = try_mechanical_rungs(&db, &publisher, &cube, &candidate, &attempt, Default::default()).await;
    assert_eq!(outcome, LadderOutcome::Retired);

    let draft = db.draft_publication(&candidate.pr_url).unwrap().unwrap();
    assert_eq!(draft.delivered_head.as_deref(), Some(pushed_head.as_str()));
    assert_eq!(draft.delivered_execution_id.as_deref(), Some("exec-1"));

    // Run publication with a green draft probe at the pushed head and confirm it publishes.
    let gh = ReadyDraftGhRunner {
        head: pushed_head.clone(),
        marked_ready: std::sync::atomic::AtomicBool::new(false),
    };
    let watches = db.draft_publication_watches().unwrap();
    let mut probes = std::collections::HashMap::new();
    probes.insert(
        candidate.pr_url.clone(),
        Ok(green_draft_probe(&candidate.pr_url, &pushed_head)),
    );
    let report = boss_engine_pr_publication::DraftPrPublisher::new(&db, &gh)
        .publish_ready(&watches, &probes, true, 1_000_000)
        .await;
    assert_eq!(report.published, vec![candidate.pr_url.clone()]);
    assert!(gh.marked_ready.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        db.draft_publication(&candidate.pr_url)
            .unwrap()
            .unwrap()
            .published_at
            .is_some()
    );

    // A rebase whose previous head does not match the delivered head must not adopt it.
    assert!(
        !db.advance_draft_pr_delivery_for_engine_rebase(&candidate.pr_url, "different-head", "ccc", true)
            .unwrap()
    );
}

#[tokio::test]
async fn engine_rebase_carries_forward_when_delivered_head_not_yet_recorded() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _product_id) = blocked_with_attempt(&db);
    let head_before = attempt.head_sha_before.clone().unwrap_or_else(|| "aaa".to_owned());
    let pushed_head = "bbb".to_owned();

    // Seed an execution that finished delivering `head_before` without a
    // `delivered_head` recorded yet on `pr_draft_publications`.
    let exec = db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(candidate.work_item_id.clone())
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .repo_remote_url("https://github.com/spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions
             SET status = 'completed', run_done_outcome = 'delivered', started_at = '100', pr_head_after = ?2
             WHERE id = ?1",
            rusqlite::params![exec.id, head_before],
        )
        .unwrap();
    db.record_draft_pr_created(&candidate.pr_url, &candidate.work_item_id, false)
        .unwrap();
    db.record_draft_pr_published_head(&candidate.pr_url, &exec.id, &head_before)
        .unwrap();
    assert_eq!(
        db.draft_publication(&candidate.pr_url).unwrap().unwrap().delivered_head,
        None
    );

    let mut cube = ScriptCube::new(Script::CleanPushed);
    cube.pushed_head = Some(pushed_head.clone());
    let publisher = RecordingPublisher::default();

    let outcome = try_mechanical_rungs(&db, &publisher, &cube, &candidate, &attempt, Default::default()).await;
    assert_eq!(outcome, LadderOutcome::Retired);

    let draft = db.draft_publication(&candidate.pr_url).unwrap().unwrap();
    assert_eq!(draft.delivered_head.as_deref(), Some(pushed_head.as_str()));
    assert_eq!(draft.delivered_execution_id.as_deref(), Some(exec.id.as_str()));

    let gh = ReadyDraftGhRunner {
        head: pushed_head.clone(),
        marked_ready: std::sync::atomic::AtomicBool::new(false),
    };
    let watches = db.draft_publication_watches().unwrap();
    let mut probes = std::collections::HashMap::new();
    probes.insert(
        candidate.pr_url.clone(),
        Ok(green_draft_probe(&candidate.pr_url, &pushed_head)),
    );
    let report = boss_engine_pr_publication::DraftPrPublisher::new(&db, &gh)
        .publish_ready(&watches, &probes, true, 1_000_000)
        .await;
    assert_eq!(report.published, vec![candidate.pr_url.clone()]);
    assert!(gh.marked_ready.load(std::sync::atomic::Ordering::SeqCst));
}

#[path = "conflict_ladder_merge_safety_tests.rs"]
mod merge_safety;

#[tokio::test]
async fn deletion_signoff_approval_carries_draft_delivery_to_the_halted_push() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _product_id) = blocked_with_attempt(&db);
    let head_before = attempt.head_sha_before.clone().unwrap_or_else(|| "aaa".to_owned());
    let pushed_head = "bbb".to_owned();

    db.record_draft_pr_created(&candidate.pr_url, &candidate.work_item_id, false)
        .unwrap();
    db.accept_draft_pr_delivery(&candidate.pr_url, &head_before, Some("exec-1"))
        .unwrap();
    db.record_draft_pr_published_head(&candidate.pr_url, "exec-1", &head_before)
        .unwrap();

    db.halt_conflict_resolution_for_deletion_signoff_with_reclassify(
        &attempt.id,
        1,
        &["gone.rs".to_owned()],
        false,
        Some(&pushed_head),
        boss_work_db::DraftCarryForwardSettings {
            enabled: true,
            declarations_required: true,
        },
    )
    .unwrap();
    assert_eq!(
        db.draft_publication(&candidate.pr_url)
            .unwrap()
            .unwrap()
            .delivered_head
            .as_deref(),
        Some(head_before.as_str()),
        "the halt itself must not carry delivery"
    );

    // Moving the card back to Review approves the sign-off. The ordinary
    // WorkDb update path performs the deferred carry-forward.
    db.update_work_item(
        &candidate.work_item_id,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let draft = db.draft_publication(&candidate.pr_url).unwrap().unwrap();
    assert_eq!(draft.delivered_head.as_deref(), Some(pushed_head.as_str()));
    assert_eq!(draft.delivered_execution_id.as_deref(), Some("exec-1"));
}

#[tokio::test]
async fn deletion_signoff_approval_honours_the_recorded_carry_forward_kill_switch() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let (candidate, attempt, _product_id) = blocked_with_attempt(&db);
    let head_before = attempt.head_sha_before.clone().unwrap_or_else(|| "aaa".to_owned());

    db.record_draft_pr_created(&candidate.pr_url, &candidate.work_item_id, false)
        .unwrap();
    db.accept_draft_pr_delivery(&candidate.pr_url, &head_before, Some("exec-1"))
        .unwrap();

    db.halt_conflict_resolution_for_deletion_signoff_with_reclassify(
        &attempt.id,
        1,
        &["gone.rs".to_owned()],
        false,
        Some("bbb"),
        boss_work_db::DraftCarryForwardSettings {
            enabled: false,
            declarations_required: true,
        },
    )
    .unwrap();

    db.update_work_item(
        &candidate.work_item_id,
        WorkItemPatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();

    let draft = db.draft_publication(&candidate.pr_url).unwrap().unwrap();
    assert_eq!(draft.delivered_head.as_deref(), Some(head_before.as_str()));
}

#[test]
fn draft_carry_policy_comes_from_feature_flags_at_each_entry_point() {
    let dir = tempdir().unwrap();
    let flags = boss_feature_flags::FeatureFlagsStore::new(dir.path().join("flags.toml"));
    flags.load().unwrap();
    let policy = DraftCarryForwardPolicy::from_feature_flags(Some(&flags));
    assert!(policy.enabled);
    assert!(policy.declarations_required);

    flags
        .set(boss_feature_flags::DRAFT_PR_ENGINE_REBASE_CARRY_FORWARD_FLAG, false)
        .unwrap();
    flags.set("worker_terminal_protocol", false).unwrap();
    let policy = DraftCarryForwardPolicy::from_feature_flags(Some(&flags));
    assert!(!policy.enabled);
    assert!(!policy.declarations_required);

    flags.set("worker_terminal_protocol", true).unwrap();
    flags.set("pr_inference_recovery_only", false).unwrap();
    let policy = DraftCarryForwardPolicy::from_feature_flags(Some(&flags));
    assert!(!policy.declarations_required);
}
