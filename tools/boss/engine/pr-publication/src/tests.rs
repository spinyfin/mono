use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use boss_engine_storage_values::attention_kinds::PR_DRAFT_UNPUBLISHED;
use boss_github::LeafVerdict;
use boss_github::gh_runner::{GhResponse, GhRunner, GhRunnerError};
use boss_observation_contracts::ci_observations::{CheckRole, CiCheck, CiChecks, CiCompleteness};
use boss_observation_contracts::{
    OpenPrCiStatus, OpenPrMergeability, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState,
};
use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus};
use boss_work_db::{
    DRAFT_CREATED_PROPERTY, DRAFT_PUBLISHED_PROPERTY, DRAFT_RETURNED_PROPERTY, DraftAttemptFailure, DraftClaim,
    MARKED_READY_BASIS, OBSERVED_BASIS, WorkDb,
};
use boss_work_db_test_support::{create_test_chore_manual, create_test_product, open_db};
use serde_json::{Value, json};

use super::*;

mod continuation;
mod continuation_diagnostics;
mod revision_continuation;

const URL: &str = "https://github.com/test/repo/pull/7";
const NOW: i64 = 1_000_000;
const LATER: i64 = NOW + 100_000;

/// Records each mutation and answers it with the queued failures, then
/// successes (a queued `None` never answers). Reads report `head` and the configured branch rules.
struct FakeGitHub {
    failures: Mutex<VecDeque<Option<GhRunnerError>>>,
    calls: Mutex<Vec<String>>,
    head: Mutex<String>,
    base: FakeBase,
    /// Reads that fail, or never answer when there is no error, by the path or
    /// query they ask for.
    broken_read: Mutex<Option<(&'static str, Option<&'static str>)>>,
}

/// The base branch reads of a [`FakeGitHub`].
struct FakeBase {
    /// The branch and ruleset responses.
    responses: Mutex<(Value, Value)>,
    /// A REST path fragment and the error its next read returns.
    failure: Mutex<Option<(&'static str, GhRunnerError)>>,
    reads: std::sync::atomic::AtomicUsize,
}

/// Classic protection requiring `names`.
fn protected(names: &[&str]) -> Value {
    json!({"protected": true, "protection": {"required_status_checks":
        {"enforcement_level": "non_admins", "contexts": names}}})
}

impl Default for FakeGitHub {
    fn default() -> Self {
        Self {
            failures: Mutex::default(),
            calls: Mutex::default(),
            head: Mutex::new("a".to_owned()),
            base: FakeBase {
                responses: Mutex::new((protected(&["build"]), json!([]))),
                failure: Mutex::default(),
                reads: Default::default(),
            },
            broken_read: Default::default(),
        }
    }
}

impl FakeGitHub {
    fn fail(&self, error: GhRunnerError) {
        self.failures.lock().unwrap().push_back(Some(error));
    }

    fn hang_once(&self) {
        self.failures.lock().unwrap().push_back(None);
    }

    async fn read(&self, what: &str) -> Result<(), GhRunnerError> {
        let broken = *self.broken_read.lock().unwrap();
        match broken {
            Some((broken, error)) if what.contains(broken) => match error {
                Some(message) => Err(GhRunnerError::transient(message)),
                None => std::future::pending().await,
            },
            _ => Ok(()),
        }
    }

    fn fail_read(&self, path_part: &'static str, error: GhRunnerError) {
        *self.base.failure.lock().unwrap() = Some((path_part, error));
    }

    fn reads(&self) -> usize {
        self.base.reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

#[async_trait]
impl GhRunner for FakeGitHub {
    async fn graphql(&self, query: &str, vars: &[(&str, &str)], _: Option<&str>) -> Result<Value, GhRunnerError> {
        if query == PR_TARGET_QUERY {
            self.base.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.read("target").await?;
            let head = self.head.lock().unwrap().clone();
            return Ok(json!({"data": {"node": {"headRefOid": head, "baseRefName": "main",
                "baseRepository": {"nameWithOwner": "test/repo"}}}}));
        }
        self.calls.lock().unwrap().push(vars[0].1.to_owned());
        let next = self.failures.lock().unwrap().pop_front();
        match next {
            Some(Some(error)) => Err(error),
            Some(None) => std::future::pending().await,
            None => Ok(json!({"data": {"markPullRequestReadyForReview": {"pullRequest": {"isDraft": false}}}})),
        }
    }

    async fn rest_get(&self, path: &str, _: Option<&str>) -> Result<GhResponse, GhRunnerError> {
        self.base.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.read(path).await?;
        let mut failure = self.base.failure.lock().unwrap();
        if let Some((_, error)) = failure.take_if(|(part, _)| path.contains(*part)) {
            return Err(error);
        }
        let (branch, rules) = self.base.responses.lock().unwrap().clone();
        Ok(GhResponse {
            body: if path.contains("/rules/") { rules } else { branch },
        })
    }

    async fn rest_patch(&self, _: &str, _: &[(&str, &str)], _: Option<&str>) -> Result<GhResponse, GhRunnerError> {
        unimplemented!()
    }

    async fn rest_post(&self, _: &str, _: &Value, _: Option<&str>) -> Result<GhResponse, GhRunnerError> {
        unimplemented!()
    }
}

struct Fixture {
    _dir: Box<dyn std::any::Any>,
    db: Arc<WorkDb>,
    github: Arc<FakeGitHub>,
    task_id: String,
}

fn fixture() -> Fixture {
    let f = bound_task();
    f.db.record_draft_pr_created(URL, &f.task_id, false).unwrap();
    f
}

/// An item bound to the PR, with nothing recorded about its draft.
fn bound_task() -> Fixture {
    let (dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, product.id.clone(), "owner");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", [task.id.as_str(), URL])
        .unwrap();
    let db = Arc::new(db);
    let github = Arc::new(FakeGitHub::default());
    Fixture {
        _dir: Box::new(dir),
        db,
        github,
        task_id: task.id,
    }
}

impl Fixture {
    fn publisher(&self) -> DraftPrPublisher<'_> {
        DraftPrPublisher::new(&self.db, self.github.as_ref())
    }

    fn deliver(&self, head: &str) {
        assert!(self.db.accept_draft_pr_delivery(URL, head, None).unwrap());
        *self.github.head.lock().unwrap() = head.to_owned();
    }

    fn generation(&self) -> i64 {
        self.db.pr_head_observation_generation(&self.task_id).unwrap()
    }

    async fn run(&self, probe: &PrLifecycleProbe, now: i64) -> PublicationOutcome {
        self.publisher().reconcile(probe, self.generation(), now).await.unwrap()
    }

    fn execution(&self, kind: ExecutionKind, status: ExecutionStatus) -> String {
        self.db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(self.task_id.clone())
                    .kind(kind)
                    .status(status)
                    .build(),
            )
            .unwrap()
            .id
    }

