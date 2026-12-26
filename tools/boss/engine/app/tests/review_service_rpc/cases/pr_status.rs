// Behaviour tests for `FrontendRequest::GetPrStatus` / `GetPrBody` /
// `GetPrChecks` — `boss pr status` / `boss pr body` / `boss pr checks`,
// dispatched into `app::pr_status`.
//
// Attribution is exercised the same way `app::tests::context` does: this
// process's own pid is registered as the worker running the fixture's
// execution, so `lookup_with_ancestor_walk` resolves it exactly like a live
// worker session — see that file's doc comment for why this stands in for
// "an actual worker session" without spawning a real `claude` process.

use super::super::*;
use boss_work_db::WorkDbTestCreators;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use boss_github::LeafVerdict;
use boss_observation_contracts::ci_observations::{CheckRole, CiCheck, CiChecks, CiCompleteness};
use boss_protocol::{
    DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, PrBodyView, PrChecksOutcome, PrChecksView, PrStatusView,
    ProposalErrorCode, WAIT_MAX_DURATION_SECS,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::super::{pr_status, review};

mod first_ci;
use boss_engine_merge_poller::{
    MergeProbe, OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};

/// This process's own pid, standing in for the worker's socket peer — see
/// `app::tests::context`'s identical helper.
fn self_pid() -> libc::pid_t {
    std::process::id() as libc::pid_t
}

static FIXTURE_PR_SEQ: AtomicUsize = AtomicUsize::new(42);

/// A chore with a bound PR, plus a `ready` execution for it with
/// [`self_pid`] registered as the worker running it.
struct PrFixture {
    server_state: TestServer,
    _dir: tempfile::TempDir,
    execution_id: String,
    task_id: String,
    pr_url: String,
}

impl PrFixture {
    fn new_with_probe(probe: Option<Arc<dyn MergeProbe>>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let cfg = Arc::new(RuntimeConfig::from_parts(
            boss_engine_runtime::config::WorkConfig::builder()
                .cwd(temp.path().to_path_buf())
                .db_path(temp.path().join("state.db"))
                .build(),
            None,
        ));
        let server_state =
            TestServer::from_config(cfg, ServerStateOverrides::builder().maybe_merge_probe(probe).build());
        let db = &server_state.work_db;

        let product = boss_engine_runtime::test_support::create_test_product(db);
        let task = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Ship it");
        let execution = boss_engine_runtime::test_support::create_execution_started_now(db, &task.id);
        let n = FIXTURE_PR_SEQ.fetch_add(1, Ordering::Relaxed);
        let pr_url = format!("https://github.com/example/repo/pull/{n}");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
                rusqlite::params![pr_url, task.id],
            )
            .unwrap();

        server_state.worker_registry.register(self_pid(), execution.clone());

        Self {
            server_state,
            _dir: temp,
            execution_id: execution,
            task_id: task.id,
            pr_url,
        }
    }

    /// Subscribe an observer session to the fixture product's work topic, so
    /// a test can see the `work_invalidated` pushes the handler fans out to
    /// the board. Returns the observer's sink; close it and drain `next()`.
    async fn observe_board_pushes(&self, session: &str) -> Arc<SessionSink> {
        let product_id = match self.server_state.work_db.get_work_item(&self.task_id).unwrap() {
            WorkItem::Chore(task) | WorkItem::Task(task) => task.product_id,
            other => panic!("fixture task is not a task row: {other:?}"),
        };
        let sink = make_session_sink();
        self.server_state
            .topic_broker
            .register_session(session, sink.clone())
            .await;
        self.server_state
            .topic_broker
            .subscribe(session, &[boss_protocol::work_product_topic(&product_id)])
            .await;
        sink
    }

    fn new() -> Self {
        Self::new_with_probe(None)
    }

    fn pin_driver(&self, driver: &str) {
        self.server_state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET driver = ?1 WHERE id = ?2",
                rusqlite::params![driver, self.task_id],
            )
            .unwrap();
    }

    /// Stamp the merge-poller-shaped snapshot columns directly, standing in
    /// for a completed sweep without running one.
    fn seed_snapshot(&self, mergeable: &str, merge_state_status: &str, head_sha: &str, observed_at: &str) {
        self.server_state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_mergeable_state = ?2, pr_merge_state_status = ?3, pr_head_sha = ?4, \
                 pr_status_observed_at = ?5 WHERE id = ?1",
                rusqlite::params![self.task_id, mergeable, merge_state_status, head_sha, observed_at],
            )
            .unwrap();
    }
}

fn dispatch_with_peer(state: &TestServer, sink: &Arc<SessionSink>, peer_pid: Option<libc::pid_t>) -> Dispatch {
    state.dispatch_ctx_with_peer(sink, "session-test", "req-1", peer_pid)
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must send a response").payload;
    assert!(
        sink.next().await.is_none(),
        "handler must send exactly one response, got a second",
    );
    response
}

async fn call_status(state: &TestServer, peer_pid: Option<libc::pid_t>, run_id: &str, refresh: bool) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, peer_pid);
    pr_status::handle_get_pr_status(
        ctx,
        FrontendRequest::GetPrStatus {
            run_id: run_id.to_owned(),
            refresh,
        },
    )
    .await;
    sole_response(&sink).await
}

async fn call_body(state: &TestServer, peer_pid: Option<libc::pid_t>, run_id: &str) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, peer_pid);
    pr_status::handle_get_pr_body(
        ctx,
        FrontendRequest::GetPrBody {
            run_id: run_id.to_owned(),
        },
    )
    .await;
    sole_response(&sink).await
}

fn status_view(event: FrontendEvent) -> PrStatusView {
    match event {
        FrontendEvent::PrStatusResult { status } => status,
        FrontendEvent::ProposalRejected { error } => panic!("expected a status, got rejection: {error}"),
        other => panic!("expected PrStatusResult, got {other:?}"),
    }
}

fn body_view(event: FrontendEvent) -> PrBodyView {
    match event {
        FrontendEvent::PrBodyResult { body } => body,
        FrontendEvent::ProposalRejected { error } => panic!("expected a body, got rejection: {error}"),
        other => panic!("expected PrBodyResult, got {other:?}"),
    }
}

struct FixedProbe {
    raw_mergeable: &'static str,
    raw_merge_state_status: &'static str,
    head_ref_oid: Option<&'static str>,
    state: PrLifecycleState,
    calls: Arc<AtomicUsize>,
}

impl FixedProbe {
    /// The common case exercised by most tests: an `Open` probe carrying
    /// the given raw fields, with `state`'s mergeability derived from
    /// `raw_mergeable` the same way `merge_poller::classify::classify_state`
    /// would — so a test asserting on the response's `mergeable` string
    /// exercises the real classification path, not a hard-coded "clean".
    fn open(
        raw_mergeable: &'static str,
        raw_merge_state_status: &'static str,
        head_ref_oid: &'static str,
        calls: Arc<AtomicUsize>,
    ) -> Self {
        let mergeability = match raw_mergeable.to_ascii_uppercase().as_str() {
            "CONFLICTING" => OpenPrMergeability::Conflict,
            "UNKNOWN" => OpenPrMergeability::Unknown,
            _ => OpenPrMergeability::Clean,
        };
        Self {
            raw_mergeable,
            raw_merge_state_status,
            head_ref_oid: Some(head_ref_oid),
            state: PrLifecycleState::Open(OpenPrStatus {
                mergeability,
                ci: OpenPrCiStatus::Clean,
            }),
            calls,
        }
    }
}

#[async_trait]
impl MergeProbe for FixedProbe {
    async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(PrLifecycleProbe::builder()
            .url(url.to_owned())
            .state(self.state.clone())
            .labels(Vec::new())
            .review(PrReviewState::Unknown)
            .raw_mergeable(self.raw_mergeable)
            .raw_merge_state_status(self.raw_merge_state_status)
            .maybe_head_ref_oid(self.head_ref_oid.map(str::to_owned))
            .build())
    }
}

/// A probe that always fails — exercises the `Err(...)` arm of a
/// `--refresh` call: the stored snapshot must come back unmodified, with
/// neither `refreshed` nor `refresh_throttled` set.
struct ErrProbe {
    message: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl MergeProbe for ErrProbe {
    async fn probe(&self, _url: &str) -> anyhow::Result<PrLifecycleProbe> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(anyhow::anyhow!(self.message))
    }
}

#[tokio::test]
async fn status_without_refresh_reads_stored_snapshot_only() {
    let fx = PrFixture::new();
    fx.seed_snapshot("mergeable", "CLEAN", "abc123", "1747000000");

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, false).await);

    assert_eq!(status.pr_url.as_deref(), Some(fx.pr_url.as_str()));
    assert_eq!(status.mergeable.as_deref(), Some("mergeable"));
    assert_eq!(status.merge_state_status.as_deref(), Some("CLEAN"));
    assert_eq!(status.head_sha.as_deref(), Some("abc123"));
    assert_eq!(status.observed_at.as_deref(), Some("1747000000"));
    assert!(!status.refreshed, "a plain call must never issue a live probe");
    assert!(!status.refresh_throttled);
}

#[tokio::test]
async fn status_with_no_pr_yet_returns_all_none() {
    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let task = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "No PR yet");
    let execution = boss_engine_runtime::test_support::create_execution_started_now(db, &task.id);
    server_state.worker_registry.register(self_pid(), execution.clone());

    let status = status_view(call_status(&server_state, Some(self_pid()), &execution, true).await);

    assert!(status.pr_url.is_none());
    assert!(status.mergeable.is_none());
    assert!(!status.refreshed, "nothing to refresh with no bound PR");
    assert!(!status.refresh_throttled);
}

async fn asks_for_a_draft(fx: &PrFixture) -> bool {
    status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, false).await).create_draft
}

#[tokio::test]
async fn status_asks_for_a_draft_unless_the_flag_is_off_and_nobody_publishes_by_hand() {
    let fx = PrFixture::new();
    assert!(asks_for_a_draft(&fx).await);

    fx.server_state
        .feature_flags
        .set(boss_feature_flags::WORKER_PR_DRAFT_PUBLICATION_FLAG, false)
        .unwrap();
    assert!(!asks_for_a_draft(&fx).await);

    fx.server_state.settings.set("default_pr_draft_mode", true).unwrap();
    assert!(asks_for_a_draft(&fx).await);
}

