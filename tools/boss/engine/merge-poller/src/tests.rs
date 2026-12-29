use boss_work_db::WorkDbTestCreators;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::metrics::Registry;
use anyhow::Result;
use async_trait::async_trait;
use boss_execution_contracts::{CubeClient, CubeRepoSummary, CubeWorkspaceStatus, ExecutionPublisher};
use boss_observation_contracts::DesignDetection;
#[cfg(test)]
use tempfile::tempdir;
use tokio::sync::Mutex;

use super::*;
use crate::test_support::*;
#[cfg(test)]
use crate::work::{CommentAnchor, CreateCommentInput, WorkItem};
use crate::work::{
    CreateProjectInput, CreateTaskInput, ExecutionStatus, FinishExecutionRunInput, PendingMergeCheck, PrStateChecker,
    WorkDb, WorkItemPatch,
};

pub struct StubProbe {
    pub states: std::sync::Mutex<std::collections::HashMap<String, Result<PrLifecycleProbe, String>>>,
    pub calls: std::sync::Mutex<Vec<String>>,
}

impl StubProbe {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            states: std::sync::Mutex::new(Default::default()),
            calls: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn call_count(&self, url: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| seen.as_str() == url)
            .count()
    }

    pub fn set_probe(&self, url: &str, probe: PrLifecycleProbe) {
        self.states.lock().unwrap().insert(url.to_owned(), Ok(probe));
    }

    pub fn set(&self, url: &str, state: PrLifecycleState) {
        self.set_with_base(url, state, None);
    }

    pub fn set_with_base(&self, url: &str, state: PrLifecycleState, base_ref_oid: Option<&str>) {
        self.states.lock().unwrap().insert(
            url.to_owned(),
            Ok(PrLifecycleProbe::builder()
                .url(url.to_owned())
                .state(state)
                .maybe_base_ref_oid(base_ref_oid.map(str::to_owned))
                .labels(Vec::new())
                .review(PrReviewState::Unknown)
                .build()),
        );
    }

    /// Set a probe with both `base_ref_oid` and `head_ref_oid`
    /// populated. The conflict attempt's unique key is keyed on the
    /// base sha; the CI remediation's unique key needs the head sha
    /// (and `on_ci_failure_detected` defers entirely when it is
    /// missing). Stranded-recovery regression tests vary both across
    /// sweeps so a fresh attempt row (and a fresh revision) can be
    /// inserted for the re-conflict / re-failure.
    pub fn set_with_base_head(&self, url: &str, state: PrLifecycleState, base_ref_oid: &str, head_ref_oid: &str) {
        self.states.lock().unwrap().insert(
            url.to_owned(),
            Ok(PrLifecycleProbe::builder()
                .url(url.to_owned())
                .state(state)
                .base_ref_oid(base_ref_oid.to_owned())
                .head_ref_oid(head_ref_oid.to_owned())
                .head_ref_name("feature-branch")
                .base_ref_name("main")
                .labels(Vec::new())
                .review(PrReviewState::Unknown)
                .build()),
        );
    }

    pub fn set_with_labels(&self, url: &str, state: PrLifecycleState, labels: &[&str]) {
        self.states.lock().unwrap().insert(
            url.to_owned(),
            Ok(PrLifecycleProbe::builder()
                .url(url.to_owned())
                .state(state)
                .labels(labels.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
                .review(PrReviewState::Unknown)
                .build()),
        );
    }

    pub fn set_err(&self, url: &str, msg: &str) {
        self.states.lock().unwrap().insert(url.to_owned(), Err(msg.to_owned()));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tier {
    Full,
    Shallow,
}

/// A probe that answers from a [`StubProbe`] and records, per call, which
/// tier asked and for which PRs.
pub struct TierProbe {
    pub stub: Arc<StubProbe>,
    pub calls: std::sync::Mutex<Vec<(Tier, Vec<String>)>>,
}

impl TierProbe {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            stub: StubProbe::new(),
            calls: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// The PRs each tier was asked about since the last call.
    pub fn take(&self) -> (std::collections::HashSet<String>, std::collections::HashSet<String>) {
        let mut full = std::collections::HashSet::new();
        let mut shallow = std::collections::HashSet::new();
        for (tier, urls) in std::mem::take(&mut *self.calls.lock().unwrap()) {
            match tier {
                Tier::Full => full.extend(urls),
                Tier::Shallow => shallow.extend(urls),
            }
        }
        (full, shallow)
    }
}

#[async_trait]
impl MergeProbe for TierProbe {
    async fn probe(&self, url: &str) -> Result<PrLifecycleProbe> {
        self.stub.probe(url).await
    }

    async fn probe_batch(&self, urls: &[String]) -> HashMap<String, std::result::Result<PrLifecycleProbe, String>> {
        self.calls.lock().unwrap().push((Tier::Full, urls.to_vec()));
        let mut out = HashMap::new();
        for url in urls {
            out.insert(url.clone(), self.stub.probe(url).await.map_err(|err| err.to_string()));
        }
        out
    }

    async fn probe_shallow_batch(&self, urls: &[String]) -> HashMap<String, std::result::Result<ShallowProbe, String>> {
        self.calls.lock().unwrap().push((Tier::Shallow, urls.to_vec()));
        let mut out = HashMap::new();
        for url in urls {
            let result = self
                .stub
                .probe(url)
                .await
                .map(ShallowProbe::from_full)
                .map_err(|err| err.to_string());
            out.insert(url.clone(), result);
        }
        out
    }
}

/// Sweep host that records `disarm_stopped_merge` and no-ops everything else.
#[derive(Default)]
pub struct NoopSweepHost {
    pub size_eligible_family: Option<String>,
    pub disarms: AtomicUsize,
}

struct NoopSweepPasses;

#[async_trait]
impl SweepPasses for NoopSweepPasses {
    async fn run_speculative_pass(&mut self, _: &WorkDb, _: &dyn CubeClient, _: &Registry, _: &[PendingMergeCheck]) {}

    fn stacking_pass_due(&self, _: Instant) -> bool {
        false
    }

    async fn run_stacking_pass(
        &mut self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: &Registry,
        _: &[PendingMergeCheck],
    ) {
    }
}

#[async_trait]
impl ConflictHandling for NoopSweepHost {
    async fn on_conflict_detected(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: ConflictResponse<'_>,
        _: &dyn PrStateChecker,
        _: &PendingMergeCheck,
        _: &PrLifecycleProbe,
    ) -> bool {
        false
    }

    async fn on_conflict_resolved(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: Option<&dyn CubeClient>,
        _: &PendingMergeCheck,
        _: ConflictCleared<'_>,
    ) -> bool {
        false
    }

    async fn disarm_stopped_merge(&self, _: &WorkDb, _: &dyn ExecutionPublisher, _: &PendingMergeCheck) {
        self.disarms.fetch_add(1, Ordering::SeqCst);
    }

    fn retire_moot_conflict_revisions(&self, _: &WorkDb, _: &PendingMergeCheck, _: &[String]) -> usize {
        0
    }
}

#[async_trait]
impl DesignDetection for NoopSweepHost {
    async fn on_task_doc_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str) {}

    async fn on_task_doc_pr_merged(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: Option<&str>) {}

    async fn on_design_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: &str) {}

    async fn on_design_pr_merged(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: &str, _: Option<&str>) {}
}