    /// A run of the item that started, reached `status` and declared `outcome`.
    fn ran(&self, status: ExecutionStatus, outcome: Option<&str>) -> String {
        let id = self.execution(ExecutionKind::ChoreImplementation, status);
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET started_at = '1', run_done_outcome = ?2 WHERE id = ?1",
                rusqlite::params![id, outcome],
            )
            .unwrap();
        id
    }

    /// Cube confirmed to `execution_id` that it published `head`.
    fn pushed(&self, execution_id: &str, head: &str) {
        self.db.record_draft_pr_published_head(URL, execution_id, head).unwrap();
    }

    /// A run that published `head` and declared it delivered.
    fn delivered_run(&self, head: &str) -> String {
        let id = self.ran(ExecutionStatus::Completed, Some("delivered"));
        self.pushed(&id, head);
        id
    }

    fn deliver_run(&self, execution_id: &str) {
        self.db
            .connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET status = 'completed', run_done_outcome = 'delivered' WHERE id = ?1",
                [execution_id],
            )
            .unwrap();
    }

    /// Reconcile a green observation of the run that delivered "a".
    async fn run_delivered(&self, now: i64) -> PublicationOutcome {
        let execution = self
            .db
            .draft_pr_producers(URL, &self.task_id, true)
            .unwrap()
            .delivered_by;
        self.db
            .accept_draft_pr_delivery(URL, "a", execution.as_deref())
            .unwrap();
        self.run(&green("a"), now).await
    }

    /// One publication pass over whatever the database says to watch.
    async fn pass(&self, probe: &PrLifecycleProbe) -> PassReport {
        self.pass_with(probe, true, NOW).await
    }

    async fn pass_with(&self, probe: &PrLifecycleProbe, declarations_required: bool, now: i64) -> PassReport {
        let watches = self.db.draft_publication_watches().unwrap();
        *self.github.head.lock().unwrap() = probe.head_ref_oid.clone().unwrap();
        let probes = HashMap::from([(URL.to_owned(), Ok(probe.clone()))]);
        self.publisher()
            .publish_ready(&watches, &probes, declarations_required, now)
            .await
    }

    /// What the item says about a draft nothing will publish.
    fn stranded(&self) -> Option<String> {
        self.db
            .list_attention_items_for_work_item(&self.task_id)
            .unwrap()
            .into_iter()
            .find(|item| item.kind == PR_DRAFT_UNPUBLISHED && item.status == "open")
            .map(|item| item.body_markdown)
    }

    fn audit_count(&self, property: &str) -> i64 {
        self.db
            .connect()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1 AND property = ?2",
                rusqlite::params![self.task_id, property],
                |row| row.get(0),
            )
            .unwrap()
    }
}

fn check(verdict: LeafVerdict, required: bool) -> CiCheck {
    CiCheck::builder()
        .name("build")
        .verdict(verdict)
        .required(required)
        .role(CheckRole::Ci)
        .build()
}

fn checks(completeness: CiCompleteness, checks: Vec<CiCheck>) -> CiChecks {
    CiChecks {
        checks,
        completeness,
        required_status: OpenPrCiStatus::Clean,
    }
}

fn probe_with(head: &str, ci: CiChecks) -> PrLifecycleProbe {
    PrLifecycleProbe::builder()
        .url(URL)
        .state(PrLifecycleState::Open(OpenPrStatus {
            mergeability: OpenPrMergeability::Clean,
            ci: OpenPrCiStatus::Clean,
        }))
        .head_ref_oid(head)
        .is_draft(true)
        .node_id("PR_node")
        .ci_checks(ci)
        .labels(Vec::new())
        .review(PrReviewState::Unknown)
        .build()
}

fn probe(head: &str, verdict: LeafVerdict) -> PrLifecycleProbe {
    probe_with(head, checks(CiCompleteness::Complete, vec![check(verdict, true)]))
}

fn green(head: &str) -> PrLifecycleProbe {
    probe(head, LeafVerdict::Pass)
}

fn failed_check() -> LeafVerdict {
    LeafVerdict::Fail {
        conclusion: "FAILURE".to_owned(),
    }
}

fn waiting(reason: &str) -> PublicationOutcome {
    PublicationOutcome::Waiting(reason.to_owned())
}

#[test]
fn the_queries_are_valid_against_githubs_schema() {
    boss_github_graphql_schema::validate_query(MARK_READY_MUTATION).unwrap();
    boss_github_graphql_schema::validate_query(PR_TARGET_QUERY).unwrap();
}

#[tokio::test]
async fn publishes_whichever_of_delivery_and_checks_arrives_last() {
    let f = fixture();
    assert_eq!(
        f.run(&green("a"), NOW).await,
        waiting("The work has not been delivered yet")
    );
    f.deliver("a");
    assert_eq!(f.run(&green("a"), NOW).await, PublicationOutcome::Published);

    let f = fixture();
    f.deliver("a");
    assert_eq!(
        f.run(&probe("a", LeafVerdict::InFlight), NOW).await,
        waiting("Required checks are still running")
    );
    assert_eq!(f.github.calls(), 0);
    assert_eq!(f.run(&green("a"), NOW).await, PublicationOutcome::Published);
    assert_eq!(*f.github.calls.lock().unwrap(), ["PR_node"]);
}