#[tokio::test]
async fn a_draft_cube_announces_is_adopted_as_the_status_call_asked_for_it() {
    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let task = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Draft me");
    let execution = boss_engine_runtime::test_support::create_execution_started_now(db, &task.id);
    server_state.worker_registry.register(self_pid(), execution.clone());
    server_state.settings.set("default_pr_draft_mode", true).unwrap();

    let status = status_view(call_status(&server_state, Some(self_pid()), &execution, false).await);
    assert!(status.create_draft);

    let url = "https://github.com/example/repo/pull/7";
    // What `cube pr create` prints.
    let output = format!("{url}\nhead {CHECKS_HEAD}\n");
    let announce = |output: &str| {
        pr_status::record_draft_creation(
            db,
            &execution,
            "cube pr create --branch b --title t --body-file f",
            output,
            &[url.to_owned()],
            false,
        );
        db.draft_publication(url).unwrap()
    };
    assert!(announce(&output).is_none(), "a normal PR is not adopted");
    let published: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT head FROM pr_draft_published_heads WHERE pr_url = ?1 AND execution_id = ?2",
            [url, execution.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(published, CHECKS_HEAD, "the head the run published is kept either way");

    let adopted = announce(&format!("{output}draft true")).expect("the draft is adopted");
    assert_eq!(adopted.work_item_id, task.id);
    assert!(adopted.manual, "a person publishes this one");
    assert_eq!(db.draft_pr_intent(&task.id).unwrap(), None);
}

#[tokio::test]
async fn a_draft_with_no_recorded_intent_follows_the_manual_draft_setting() {
    for default_manual in [true, false] {
        let fx = PrFixture::new();
        let db = &fx.server_state.work_db;
        // A second PR from an item that is already bound leaves no intent.
        let url = "https://github.com/example/repo/pull/7";
        pr_status::record_draft_creation(
            db,
            &fx.execution_id,
            "cube pr create --branch b --title t --body-file f",
            &format!("{url}\nhead {CHECKS_HEAD}\ndraft true"),
            &[url.to_owned()],
            default_manual,
        );
        assert_eq!(db.draft_publication(url).unwrap().unwrap().manual, default_manual);
    }
}

#[tokio::test]
async fn status_with_refresh_calls_the_probe_and_persists_the_observation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open("CONFLICTING", "DIRTY", "deadbeef", calls.clone()));
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("mergeable", "CLEAN", "stale-sha", "1000000000");

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);

    assert_eq!(calls.load(Ordering::SeqCst), 1, "refresh must issue exactly one probe");
    assert!(status.refreshed);
    assert!(!status.refresh_throttled);
    assert_eq!(status.mergeable.as_deref(), Some("conflicting"));
    assert_eq!(status.merge_state_status.as_deref(), Some("DIRTY"));
    assert_eq!(status.head_sha.as_deref(), Some("deadbeef"));
    assert_ne!(
        status.observed_at.as_deref(),
        Some("1000000000"),
        "observed_at must move forward on a live refresh"
    );

    // The refresh must have persisted, so a follow-up plain call (no
    // --refresh) sees the fresh values without issuing a second probe.
    let follow_up = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, false).await);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the follow-up call must not probe again"
    );
    assert_eq!(follow_up.mergeable.as_deref(), Some("conflicting"));
    assert_eq!(follow_up.head_sha.as_deref(), Some("deadbeef"));
}

#[tokio::test]
async fn status_refresh_is_throttled_once_the_budget_is_exhausted() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open("MERGEABLE", "CLEAN", "sha0", calls.clone()));
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("unknown", "UNKNOWN", "stale-sha", "1000000000");

    let db = &fx.server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);

    // `PrStatusRefreshBudget::MAX_PER_WINDOW` is 20 — burn through the
    // engine-wide window. The per-execution cooldown means a single
    // execution can only refresh once, so exhausting the *global* cap needs
    // that many distinct callers, each bound to the same PR.
    for i in 0..pr_status::PrStatusRefreshBudget::MAX_PER_WINDOW {
        let task = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), format!("Chore {i}"));
        let execution = boss_engine_runtime::test_support::create_execution_started_now(db, &task.id);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
                rusqlite::params![fx.pr_url, task.id],
            )
            .unwrap();
        fx.server_state.worker_registry.register(self_pid(), execution.clone());
        let status = status_view(call_status(&fx.server_state, Some(self_pid()), &execution, true).await);
        assert!(status.refreshed);
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        pr_status::PrStatusRefreshBudget::MAX_PER_WINDOW as usize
    );

    // A fresh, never-before-seen execution is still throttled — the global
    // window itself is exhausted, independent of the per-execution cooldown.
    let overflow_task = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Chore overflow");
    let overflow_execution = boss_engine_runtime::test_support::create_execution_started_now(db, &overflow_task.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
            rusqlite::params![fx.pr_url, overflow_task.id],
        )
        .unwrap();
    fx.server_state
        .worker_registry
        .register(self_pid(), overflow_execution.clone());
    let throttled = status_view(call_status(&fx.server_state, Some(self_pid()), &overflow_execution, true).await);
    assert!(
        !throttled.refreshed,
        "budget is exhausted — this call must fall back to the stored snapshot"
    );
    assert!(throttled.refresh_throttled);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        pr_status::PrStatusRefreshBudget::MAX_PER_WINDOW as usize,
        "a throttled call must never reach the probe — that is the whole point of the budget",
    );
    // Never errors or blocks: the caller still gets a usable (if stale) status.
    assert_eq!(throttled.pr_url.as_deref(), Some(fx.pr_url.as_str()));
}

#[tokio::test]
async fn status_refresh_is_throttled_by_per_execution_cooldown() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open("MERGEABLE", "CLEAN", "sha0", calls.clone()));
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("unknown", "UNKNOWN", "stale-sha", "1000000000");

    let first = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);
    assert!(first.refreshed);

    // Same execution, immediately again — nowhere near the engine-wide
    // window's cap, but the per-execution cooldown must still throttle it:
    // one worker looping `--refresh` must not be able to out-poll the cap
    // by spending it all itself.
    let second = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);
    assert!(!second.refreshed);
    assert!(second.refresh_throttled);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the cooldown must stop the probe before it's issued, not just the persistence",
    );
}

#[tokio::test]
async fn status_refresh_probe_failure_falls_back_to_stored_snapshot() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(ErrProbe {
        message: "gh: network error",
        calls: calls.clone(),
    });
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("mergeable", "CLEAN", "stable-sha", "1000000000");

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!status.refreshed, "a failed probe must not claim to have refreshed");
    assert!(!status.refresh_throttled);
    assert_eq!(status.mergeable.as_deref(), Some("mergeable"));
    assert_eq!(status.head_sha.as_deref(), Some("stable-sha"));
    assert_eq!(status.observed_at.as_deref(), Some("1000000000"));
}

#[tokio::test]
async fn status_refresh_of_a_merged_pr_does_not_clobber_the_stored_snapshot() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe {
        raw_mergeable: "",
        raw_merge_state_status: "",
        head_ref_oid: None,
        state: PrLifecycleState::Merged,
        calls: calls.clone(),
    });
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("mergeable", "CLEAN", "known-good-sha", "1000000000");

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a merged PR must still be probed exactly once"
    );
    assert_eq!(
        status.mergeable.as_deref(),
        Some("mergeable"),
        "the known-good stored mergeability must survive a merged-PR probe untouched"
    );
    assert_eq!(status.head_sha.as_deref(), Some("known-good-sha"));
    assert_eq!(status.observed_at.as_deref(), Some("1000000000"));

    // The DB row itself must be untouched too, not just this response.
    let reread = fx
        .server_state
        .work_db
        .get_pr_status_snapshot(&fx.task_id)
        .unwrap()
        .unwrap();
    assert_eq!(reread.mergeable.as_deref(), Some("mergeable"));
    assert_eq!(reread.head_sha.as_deref(), Some("known-good-sha"));
}

#[tokio::test]
async fn status_refresh_with_missing_head_ref_oid_does_not_null_out_the_stored_sha() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe {
        raw_mergeable: "MERGEABLE",
        raw_merge_state_status: "",
        head_ref_oid: None,
        state: PrLifecycleState::Open(OpenPrStatus::clean()),
        calls: calls.clone(),
    });
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("mergeable", "CLEAN", "known-good-sha", "1000000000");

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);

    assert!(status.refreshed);
    assert_eq!(status.mergeable.as_deref(), Some("mergeable"));
    // The response itself must COALESCE a missing probe field against the
    // stored value, not just the DB write — a `--refresh` caller must see
    // the same known-good SHA a later plain `boss pr status` would.
    assert_eq!(
        status.head_sha.as_deref(),
        Some("known-good-sha"),
        "a probe with no headRefOid must not null out a previously known SHA in the response"
    );
    // The DB write must COALESCE the same way, not just the response.
    let reread = fx
        .server_state
        .work_db
        .get_pr_status_snapshot(&fx.task_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        reread.head_sha.as_deref(),
        Some("known-good-sha"),
        "a probe with no headRefOid must not null out a previously known SHA"
    );
}