impl PopulationRequests for NoopSweepHost {
    fn enqueue_from_merge(&self, _: &WorkDb, _: PopulationRequest) {}
}

impl crate::host::SweepHost for NoopSweepHost {
    fn post_merge_size_eligibility(&self, cycle_root_id: &str) -> bool {
        self.size_eligible_family.as_deref() == Some(cycle_root_id)
    }
}

impl LoopPasses for NoopSweepHost {
    fn start_passes(&self) -> Box<dyn SweepPasses> {
        Box::new(NoopSweepPasses)
    }
}

#[async_trait]
impl MergeProbe for StubProbe {
    async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
        self.calls.lock().unwrap().push(pr_url.to_owned());
        let map = self.states.lock().unwrap();
        match map.get(pr_url) {
            Some(Ok(state)) => Ok(state.clone()),
            Some(Err(msg)) => Err(anyhow!(msg.clone())),
            None => Ok(PrLifecycleProbe::builder()
                .url(pr_url.to_owned())
                .state(PrLifecycleState::Open(OpenPrStatus::clean()))
                .labels(Vec::new())
                .review(PrReviewState::Unknown)
                .build()),
        }
    }
}

/// Build a `kind = 'project_task'` row in `in_review` with a PR
/// attached — the post-completion shape that the merge poller
/// must also sweep, not just `kind = 'chore'`.
pub fn make_project_task_in_review(db: &WorkDb, name: &str, pr_url: &str) -> (String, String) {
    let product = create_test_product_with_repo(db, &format!("Product-{name}"), Some("git@github.com:foo/bar.git"));
    let project = db
        .create_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: format!("Project-{name}"),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let task = db
        .create_task(
            CreateTaskInput::builder()
                .product_id(product.id.clone())
                .project_id(project.id.clone())
                .name(name)
                .autostart(false)
                .build(),
        )
        .unwrap();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    (product.id, task.id)
}