#[tokio::test]
async fn a_failed_head_waits_for_a_later_delivered_head_and_ignores_stale_observations() {
    let f = fixture();
    f.deliver("a");
    assert_eq!(
        f.run(&probe("a", failed_check()), NOW).await,
        waiting("Required checks failed")
    );
    f.deliver("b");
    assert_eq!(
        f.run(&green("a"), NOW).await,
        waiting("The latest commit has not been delivered")
    );
    assert_eq!(f.github.calls(), 0);
    assert_eq!(f.run(&green("b"), NOW).await, PublicationOutcome::Published);
    // An observation taken before publication still says "draft".
    assert_eq!(f.run(&green("b"), LATER).await, PublicationOutcome::Published);
    assert_eq!(f.github.calls(), 1);
    assert_eq!(f.audit_count(DRAFT_PUBLISHED_PROPERTY), 1);
}

#[tokio::test]
async fn nothing_is_mutated_without_positive_evidence() {
    let f = fixture();
    f.deliver("a");

    let mut unowned = green("a");
    unowned.url = "https://github.com/test/repo/pull/8".to_owned();
    assert_eq!(f.run(&unowned, NOW).await, PublicationOutcome::NotOwned);

    let mut closed = green("a");
    closed.state = PrLifecycleState::ClosedUnmerged;
    assert_eq!(f.run(&closed, NOW).await, PublicationOutcome::Closed);

    let mut unknown_draft = green("a");
    unknown_draft.is_draft = None;
    let mut no_node = green("a");
    no_node.node_id = None;
    let mut no_checks = green("a");
    no_checks.ci_checks = None;
    let incomplete = probe_with(
        "a",
        checks(
            CiCompleteness::Incomplete {
                reason: "paged".to_owned(),
            },
            vec![check(LeafVerdict::Pass, true)],
        ),
    );
    let empty = probe_with("a", checks(CiCompleteness::Missing, Vec::new()));
    for (at, probe) in (0..).zip([unknown_draft, no_node, no_checks, incomplete, empty]) {
        let now = NOW + at * UNPROVEN_RETRY_SECS;
        assert!(matches!(f.run(&probe, now).await, PublicationOutcome::Waiting(_)));
    }
    assert_eq!(f.github.calls(), 0);

    let mut already_ready = green("a");
    already_ready.is_draft = Some(false);
    assert_eq!(f.run(&already_ready, NOW).await, PublicationOutcome::Published);
    assert_eq!(f.github.calls(), 0);
}

#[tokio::test]
async fn publication_needs_proof_of_what_the_base_branch_requires() {
    let optional = || {
        let mut check = check(failed_check(), false);
        check.name = "optional".to_owned();
        check
    };
    let review = CiCheck::builder()
        .name("review")
        .verdict(LeafVerdict::Pass)
        .required(true)
        .role(CheckRole::Review)
        .build();
    let queue = CiCheck::builder()
        .name("queue")
        .verdict(LeafVerdict::Pass)
        .required(true)
        .role(CheckRole::MergeQueue)
        .build();
    // Each arrives before the required CI check has registered.
    let f = fixture();
    f.deliver("a");
    for early in [vec![], vec![review], vec![queue], vec![optional()]] {
        let ci = checks(CiCompleteness::Complete, early);
        assert_eq!(
            required_checks(Some(&ci), &RequiredContexts::Unknown),
            RequiredChecks::Unknown
        );
        assert_eq!(
            f.run(&probe_with("a", ci), NOW).await,
            waiting("Required checks are still running")
        );
    }
    // A passing required check says nothing about the rest either.
    f.github.base.responses.lock().unwrap().1 = json!([{"type": "workflows"}]);
    assert_eq!(
        f.run(&green("a"), NOW).await,
        waiting("The full check results are not known yet")
    );
    f.github.base.responses.lock().unwrap().1 = json!([{"type": "required_status_checks",
        "parameters": {"required_status_checks": [{"context": "lint"}]}}]);
    assert_eq!(
        f.run(&green("a"), NOW + UNPROVEN_RETRY_SECS).await,
        waiting("Required checks are still running")
    );
    assert_eq!(f.github.calls(), 0);
}

#[tokio::test]
async fn a_proven_empty_requirement_set_publishes() {
    for ci in [
        checks(CiCompleteness::Complete, vec![check(failed_check(), false)]),
        checks(CiCompleteness::Missing, Vec::new()),
    ] {
        let f = fixture();
        f.deliver("a");
        f.github.base.responses.lock().unwrap().0 = json!({"protected": false});
        assert_eq!(f.run(&probe_with("a", ci), NOW).await, PublicationOutcome::Published);
    }
}

#[tokio::test]
async fn a_delayed_observation_of_an_older_head_is_not_published() {
    let f = fixture();
    f.deliver("a");
    let before_probe = f.generation();
    // A later run pushes "b" and stops without delivering it.
    f.db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'b' WHERE id = ?1", [&f.task_id])
        .unwrap();
    f.execution(ExecutionKind::CiRemediation, ExecutionStatus::Failed);
    assert_eq!(
        f.publisher().reconcile(&green("a"), before_probe, NOW).await.unwrap(),
        waiting("The pull request has newer commits than this observation")
    );
    // The same answer when only GitHub has seen the newer head.
    *f.github.head.lock().unwrap() = "b".to_owned();
    assert_eq!(
        f.run(&green("a"), NOW).await,
        waiting("The pull request has newer commits than this observation")
    );
    assert_eq!(f.github.calls(), 0);
    // A stored head that merely lags a fresh observation does not block.
    *f.github.head.lock().unwrap() = "a".to_owned();
    assert_eq!(f.run(&green("a"), NOW).await, PublicationOutcome::Published);
}

#[tokio::test]
async fn a_late_failure_from_an_earlier_claim_changes_nothing() {
    let f = fixture();
    f.deliver("a");
    let claim = |now: i64| match f
        .db
        .claim_draft_publication(URL, "a", f.generation(), now, now + 300, true)
        .unwrap()
    {
        DraftClaim::Claimed { token, .. } => token,
        blocked => panic!("{blocked:?}"),
    };
    let stalled = claim(NOW);
    // Handing the attempt back lets the next claim reuse its number.
    assert!(
        f.db.record_draft_publication_failure(URL, stalled, DraftAttemptFailure::NotSent, "paused")
            .unwrap()
    );
    claim(NOW);
    let row = f.db.draft_publication(URL).unwrap();
    assert!(
        !f.db
            .record_draft_publication_failure(URL, stalled, DraftAttemptFailure::Stop, "late")
            .unwrap()
    );
    assert_eq!(f.db.draft_publication(URL).unwrap(), row);
}