#[tokio::test]
async fn status_unattributed_caller_is_rejected() {
    let (server_state, _dir) = test_server_state();
    let event = call_status(&server_state, Some(self_pid()), "exec_missing", false).await;
    match event {
        FrontendEvent::ProposalRejected { error } => {
            assert_eq!(error.code, ProposalErrorCode::AttributionUnresolved);
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn body_returns_the_execution_start_snapshot() {
    let fx = PrFixture::new();
    fx.server_state
        .work_db
        .set_execution_pr_body_before(&fx.execution_id, "## Summary\nDid the thing.")
        .unwrap();
    fx.server_state
        .work_db
        .set_execution_pr_title_before(&fx.execution_id, "Ship it")
        .unwrap();

    let body = body_view(call_body(&fx.server_state, Some(self_pid()), &fx.execution_id).await);

    assert_eq!(body.pr_url.as_deref(), Some(fx.pr_url.as_str()));
    assert_eq!(body.title.as_deref(), Some("Ship it"));
    assert_eq!(body.body.as_deref(), Some("## Summary\nDid the thing."));
}

#[tokio::test]
async fn body_is_none_when_no_snapshot_was_taken() {
    let fx = PrFixture::new();

    let body = body_view(call_body(&fx.server_state, Some(self_pid()), &fx.execution_id).await);

    assert_eq!(body.pr_url.as_deref(), Some(fx.pr_url.as_str()));
    assert!(
        body.title.is_none(),
        "a fresh-PR-flow execution never snapshots a baseline title",
    );
    assert!(
        body.body.is_none(),
        "a fresh-PR-flow execution never snapshots a baseline body",
    );
}

#[tokio::test]
async fn body_unattributed_caller_is_rejected() {
    let (server_state, _dir) = test_server_state();
    let event = call_body(&server_state, Some(self_pid()), "exec_missing").await;
    match event {
        FrontendEvent::ProposalRejected { error } => {
            assert_eq!(error.code, ProposalErrorCode::AttributionUnresolved);
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

// ── GetConflictRules ──

async fn call_conflict_rules(state: &TestServer, peer_pid: Option<libc::pid_t>, run_id: &str) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, peer_pid);
    conflict_rules::handle_get_conflict_rules(
        ctx,
        FrontendRequest::GetConflictRules {
            run_id: run_id.to_owned(),
            refresh: false,
        },
    )
    .await;
    sole_response(&sink).await
}

#[tokio::test]
async fn conflict_rules_deliver_the_configured_rules_to_the_attributed_worker() {
    let fx = PrFixture::new();
    // The fixture's work database is `<dir>/state.db`; the rules file sits beside it.
    let none = match call_conflict_rules(&fx.server_state, Some(self_pid()), &fx.execution_id).await {
        FrontendEvent::ConflictRulesResult {
            rules,
            repair_divergence,
        } => {
            assert!(repair_divergence, "the divergence repair is on by default");
            rules
        }
        other => panic!("expected ConflictRulesResult, got {other:?}"),
    };
    assert!(none.recipes.is_empty() && none.keep_both.is_empty());

    std::fs::write(
        fx._dir.path().join("conflict-recipes.toml"),
        "[[recipe]]\nname = \"cargo_lock\"\nglob = \"**/Cargo.lock\"\nresolve_command = [\"cargo\", \"generate-lockfile\"]\n\
         [[keep_both]]\nname = \"entry_list\"\nglob = \"registry.list\"\n",
    )
    .unwrap();
    fx.server_state
        .feature_flags
        .set("conflict_divergence_repair", false)
        .unwrap();
    let rules = match call_conflict_rules(&fx.server_state, Some(self_pid()), &fx.execution_id).await {
        FrontendEvent::ConflictRulesResult {
            rules,
            repair_divergence,
        } => {
            assert!(!repair_divergence, "the kill switch turns the repair off");
            rules
        }
        other => panic!("expected ConflictRulesResult, got {other:?}"),
    };
    assert_eq!(rules.recipes.len(), 1);
    assert_eq!(rules.recipes[0].glob, "**/Cargo.lock");
    assert_eq!(rules.keep_both.len(), 1);
    assert_eq!(rules.keep_both[0].name, "entry_list");
}

#[tokio::test]
async fn conflict_rules_follow_the_live_cleanup_flag() {
    let fx = PrFixture::new();
    for enabled in [true, false] {
        fx.server_state
            .feature_flags
            .set(boss_feature_flags::EXPIRED_BOOKMARK_CLEANUP_FLAG, enabled)
            .unwrap();
        match call_conflict_rules(&fx.server_state, Some(self_pid()), &fx.execution_id).await {
            FrontendEvent::ConflictRulesResult { rules, .. } => {
                assert_eq!(rules.forget_leftover_bookmarks, enabled);
            }
            other => panic!("expected ConflictRulesResult, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn conflict_rules_unattributed_caller_is_rejected() {
    let (server_state, _dir) = test_server_state();
    match call_conflict_rules(&server_state, Some(self_pid()), "exec_missing").await {
        FrontendEvent::ProposalRejected { error } => {
            assert_eq!(error.code, ProposalErrorCode::AttributionUnresolved);
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

// ── revision_implementation PR resolution (task.pr_url is NULL by design) ──

#[tokio::test]
async fn status_and_body_resolve_pr_via_chain_root_for_revision_execution() {
    use boss_protocol::{CreateExecutionInput, CreateRevisionInput};
    use boss_work_db::{FakePrStateChecker, PrOpenState};

    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let root = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Root chore");
    let pr_url = "https://github.com/example/repo/pull/77".to_owned();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?1 WHERE id = ?2",
            rusqlite::params![pr_url, root.id],
        )
        .unwrap();

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root.id.clone())
                .description("Fix the thing")
                .build(),
            &checker,
        )
        .unwrap();

    // Sanity: the revision task's own `pr_url` really is NULL, confirming
    // this fixture exercises the fallback path rather than a setup accident.
    match db.get_work_item(&revision.id).unwrap() {
        WorkItem::Task(task) => assert!(task.pr_url.is_none(), "revision tasks never own a pr_url"),
        other => panic!("expected a task, got {other:?}"),
    }

    // Create the execution WITHOUT `execution.pr_url` (the older-dispatch
    // shape the design doc calls out), forcing resolution all the way to the
    // chain-root lookup rather than stopping at `execution.pr_url`.
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    server_state.worker_registry.register(self_pid(), execution.id.clone());

    // Seed the CHAIN ROOT's PR-state columns, exactly as a real merge-poller
    // sweep would: the poller only ever probes rows with a bound `pr_url`,
    // which is the root, never the revision.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_mergeable_state = 'mergeable', pr_merge_state_status = 'CLEAN', \
             pr_head_sha = 'root-sha', pr_status_observed_at = '1700000000' WHERE id = ?1",
            rusqlite::params![root.id],
        )
        .unwrap();

    let status = status_view(call_status(&server_state, Some(self_pid()), &execution.id, false).await);
    assert_eq!(
        status.pr_url.as_deref(),
        Some(pr_url.as_str()),
        "must resolve via the chain-root fallback, not the revision's own (NULL) pr_url"
    );
    assert_eq!(status.mergeable.as_deref(), Some("mergeable"));
    assert_eq!(status.head_sha.as_deref(), Some("root-sha"));
    assert!(
        status.append_only,
        "revision publication preserves prior commits by default"
    );
    assert!(
        !status.rebase_required,
        "ordinary review/fix revision does not require rebasing a mergeable PR"
    );
    assert!(status.rebase_required_reason.is_none());
    server_state
        .feature_flags
        .set(boss_feature_flags::APPEND_FIX_COMMITS_FLAG, false)
        .unwrap();
    let status = status_view(call_status(&server_state, Some(self_pid()), &execution.id, false).await);
    assert!(
        !status.append_only,
        "runtime kill switch restores the previous publication policy"
    );

    db.set_execution_pr_body_before(&execution.id, "## Summary\nFixed it.")
        .unwrap();
    db.set_execution_pr_title_before(&execution.id, "Fix the thing")
        .unwrap();
    let body = body_view(call_body(&server_state, Some(self_pid()), &execution.id).await);
    assert_eq!(body.pr_url.as_deref(), Some(pr_url.as_str()));
    assert_eq!(body.title.as_deref(), Some("Fix the thing"));
    assert_eq!(body.body.as_deref(), Some("## Summary\nFixed it."));
}

#[tokio::test]
async fn pr_status_marks_rebase_required_for_queue_ci_main_red_resume_and_conflicts_while_keeping_append_only() {
    use boss_work_db::{CreateExecutionInput, CreateRevisionInput, FakePrStateChecker, PrOpenState};

    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let server_state = TestServer::from_config(cfg, ServerStateOverrides::default());
    let db = &server_state.work_db;

    let product = boss_engine_runtime::test_support::create_test_product(db);
    let root = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Parent PR");
    let pr_url = "https://github.com/example/repo/pull/888".to_owned();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?1 WHERE id = ?2",
            rusqlite::params![pr_url, root.id],
        )
        .unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);

    // 1. Queue-CI verification revision: append_only stays true, rebase_required is true.
    let queue_attempt_id = "crm_queue_888";
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO ci_remediations (id, product_id, work_item_id, pr_url, pr_number, head_branch, \
             head_sha_at_trigger, attempt_kind, consumes_budget, failed_checks, failure_kind, status, created_at) \
             VALUES (?1, ?2, ?3, ?4, 888, 'feat', 'head1', 'fix', 1, '[\"ci\"]', 'merge_queue_rebounce', 'dispatched', '2026-01-01T00:00:00Z')",
            rusqlite::params![queue_attempt_id, product.id, root.id, pr_url],
        )
        .unwrap();
    let queue_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root.id.clone())
                .description("Verify on current main")
                .build(),
            &checker,
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET created_via = ?1 WHERE id = ?2",
            rusqlite::params![format!("ci-fix:{queue_attempt_id}"), queue_rev.id],
        )
        .unwrap();
    let queue_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(queue_rev.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    server_state.worker_registry.register(self_pid(), queue_exec.id.clone());
    let status = status_view(call_status(&server_state, Some(self_pid()), &queue_exec.id, false).await);
    assert!(
        status.append_only,
        "publication protection must stay active for queue-CI"
    );
    assert!(
        status.rebase_required,
        "queue-CI verification requires rebasing onto main"
    );
    assert_eq!(
        status.rebase_required_reason.as_deref(),
        Some("Rebased onto current main for merge-queue CI verification")
    );

    // 2. Resumed main-red wait revision: append_only stays true, rebase_required is true.
    let resume_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root.id.clone())
                .description("Resume after main went green")
                .build(),
            &checker,
        )
        .unwrap();
    let resume_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(resume_rev.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO ci_main_red_waits (id, work_item_id, parent_work_item_id, repo_slug, check_name, \
             claimed_main_sha, failing_main_sha, status, created_at, updated_at, resolved_main_sha, resume_execution_id) \
             VALUES ('mrw_888', ?1, ?2, 'example/repo', 'bazel-build', 'bad1234567890', 'bad1234567890', 'resolved', \
             '2026-01-01T00:00:00Z', '2026-01-01T00:10:00Z', 'good1234567890', ?3)",
            rusqlite::params![resume_rev.id, root.id, resume_exec.id],
        )
        .unwrap();
    server_state
        .worker_registry
        .register(self_pid(), resume_exec.id.clone());
    let status = status_view(call_status(&server_state, Some(self_pid()), &resume_exec.id, false).await);
    assert!(
        status.append_only,
        "publication protection must stay active for main-red resume"
    );
    assert!(
        status.rebase_required,
        "resumed main-red wait requires rebasing onto green main"
    );
    assert_eq!(
        status.rebase_required_reason.as_deref(),
        Some("Rebased onto green main after main-red CI wait")
    );

    // 3. Conflict resolution revision: append_only stays true, rebase_required is true.
    let conflict_id = "crz_888";
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO conflict_resolutions (id, product_id, work_item_id, pr_url, pr_number, head_branch, \
             base_branch, status, created_at) \
             VALUES (?1, ?2, ?3, ?4, 888, 'feat', 'main', 'dispatched', '2026-01-01T00:00:00Z')",
            rusqlite::params![conflict_id, product.id, root.id, pr_url],
        )
        .unwrap();
    let conflict_rev = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root.id.clone())
                .description("Resolve merge conflict")
                .build(),
            &checker,
        )
        .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET created_via = ?1 WHERE id = ?2",
            rusqlite::params![format!("merge-conflict:{conflict_id}"), conflict_rev.id],
        )
        .unwrap();
    let conflict_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(conflict_rev.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    server_state
        .worker_registry
        .register(self_pid(), conflict_exec.id.clone());
    let status = status_view(call_status(&server_state, Some(self_pid()), &conflict_exec.id, false).await);
    assert!(
        status.append_only,
        "publication protection must stay active for conflicts"
    );
    assert!(status.rebase_required, "conflict resolution requires rebasing");
    assert_eq!(
        status.rebase_required_reason.as_deref(),
        Some("Rebased onto the default branch to resolve merge conflicts")
    );
}

