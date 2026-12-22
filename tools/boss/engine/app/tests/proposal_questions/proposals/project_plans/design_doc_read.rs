//! A plan review reads the whole design document, and cannot approve without.

use super::*;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use boss_engine_pr_diff::{
    CanonicalPrId, PrDiffApiError, PrDiffApiErrorKind, PrDiffService, PrDiffSource, PrFileSource,
};
use boss_engine_runtime::merge_when_ready::DirectMergeExecutor;
use boss_github::pr_files::{PrComparisonRevision, PrFileInventoryEntry};
use boss_protocol::{
    GatekeeperOutcome, GatekeeperPrFilePage, GatekeeperRefusal, GatekeeperResolution, OperatorAnswerType,
    OperatorQuestion, ProjectPlanReviewStatus, ProjectPlanReviewVerdict,
};
use boss_work_db::gatekeeper_guard::GatekeeperBinding;

pub(super) const PR_URL: &str = "https://github.com/spinyfin/mono/pull/5058";
pub(super) const DOC: &str = "tools/boss/docs/designs/release-mirror.md";
const BG_PID: libc::pid_t = 99_981;

/// A design pull request on a fake GitHub.
pub(super) struct DesignPr {
    head_sha: StdMutex<String>,
    files: StdMutex<Vec<(String, String)>>,
    unreachable: AtomicBool,
}

impl DesignPr {
    pub(super) fn new(files: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            head_sha: StdMutex::new("head1".into()),
            files: StdMutex::new(
                files
                    .iter()
                    .map(|(path, text)| (path.to_string(), text.to_string()))
                    .collect(),
            ),
            unreachable: AtomicBool::new(false),
        })
    }

    pub(super) fn push(&self, head_sha: &str) {
        *self.head_sha.lock().unwrap() = head_sha.to_owned();
    }

    fn check_reachable(&self) -> Result<(), PrDiffApiError> {
        if self.unreachable.load(Ordering::SeqCst) {
            return Err(PrDiffApiError::new(
                PrDiffApiErrorKind::NotFound,
                "GitHub has no such pull request",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl PrDiffSource for DesignPr {
    async fn fetch_metadata(&self, _pr: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffApiError> {
        self.check_reachable()?;
        Ok(PrComparisonRevision {
            base_sha: "base1".into(),
            head_sha: self.head_sha.lock().unwrap().clone(),
            changed_files: self.files.lock().unwrap().len() as u64,
        })
    }

    async fn fetch_files(
        &self,
        _pr: &CanonicalPrId,
        revision: &PrComparisonRevision,
    ) -> Result<Vec<PrFileInventoryEntry>, PrDiffApiError> {
        let entry = |(path, _): &(String, String)| {
            PrFileInventoryEntry::builder()
                .filename(path.as_str())
                .contents_ref(revision.head_sha.as_str())
                .status("added")
                .additions(1)
                .deletions(0)
                .patch("@@ -0,0 +1 @@\n+a")
                .build()
        };
        Ok(self.files.lock().unwrap().iter().map(entry).collect())
    }
}

#[async_trait]
impl PrFileSource for DesignPr {
    async fn fetch_file(
        &self,
        _pr: &CanonicalPrId,
        path: &str,
        _head_sha: &str,
    ) -> Result<Option<Vec<u8>>, PrDiffApiError> {
        self.check_reachable()?;
        let files = self.files.lock().unwrap();
        Ok(files
            .iter()
            .find(|(name, _)| name == path)
            .map(|(_, text)| text.clone().into_bytes()))
    }
}

/// A running design worker whose task is bound to `pr`.
fn fixture_with_pr(pr: &Arc<DesignPr>) -> WorkerFixture {
    fixture_with_pr_and_merge_executor(pr, None)
}

pub(super) fn fixture_with_pr_and_merge_executor(
    pr: &Arc<DesignPr>,
    direct_merge_executor: Option<Arc<dyn DirectMergeExecutor>>,
) -> WorkerFixture {
    fixture_with_pr_merge_executor_and_probe(pr, direct_merge_executor, None, None)
}

pub(super) fn fixture_with_pr_merge_executor_and_probe(
    pr: &Arc<DesignPr>,
    direct_merge_executor: Option<Arc<dyn DirectMergeExecutor>>,
    merge_probe: Option<Arc<dyn boss_engine_runtime::merge_poller::MergeProbe>>,
    trunk_client: Option<boss_trunk_client::TrunkClient>,
) -> WorkerFixture {
    let fx = WorkerFixture::with_state(test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .cube_client(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube))
            .execution_runner(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner))
            .pr_state_checker(Arc::new(boss_work_db::FakePrStateChecker::always(
                boss_work_db::PrOpenState::Open,
            )))
            .pr_diff(Arc::new(PrDiffService::with_source(pr.clone())))
            .pr_file_source(pr.clone())
            .maybe_direct_merge_executor(direct_merge_executor)
            .maybe_merge_probe(merge_probe)
            .maybe_trunk_client(trunk_client)
            .build(),
    ));
    fx.server_state
        .feature_flags
        .set("worker_terminal_protocol", false)
        .unwrap();
    let fx = into_design(fx.running());
    bind_pr(&fx, Some(PR_URL));
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1",
            rusqlite::params![fx.work_item_id, pr.head_sha.lock().unwrap().as_str()],
        )
        .unwrap();
    fx
}

/// A design worker that published a one-page document, for tests that are
/// about what happens after an approval.
pub(super) fn published_design_fixture() -> WorkerFixture {
    fixture_with_pr(&DesignPr::new(&[(DOC, "# Design\n")]))
}

fn bind_pr(fx: &WorkerFixture, pr_url: Option<&str>) {
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
            rusqlite::params![fx.work_item_id, pr_url],
        )
        .unwrap();
}