#[tokio::test]
async fn waiting_does_not_replace_the_reason_for_stopping_or_backing_off() {
    for failures in [1, 3] {
        let f = fixture();
        f.deliver("a");
        for attempt in 0..failures {
            f.github
                .fail(GhRunnerError::transient("Resource not accessible by integration"));
            f.run(&green("a"), NOW + attempt * 10_000).await;
        }
        let reason = f.db.draft_publication(URL).unwrap().unwrap().reason;
        let now = NOW + (failures - 1) * 10_000 + 1;
        let incomplete = probe_with("a", checks(CiCompleteness::Missing, Vec::new()));
        f.run(&incomplete, now).await;
        assert_eq!(f.db.draft_publication(URL).unwrap().unwrap().reason, reason);
    }
}

#[tokio::test(start_paused = true)]
async fn a_hung_mutation_times_out_and_is_retried() {
    let f = fixture();
    f.deliver("a");
    f.github.hang_once();
    assert!(matches!(
        f.run(&green("a"), NOW).await,
        PublicationOutcome::RetryLater(reason) if reason.contains("timed out")
    ));
}

#[tokio::test]
async fn a_status_less_authorization_failure_is_a_refusal() {
    let f = fixture();
    f.deliver("a");
    for attempt in 0..3 {
        f.github
            .fail(GhRunnerError::transient("To get started, please run: gh auth login"));
        f.run(&green("a"), NOW + attempt * 10_000).await;
    }
    assert!(matches!(
        f.run(&green("a"), LATER).await,
        PublicationOutcome::Stopped(_)
    ));
    assert_eq!(f.github.calls(), 3);
}

#[tokio::test]
async fn manual_drafts_are_never_published_and_later_runs_cannot_undo_that() {
    let f = fixture();
    assert!(f.db.require_manual_draft_publication(URL).unwrap());
    // A later fixing run records the same PR again.
    assert!(!f.db.record_draft_pr_created(URL, "another-item", false).unwrap());
    f.deliver("a");
    assert_eq!(
        f.run(&green("a"), NOW).await,
        waiting("Left as a draft for a person to publish")
    );
    assert_eq!(f.github.calls(), 0);
    let row = f.db.draft_publication(URL).unwrap().unwrap();
    assert!(row.manual);
    assert_eq!(row.work_item_id, f.task_id);
    assert_eq!(f.audit_count(DRAFT_CREATED_PROPERTY), 1);

    // A person publishing it is still recorded.
    let mut ready = green("a");
    ready.is_draft = Some(false);
    assert_eq!(f.run(&ready, NOW).await, PublicationOutcome::Published);
    assert_eq!(f.audit_count(DRAFT_PUBLISHED_PROPERTY), 1);
}

#[tokio::test]
async fn another_active_producer_holds_publication_until_it_stops() {
    for status in [
        ExecutionStatus::Queued,
        ExecutionStatus::Ready,
        ExecutionStatus::WaitingDependency,
        ExecutionStatus::Claimed,
        ExecutionStatus::Running,
        ExecutionStatus::WaitingHuman,
    ] {
        let f = fixture();
        f.deliver("a");
        f.execution(ExecutionKind::CiRemediation, status);
        assert_eq!(
            f.run(&green("a"), NOW).await,
            waiting("Another run is still working on this pull request")
        );
        assert_eq!(f.github.calls(), 0);
    }
    for status in [
        ExecutionStatus::Completed,
        ExecutionStatus::Failed,
        ExecutionStatus::Abandoned,
        ExecutionStatus::Cancelled,
    ] {
        let f = fixture();
        f.deliver("a");
        f.execution(ExecutionKind::CiRemediation, status);
        assert_eq!(f.run(&green("a"), NOW).await, PublicationOutcome::Published);
    }
}

#[tokio::test]
async fn reviewers_and_the_delivering_run_do_not_hold_publication() {
    let f = fixture();
    let delivering = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Running);
    f.execution(ExecutionKind::PrReview, ExecutionStatus::Running);
    f.db.accept_draft_pr_delivery(URL, "a", Some(&delivering)).unwrap();
    assert_eq!(f.run(&green("a"), NOW).await, PublicationOutcome::Published);
}

#[tokio::test]
async fn a_claimed_attempt_is_not_duplicated_and_a_crashed_one_is_retried() {
    let f = fixture();
    f.deliver("a");
    // Another pass claimed the attempt and then never finished.
    f.db.claim_draft_publication(URL, "a", f.generation(), NOW, NOW + 300, true)
        .unwrap();
    assert!(matches!(
        f.run(&green("a"), NOW).await,
        PublicationOutcome::RetryLater(_)
    ));
    assert_eq!(f.github.calls(), 0);
    assert_eq!(f.run(&green("a"), NOW + 301).await, PublicationOutcome::Published);
    assert_eq!(f.github.calls(), 1);
}

#[tokio::test]
async fn state_survives_reopening_the_database() {
    let (dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, product.id.clone(), "owner");
    db.record_draft_pr_created(URL, &task.id, false).unwrap();
    db.accept_draft_pr_delivery(URL, "a", None).unwrap();
    let path = db.path().to_path_buf();
    drop(db);

    let db = boss_work_db_test_support::open_with_cached_schema(path).unwrap();
    let github = FakeGitHub::default();
    let publisher = DraftPrPublisher::new(&db, &github);
    assert_eq!(
        publisher.reconcile(&green("a"), 0, NOW).await.unwrap(),
        PublicationOutcome::Published
    );
    drop(dir);
}

#[tokio::test]
async fn a_publication_that_could_not_be_recorded_is_recovered_from_the_next_observation() {
    let f = fixture();
    f.deliver("a");
    f.db.connect()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_publish BEFORE UPDATE OF published_at ON pr_draft_publications
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
    assert!(f.publisher().reconcile(&green("a"), f.generation(), NOW).await.is_err());
    assert_eq!(f.audit_count(DRAFT_PUBLISHED_PROPERTY), 0);
    f.db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_publish")
        .unwrap();

    let mut ready = green("a");
    ready.is_draft = Some(false);
    assert_eq!(f.run(&ready, NOW).await, PublicationOutcome::Published);
    assert_eq!(f.run(&ready, LATER).await, PublicationOutcome::Published);
    assert_eq!(f.github.calls(), 1);
    assert_eq!(f.audit_count(DRAFT_PUBLISHED_PROPERTY), 1);
}