pub fn make_chore_in_review(db: &WorkDb, name: &str, pr_url: &str) -> (String, String) {
    let product = create_test_product_with_repo(db, &format!("Product-{name}"), Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), name);
    // Move chore directly to in_review with a pr_url, mirroring
    // the post-completion state.
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    (product.id, chore.id)
}

/// Stub `CubeClient` that records every `release_workspace` call.
#[derive(Default)]
pub struct RecordingCubeClient {
    pub releases: Mutex<Vec<String>>,
}

crate::stub_cube_client! { RecordingCubeClient {
    async fn release_workspace(&self, lease_id: &str) -> Result<()> {
        self.releases.lock().await.push(lease_id.to_owned());
        Ok(())
    }
    async fn heartbeat_lease(&self, _: &str, _: Option<u64>) -> Result<()> {
        Ok(())
    }
    async fn force_release_lease(&self, _: &str, _: Option<&str>) -> Result<()> {
        Ok(())
    }
    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        Ok(Vec::new())
    }
    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        Ok(Vec::new())
    }
} }

/// Helper to build a probe with CI failures + a head sha.
pub fn probe_ci_failing(pr: &str, head_sha: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr.to_owned())
        .state(PrLifecycleState::Open(OpenPrStatus::ci_failing(vec![
            RequiredCheckFailure {
                job_key: None,
                name: "ci/test".into(),
                conclusion: "FAILURE".into(),
                target_url: "".into(),
                provider: CiProvider::Other,
                provider_job_id: None,
            },
        ])))
        .base_ref_oid("base-1")
        .head_ref_oid(head_sha.to_owned())
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

pub fn probe_ci_clean(pr: &str, head_sha: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr.to_owned())
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .base_ref_oid("base-1")
        .head_ref_oid(head_sha.to_owned())
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

/// Probe whose CI is non-terminal (`InFlight`) — the state a rollup
/// with at least one still-running required check collapses to,
/// including the "one leaf already failed but others are still running"
/// case after the terminal-failure gate (see `classify_ci`).
pub fn probe_ci_in_flight(pr: &str, head_sha: &str) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr.to_owned())
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::InFlight,
        }))
        .base_ref_oid("base-1")
        .head_ref_oid(head_sha.to_owned())
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

/// Which blocking signal a stranded-recovery case exercises. The
/// reconciliation pass is parameterised over both so a conflict-only or
/// ci-only regression cannot hide (work-item requirement #6).
#[derive(Clone, Copy)]
pub enum StrandKind {
    Conflict,
    Ci,
}

impl StrandKind {
    /// The `task_blocked_signals.reason` literal this kind arms.
    pub fn reason(self) -> &'static str {
        match self {
            StrandKind::Conflict => "merge_conflict",
            StrandKind::Ci => "ci_failure",
        }
    }
}