/// Drain every `work_invalidated` push an observer sink received, as
/// `(reason, item_ids)` pairs. Closes the sink.
async fn drain_invalidations(sink: &SessionSink) -> Vec<(String, Vec<String>)> {
    sink.close();
    let mut seen = Vec::new();
    while let Some(event) = sink.next().await {
        if let FrontendEvent::TopicEvent {
            event: boss_protocol::TopicEventPayload::WorkInvalidated { reason, item_ids, .. },
            ..
        } = event.payload
        {
            seen.push((reason, item_ids));
        }
    }
    seen
}

#[tokio::test]
async fn retry_exhausted_ci_publishes_the_changed_parent() {
    let fx = PrFixture::new_with_probe(None);
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'ci_failure_exhausted' WHERE id = ?1",
            [&fx.task_id],
        )
        .unwrap();
    let observer = fx.observe_board_pushes("retry-board").await;
    let sink = make_session_sink();
    ci_remediation::handle_retry_ci_remediation(
        dispatch_with_peer(&fx.server_state, &sink, None),
        FrontendRequest::RetryCiRemediation {
            selector: fx.task_id.clone(),
        },
    )
    .await;
    assert!(matches!(
        sole_response(&sink).await,
        FrontendEvent::CiRemediationRetryDone {
            was_exhausted: true,
            ..
        }
    ));
    assert_eq!(
        drain_invalidations(&observer).await,
        vec![("ci_remediation_retried".into(), vec![fx.task_id])]
    );
}

/// Root cause of "Review column shows Ready cards under Pending": a worker's
/// `boss pr status --refresh` persisted the live mergeability (and dropped
/// the CI state for a new head) straight into the `tasks` row without
/// telling the board, and the merge poller's next sweep — which diffs its
/// probe against that very row — then found nothing changed and published
/// nothing either. The engine classified the card Ready; the app kept the
/// last section it had been sent. A refresh that moves a classification
/// input must publish the invalidation itself.
#[tokio::test]
async fn status_refresh_that_moves_the_row_publishes_a_board_invalidation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open("MERGEABLE", "CLEAN", "sha0", calls.clone()));
    let fx = PrFixture::new_with_probe(Some(probe));
    // The poller's last sweep saw GitHub still computing mergeability.
    fx.seed_snapshot("unknown", "UNKNOWN", "sha0", "1000000000");
    let observer = fx.observe_board_pushes("board").await;

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);
    assert!(status.refreshed);
    assert_eq!(status.mergeable.as_deref(), Some("mergeable"));

    let pushes = drain_invalidations(&observer).await;
    assert_eq!(
        pushes,
        vec![(
            pr_status::PR_STATUS_REFRESHED_REASON.to_owned(),
            vec![fx.task_id.clone()]
        )],
        "a refresh that changed pr_mergeable_state must publish exactly one work_invalidated for the status row",
    );
}

/// A refresh whose live probe matches what the row already stores is not
/// news for the board: no invalidation, so a worker polling `--refresh`
/// cannot turn into a second source of board churn.
#[tokio::test]
async fn status_refresh_that_changes_nothing_publishes_no_board_invalidation() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open("MERGEABLE", "CLEAN", "sha0", calls.clone()));
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("mergeable", "CLEAN", "sha0", "1000000000");
    let observer = fx.observe_board_pushes("board").await;

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &fx.execution_id, true).await);
    assert!(status.refreshed, "the probe still runs; only the publish is skipped");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    assert!(
        drain_invalidations(&observer).await.is_empty(),
        "an observation identical to the stored row must not invalidate the board",
    );
}

/// The refresh handler publishes for the row the observation was written to
/// — the chain root for a revision worker — not the caller's own revision
/// row, which never carries PR state.
#[tokio::test]
async fn status_refresh_from_a_revision_worker_invalidates_the_chain_root() {
    use boss_protocol::{CreateExecutionInput, CreateRevisionInput};
    use boss_work_db::{FakePrStateChecker, PrOpenState};

    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open("MERGEABLE", "CLEAN", "sha1", calls.clone()));
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.seed_snapshot("unknown", "UNKNOWN", "sha0", "1000000000");
    let db = &fx.server_state.work_db;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            rusqlite::params![fx.task_id],
        )
        .unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(fx.task_id.clone())
                .description("follow-up")
                .build(),
            &checker,
        )
        .unwrap();
    let revision_execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    fx.server_state
        .worker_registry
        .register(self_pid(), revision_execution.id.clone());
    let observer = fx.observe_board_pushes("board").await;

    let status = status_view(call_status(&fx.server_state, Some(self_pid()), &revision_execution.id, true).await);
    assert!(status.refreshed);

    assert_eq!(
        drain_invalidations(&observer).await,
        vec![(
            pr_status::PR_STATUS_REFRESHED_REASON.to_owned(),
            vec![fx.task_id.clone()]
        )],
    );
}

/// `set_pr_status_observation` reports whether it moved a column the
/// Review classifier or the poller's changed-guard reads; the timestamp
/// alone never counts.
#[tokio::test]
async fn set_pr_status_observation_reports_whether_classification_inputs_moved() {
    let fx = PrFixture::new();
    let db = &fx.server_state.work_db;
    fx.seed_snapshot("unknown", "UNKNOWN", "sha0", "1000000000");

    // Mergeability resolves: changed.
    assert!(
        db.set_pr_status_observation(&fx.task_id, "mergeable", Some("CLEAN"), Some("sha0"), "1000000001")
            .unwrap()
    );
    // Same observation again, only the timestamp moves: unchanged.
    assert!(
        !db.set_pr_status_observation(&fx.task_id, "mergeable", Some("CLEAN"), Some("sha0"), "1000000002")
            .unwrap()
    );
    // A field GitHub omitted keeps the stored value, so still unchanged.
    assert!(
        !db.set_pr_status_observation(&fx.task_id, "mergeable", None, None, "1000000003")
            .unwrap()
    );
    // A new head drops the stored CI state (and moves pr_head_sha): changed.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'success' WHERE id = ?1",
            rusqlite::params![fx.task_id],
        )
        .unwrap();
    assert!(
        db.set_pr_status_observation(&fx.task_id, "mergeable", Some("CLEAN"), Some("sha1"), "1000000004")
            .unwrap()
    );
    let ci: Option<String> = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT ci_required_state FROM tasks WHERE id = ?1",
            rusqlite::params![fx.task_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ci, None, "CI for the previous head is dropped on a head change");
}

const CHECKS_HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CHECKS_HEAD_NEW: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

async fn call_checks(
    state: &TestServer,
    peer_pid: Option<libc::pid_t>,
    run_id: &str,
    wait: bool,
    timeout_secs: Option<u64>,
) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(state, &sink, peer_pid);
    pr_status::handle_get_pr_checks(
        ctx,
        FrontendRequest::GetPrChecks {
            run_id: run_id.to_owned(),
            wait,
            timeout_secs,
            pushed_head: None,
        },
    )
    .await;
    sole_response(&sink).await
}

fn checks_view(event: FrontendEvent) -> PrChecksView {
    match event {
        FrontendEvent::PrChecksResult { checks } => checks,
        FrontendEvent::ProposalRejected { error } => panic!("expected checks, got rejection: {error}"),
        other => panic!("expected PrChecksResult, got {other:?}"),
    }
}

fn ci_leaf(name: &str, role: CheckRole, verdict: LeafVerdict, required: bool) -> CiCheck {
    CiCheck::builder()
        .name(name)
        .verdict(verdict)
        .required(required)
        .role(role)
        .build()
}

fn settled_probe(url: &str, head: &str, required_status: OpenPrCiStatus, checks: Vec<CiCheck>) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(url.to_owned())
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: required_status.clone(),
        }))
        .ci_checks(CiChecks {
            checks,
            completeness: CiCompleteness::Complete,
            required_status,
        })
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .head_ref_oid(head.to_owned())
        .build()
}

fn publish_for(state: &TestServer, url: &str, probe: PrLifecycleProbe) {
    let fetch = state
        .ci_observations
        .claim(url)
        .expect("shared CI fetch should be claimable");
    assert!(fetch.publish(&Ok(probe)), "publish must apply to the announced head");
}

async fn wait_until_declared(state: &TestServer, execution_id: &str) {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
    loop {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        if state.wait_registry.active(execution_id, now).is_some() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("pr checks wait was not declared");
        }
        tokio::task::yield_now().await;
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        if state.wait_registry.active(execution_id, now).is_some() {
            return;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    }
}