async fn read_page(fx: &WorkerFixture, bg_pid: libc::pid_t, event_id: &str, path: &str, page: u32) -> FrontendEvent {
    call_plan_verb(
        &fx.server_state,
        Some(bg_pid),
        FrontendRequest::GetGatekeeperPrFile {
            event_id: event_id.into(),
            page: Some(page),
            path: Some(path.into()),
        },
    )
    .await
}

fn served(reply: FrontendEvent) -> GatekeeperPrFilePage {
    match reply {
        FrontendEvent::GatekeeperPrFilePage { page } => page,
        other => panic!("expected a page, got {other:?}"),
    }
}

/// Read every page of the design document, returning its text.
pub(super) async fn read_whole_design_doc(fx: &WorkerFixture, bg_pid: libc::pid_t, event_id: &str) -> String {
    let first = served(read_page(fx, bg_pid, event_id, DOC, 1).await);
    let mut text = first.content;
    for page in 2..=first.total_pages {
        text.push_str(&served(read_page(fx, bg_pid, event_id, DOC, page).await).content);
    }
    text
}

/// Submit a plan and start its review, returning the event id.
async fn start_review(fx: &WorkerFixture) -> String {
    fx.server_state
        .feature_flags
        .set("background_coordinator", true)
        .unwrap();
    submitted(submit(fx, ProposalKind::ProjectPlan, project_plan_payload()).await);
    let event = fx
        .server_state
        .work_db
        .get_active_gatekeeper_event_for_item(&fx.work_item_id)
        .unwrap()
        .unwrap();
    fx.server_state.set_bg_coordinator_pid(Some(BG_PID));
    start_turn(fx, &event.id, "bg-tok");
    event.id
}

fn start_turn(fx: &WorkerFixture, event_id: &str, spawn_token: &str) {
    fx.server_state
        .work_db
        .mark_gatekeeper_event_evaluating(event_id, Some(spawn_token))
        .unwrap();
    fx.server_state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: event_id.into(),
        spawn_token: spawn_token.into(),
    }));
}

async fn resolve(fx: &WorkerFixture, event_id: &str, verdict: ProjectPlanReviewVerdict) -> FrontendEvent {
    let resolution = match verdict {
        ProjectPlanReviewVerdict::Approve => GatekeeperResolution::ProjectPlanReview {
            verdict,
            findings: vec![],
            question: None,
        },
        ProjectPlanReviewVerdict::MergeSignoff => GatekeeperResolution::ProjectPlanMergeSignoff {
            size_signoff: true,
            size_note: None,
            scope_decisions: vec!["Decision S1: Keep v1 local.".into()],
        },
        ProjectPlanReviewVerdict::RequestChanges => GatekeeperResolution::ProjectPlanReview {
            verdict,
            findings: vec!["Publish the design doc's PR and resubmit.".into()],
            question: None,
        },
        ProjectPlanReviewVerdict::Escalate => GatekeeperResolution::ProjectPlanReview {
            verdict,
            findings: vec!["The design doc could not be read.".into()],
            question: Some(Box::new(OperatorQuestion {
                text: "Approve the plan without a full read of its design?".into(),
                answer_type: OperatorAnswerType::YesNo,
                explanation: "Context:\nThe design could not be read.\nYes:\nApprove the plan as it is.\nNo:\nReturn it to the design worker.\nRecommendation:\nI recommend No because nobody checked it.".into(),
            })),
        },
    };
    call_plan_verb(
        &fx.server_state,
        Some(BG_PID),
        FrontendRequest::ResolveGatekeeperEvent {
            event_id: event_id.into(),
            outcome: GatekeeperOutcome {
                situation: "Submitted plan.".into(),
                decision: "Verdict.".into(),
                reason: "Compared with the design doc.".into(),
                actions: vec!["Recorded the verdict.".into()],
            },
            resolution,
        },
    )
    .await
}