#[tokio::test]
async fn transient_failures_and_rate_limits_back_off_then_succeed() {
    for (error, delay) in [
        (GhRunnerError::transient("connection reset"), 60),
        (GhRunnerError::transient("API rate limit exceeded"), 900),
    ] {
        let f = fixture();
        f.deliver("a");
        f.github.fail(error);
        let first = f.run(&green("a"), NOW).await;
        assert!(matches!(first, PublicationOutcome::RetryLater(_)));
        assert_eq!(f.run(&green("a"), NOW + delay - 1).await, first);
        assert_eq!(f.github.calls(), 1);
        assert_eq!(f.run(&green("a"), NOW + delay).await, PublicationOutcome::Published);
    }
}

#[tokio::test]
async fn a_repeated_refusal_stops_until_a_new_head_is_delivered() {
    let f = fixture();
    f.deliver("a");
    for attempt in 0..3 {
        f.github
            .fail(GhRunnerError::transient("Resource not accessible by integration"));
        f.run(&green("a"), NOW + attempt * 10_000).await;
    }
    let outcome = f.run(&green("a"), LATER).await;
    assert!(matches!(&outcome, PublicationOutcome::Stopped(reason) if reason.contains("not accessible")));
    assert_eq!(f.github.calls(), 3);
    // Replaying the same delivery does not restart the attempts.
    f.deliver("a");
    assert_eq!(f.run(&green("a"), LATER).await, outcome);
    f.deliver("b");
    assert_eq!(f.run(&green("b"), LATER).await, PublicationOutcome::Published);
}

#[tokio::test]
async fn a_paused_call_does_not_use_up_an_attempt() {
    let f = fixture();
    f.deliver("a");
    f.github.fail(GhRunnerError::paused());
    assert!(matches!(
        f.run(&green("a"), NOW).await,
        PublicationOutcome::RetryLater(_)
    ));
    assert_eq!(f.db.draft_publication(URL).unwrap().unwrap().attempts, 0);
    assert_eq!(f.run(&green("a"), NOW).await, PublicationOutcome::Published);
}

#[tokio::test]
async fn refused_and_rate_limited_reads_back_off_before_reading_again() {
    for (path, error, expected) in [
        (
            "/branches/main",
            GhRunnerError::with_status(403, "Resource not accessible by integration"),
            "refused to say which checks are required",
        ),
        (
            "/rules/branches/",
            GhRunnerError::with_status(429, "API rate limit exceeded"),
            "rate limiting",
        ),
    ] {
        let f = fixture();
        f.deliver("a");
        f.github.fail_read(path, error);
        let first = f.run(&green("a"), NOW).await;
        assert!(
            matches!(&first, PublicationOutcome::RetryLater(reason) if reason.contains(expected)),
            "{first:?}"
        );
        let reads = f.github.reads();
        assert_eq!(f.run(&green("a"), NOW + 899).await, first);
        assert_eq!(f.github.reads(), reads);
        assert_eq!(f.github.calls(), 0);
        assert_eq!(f.run(&green("a"), NOW + 900).await, PublicationOutcome::Published);
    }
}

#[tokio::test]
async fn a_persistently_refused_read_stops() {
    let f = fixture();
    f.deliver("a");
    for attempt in 0..3 {
        f.github
            .fail_read("/branches/main", GhRunnerError::with_status(404, "Not Found"));
        f.run(&green("a"), NOW + attempt * 10_000).await;
    }
    let reads = f.github.reads();
    let outcome = f.run(&green("a"), LATER).await;
    assert!(matches!(&outcome, PublicationOutcome::Stopped(reason) if reason.contains("refused")));
    assert_eq!(f.github.reads(), reads);
    assert_eq!(f.github.calls(), 0);
}

#[tokio::test]
async fn a_delivery_declared_before_checks_finish_publishes_after_a_restart() {
    let mut f = fixture();
    f.delivered_run("a");
    // A later run with nothing to change does not undo the delivery.
    f.ran(ExecutionStatus::Completed, Some("no_changes_needed"));
    assert_eq!(f.pass(&probe("a", LeafVerdict::InFlight)).await, PassReport::default());
    assert_eq!(f.stranded(), None);
    assert_eq!(f.github.calls(), 0);

    let path = f.db.path().to_path_buf();
    f.db = Arc::new(boss_work_db_test_support::open_with_cached_schema(path).unwrap());
    assert_eq!(f.pass(&green("a")).await.published, [URL]);
    assert_eq!(f.github.calls(), 1);
    assert!(f.db.draft_publication_watches().unwrap().is_empty());
}

#[tokio::test]
async fn without_declarations_a_completed_run_is_the_delivery() {
    let f = fixture();
    let run = f.ran(ExecutionStatus::Completed, None);
    f.pushed(&run, "a");
    assert!(f.pass(&green("a")).await.published.is_empty());
    assert_eq!(f.pass_with(&green("a"), false, NOW).await.published, [URL]);
}

#[tokio::test]
async fn a_run_that_stopped_early_strands_the_draft_until_a_later_one_delivers() {
    let f = bound_task();
    f.db.record_draft_pr_intent(&f.task_id, false).unwrap();
    f.ran(ExecutionStatus::Failed, None);

    // The run never reported its PR; the pass adopts the draft it asked for.
    assert_eq!(f.pass(&green("a")).await.changed_items.len(), 1);
    assert!(
        f.stranded()
            .unwrap()
            .contains("is still a draft. The work stopped before it was declared delivered")
    );
    assert_eq!(f.db.draft_pr_intent(&f.task_id).unwrap(), None);
    assert_eq!(f.audit_count(DRAFT_CREATED_PROPERTY), 1);
    // Nothing has changed, so nothing is announced again.
    assert_eq!(f.pass(&green("a")).await, PassReport::default());

    let retry = f.ran(ExecutionStatus::Running, None);
    f.pass(&green("a")).await;
    assert_eq!(f.stranded(), None);
    assert_eq!(f.github.calls(), 0);
    f.pushed(&retry, "a");
    f.deliver_run(&retry);
    assert_eq!(f.pass(&green("a")).await.published, [URL]);
    assert_eq!(f.stranded(), None);
}