/// Point a stub probe at `pr` reporting the dirty/red signal for `kind`,
/// keyed on the given base/head SHAs so a fresh attempt row can be
/// inserted for a re-conflict / re-failure.
pub fn set_dirty_probe(probe: &StubProbe, pr: &str, kind: StrandKind, base_sha: &str, head_sha: &str) {
    match kind {
        StrandKind::Conflict => probe.set_with_base_head(
            pr,
            PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            base_sha,
            head_sha,
        ),
        StrandKind::Ci => {
            probe
                .states
                .lock()
                .unwrap()
                .insert(pr.to_owned(), Ok(probe_ci_failing(pr, head_sha)));
        }
    }
}

/// Helper to build a `gh pr view --json …` JSON document for the
/// parser-matrix tests. Defaults give an OPEN mergeable PR with no
/// labels and no rollup; per-test overrides re-shape specific fields.
pub fn json_doc(
    state: &str,
    merged_at: &str,
    mergeable: &str,
    merge_state_status: &str,
    // (base_ref_oid, head_ref_oid) — bundled to keep the parameter
    // count under clippy::too_many_arguments.
    ref_oids: (&str, &str),
    labels: &[&str],
    rollup: serde_json::Value,
) -> String {
    let (base_ref_oid, head_ref_oid) = ref_oids;
    let labels_json: Vec<serde_json::Value> = labels.iter().map(|n| serde_json::json!({ "name": n })).collect();
    serde_json::json!({
        "state": state,
        "mergedAt": merged_at,
        "closedAt": "",
        "mergeable": mergeable,
        "mergeStateStatus": merge_state_status,
        "baseRefOid": base_ref_oid,
        "headRefOid": head_ref_oid,
        "labels": labels_json,
        "statusCheckRollup": rollup,
        "ciRollupComplete": true,
    })
    .to_string()
}

pub fn gh_api_include_body(status_line: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut out = format!("{status_line}\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(body);
    out
}

#[cfg(unix)]
pub fn test_exit_status(code: i32) -> std::process::ExitStatus {
    use std::os::unix::process::ExitStatusExt;
    std::process::ExitStatus::from_raw(code << 8)
}

/// Build a CheckRun rollup leaf with the given name + verdict shape.
pub fn check_run(name: &str, status: &str, conclusion: &str) -> serde_json::Value {
    serde_json::json!({
        "name": name,
        "status": status,
        "conclusion": conclusion,
        "isRequired": true,
    })
}

pub struct NoopCubeClient;

crate::stub_cube_client! { NoopCubeClient {
    async fn goto_workspace(&self, _: &std::path::Path, _: u64) -> Result<()> {
        Ok(())
    }
    async fn release_workspace(&self, _: &str) -> Result<()> {
        Ok(())
    }
    async fn heartbeat_lease(&self, _: &str, _: Option<u64>) -> Result<()> {
        Ok(())
    }
    async fn force_release_lease(&self, _: &str, _: Option<&str>) -> Result<()> {
        Ok(())
    }
    async fn list_workspaces(&self) -> Result<Vec<CubeWorkspaceStatus>> {
        Ok(Vec::new())
    }
    async fn list_repos(&self) -> Result<Vec<CubeRepoSummary>> {
        Ok(Vec::new())
    }
} }

pub fn make_abandoned_chore_with_workspace(db: &WorkDb, name: &str) -> (String, String, String) {
    let product = create_test_product_with_repo(db, &format!("Prod-{name}"), Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), name);
    let exec = crate::work::test_support::request_manual_execution(db, chore.id.clone());
    let (exec, run) = db
        .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/ws/1")
        .unwrap();
    db.finish_execution_run(
        FinishExecutionRunInput::builder()
            .execution_id(&exec.id)
            .run_id(&run.id)
            .execution_status(ExecutionStatus::WaitingHuman)
            .run_status("completed")
            .build(),
    )
    .unwrap();
    // Simulate orphan sweep abandoning exec_A.
    db.mark_execution_redundant(&exec.id).unwrap();
    (product.id, chore.id, exec.id)
}