#[test]
fn parse_published_head_reads_cube_json_even_with_preamble() {
    assert_eq!(
        pr_status::parse_published_head(
            r#"{"action":"updated","url":"https://github.com/o/r/pull/1","number":1,"head":"abc123"}"#
        )
        .as_deref(),
        Some("abc123")
    );
    assert_eq!(
        pr_status::parse_published_head("cube: pushed\n{\"action\":\"pushed\",\"head\":\" deadbeef \"}\n"),
        Some("deadbeef".to_owned())
    );
    assert_eq!(
        pr_status::parse_published_head(&format!(
            "https://github.com/spinyfin/mono/pull/1\nhead {CHECKS_HEAD}\n"
        ))
        .as_deref(),
        Some(CHECKS_HEAD)
    );
    assert!(pr_status::parse_published_head("no json here").is_none());
    assert!(pr_status::parse_published_head(r#"{"action":"created"}"#).is_none());
    assert!(pr_status::parse_published_head("head not-a-sha").is_none());
    assert!(pr_status::parse_published_head("head abcd").is_none());
    let grok_combined = format!(
        "exit: 0\ncheckleft: Found in post-merge review of https://github.com/spinyfin/mono/pull/9\n\
         https://github.com/spinyfin/mono/pull/25\nhead {CHECKS_HEAD}\n\
         github: head confirmed, mergeable (merge state clean), waited 0.4s\n"
    );
    assert_eq!(
        pr_status::parse_published_announcement(&grok_combined),
        Some(pr_status::PublishedAnnouncement {
            sha: CHECKS_HEAD.to_owned(),
            pr_url: Some("https://github.com/spinyfin/mono/pull/25".to_owned()),
        })
    );
    assert_eq!(
        pr_status::parse_published_announcement(
            r#"{"action":"updated","url":"https://github.com/o/r/pull/1","github_head":"abc123"}"#
        ),
        Some(pr_status::PublishedAnnouncement {
            sha: "abc123".to_owned(),
            pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
        })
    );
}

#[test]
fn announce_from_publication_output_requires_a_publication_command_and_verified_sha() {
    let observations = boss_observation_contracts::ci_observations::CiObservations::default();
    let url = "https://github.com/spinyfin/mono/pull/1";
    let output = format!("{url}\nhead {CHECKS_HEAD}\n");
    pr_status::announce_from_publication_output(&observations, "gh pr view 1", &output, &[url.to_owned()]);
    assert!(observations.announced_head(url).is_none());
    pr_status::announce_from_publication_output(
        &observations,
        "cube pr create --branch b --title t --body-file f",
        &output,
        &[url.to_owned()],
    );
    assert_eq!(observations.announced_head(url).as_deref(), Some(CHECKS_HEAD));
}

#[test]
fn announce_from_publication_output_binds_two_line_head_to_the_published_pr() {
    let observations = boss_observation_contracts::ci_observations::CiObservations::default();
    let origin = "https://github.com/spinyfin/mono/pull/9";
    let published = "https://github.com/spinyfin/mono/pull/25";
    let output = format!("see {origin}\n{published}\nhead {CHECKS_HEAD}\n");
    pr_status::announce_from_publication_output(
        &observations,
        "cube pr create --branch b",
        &output,
        &[origin.to_owned(), published.to_owned()],
    );
    assert!(observations.announced_head(origin).is_none());
    assert_eq!(observations.announced_head(published).as_deref(), Some(CHECKS_HEAD));
}

#[test]
fn announce_from_publication_output_binds_the_json_url_when_output_cites_another_pr() {
    let observations = boss_observation_contracts::ci_observations::CiObservations::default();
    let origin = "https://github.com/spinyfin/mono/pull/9";
    let published = "https://github.com/spinyfin/mono/pull/25";
    let output = format!(
        "see {origin}\n{{\"action\":\"created\",\"url\":\"{published}\",\"number\":25,\"head\":\"{CHECKS_HEAD}\"}}\n"
    );
    pr_status::announce_from_publication_output(
        &observations,
        "cube pr create --branch b",
        &output,
        &[origin.to_owned(), published.to_owned()],
    );
    assert_eq!(observations.announced_head(published).as_deref(), Some(CHECKS_HEAD));
    assert!(observations.announced_head(origin).is_none());
}

#[test]
fn publication_pushed_nothing_recognises_both_output_forms() {
    let url = "https://github.com/spinyfin/mono/pull/25";
    for action in ["already_exists", "noop"] {
        let json = format!(r#"{{"action":"{action}","url":"{url}","head":"{CHECKS_HEAD}"}}"#);
        assert!(pr_status::publication_pushed_nothing(&json), "{action}");
    }
    assert!(pr_status::publication_pushed_nothing(&format!(
        "{url}\nhead {CHECKS_HEAD}\nnothing pushed\n"
    )));
    assert!(!pr_status::publication_pushed_nothing(&format!(
        "{url}\nhead {CHECKS_HEAD}\n"
    )));
    let created = format!(r#"{{"action":"created","url":"{url}","head":"{CHECKS_HEAD}"}}"#);
    assert!(!pr_status::publication_pushed_nothing(&created));
}

#[tokio::test]
async fn checks_snapshot_without_announced_head_is_no_data() {
    let fx = PrFixture::new();
    fx.seed_snapshot("mergeable", "CLEAN", "stale-db-head", "1700000000");
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::NoData);
    assert_eq!(view.pr_url.as_deref(), Some(fx.pr_url.as_str()));
    assert!(view.head_sha.is_none());
}

#[tokio::test]
async fn checks_snapshot_of_settled_announced_head_is_pass() {
    let fx = PrFixture::new();
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
    assert_eq!(view.head_sha.as_deref(), Some(CHECKS_HEAD));
    assert_eq!(view.completeness.as_deref(), Some("complete"));
    assert_eq!(view.checks.len(), 1);
    assert_eq!(view.checks[0].role, "ci");
    assert_eq!(view.checks[0].verdict, "pass");
}

#[tokio::test]
async fn checks_snapshot_of_review_only_never_passes() {
    let fx = PrFixture::new();
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("Owner Approval", CheckRole::Review, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pending);
    assert_eq!(view.checks[0].role, "review");
}

#[tokio::test]
async fn checks_snapshot_of_incomplete_or_error_is_explicit() {
    let fx = PrFixture::new();
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    let fetch = fx.server_state.ci_observations.claim(&fx.pr_url).unwrap();
    let mut probe = settled_probe(
        &fx.pr_url,
        CHECKS_HEAD,
        OpenPrCiStatus::InFlight,
        vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::InFlight, true)],
    );
    probe.ci_checks = Some(CiChecks {
        checks: probe.ci_checks.unwrap().checks,
        completeness: CiCompleteness::Incomplete {
            reason: "check rollup truncated".into(),
        },
        required_status: OpenPrCiStatus::InFlight,
    });
    assert!(fetch.publish(&Ok(probe)));
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::NoData);
    assert_eq!(view.completeness.as_deref(), Some("incomplete"));

    fx.server_state
        .ci_observations
        .announce_head(&fx.pr_url, CHECKS_HEAD_NEW);
    let fetch = fx.server_state.ci_observations.claim(&fx.pr_url).unwrap();
    assert!(fetch.publish(&Err("github unavailable".into())));
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Error);
    assert_eq!(view.error.as_deref(), Some("github unavailable"));
}

#[tokio::test]
async fn checks_wait_times_out_without_data() {
    let fx = PrFixture::new();
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    let view = checks_view(
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, true, Some(1)),
        )
        .await
        .expect("timeout path must finish"),
    );
    assert_eq!(view.outcome, PrChecksOutcome::Timeout);
    assert_eq!(view.pr_url.as_deref(), Some(fx.pr_url.as_str()));
}

#[tokio::test]
async fn checks_wait_returns_fail_for_required_ci() {
    let fx = PrFixture::new();
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, Some(5)).await }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Failing { failures: vec![] },
            vec![
                CiCheck::builder()
                    .name("build")
                    .verdict(LeafVerdict::Fail {
                        conclusion: "FAILURE".into(),
                    })
                    .required(true)
                    .role(CheckRole::Ci)
                    .details_url("https://ci.example/job/1")
                    .build(),
            ],
        ),
    );
    let view = checks_view(waiter.await.unwrap());
    assert_eq!(view.outcome, PrChecksOutcome::Fail);
    assert_eq!(view.checks[0].details_url.as_deref(), Some("https://ci.example/job/1"));
}

/// Open the fixture family's experiment ledger row, as its first launch does.
fn open_family_ledger(fx: &PrFixture) {
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_family_outcomes (work_item_id, opened_at, baseline_head, green_tracked)
             VALUES (?1, '0', 'baseline', 1)",
            rusqlite::params![fx.task_id],
        )
        .unwrap();
}

fn family_ledger(fx: &PrFixture) -> (Option<String>, Option<String>) {
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT first_head, first_ci FROM pr_family_outcomes WHERE work_item_id = ?1",
            rusqlite::params![fx.task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn failing_with_check_still_running(url: &str, head: &str) -> PrLifecycleProbe {
    settled_probe(
        url,
        head,
        OpenPrCiStatus::InFlight,
        vec![
            ci_leaf(
                "build",
                CheckRole::Ci,
                LeafVerdict::Fail {
                    conclusion: "FAILURE".into(),
                },
                true,
            ),
            ci_leaf("test", CheckRole::Ci, LeafVerdict::InFlight, true),
        ],
    )
}

#[tokio::test]
async fn checks_record_the_first_head_failure_and_keep_it_after_a_passing_head() {
    let fx = PrFixture::new();
    open_family_ledger(&fx);
    let state = &fx.server_state;
    let _interest = state.ci_observations.subscribe(&fx.pr_url);

    pr_status::record_first_head_publication(state, &fx.execution_id, CHECKS_HEAD, None);
    state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    // One required check already failed while another still runs: the view is
    // not settled, but the first CI result is a failure.
    publish_for(
        state,
        &fx.pr_url,
        failing_with_check_still_running(&fx.pr_url, CHECKS_HEAD),
    );
    let view = checks_view(call_checks(state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pending);
    assert_eq!(
        family_ledger(&fx),
        (Some(CHECKS_HEAD.to_owned()), Some("fail".to_owned()))
    );

    pr_status::record_first_head_publication(state, &fx.execution_id, CHECKS_HEAD_NEW, None);
    state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD_NEW);
    publish_for(
        state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD_NEW,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(call_checks(state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
    assert_eq!(
        family_ledger(&fx),
        (Some(CHECKS_HEAD.to_owned()), Some("fail".to_owned()))
    );
}

#[tokio::test]
async fn publication_pins_the_first_head_even_with_the_history_timeline_disabled() {
    let fx = PrFixture::new();
    open_family_ledger(&fx);
    fx.server_state
        .feature_flags
        .set("work_item_history_plain_timeline", false)
        .unwrap();
    pr_status::record_first_head_publication(&fx.server_state, &fx.execution_id, CHECKS_HEAD, None);
    pr_status::record_first_head_publication(&fx.server_state, &fx.execution_id, CHECKS_HEAD_NEW, None);
    assert_eq!(family_ledger(&fx), (Some(CHECKS_HEAD.to_owned()), None));
}

#[tokio::test]
async fn the_engine_records_a_failed_first_head_no_worker_ever_asked_about() {
    let fx = PrFixture::new();
    open_family_ledger(&fx);
    let state = &fx.server_state;
    pr_status::record_first_head_publication(state, &fx.execution_id, CHECKS_HEAD, Some(&fx.pr_url));
    state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    // The engine's own watcher subscribes; no worker calls `boss pr checks`.
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
    while !state.ci_observations.interested_urls().contains(&fx.pr_url) {
        assert!(tokio::time::Instant::now() < deadline, "the watcher never subscribed");
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    }
    publish_for(
        state,
        &fx.pr_url,
        failing_with_check_still_running(&fx.pr_url, CHECKS_HEAD),
    );
    while family_ledger(&fx).1.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the watcher never recorded the failure"
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    }

    // The worker then pushes a passing head: the recorded first result stands.
    pr_status::record_first_head_publication(state, &fx.execution_id, CHECKS_HEAD_NEW, Some(&fx.pr_url));
    state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD_NEW);
    assert_eq!(
        family_ledger(&fx),
        (Some(CHECKS_HEAD.to_owned()), Some("fail".to_owned()))
    );
}

#[tokio::test]
async fn superseded_head_never_satisfies_a_wait() {
    let fx = PrFixture::new();
    let interest = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    fx.server_state
        .ci_observations
        .announce_head(&fx.pr_url, CHECKS_HEAD_NEW);
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, Some(5)).await }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    assert!(!waiter.is_finished(), "a wait must not complete on a superseded head");
    let fetch = fx
        .server_state
        .ci_observations
        .claim(&fx.pr_url)
        .expect("new announcement is due");
    assert!(
        fetch.publish(&Ok(settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ))),
        "a mismatched head must still reach lifecycle handling"
    );
    assert_eq!(
        interest.current(CHECKS_HEAD),
        boss_observation_contracts::ci_observations::CiReading::Pending
    );
    assert_eq!(
        interest.current(CHECKS_HEAD_NEW),
        boss_observation_contracts::ci_observations::CiReading::Pending
    );
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "mismatched lifecycle publication must not settle CI"
    );
    // A mismatched publish backs the cadence off; re-announce so the new
    // head is claimable immediately, as a later push would be.
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    fx.server_state
        .ci_observations
        .announce_head(&fx.pr_url, CHECKS_HEAD_NEW);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD_NEW,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(waiter.await.unwrap());
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
    assert_eq!(view.head_sha.as_deref(), Some(CHECKS_HEAD_NEW));
}