fn review_status(fx: &WorkerFixture) -> ProjectPlanReviewStatus {
    fx.server_state
        .work_db
        .project_plan_for_design_task(&fx.work_item_id)
        .unwrap()
        .unwrap()
        .review
        .status
}

/// Approving must be refused, for a reason mentioning `expected`, and leave
/// the review open.
async fn assert_approval_refused(fx: &WorkerFixture, event_id: &str, expected: &str) {
    match resolve(fx, event_id, ProjectPlanReviewVerdict::Approve).await {
        FrontendEvent::GatekeeperRejected { reason, message, .. } => {
            assert_eq!(reason, GatekeeperRefusal::InvalidResolution);
            assert!(message.contains("cannot be approved"), "{message}");
            assert!(message.contains(expected), "expected `{expected}` in: {message}");
            assert!(message.contains("request-changes"), "{message}");
        }
        other => panic!("expected the approval to be refused, got {other:?}"),
    }
    assert_eq!(review_status(fx), ProjectPlanReviewStatus::Pending);
}

async fn assert_approved(fx: &WorkerFixture, event_id: &str) {
    let reply = resolve(fx, event_id, ProjectPlanReviewVerdict::Approve).await;
    assert!(matches!(reply, FrontendEvent::GatekeeperEvent { .. }), "{reply:?}");
    assert_eq!(review_status(fx), ProjectPlanReviewStatus::Approved);
}

/// Markdown of more than 100 KB in which every line is different.
fn long_design_doc() -> String {
    let mut text = String::from("# Release mirror\n\n");
    let mut line = 0;
    while text.len() <= 110_000 {
        line += 1;
        text.push_str(&format!("{line}. Upload \"artifact-{line}\" → verify its digest.\n"));
    }
    text.push_str("## Proposed implementation task breakdown\n");
    text
}

#[tokio::test]
async fn plan_review_reads_a_design_doc_over_100_kb_completely_then_approves() {
    let doc = long_design_doc();
    assert!(doc.len() > 100_000);
    let fx = fixture_with_pr(&DesignPr::new(&[(DOC, &doc)]));
    let event_id = start_review(&fx).await;

    assert_approval_refused(&fx, &event_id, "no page read").await;
    let first = served(read_page(&fx, BG_PID, &event_id, DOC, 1).await);
    assert!(first.total_pages > 1);
    assert_eq!(first.total_bytes, doc.len() as u64);
    assert_approval_refused(&fx, &event_id, "unread pages 2, 3").await;
    for page in 2..first.total_pages {
        served(read_page(&fx, BG_PID, &event_id, DOC, page).await);
    }
    assert_approval_refused(&fx, &event_id, &format!("unread pages {0} of {0}", first.total_pages)).await;

    assert!(read_whole_design_doc(&fx, BG_PID, &event_id).await == doc);
    assert_approved(&fx, &event_id).await;
}

#[tokio::test]
async fn a_changed_head_or_a_new_turn_has_to_read_the_doc_again() {
    let pr = DesignPr::new(&[(DOC, "# Design\n")]);
    let fx = fixture_with_pr(&pr);
    let event_id = start_review(&fx).await;
    read_whole_design_doc(&fx, BG_PID, &event_id).await;

    pr.push("head2");
    assert_approval_refused(&fx, &event_id, "head head2").await;
    read_whole_design_doc(&fx, BG_PID, &event_id).await;

    fx.server_state
        .work_db
        .requeue_evaluating_gatekeeper_event(&event_id, "session_restarted")
        .unwrap();
    start_turn(&fx, &event_id, "bg-tok-2");
    assert_approval_refused(&fx, &event_id, "no page read").await;
    read_whole_design_doc(&fx, BG_PID, &event_id).await;
    assert_approved(&fx, &event_id).await;
}