/// Build a chore that is `blocked: ci_failure` with a PR and a live
/// worker execution still attached (status `running`). Mirrors the
/// issue-#898 scenario: a worker that fixed CI but is left polling.
/// Returns `(product_id, chore_id, execution_id)`.
pub fn make_blocked_ci_chore_with_live_worker(db: &WorkDb, name: &str, pr: &str) -> (String, String, String) {
    // Launch the worker first: its PR and block are recorded afterwards, so
    // the sweep finds a blocked item with a live worker, and an explicit
    // start does not clear the block.
    let product = create_test_product_with_repo(db, &format!("Product-{name}"), Some("git@github.com:foo/bar.git"));
    let chore = create_test_chore_manual(db, product.id.clone(), name).id;
    let product_id = product.id;
    let exec = crate::work::test_support::request_manual_execution(db, chore.clone());
    let (exec, _run) = db
        .start_execution_run(&exec.id, "agent-1", "repo-1", "lease-1", "ws-1", "/ws/1")
        .unwrap();
    db.update_work_item(
        &chore,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    db.mark_chore_blocked_ci_failure(&chore, pr, None).unwrap();
    // Precondition: the worker is live for the task.
    assert!(
        db.get_live_execution_for_work_item(&chore, "").unwrap().is_some(),
        "setup: worker should be live before the sweep",
    );
    (product_id, chore, exec.id)
}

/// Stable string tag for a `LeafVerdict` so the `normalize_leaf` cases
/// can assert with `assert_eq!` (the enum itself isn't `PartialEq`).
/// `Fail` carries its conclusion so we can check it is preserved.
#[cfg(test)]
pub(crate) fn leaf_tag(v: &super::LeafVerdict) -> String {
    match v {
        super::LeafVerdict::InFlight => "InFlight".to_owned(),
        super::LeafVerdict::Pass => "Pass".to_owned(),
        super::LeafVerdict::Fail { conclusion } => format!("Fail:{conclusion}"),
    }
}

/// Build a minimal `RequiredCheckFailure` for the pure-helper tests
/// below; only `name` and `conclusion` are meaningful to those helpers,
/// the rest are filler.
pub fn failure(name: &str, conclusion: &str) -> RequiredCheckFailure {
    RequiredCheckFailure {
        job_key: None,
        name: name.to_owned(),
        conclusion: conclusion.to_owned(),
        target_url: String::new(),
        provider: CiProvider::Other,
        provider_job_id: None,
    }
}

/// Test-only helper for building a minimal `Open(clean)` probe with the
/// merge-queue and auto-merge fields under test; every other field is a
/// harmless default.
pub fn probe_with_queue_fields(
    in_merge_queue: bool,
    merge_queue_entry_state: Option<&str>,
    merge_queue_position: Option<i64>,
    merge_queue_enqueued_at: Option<&str>,
    auto_merge_enabled: bool,
    auto_merge_enabled_at: Option<&str>,
) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url("https://github.com/foo/bar/pull/1")
        .state(PrLifecycleState::Open(OpenPrStatus::clean()))
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .github_merge_queue_available(true)
        .in_merge_queue(in_merge_queue)
        .maybe_merge_queue_entry_state(merge_queue_entry_state.map(str::to_owned))
        .maybe_merge_queue_position(merge_queue_position)
        .maybe_merge_queue_enqueued_at(merge_queue_enqueued_at.map(str::to_owned))
        .auto_merge_enabled(auto_merge_enabled)
        .maybe_auto_merge_enabled_at(auto_merge_enabled_at.map(str::to_owned))
        .build()
}

/// Second (or later) chore in an existing product, moved straight to
/// `in_review` with a bound `pr_url` — mirrors `make_chore_in_review`
/// but reuses a caller-supplied product so multiple chores land in the
/// same merge queue.
pub fn chore_in_review_for_product(db: &WorkDb, product_id: &str, name: &str, pr_url: &str) -> String {
    let chore = create_test_chore_manual(db, product_id.to_owned(), name);
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    chore.id
}