#[tokio::test]
async fn concurrent_waiters_share_one_upstream_fetch() {
    let fx = PrFixture::new();
    let waiter_a = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, Some(5)).await }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    let waiter_b = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, Some(5)).await }
    });
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    let fetch = fx
        .server_state
        .ci_observations
        .claim(&fx.pr_url)
        .expect("one waiter-shared fetch");
    assert!(
        fx.server_state.ci_observations.claim(&fx.pr_url).is_none(),
        "a second claim must not start another GitHub fetch"
    );
    assert!(fetch.publish(&Ok(settled_probe(
        &fx.pr_url,
        CHECKS_HEAD,
        OpenPrCiStatus::Clean,
        vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
    ))));
    let a = checks_view(waiter_a.await.unwrap());
    let b = checks_view(waiter_b.await.unwrap());
    assert_eq!(a.outcome, PrChecksOutcome::Pass);
    assert_eq!(b.outcome, PrChecksOutcome::Pass);
    assert_eq!(a.head_sha, b.head_sha);
}

#[tokio::test]
async fn checks_wait_cleanup_clears_nudge_hold_and_keeps_budget() {
    let fx = PrFixture::new();
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, Some(30)).await }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let granted = fx.server_state.wait_registry.total_granted_secs(&fx.execution_id);
    assert!(granted > 0);
    waiter.abort();
    let _ = waiter.await;
    let now_after = now.max(boss_engine_utils::epoch_time::now_epoch_secs());
    assert!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, now_after)
            .is_none()
    );
    let remaining = fx.server_state.wait_registry.total_granted_secs(&fx.execution_id);
    assert!(
        remaining < granted,
        "unused CI wait time must be refunded: remaining {remaining}, granted {granted}"
    );
}

#[tokio::test]
async fn checks_wait_does_not_replace_an_already_active_wait() {
    let fx = PrFixture::new();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    fx.server_state
        .wait_registry
        .declare(
            &fx.execution_id,
            "waiting on a long job".into(),
            Some("pid".into()),
            120,
            now,
        )
        .unwrap();
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, Some(5)).await }
    });
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    let active = fx
        .server_state
        .wait_registry
        .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
        .expect("original wait remains");
    assert_eq!(active.reason, "waiting on a long job");
    waiter.abort();
    let _ = waiter.await;
    let still = fx
        .server_state
        .wait_registry
        .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
        .expect("aborting pr checks must not cancel a pre-existing wait");
    assert_eq!(still.reason, "waiting on a long job");
}

#[tokio::test]
async fn checks_resolve_pr_via_chain_root_for_revision_execution() {
    use boss_protocol::{CreateExecutionInput, CreateRevisionInput};
    use boss_work_db::{FakePrStateChecker, PrOpenState};

    let (server_state, _dir) = test_server_state();
    let db = &server_state.work_db;
    let product = boss_engine_runtime::test_support::create_test_product(db);
    let root = boss_engine_runtime::test_support::create_test_chore(db, product.id.clone(), "Root chore");
    let pr_url = "https://github.com/example/repo/pull/77".to_owned();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?1 WHERE id = ?2",
            rusqlite::params![pr_url, root.id],
        )
        .unwrap();
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(root.id.clone())
                .description("Fix the thing")
                .build(),
            &checker,
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    server_state.worker_registry.register(self_pid(), execution.id.clone());

    let _keep = server_state.ci_observations.subscribe(&pr_url);
    server_state.ci_observations.announce_head(&pr_url, CHECKS_HEAD);
    publish_for(
        &server_state,
        &pr_url,
        settled_probe(
            &pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(call_checks(&server_state, Some(self_pid()), &execution.id, false, None).await);
    assert_eq!(view.pr_url.as_deref(), Some(pr_url.as_str()));
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
}

#[tokio::test]
async fn checks_snapshot_of_in_flight_ci_is_pending() {
    let fx = PrFixture::new();
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::InFlight,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::InFlight, true)],
        ),
    );
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pending);
}

#[tokio::test]
async fn checks_snapshot_waits_briefly_for_the_first_announced_reading() {
    let fx = PrFixture::new();
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, false, None).await }
    });
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
    loop {
        if fx
            .server_state
            .ci_observations
            .interested_urls()
            .iter()
            .any(|url| url == &fx.pr_url)
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("snapshot did not subscribe in time for a fetch");
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    }
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(waiter.await.unwrap());
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
}

#[tokio::test]
async fn checks_wait_without_announced_head_explains_how_to_publish() {
    let fx = PrFixture::new();
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, Some(120)).await }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    if let Some(fetch) = fx.server_state.ci_observations.claim(&fx.pr_url) {
        assert!(fetch.publish(&Ok(settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ))));
    }
    let view = checks_view(
        tokio::time::timeout(tokio::time::Duration::from_secs(5), waiter)
            .await
            .expect("timeout path must finish")
            .unwrap(),
    );
    assert_eq!(view.outcome, PrChecksOutcome::NoData);
    assert!(view.error.as_deref().unwrap().contains("cube pr update"));
    assert!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_none()
    );
}

fn bind_pr_url(fx: &PrFixture, pr_url: Option<&str>) {
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
            rusqlite::params![pr_url, fx.task_id],
        )
        .unwrap();
}

#[tokio::test]
async fn checks_after_create_then_bind_observes_the_published_head() {
    let fx = PrFixture::new();
    let origin = "https://github.com/example/repo/pull/9";
    bind_pr_url(&fx, None);
    pr_status::announce_from_publication_output(
        &fx.server_state.ci_observations,
        "cube pr create --branch b --title t --body-file f",
        &format!("checkleft: origin {origin}\n{}\nhead {CHECKS_HEAD}\n", fx.pr_url),
        &[origin.to_owned(), fx.pr_url.clone()],
    );
    assert_eq!(
        fx.server_state.ci_observations.announced_head(&fx.pr_url).as_deref(),
        Some(CHECKS_HEAD)
    );
    assert!(fx.server_state.ci_observations.announced_head(origin).is_none());
    bind_pr_url(&fx, Some(&fx.pr_url));
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
    assert_eq!(view.head_sha.as_deref(), Some(CHECKS_HEAD));
    assert_eq!(view.pr_url.as_deref(), Some(fx.pr_url.as_str()));
}

#[tokio::test]
async fn checks_after_update_observes_the_new_published_head() {
    let fx = PrFixture::new();
    let origin = "https://github.com/example/repo/pull/9";
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    pr_status::announce_from_publication_output(
        &fx.server_state.ci_observations,
        "cube pr update --branch b",
        &format!(
            "exit: 0\ncheckleft: origin {origin}\n{}\nhead {CHECKS_HEAD_NEW}\n\
             github: head confirmed, mergeable (merge state clean), waited 0.4s\n",
            fx.pr_url
        ),
        &[origin.to_owned(), fx.pr_url.clone()],
    );
    assert_eq!(
        fx.server_state.ci_observations.announced_head(&fx.pr_url).as_deref(),
        Some(CHECKS_HEAD_NEW)
    );
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD_NEW,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, false, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
    assert_eq!(view.head_sha.as_deref(), Some(CHECKS_HEAD_NEW));
}

#[tokio::test]
async fn checks_wait_uses_the_workspace_head_when_no_publication_was_observed() {
    let fx = PrFixture::new();
    let waiter = tokio::spawn({
        let server = fx.server_state.clone();
        let execution = fx.execution_id.clone();
        async move {
            let sink = make_session_sink();
            let ctx = dispatch_with_peer(&server, &sink, Some(self_pid()));
            pr_status::handle_get_pr_checks(ctx, checks_with_workspace_head(&execution, true)).await;
            sole_response(&sink).await
        }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let view = checks_view(waiter.await.unwrap());
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
    assert_eq!(view.head_sha.as_deref(), Some(CHECKS_HEAD));
    assert_eq!(
        fx.server_state.ci_observations.announced_head(&fx.pr_url),
        None,
        "a caller's head is never written to the shared observations"
    );
}

#[tokio::test]
async fn checks_ignore_the_workspace_head_when_the_flag_is_off() {
    let fx = PrFixture::new();
    fx.server_state
        .feature_flags
        .set("pr_checks_workspace_head", false)
        .unwrap();
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(&fx.server_state, &sink, Some(self_pid()));
    pr_status::handle_get_pr_checks(ctx, checks_with_workspace_head(&fx.execution_id, false)).await;
    let view = checks_view(sole_response(&sink).await);
    assert_eq!(view.outcome, PrChecksOutcome::NoData);
    assert!(
        view.error
            .as_deref()
            .is_some_and(|error| error.contains("head is unknown")),
        "{:?}",
        view.error
    );
}

#[tokio::test]
async fn checks_wait_fails_when_the_workspace_head_is_not_the_pr_head() {
    let fx = PrFixture::new();
    let waiter = tokio::spawn({
        let server = fx.server_state.clone();
        let execution = fx.execution_id.clone();
        async move {
            let sink = make_session_sink();
            let ctx = dispatch_with_peer(&server, &sink, Some(self_pid()));
            let request = FrontendRequest::GetPrChecks {
                run_id: execution,
                wait: true,
                timeout_secs: Some(600),
                pushed_head: Some(CHECKS_HEAD.to_owned()),
            };
            pr_status::handle_get_pr_checks(ctx, request).await;
            sole_response(&sink).await
        }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    let moved = || {
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD_NEW,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        )
    };
    publish_for(&fx.server_state, &fx.pr_url, moved());
    tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    assert!(!waiter.is_finished(), "a just-completed push gets an allowance");

    tokio::time::pause();
    tokio::time::advance(boss_observation_contracts::ci_observations::MIN_CI_INTERVAL).await;
    publish_for(&fx.server_state, &fx.pr_url, moved());
    let view = checks_view(waiter.await.unwrap());
    assert_eq!(view.outcome, PrChecksOutcome::Error);
    assert_eq!(view.head_sha.as_deref(), Some(CHECKS_HEAD_NEW));
    assert!(
        view.error
            .as_deref()
            .is_some_and(|error| error.contains("differs from workspace pushed head")),
        "{:?}",
        view.error
    );
}

#[tokio::test]
async fn checks_prefer_an_announced_head_over_the_callers() {
    let fx = PrFixture::new();
    fx.server_state
        .ci_observations
        .announce_head(&fx.pr_url, CHECKS_HEAD_NEW);
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD_NEW,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        ),
    );
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(&fx.server_state, &sink, Some(self_pid()));
    pr_status::handle_get_pr_checks(ctx, checks_with_workspace_head(&fx.execution_id, false)).await;
    let view = checks_view(sole_response(&sink).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
    assert_eq!(view.head_sha.as_deref(), Some(CHECKS_HEAD_NEW));
}

#[tokio::test]
async fn checks_ignore_a_malformed_workspace_head() {
    let fx = PrFixture::new();
    for head in ["abc123".to_owned(), "z".repeat(40)] {
        let sink = make_session_sink();
        let ctx = dispatch_with_peer(&fx.server_state, &sink, Some(self_pid()));
        let request = FrontendRequest::GetPrChecks {
            run_id: fx.execution_id.clone(),
            wait: false,
            timeout_secs: None,
            pushed_head: Some(head.clone()),
        };
        pr_status::handle_get_pr_checks(ctx, request).await;
        let view = checks_view(sole_response(&sink).await);
        assert_eq!(view.outcome, PrChecksOutcome::NoData, "{head}");
        assert!(
            view.error
                .as_deref()
                .is_some_and(|error| error.contains("head is unknown")),
            "{head}: {:?}",
            view.error
        );
    }
}

fn checks_with_workspace_head(run_id: &str, wait: bool) -> FrontendRequest {
    FrontendRequest::GetPrChecks {
        run_id: run_id.to_owned(),
        wait,
        timeout_secs: wait.then_some(30),
        pushed_head: Some(CHECKS_HEAD.to_owned()),
    }
}

#[tokio::test]
async fn checks_wait_fails_when_nudge_protection_cannot_be_declared() {
    let fx = PrFixture::new();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let first = fx
        .server_state
        .wait_registry
        .declare(&fx.execution_id, "first".into(), None, WAIT_MAX_DURATION_SECS, now)
        .unwrap();
    fx.server_state
        .wait_registry
        .release(&fx.execution_id, first.holder_id, now, "done");
    let second = fx
        .server_state
        .wait_registry
        .declare(&fx.execution_id, "second".into(), None, WAIT_MAX_DURATION_SECS, now)
        .unwrap();
    fx.server_state
        .wait_registry
        .release(&fx.execution_id, second.holder_id, now, "done");
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, true, Some(1)).await);
    assert_eq!(view.outcome, PrChecksOutcome::Error);
    assert!(
        view.error
            .as_deref()
            .is_some_and(|error| error.contains("cannot be protected")),
        "{:?}",
        view.error
    );
}