#[tokio::test]
async fn an_unreadable_design_doc_blocks_approval_but_not_the_other_verdicts() {
    for verdict in [
        ProjectPlanReviewVerdict::RequestChanges,
        ProjectPlanReviewVerdict::Escalate,
    ] {
        let pr = DesignPr::new(&[(DOC, "# Design\n")]);
        let fx = fixture_with_pr(&pr);
        let event_id = start_review(&fx).await;

        bind_pr(&fx, None);
        let reply = read_page(&fx, BG_PID, &event_id, DOC, 1).await;
        assert!(
            matches!(&reply, FrontendEvent::WorkError { message } if message.contains("no pull request")),
            "{reply:?}"
        );
        assert_approval_refused(&fx, &event_id, "has no pull request").await;

        bind_pr(&fx, Some(PR_URL));
        read_whole_design_doc(&fx, BG_PID, &event_id).await;
        pr.unreachable.store(true, Ordering::SeqCst);
        let reply = read_page(&fx, BG_PID, &event_id, DOC, 1).await;
        assert!(matches!(reply, FrontendEvent::WorkError { .. }), "{reply:?}");
        assert_approval_refused(&fx, &event_id, "could not be checked").await;

        let reply = resolve(&fx, &event_id, verdict).await;
        assert!(matches!(reply, FrontendEvent::GatekeeperEvent { .. }), "{reply:?}");
        assert_ne!(review_status(&fx), ProjectPlanReviewStatus::Approved);
    }
}

#[tokio::test]
async fn the_doc_to_read_is_the_projects_own_or_else_every_markdown_file() {
    let other = "docs/notes.md";
    let fx = fixture_with_pr(&DesignPr::new(&[
        (DOC, "# Design\n"),
        (other, "# Notes\n"),
        ("src/lib.rs", "fn main() {}\n"),
    ]));
    let event_id = start_review(&fx).await;
    read_whole_design_doc(&fx, BG_PID, &event_id).await;
    assert_approval_refused(&fx, &event_id, "`docs/notes.md` (no page read)").await;
    fx.server_state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE projects SET design_doc_path = ?1", [DOC])
        .unwrap();
    assert_approved(&fx, &event_id).await;

    let fx = fixture_with_pr(&DesignPr::new(&[("src/lib.rs", "fn main() {}\n")]));
    let event_id = start_review(&fx).await;
    served(read_page(&fx, BG_PID, &event_id, "src/lib.rs", 1).await);
    assert_approval_refused(&fx, &event_id, "no design document was found").await;
}

#[tokio::test]
async fn kill_switch_off_restores_approval_without_a_recorded_read() {
    let fx = fixture_with_pr(&DesignPr::new(&[(DOC, "# Design\n")]));
    let event_id = start_review(&fx).await;
    assert_approval_refused(&fx, &event_id, "no page read").await;
    fx.server_state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_PR_FILE_READ_FLAG, false)
        .unwrap();
    assert_approved(&fx, &event_id).await;
}

#[tokio::test]
async fn merge_signoff_verdict_requires_reading_the_design_doc_completely() {
    let fx = fixture_with_pr(&DesignPr::new(&[(DOC, "# Design\n")]));
    let event_id = start_review(&fx).await;
    match resolve(&fx, &event_id, ProjectPlanReviewVerdict::MergeSignoff).await {
        FrontendEvent::GatekeeperRejected { reason, message, .. } => {
            assert_eq!(reason, GatekeeperRefusal::InvalidResolution);
            assert!(message.contains("no page read"), "{message}");
        }
        other => panic!("expected merge-signoff without doc read to be refused, got {other:?}"),
    }
    assert_eq!(review_status(&fx), ProjectPlanReviewStatus::Pending);

    read_whole_design_doc(&fx, BG_PID, &event_id).await;
    let reply = resolve(&fx, &event_id, ProjectPlanReviewVerdict::MergeSignoff).await;
    assert!(matches!(reply, FrontendEvent::GatekeeperEvent { .. }), "{reply:?}");
    assert_eq!(review_status(&fx), ProjectPlanReviewStatus::AwaitingMergeApproval);
}