/// Read back `merge_queue_state` / `merge_queue_detail` for a task,
/// parsing the detail JSON into a `serde_json::Value` (or `Value::Null`
/// when the column is NULL) for easy field assertions.
pub fn merge_queue_columns(db: &WorkDb, task_id: &str) -> (Option<String>, serde_json::Value) {
    let conn = db.connect().unwrap();
    let (state, detail): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT merge_queue_state, merge_queue_detail FROM tasks WHERE id = ?1",
            rusqlite::params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let detail_json = detail
        .as_deref()
        .map(|s| serde_json::from_str(s).unwrap())
        .unwrap_or(serde_json::Value::Null);
    (state, detail_json)
}

pub fn seed_queued(db: &WorkDb, task_id: &str, position: Option<i64>, enqueued_at: &str, state: &str) {
    // Mirrors `merge_queue_detail_json`'s real shape (section_order always
    // present alongside position) so these fixtures match what a genuine
    // probe write leaves behind, rather than an artifact of the test.
    let detail = serde_json::json!({
        "position": position,
        "state": state,
        "enqueued_at": enqueued_at,
        "section_order": position.unwrap_or(QUEUED_NO_POSITION_SECTION_ORDER),
    })
    .to_string();
    db.update_task_pr_poll_state(
        task_id,
        PrPollStateInput {
            ci_required_state: "success",
            review_required_state: "approved",
            merge_queue_state: Some("queued"),
            merge_queue_detail: Some(&detail),
            ..Default::default()
        },
    )
    .unwrap();
}

pub fn recent_completed_at() -> String {
    chrono::DateTime::from_timestamp(boss_engine_utils::epoch_time::now_epoch_secs() - 60, 0)
        .unwrap()
        .to_rfc3339()
}

pub fn trunk_check_failure() -> TrunkQueueCheckFailure {
    TrunkQueueCheckFailure {
        name: "Trunk Merge Queue (main)".to_owned(),
        conclusion: "FAILURE".to_owned(),
        details_url: "https://app.trunk.io/flunge/merge-queue/example/1508".to_owned(),
        completed_at: Some(recent_completed_at()),
    }
}

pub fn probe_with(
    pr: &str,
    mergeability: OpenPrMergeability,
    ci: OpenPrCiStatus,
    trunk_check: Option<TrunkQueueCheckFailure>,
) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(pr)
        .state(PrLifecycleState::Open(OpenPrStatus { mergeability, ci }))
        .base_ref_oid("base-1")
        .head_ref_oid("head-evicted")
        .head_ref_name("feature")
        .base_ref_name("main")
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .maybe_trunk_queue_check_failure(trunk_check)
        .build()
}

#[cfg(test)]
mod adaptive_tests;
#[cfg(test)]
mod ci_continuation_tests;
#[cfg(test)]
mod ci_stall_tests;
#[cfg(test)]
mod classify_tests;
#[cfg(test)]
mod deferred_review_admission_tests;
#[cfg(test)]
mod dequeue_batch_tests;
#[cfg(test)]
mod graphql_query_tests;
#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod merge_flow_subscriber_tests;
#[cfg(test)]
mod merge_queue_tests;
#[cfg(test)]
mod metrics_tests;
#[cfg(test)]
mod pass_fairness_tests;
#[cfg(test)]
mod poll_stability_tests;
#[cfg(test)]
mod post_merge_review_trigger_tests;
#[cfg(test)]
mod probe_chunk_tests;
#[cfg(test)]
mod probe_snapshot_tests;
#[cfg(test)]
mod probe_tests;
#[cfg(test)]
mod probe_tier_tests;
#[cfg(test)]
mod remediation_push_tests;
#[cfg(test)]
mod schedule_tests;
#[cfg(test)]
mod shared_ci_tests;
#[cfg(test)]
mod sweep_tests;
#[cfg(test)]
mod unlisted_pr_terminal_tests;
#[cfg(test)]
mod unmergeable_reaction_tests;

#[cfg(test)]
mod probe_budget_tests;

#[cfg(test)]
#[path = "tests/queue_capability_tests.rs"]
mod queue_capability_tests;