#[tokio::test]
async fn checks_wait_reports_cancelled_when_the_sink_closes() {
    let fx = PrFixture::new();
    let sink = make_session_sink();
    let ctx = dispatch_with_peer(&fx.server_state, &sink, Some(self_pid()));
    let waiter = tokio::spawn(pr_status::handle_get_pr_checks(
        ctx,
        FrontendRequest::GetPrChecks {
            run_id: fx.execution_id.clone(),
            wait: true,
            timeout_secs: Some(30),
            pushed_head: None,
        },
    ));
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    sink.close();
    tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
        .await
        .expect("wait must end when the session closes, not after the CI timeout")
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(
        fx.server_state.wait_registry.active(&fx.execution_id, now).is_none(),
        "closing the session must release the CI wait hold"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_disconnect_during_pr_checks_wait_clears_the_nudge_hold() {
    let fx = PrFixture::new();
    let (client, server) = UnixStream::pair().unwrap();
    let handler = tokio::spawn(handle_frontend_connection(
        server,
        fx.server_state.clone(),
        Some(self_pid()),
    ));
    let (read_half, mut write_half) = client.into_split();
    let mut reader = BufReader::new(read_half);
    let mut hello = String::new();
    reader.read_line(&mut hello).await.unwrap();
    let request = serde_json::json!({
        "request_id": "req-checks-wait",
        "payload": {
            "type": "get_pr_checks",
            "run_id": fx.execution_id,
            "wait": true,
            "timeout_secs": 120,
        },
    })
    .to_string();
    write_half.write_all(request.as_bytes()).await.unwrap();
    write_half.write_all(b"\n").await.unwrap();
    write_half.flush().await.unwrap();
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    drop(write_half);
    drop(reader);
    tokio::time::timeout(std::time::Duration::from_secs(5), handler)
        .await
        .expect("session must end after the peer closed, not after the CI timeout")
        .unwrap()
        .unwrap();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    assert!(
        fx.server_state.wait_registry.active(&fx.execution_id, now).is_none(),
        "disconnect must release the CI wait hold"
    );
}

#[tokio::test]
async fn checks_wait_reads_terminal_pr_observations() {
    for state in [PrLifecycleState::Merged, PrLifecycleState::ClosedUnmerged] {
        let fx = PrFixture::new();
        fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
        let waiter = tokio::spawn({
            let server = fx.server_state.clone();
            let execution = fx.execution_id.clone();
            async move { call_checks(&server, Some(self_pid()), &execution, true, Some(120)).await }
        });
        wait_until_declared(&fx.server_state, &fx.execution_id).await;
        let mut probe = settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::Clean,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::Pass, true)],
        );
        probe.state = state;
        publish_for(&fx.server_state, &fx.pr_url, probe);
        let view = checks_view(
            tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
                .await
                .expect("terminal probe must wake the waiter")
                .unwrap(),
        );
        assert_eq!(view.outcome, PrChecksOutcome::Pass);
    }
}

#[tokio::test]
async fn ending_an_extended_ci_wait_restores_the_durable_original_deadline() {
    let fx = PrFixture::new();
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let original = fx
        .server_state
        .wait_registry
        .declare(&fx.execution_id, "short job".into(), None, 60, now)
        .unwrap();
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution, true, Some(120)).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if fx
                .server_state
                .wait_registry
                .active(&fx.execution_id, now)
                .unwrap()
                .holders
                == 2
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let durable_deadline = || {
        fx.server_state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT expires_at FROM execution_declared_waits WHERE id = ?1",
                rusqlite::params![original.wait_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert!(durable_deadline() >= now + 120);
    waiter.abort();
    let _ = waiter.await;
    assert_eq!(durable_deadline(), original.expires_at_epoch);
    assert_eq!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, now)
            .unwrap()
            .expires_at_epoch,
        original.expires_at_epoch
    );
    assert_eq!(fx.server_state.wait_registry.total_granted_secs(&fx.execution_id), 60);
}

#[tokio::test]
async fn closure_waiters_do_not_consume_writer_wakeups() {
    use std::future::Future;
    let sink = make_session_sink();
    let a = sink.closed();
    let b = sink.closed();
    let writer = async {
        let next = sink.next();
        tokio::pin!(next);
        std::future::poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        sink.enqueue(FrontendEventEnvelope::response(
            "delivered",
            FrontendEvent::PrChecksResult {
                checks: PrChecksView::builder().outcome(PrChecksOutcome::Pending).build(),
            },
        ));
        assert_eq!(next.await.unwrap().request_id.as_deref(), Some("delivered"));
        let next = sink.next();
        tokio::pin!(next);
        std::future::poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        sink.close();
        assert!(next.await.is_none());
    };
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(a, b, writer);
    })
    .await
    .expect("all closure listeners and the writer must finish");
}

#[tokio::test]
async fn publication_without_sha_invalidates_only_the_bound_pr() {
    let fx = PrFixture::new();
    let observations = &fx.server_state.ci_observations;
    let unrelated = "https://github.com/foo/bar/pull/999";
    observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    observations.announce_head(unrelated, CHECKS_HEAD);
    let execution = fx.server_state.work_db.get_execution(&fx.execution_id).unwrap();
    let task = context::own_task(&fx.server_state.work_db, &fx.task_id).unwrap();
    pr_status::invalidate_unverified_push(observations, &fx.server_state.work_db, &task, &execution);
    assert!(observations.announced_head(&fx.pr_url).is_none());
    assert_eq!(observations.announced_head(unrelated).as_deref(), Some(CHECKS_HEAD));
}

#[tokio::test]
async fn recheck_pr_checks_reconciles_stale_failed_card_to_current_green_head() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open(
        "CONFLICTING",
        "DIRTY",
        "new_green_head",
        calls.clone(),
    ));
    let fx = PrFixture::new_with_probe(Some(probe));
    let db = &fx.server_state.work_db;
    db.update_work_item(
        &fx.task_id,
        boss_protocol::WorkItemPatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET ci_required_state = 'fail', pr_head_sha = 'old_failed_head', pr_mergeable_state = 'mergeable' WHERE id = ?1",
            rusqlite::params![fx.task_id],
        )
        .unwrap();

    let sink = make_session_sink();
    let ctx = dispatch_with_peer(&fx.server_state, &sink, None);
    dispatch::dispatch_request(
        ctx,
        FrontendRequest::RecheckPrChecks {
            work_item_id: fx.task_id.clone(),
        },
        false,
    )
    .await;

    let response = sole_response(&sink).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "must probe GitHub live on click");
    let FrontendEvent::WorkRuntimePatch { items, absent, .. } = response else {
        panic!("expected WorkRuntimePatch, got {response:?}");
    };
    assert!(absent.is_empty());
    assert_eq!(items.len(), 1);
    let WorkItem::Chore(updated) = &items[0].item else {
        panic!("expected chore item, got {:?}", items[0].item);
    };
    let snapshot = db.get_pr_status_snapshot(&fx.task_id).unwrap().unwrap();
    assert_eq!(snapshot.head_sha.as_deref(), Some("new_green_head"));
    assert_eq!(updated.ci_required_state.as_deref(), Some("success"));
    assert_eq!(
        updated.merge_blocking_state.as_ref().map(|s| s.kind.as_str()),
        Some(boss_protocol::MERGE_BLOCKING_KIND_CONFLICT)
    );
}

#[tokio::test]
async fn recheck_pr_checks_surfaces_work_error_when_probe_fails() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(ErrProbe {
        message: "gh api rate limit exceeded",
        calls: calls.clone(),
    });
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.server_state
        .work_db
        .update_work_item(
            &fx.task_id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let sink = make_session_sink();
    let ctx = dispatch_with_peer(&fx.server_state, &sink, None);
    dispatch::dispatch_request(
        ctx,
        FrontendRequest::RecheckPrChecks {
            work_item_id: fx.task_id.clone(),
        },
        false,
    )
    .await;

    let response = sole_response(&sink).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let FrontendEvent::WorkError { message } = response else {
        panic!("expected WorkError on probe failure, got {response:?}");
    };
    assert!(
        message.contains("Could not refresh checks") && message.contains("rate limit"),
        "unexpected error message: {message}"
    );
}