#[tokio::test]
async fn failed_checks_strand_a_draft_only_once_no_run_picks_them_up() {
    let f = fixture();
    f.delivered_run("a");
    let failed = probe("a", failed_check());
    // The pass that first sees a failure is the one that starts a fix.
    f.pass(&failed).await;
    assert_eq!(f.stranded(), None);
    f.pass(&failed).await;
    assert!(
        f.stranded()
            .unwrap()
            .contains("Required checks failed, and no run is working on a fix")
    );

    let fix = f.ran(ExecutionStatus::Running, None);
    f.pass(&failed).await;
    assert_eq!(f.stranded(), None);
    f.pushed(&fix, "b");
    f.deliver_run(&fix);
    assert_eq!(f.pass(&green("b")).await.published, [URL]);
}

#[tokio::test]
async fn a_refused_publication_says_so_on_the_item() {
    let f = fixture();
    f.delivered_run("a");
    for attempt in 0..3 {
        f.github
            .fail(GhRunnerError::transient("Resource not accessible by integration"));
        f.pass_with(&green("a"), true, NOW + attempt * 10_000).await;
    }
    assert!(f.stranded().unwrap().contains("Gave up publishing after 3 attempts"));
}

#[tokio::test]
async fn manual_drafts_are_adopted_but_never_published_or_reported() {
    let f = bound_task();
    f.db.record_draft_pr_intent(&f.task_id, true).unwrap();
    f.ran(ExecutionStatus::Completed, Some("delivered"));
    f.pass(&green("a")).await;
    assert!(f.db.draft_publication(URL).unwrap().unwrap().manual);
    assert_eq!(f.stranded(), None);
    // Nor does asking to merge it publish it.
    assert!(!f.db.accept_draft_pr_for_merge(URL, "a", NOW).unwrap());
    f.pass(&green("a")).await;
    assert_eq!(f.github.calls(), 0);
}

#[tokio::test]
async fn only_a_draft_the_engine_asked_for_is_adopted() {
    let f = bound_task();
    assert!(f.db.draft_publication_watches().unwrap().is_empty());
    assert!(!f.db.accept_draft_pr_for_merge(URL, "a", NOW).unwrap());

    // Asked for, but the PR turned out to be open for review.
    f.db.record_draft_pr_intent(&f.task_id, false).unwrap();
    let mut ready = green("a");
    ready.is_draft = Some(false);
    f.pass(&ready).await;
    assert_eq!(f.db.draft_publication(URL).unwrap(), None);
    assert!(f.db.draft_publication_watches().unwrap().is_empty());
}

#[tokio::test]
async fn stale_intent_does_not_adopt_a_draft_on_another_branch() {
    let f = bound_task();
    let failed_exec = f.ran(ExecutionStatus::Failed, None);
    f.db.record_draft_pr_intent_for_execution(&f.task_id, false, Some(&failed_exec), Some("boss/exec_expected"))
        .unwrap();

    // A Merge press after the requesting run failed must not adopt a draft.
    assert!(!f.db.accept_draft_pr_for_merge(URL, "a", NOW).unwrap());
    assert_eq!(f.db.draft_publication(URL).unwrap(), None);

    // A probe showing a draft on a different branch must not adopt it either,
    // and clears the stale intent.
    let mut human_draft = green("a");
    human_draft.head_ref_name = Some("alice/my-draft".to_owned());
    f.pass(&human_draft).await;
    assert_eq!(f.db.draft_publication(URL).unwrap(), None);
    assert_eq!(f.db.draft_pr_intent(&f.task_id).unwrap(), None);
}

#[tokio::test]
async fn completed_run_intent_does_not_adopt_draft_on_another_branch_on_merge_press() {
    let f = bound_task();
    let completed = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Completed);
    f.db.record_draft_pr_intent_for_execution(&f.task_id, false, Some(&completed), Some(&format!("boss/{completed}")))
        .unwrap();

    // Unknown branch on Merge press must not adopt a draft when the intent expects a branch.
    assert!(
        !f.db
            .accept_draft_pr_for_merge_with_policy(URL, "a", None, true, NOW)
            .unwrap()
    );
    assert_eq!(f.db.draft_publication(URL).unwrap(), None);

    // A draft on a foreign branch must not be adopted on Merge press either.
    assert!(
        !f.db
            .accept_draft_pr_for_merge_with_policy(URL, "a", Some("alice/my-draft"), true, NOW)
            .unwrap()
    );
    assert_eq!(f.db.draft_publication(URL).unwrap(), None);

    // A draft on the matching branch IS adopted on Merge press.
    assert!(
        f.db.accept_draft_pr_for_merge_with_policy(URL, "a", Some(&format!("boss/{completed}")), true, NOW)
            .unwrap()
    );
    assert!(f.db.draft_publication(URL).unwrap().is_some());
}

#[tokio::test]
async fn adoption_matches_expected_predecessor_and_prefix_variant_branches() {
    // 1. Expected branch matches.
    let f = bound_task();
    let exec = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Completed);
    let expected = format!("boss/{exec}");
    f.db.record_draft_pr_intent_for_execution(&f.task_id, false, Some(&exec), Some(&expected))
        .unwrap();
    let mut matching = green("a");
    matching.head_ref_name = Some(expected);
    f.pass(&matching).await;
    assert!(f.db.draft_publication(URL).unwrap().is_some());

    // 2. Predecessor branch matches even when the latest intent names a retry execution.
    let f = bound_task();
    let predecessor = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Failed);
    let retry = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Completed);
    f.db.record_draft_pr_intent_for_execution(&f.task_id, false, Some(&retry), Some(&format!("boss/{retry}")))
        .unwrap();
    let mut pred_probe = green("a");
    pred_probe.head_ref_name = Some(format!("boss/{predecessor}"));
    f.pass(&pred_probe).await;
    assert!(f.db.draft_publication(URL).unwrap().is_some());

    // 3. Prefix-variant branch matches (same execution id suffix, different prefix).
    let f = bound_task();
    let exec = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Completed);
    f.db.record_draft_pr_intent_for_execution(&f.task_id, false, Some(&exec), Some(&format!("boss/{exec}")))
        .unwrap();
    let mut prefix_variant = green("a");
    prefix_variant.head_ref_name = Some(format!("alice/{exec}"));
    f.pass(&prefix_variant).await;
    assert!(f.db.draft_publication(URL).unwrap().is_some());

    // 4. Probe with head_ref_name = None leaves the intent untouched without adopting.
    let f = bound_task();
    let exec = f.execution(ExecutionKind::ChoreImplementation, ExecutionStatus::Completed);
    f.db.record_draft_pr_intent_for_execution(&f.task_id, false, Some(&exec), Some(&format!("boss/{exec}")))
        .unwrap();
    let mut unknown = green("a");
    unknown.head_ref_name = None;
    f.pass(&unknown).await;
    assert_eq!(f.db.draft_publication(URL).unwrap(), None);
    assert_eq!(f.db.draft_pr_intent(&f.task_id).unwrap(), Some(false));
}