#[tokio::test]
async fn recheck_pr_checks_returns_stored_patch_when_throttled() {
    let calls = Arc::new(AtomicUsize::new(0));
    let probe = Arc::new(FixedProbe::open("MERGEABLE", "CLEAN", "green_head", calls.clone()));
    let fx = PrFixture::new_with_probe(Some(probe));
    fx.server_state
        .work_db
        .update_work_item(
            &fx.task_id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let sink = make_session_sink();
    let ctx = dispatch_with_peer(&fx.server_state, &sink, None);
    dispatch::dispatch_request(
        ctx,
        FrontendRequest::RecheckPrChecks {
            work_item_id: fx.task_id.clone(),
        },
        false,
    )
    .await;
    let _ = sole_response(&sink).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let sink = make_session_sink();
    let ctx = dispatch_with_peer(&fx.server_state, &sink, None);
    dispatch::dispatch_request(
        ctx,
        FrontendRequest::RecheckPrChecks {
            work_item_id: fx.task_id.clone(),
        },
        false,
    )
    .await;
    let response = sole_response(&sink).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "cooldown must skip a second live probe for the same PR"
    );
    assert!(
        matches!(response, FrontendEvent::WorkRuntimePatch { .. }),
        "throttled recheck still returns the stored card patch, got {response:?}"
    );
}
fn bedrock_ci_wait_cap_secs() -> u64 {
    boss_engine_driver::prompt_cache_ci_wait_secs(
        WAIT_MAX_DURATION_SECS,
        boss_engine_driver::prompt_cache_retention_for(DRIVER_SLUG_BEDROCK),
    )
}

fn publish_in_flight_ci(fx: &PrFixture) {
    fx.server_state.ci_observations.announce_head(&fx.pr_url, CHECKS_HEAD);
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            OpenPrCiStatus::InFlight,
            vec![ci_leaf("build", CheckRole::Ci, LeafVerdict::InFlight, true)],
        ),
    );
}

fn publish_settled_ci(fx: &PrFixture, status: OpenPrCiStatus, verdict: LeafVerdict) {
    publish_for(
        &fx.server_state,
        &fx.pr_url,
        settled_probe(
            &fx.pr_url,
            CHECKS_HEAD,
            status,
            vec![ci_leaf("build", CheckRole::Ci, verdict, true)],
        ),
    );
}

async fn spawn_checks_wait(fx: &PrFixture) -> tokio::task::JoinHandle<FrontendEvent> {
    let waiter = tokio::spawn({
        let state = fx.server_state.clone();
        let execution_id = fx.execution_id.clone();
        async move { call_checks(&state, Some(self_pid()), &execution_id, true, None).await }
    });
    wait_until_declared(&fx.server_state, &fx.execution_id).await;
    waiter
}

#[tokio::test(start_paused = true)]
async fn checks_wait_on_bedrock_yields_before_prompt_cache_retention_then_picks_up_pass() {
    let fx = PrFixture::new();
    fx.pin_driver(DRIVER_SLUG_BEDROCK);
    assert_eq!(
        fx.server_state
            .work_db
            .get_execution_driver_slug(&fx.execution_id)
            .unwrap()
            .as_deref(),
        Some(DRIVER_SLUG_BEDROCK)
    );
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    publish_in_flight_ci(&fx);

    let waiter = spawn_checks_wait(&fx).await;
    let cap = bedrock_ci_wait_cap_secs();
    tokio::time::advance(tokio::time::Duration::from_secs(cap.saturating_sub(1))).await;
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "wait must still hold one second before the prompt-cache cap"
    );

    tokio::time::advance(tokio::time::Duration::from_secs(2)).await;
    let view = checks_view(waiter.await.expect("first wait"));
    assert_eq!(view.outcome, PrChecksOutcome::Pending);
    assert_eq!(view.error.as_deref(), Some(pr_status::CI_STILL_RUNNING_MESSAGE));
    assert_eq!(view.checks[0].verdict, "in_flight");
    assert!(
        fx.server_state
            .wait_registry
            .active(&fx.execution_id, boss_engine_utils::epoch_time::now_epoch_secs())
            .is_none()
    );

    publish_settled_ci(&fx, OpenPrCiStatus::Clean, LeafVerdict::Pass);
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, true, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
}

#[tokio::test(start_paused = true)]
async fn checks_wait_on_bedrock_following_wait_picks_up_fail() {
    let fx = PrFixture::new();
    fx.pin_driver(DRIVER_SLUG_BEDROCK);
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    publish_in_flight_ci(&fx);

    let waiter = spawn_checks_wait(&fx).await;
    tokio::time::advance(tokio::time::Duration::from_secs(bedrock_ci_wait_cap_secs() + 1)).await;
    let view = checks_view(waiter.await.expect("first wait"));
    assert_eq!(view.outcome, PrChecksOutcome::Pending);

    publish_settled_ci(
        &fx,
        OpenPrCiStatus::Failing { failures: vec![] },
        LeafVerdict::Fail {
            conclusion: "FAILURE".into(),
        },
    );
    let view = checks_view(call_checks(&fx.server_state, Some(self_pid()), &fx.execution_id, true, None).await);
    assert_eq!(view.outcome, PrChecksOutcome::Fail);
}

#[tokio::test(start_paused = true)]
async fn checks_wait_on_other_drivers_holds_past_bedrock_retention() {
    let fx = PrFixture::new();
    fx.pin_driver(DRIVER_SLUG_CLAUDE);
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    publish_in_flight_ci(&fx);

    let waiter = spawn_checks_wait(&fx).await;
    tokio::time::advance(tokio::time::Duration::from_secs(bedrock_ci_wait_cap_secs() + 60)).await;
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "drivers without prompt-cache retention must not yield at the Bedrock cap"
    );

    publish_settled_ci(&fx, OpenPrCiStatus::Clean, LeafVerdict::Pass);
    let view = checks_view(waiter.await.expect("wait"));
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
}

#[tokio::test(start_paused = true)]
async fn checks_wait_on_bedrock_kill_switch_restores_uncapped_wait() {
    let fx = PrFixture::new();
    fx.pin_driver(DRIVER_SLUG_BEDROCK);
    fx.server_state
        .feature_flags
        .set(boss_feature_flags::PROMPT_CACHE_CI_WAIT_CAP_FLAG, false)
        .unwrap();
    let _keep = fx.server_state.ci_observations.subscribe(&fx.pr_url);
    publish_in_flight_ci(&fx);

    let waiter = spawn_checks_wait(&fx).await;
    tokio::time::advance(tokio::time::Duration::from_secs(bedrock_ci_wait_cap_secs() + 60)).await;
    tokio::task::yield_now().await;
    assert!(
        !waiter.is_finished(),
        "kill switch off must wait past prompt-cache retention"
    );

    publish_settled_ci(&fx, OpenPrCiStatus::Clean, LeafVerdict::Pass);
    let view = checks_view(waiter.await.expect("wait"));
    assert_eq!(view.outcome, PrChecksOutcome::Pass);
}

#[tokio::test]
async fn each_merge_click_on_an_owned_draft_records_the_request_without_an_error() {
    let fx = PrFixture::new();
    let db = &fx.server_state.work_db;
    let product_id = match db.get_work_item(&fx.task_id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task.product_id,
        other => panic!("fixture task is not a task row: {other:?}"),
    };
    db.set_product_merge_mechanism(&product_id, Some("trunk_queue"))
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&fx.task_id])
        .unwrap();
    db.record_draft_pr_created(&fx.pr_url, &fx.task_id, false).unwrap();

    for click in ["first", "second"] {
        let sink = make_session_sink();
        let ctx = dispatch_with_peer(&fx.server_state, &sink, None);
        review::handle_merge_when_ready(
            ctx,
            FrontendRequest::MergeWhenReady {
                work_item_id: fx.task_id.clone(),
                confirmed_revisions: Vec::new(),
                design_plan_consent: None,
            },
        )
        .await;
        match sole_response(&sink).await {
            FrontendEvent::MergeWhenReadyAccepted { action, .. } => {
                assert_eq!(action, "merge_request_recorded", "{click} click")
            }
            other => panic!("{click} click: expected the request to be recorded, got {other:?}"),
        }
    }
    let intent = db.get_active_trunk_merge_intent(&fx.task_id).unwrap().unwrap();
    assert_eq!(
        intent.last_trunk_state.as_deref(),
        Some(boss_work_db::TRUNK_INTENT_AWAITING_PUBLICATION)
    );
}

/// Press Merge on the fixture's card and expect the request to be recorded.
async fn press_merge(fx: &PrFixture) {
    let sink = make_session_sink();
    review::handle_merge_when_ready(
        dispatch_with_peer(&fx.server_state, &sink, None),
        FrontendRequest::MergeWhenReady {
            work_item_id: fx.task_id.clone(),
            confirmed_revisions: Vec::new(),
            design_plan_consent: None,
        },
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::MergeWhenReadyAccepted { action, .. } => assert_eq!(action, "merge_request_recorded"),
        other => panic!("expected the request to be recorded, got {other:?}"),
    }
}

#[tokio::test]
async fn a_second_merge_click_restarts_publication_of_a_parked_draft() {
    let fx = PrFixture::new();
    let db = &fx.server_state.work_db;
    let product_id = match db.get_work_item(&fx.task_id).unwrap() {
        WorkItem::Chore(task) | WorkItem::Task(task) => task.product_id,
        other => panic!("fixture task is not a task row: {other:?}"),
    };
    db.set_product_merge_mechanism(&product_id, Some("trunk_queue"))
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&fx.task_id])
        .unwrap();
    db.record_draft_pr_created(&fx.pr_url, &fx.task_id, false).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'running' WHERE id = ?1",
            [&fx.execution_id],
        )
        .unwrap();
    fx.seed_snapshot("MERGEABLE", "CLEAN", CHECKS_HEAD, "1");
    let claim = |head: &str| {
        let generation = db.pr_head_observation_generation(&fx.task_id).unwrap();
        db.draft_publication_blocker(&fx.pr_url, head, generation, 1_000_000, true)
            .unwrap()
    };

    // Pressed while the run is still working, so nothing is accepted.
    press_merge(&fx).await;
    assert_eq!(claim(CHECKS_HEAD), Some(boss_work_db::DraftBlocker::NotDelivered));

    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
            [&fx.execution_id],
        )
        .unwrap();
    press_merge(&fx).await;
    assert_eq!(claim(CHECKS_HEAD), None, "the next pass may publish");

    // Publication gave up; pressing again allows another attempt.
    db.connect()
        .unwrap()
        .execute("UPDATE pr_draft_publications SET stopped = 1, attempts = 3", [])
        .unwrap();
    assert_eq!(claim(CHECKS_HEAD), Some(boss_work_db::DraftBlocker::Stopped));
    press_merge(&fx).await;
    assert_eq!(claim(CHECKS_HEAD), None);

    // The head moved outside a run; pressing again accepts the new one.
    let moved = "b".repeat(40);
    fx.seed_snapshot("MERGEABLE", "CLEAN", &moved, "2");
    press_merge(&fx).await;
    assert_eq!(claim(&moved), None);
}