#[tokio::test]
async fn asking_to_merge_a_stranded_draft_publishes_it() {
    let f = fixture();
    f.ran(ExecutionStatus::Failed, None);
    f.pass(&green("a")).await;
    assert!(f.stranded().is_some());

    assert!(f.db.accept_draft_pr_for_merge(URL, "a", NOW).unwrap());
    assert_eq!(f.pass(&green("a")).await.published, [URL]);
    assert_eq!(f.stranded(), None);
    // Observations may still say "draft" for a while, but not for ever.
    assert!(f.db.draft_publication_holds_merge(URL, NOW).unwrap());
    assert!(!f.db.draft_publication_holds_merge(URL, i64::MAX).unwrap());
}

#[tokio::test]
async fn a_head_the_delivering_run_did_not_publish_stays_a_draft() {
    let f = fixture();
    f.delivered_run("a");
    // "a" is delivered but its checks are still running when "b" arrives.
    f.pass(&probe("a", LeafVerdict::InFlight)).await;
    f.pass(&green("b")).await;
    assert_eq!(f.stranded(), None);
    f.pass(&green("b")).await;
    assert!(f.stranded().unwrap().contains("was not delivered by a run"));
    assert_eq!(f.github.calls(), 0);
    let row = f.db.draft_publication(URL).unwrap().unwrap();
    assert_eq!(row.delivered_head.as_deref(), Some("a"));

    // Asking to merge accepts "b", and later passes keep that acceptance.
    assert!(f.db.accept_draft_pr_for_merge(URL, "b", NOW).unwrap());
    assert_eq!(f.pass(&green("b")).await.published, [URL]);
}

#[tokio::test]
async fn a_head_that_moved_before_the_first_pass_is_never_adopted() {
    let f = fixture();
    f.delivered_run("a");
    assert!(f.pass(&green("b")).await.published.is_empty());
    assert_eq!(f.db.draft_publication(URL).unwrap().unwrap().delivered_head, None);
    assert_eq!(f.github.calls(), 0);
}

#[tokio::test]
async fn a_queued_revision_holds_publication() {
    let f = fixture();
    f.delivered_run("a");
    let revision = f.execution(ExecutionKind::RevisionImplementation, ExecutionStatus::Queued);
    assert!(f.pass(&green("a")).await.published.is_empty());
    assert_eq!(f.stranded(), None);
    assert_eq!(f.github.calls(), 0);
    f.db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET status = 'cancelled' WHERE id = ?1",
            [&revision],
        )
        .unwrap();
    assert_eq!(f.pass(&green("a")).await.published, [URL]);
}

#[tokio::test]
async fn a_newer_run_that_did_not_deliver_withdraws_the_earlier_delivery() {
    for status in [ExecutionStatus::Failed, ExecutionStatus::Cancelled] {
        let f = fixture();
        f.delivered_run("a");
        f.pass(&probe("a", LeafVerdict::InFlight)).await;
        f.ran(status, None);
        assert!(f.pass(&green("a")).await.published.is_empty());
        assert!(
            f.stranded()
                .unwrap()
                .contains("stopped before it was declared delivered")
        );
        assert_eq!(f.github.calls(), 0);
        // A person's acceptance does not depend on the run.
        assert!(f.db.accept_draft_pr_for_merge(URL, "a", NOW).unwrap());
        assert_eq!(f.pass(&green("a")).await.published, [URL]);
    }
}

#[tokio::test(start_paused = true)]
async fn failing_reads_back_off_and_a_refusal_is_reported() {
    for read in ["target", "repos/test/repo/branches/", "/rules/"] {
        let f = fixture();
        f.delivered_run("a");
        let fail = |error: Option<&'static str>| *f.github.broken_read.lock().unwrap() = Some((read, error));

        fail(Some("API rate limit exceeded"));
        let limited = f.run_delivered(NOW).await;
        assert!(matches!(&limited, PublicationOutcome::RetryLater(reason) if reason.contains("rate limiting")));
        // Backing off: nothing is asked again yet.
        fail(None);
        assert_eq!(f.run_delivered(NOW + 1).await, limited);
        // A read that hangs is bounded and recorded.
        assert!(matches!(
            f.run_delivered(LATER).await,
            PublicationOutcome::RetryLater(reason) if reason.contains("timed out")
        ));

        fail(Some("Resource not accessible by integration"));
        for attempt in 1..3 {
            f.pass_with(&green("a"), true, LATER + attempt * 10_000).await;
        }
        assert!(f.stranded().unwrap().contains("Gave up publishing"), "{read}");
        assert_eq!(f.github.calls(), 0);
    }
}

#[tokio::test]
async fn unprovable_required_checks_are_reported_on_the_second_sighting() {
    let f = fixture();
    f.delivered_run("a");
    f.github.base.responses.lock().unwrap().1 = json!([{"type": "workflows"}]);
    f.pass(&green("a")).await;
    assert_eq!(f.stranded(), None);
    f.pass(&green("a")).await;
    assert!(f.stranded().unwrap().contains("every required check passed"));
    assert_eq!(f.github.calls(), 0);
}

/// The draft lifecycle rows recorded for the item, as (property, basis).
fn draft_ledger(f: &Fixture) -> Vec<(String, String)> {
    let conn = f.db.connect().unwrap();
    let mut statement = conn
        .prepare(
            "SELECT property, basis FROM task_status_audit
             WHERE work_item_id = ?1 AND property LIKE 'pr_draft_%' ORDER BY id",
        )
        .unwrap();
    statement
        .query_map([&f.task_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn row(property: &str, basis: &str) -> (String, String) {
    (property.to_owned(), basis.to_owned())
}

fn observe(f: &Fixture, is_draft: bool, now: i64) {
    f.db.observe_pr_draft_states(&[(URL, is_draft)], now).unwrap();
}

#[test]
fn a_pr_created_ready_records_no_draft_history() {
    let f = bound_task();
    observe(&f, false, NOW);
    observe(&f, false, LATER);
    assert_eq!(draft_ledger(&f), []);
}

#[test]
fn a_person_publishing_and_returning_to_draft_is_recorded_each_time() {
    let f = bound_task();
    observe(&f, true, NOW);
    assert_eq!(draft_ledger(&f), [], "the first sighting is only a baseline");
    for is_draft in [false, false, true, true, false] {
        observe(&f, is_draft, LATER);
    }
    assert_eq!(
        draft_ledger(&f),
        [
            row(DRAFT_PUBLISHED_PROPERTY, OBSERVED_BASIS),
            row(DRAFT_RETURNED_PROPERTY, OBSERVED_BASIS),
            row(DRAFT_PUBLISHED_PROPERTY, OBSERVED_BASIS),
        ]
    );
}

#[tokio::test]
async fn a_stale_draft_reading_after_publication_is_not_a_return_to_draft() {
    let f = fixture();
    f.deliver("a");
    f.run(&green("a"), NOW).await;
    // The record is stamped with the database clock.
    let since_epoch = std::time::UNIX_EPOCH.elapsed().unwrap();
    let published = i64::try_from(since_epoch.as_secs()).unwrap();
    observe(&f, true, published);
    let ledger = [
        row(DRAFT_CREATED_PROPERTY, "draft_pr_created"),
        row(DRAFT_PUBLISHED_PROPERTY, MARKED_READY_BASIS),
    ];
    assert_eq!(draft_ledger(&f), ledger);
    // Still a draft long afterwards: someone put it back.
    observe(&f, true, published + 100_000);
    assert_eq!(draft_ledger(&f)[2], row(DRAFT_RETURNED_PROPERTY, OBSERVED_BASIS));
}

#[tokio::test]
async fn a_publication_whose_answer_was_lost_is_not_attributed_to_a_person() {
    let f = fixture();
    f.deliver("a");
    f.github.fail(GhRunnerError::transient("connection reset"));
    f.run(&green("a"), NOW).await;
    let mut ready = green("a");
    ready.is_draft = Some(false);
    f.run(&ready, NOW + 60).await;
    assert_eq!(draft_ledger(&f)[1], row(DRAFT_PUBLISHED_PROPERTY, MARKED_READY_BASIS));
}

#[tokio::test]
async fn a_person_publishing_an_owned_draft_is_recorded_as_observed() {
    let f = fixture();
    f.deliver("a");
    let mut ready = green("a");
    ready.is_draft = Some(false);
    f.run(&ready, NOW).await;
    assert_eq!(f.github.calls(), 0, "no mark-ready mutation should be attempted");
    assert_eq!(draft_ledger(&f)[1], row(DRAFT_PUBLISHED_PROPERTY, OBSERVED_BASIS));
}

#[tokio::test]
async fn transient_failure_then_later_draft_observation_credits_person_publication() {
    let f = fixture();
    f.deliver("a");
    f.github.fail(GhRunnerError::transient("connection reset"));
    f.run(&green("a"), NOW).await;
    // Still a draft after the lag window: clear the unanswered mark-ready note.
    observe(&f, true, LATER);
    let mut ready = green("a");
    ready.is_draft = Some(false);
    f.run(&ready, LATER + 60).await;
    assert_eq!(draft_ledger(&f)[1], row(DRAFT_PUBLISHED_PROPERTY, OBSERVED_BASIS));
}

#[tokio::test]
async fn non_transient_failure_clears_mark_ready_and_credits_person_publication() {
    let f = fixture();
    f.deliver("a");
    f.github.fail(GhRunnerError::paused());
    f.run(&green("a"), NOW).await;
    let mut ready = green("a");
    ready.is_draft = Some(false);
    f.run(&ready, NOW + 60).await;
    assert_eq!(draft_ledger(&f)[1], row(DRAFT_PUBLISHED_PROPERTY, OBSERVED_BASIS));
}

#[test]
fn observing_owned_unpublished_draft_as_ready_records_publication() {
    let f = fixture();
    observe(&f, false, NOW);
    assert_eq!(draft_ledger(&f)[1], row(DRAFT_PUBLISHED_PROPERTY, OBSERVED_BASIS));
    assert!(f.db.draft_publication(URL).unwrap().unwrap().published_at.is_some());
}

#[test]
fn late_adoption_uses_first_pr_binding_time_and_skips_ready_prs() {
    let (_dir, db) = open_db();
    let product = create_test_product(&db);
    let task = create_test_chore_manual(&db, product.id.clone(), "owner");
    let conn = db.connect().unwrap();
    conn.execute(
        "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis)
         VALUES (?1, 'pr_url', ?2, 'engine', '123456', 'test')",
        rusqlite::params![task.id, URL],
    )
    .unwrap();
    drop(conn);

    assert!(db.record_draft_pr_adopted(URL, &task.id, false).unwrap());
    let changed_at: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT changed_at FROM task_status_audit WHERE work_item_id = ?1 AND property = ?2",
            rusqlite::params![task.id, DRAFT_CREATED_PROPERTY],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(changed_at, "123456");

    // A leftover intent for a PR already observed as ready must not be adopted.
    let task2 = create_test_chore_manual(&db, product.id, "t2");
    let url2 = "https://github.com/test/repo/pull/8";
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", [task2.id.as_str(), url2])
        .unwrap();
    db.record_draft_pr_intent(&task2.id, false).unwrap();
    db.observe_pr_draft_states(&[(url2, false)], NOW).unwrap();
    assert!(!db.accept_draft_pr_for_merge(url2, "a", NOW).unwrap());
    assert!(db.draft_publication(url2).unwrap().is_none());
}
