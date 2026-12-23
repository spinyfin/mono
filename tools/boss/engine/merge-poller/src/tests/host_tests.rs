//! The sweep's contract with the engine host ([`SweepHost`]): which service each
//! PR observation is routed to, with what inputs, in what order, and how the
//! host's answer is counted.
//!
//! The host is a recording double here, so these tests pin the seam itself. The
//! engine's own suite (`merge_poller_integration_tests`) drives the real
//! conflict watch, design detector and Populator through the same sweeps.

use boss_work_db::WorkDbTestCreators;
use std::sync::Mutex as StdMutex;

use boss_observation_contracts::DesignDetection;
use boss_protocol::TaskKind;

use super::*;
use boss_work_db_fixtures::WorkDbFixtures;

#[derive(Debug, Clone, PartialEq, Eq)]
enum HostCall {
    ConflictDetected {
        ladder_enabled: bool,
        has_cube_client: bool,
    },
    ConflictResolved {
        raw_mergeable: String,
        raw_merge_state_status: String,
    },
    RetireMootConflicts,
    TaskDocMerged {
        task_id: String,
        base_ref_name: Option<String>,
    },
    DesignMerged {
        task_id: String,
        project_id: String,
    },
    Populate(PopulationRequest),
}

/// Records every call and answers the conflict questions with fixed values.
#[derive(Default, bon::Builder)]
#[builder(on(String, into))]
struct RecordingHost {
    calls: StdMutex<Vec<HostCall>>,
    conflict_flagged: bool,
    conflict_retired: bool,
    moot_closed: usize,
    resumes: StdMutex<Vec<String>>,
    waiting_probes: StdMutex<Vec<PrLifecycleState>>,
}

impl RecordingHost {
    fn record(&self, call: HostCall) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<HostCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ConflictHandling for RecordingHost {
    async fn on_conflict_detected(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        response: ConflictResponse<'_>,
        _: &dyn PrStateChecker,
        _: &PendingMergeCheck,
        _: &PrLifecycleProbe,
    ) -> bool {
        self.record(HostCall::ConflictDetected {
            ladder_enabled: response.ladder_enabled,
            has_cube_client: response.cube_client.is_some(),
        });
        self.conflict_flagged
    }

    async fn on_conflict_resolved(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: Option<&dyn CubeClient>,
        _: &PendingMergeCheck,
        cleared: ConflictCleared<'_>,
    ) -> bool {
        self.record(HostCall::ConflictResolved {
            raw_mergeable: cleared.raw_mergeable.to_owned(),
            raw_merge_state_status: cleared.raw_merge_state_status.to_owned(),
        });
        self.conflict_retired
    }

    async fn resume_waiting_merge(
        &self,
        _: &WorkDb,
        _: &dyn ExecutionPublisher,
        _: &PendingMergeCheck,
        probe: &PrLifecycleProbe,
    ) -> bool {
        self.waiting_probes.lock().unwrap().push(probe.state.clone());
        false
    }

    async fn resume_merge_after_conflict(&self, _: &WorkDb, _: &dyn ExecutionPublisher, candidate: &PendingMergeCheck) {
        self.resumes.lock().unwrap().push(candidate.pr_url.clone());
    }

    fn retire_moot_conflict_revisions(&self, _: &WorkDb, _: &PendingMergeCheck, _: &[String]) -> usize {
        self.record(HostCall::RetireMootConflicts);
        self.moot_closed
    }
}

#[async_trait]
impl DesignDetection for RecordingHost {
    async fn on_task_doc_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str) {}

    async fn on_task_doc_pr_merged(&self, _: &WorkDb, task_id: &str, _: &str, _: &str, base_ref_name: Option<&str>) {
        self.record(HostCall::TaskDocMerged {
            task_id: task_id.to_owned(),
            base_ref_name: base_ref_name.map(str::to_owned),
        });
    }

    async fn on_design_pr_detected(&self, _: &WorkDb, _: &str, _: &str, _: &str, _: &str) {}

    async fn on_design_pr_merged(
        &self,
        _: &WorkDb,
        task_id: &str,
        _: &str,
        project_id: &str,
        _: &str,
        _: Option<&str>,
    ) {
        self.record(HostCall::DesignMerged {
            task_id: task_id.to_owned(),
            project_id: project_id.to_owned(),
        });
    }
}

impl PopulationRequests for RecordingHost {
    fn enqueue_from_merge(&self, _: &WorkDb, request: PopulationRequest) {
        self.record(HostCall::Populate(request));
    }
}

struct NoPasses;

#[async_trait]
impl SweepPasses for NoPasses {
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

impl crate::host::SweepHost for RecordingHost {}

impl LoopPasses for RecordingHost {
    fn start_passes(&self) -> Box<dyn SweepPasses> {
        Box::new(NoPasses)
    }
}

/// A project whose auto-created design task is `in_review` on `pr`.
fn design_task_in_review(db: &WorkDb, pr: &str) -> (String, String, String) {
    let product = create_test_product_with_repo(db, "Product-design", Some("git@github.com:foo/bar.git"));
    let project = db
        .fixture_project(CreateProjectInput {
            product_id: product.id.clone(),
            name: "Project-design".into(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design = db
        .list_tasks(&product.id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == TaskKind::Design)
        .expect("a project is created with its design task");
    db.update_work_item(
        &design.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr.into()),
            ..WorkItemPatch::default()
        },
    )
    .unwrap();
    (product.id, project.id, design.id)
}

#[tokio::test]
async fn merged_design_pr_updates_the_doc_pointer_then_requests_population() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7001";
    let (product_id, project_id, design_id) = design_task_in_review(&db, pr);
    let probe = StubProbe::new();
    probe.set_with_base_head(pr, PrLifecycleState::Merged, "base-1", "head-1");
    let publisher = Arc::new(RecordingPublisher::default());
    let host = RecordingHost::default();

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;

    assert_eq!(outcome.merged, 1);
    assert_eq!(
        host.calls(),
        vec![
            HostCall::TaskDocMerged {
                task_id: design_id.clone(),
                base_ref_name: Some("main".into()),
            },
            HostCall::DesignMerged {
                task_id: design_id.clone(),
                project_id: project_id.clone(),
            },
            HostCall::Populate(PopulationRequest {
                project_id,
                product_id,
                design_task_id: design_id,
                pr_url: pr.into(),
            }),
        ],
        "the doc pointer must be written before the Populator reads it, and only a design task triggers population",
    );
}

#[tokio::test]
async fn merged_chore_pr_only_maintains_the_task_doc_pointer() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7002";
    let (_product, chore) = make_chore_in_review(&db, "C-merged-host", pr);
    let probe = StubProbe::new();
    probe.set_with_base_head(pr, PrLifecycleState::Merged, "base-1", "head-1");
    let publisher = Arc::new(RecordingPublisher::default());
    let host = RecordingHost::default();

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;

    assert_eq!(outcome.merged, 1);
    assert_eq!(
        host.calls(),
        vec![HostCall::TaskDocMerged {
            task_id: chore,
            base_ref_name: Some("main".into()),
        }],
    );
}

#[tokio::test]
async fn a_pass_without_a_host_still_promotes_the_merge_and_calls_nothing() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7003";
    let (_product, chore) = make_chore_in_review(&db, "C-merged-no-host", pr);
    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Merged);
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    assert_eq!(outcome.merged, 1);
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, crate::work::TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn a_conflicting_pr_is_handed_to_the_host_and_its_answer_is_counted() {
    for flagged in [true, false] {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let pr = "https://github.com/foo/bar/pull/7004";
        make_chore_in_review(&db, "C-conflicting-host", pr);
        let probe = StubProbe::new();
        probe.set_with_base_head(
            pr,
            PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            "base-1",
            "head-1",
        );
        let publisher = Arc::new(RecordingPublisher::default());
        let host = RecordingHost {
            conflict_flagged: flagged,
            ..RecordingHost::default()
        };

        let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;

        assert_eq!(outcome.conflict_flagged, usize::from(flagged));
        assert_eq!(
            host.calls(),
            vec![HostCall::ConflictDetected {
                ladder_enabled: false,
                has_cube_client: false,
            }],
            "no completion handler means the ladder is not enabled; the host decides the rest",
        );
    }
}

#[tokio::test]
async fn the_ladder_flag_and_cube_client_reach_the_host_with_the_conflict() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7005";
    make_chore_in_review(&db, "C-conflicting-cube", pr);
    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::conflict_only()),
        "base-1",
        "head-1",
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let cube = NoopCubeClient;
    let host = RecordingHost::default();

    run_one_pass(
        &db,
        probe.as_ref(),
        publisher.as_ref(),
        Some(&cube as &dyn CubeClient),
        None,
        Some(&host),
    )
    .await;

    assert_eq!(
        host.calls(),
        vec![HostCall::ConflictDetected {
            ladder_enabled: false,
            has_cube_client: true,
        }],
    );
}

#[tokio::test]
async fn a_clean_pr_with_a_recorded_conflict_asks_the_host_to_retire_it() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7006";
    let (_product, chore) = make_chore_in_review(&db, "C-resolved-host", pr);
    db.mark_chore_blocked_merge_conflict(&chore, pr).unwrap();
    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    let publisher = Arc::new(RecordingPublisher::default());
    let host = RecordingHost {
        conflict_retired: true,
        ..RecordingHost::default()
    };

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;

    assert_eq!(outcome.conflict_cleared, 1);
    let calls = host.calls();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, HostCall::ConflictResolved { .. })),
        "the retire path must go through the host: {calls:?}",
    );
}

#[tokio::test]
async fn mergeable_prs_ask_the_host_to_retire_moot_conflict_revisions_and_conflicting_ones_do_not() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let clean_pr = "https://github.com/foo/bar/pull/7007";
    let conflicting_pr = "https://github.com/foo/bar/pull/7008";
    make_chore_in_review(&db, "C-moot-clean", clean_pr);
    make_chore_in_review(&db, "C-moot-conflict", conflicting_pr);
    let probe = StubProbe::new();
    probe.set(clean_pr, PrLifecycleState::Open(OpenPrStatus::clean()));
    probe.set_with_base_head(
        conflicting_pr,
        PrLifecycleState::Open(OpenPrStatus::conflict_only()),
        "base-1",
        "head-1",
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let host = RecordingHost::default();

    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;

    let retires = host
        .calls()
        .into_iter()
        .filter(|call| *call == HostCall::RetireMootConflicts)
        .count();
    assert_eq!(
        retires, 1,
        "only the definitively mergeable PR may retire moot conflict revisions"
    );
}

// ── Parked rows ────────────────────────────────────────────────────────────
//
// A parked row atrophies: the poller keeps recording the facts about the world
// (the PR merged, the PR closed) and does nothing about an open PR.

fn park(db: &WorkDb, id: &str) {
    db.park_work_item_as_actor(id, true, Some("not now"), "human").unwrap();
}

fn unpark(db: &WorkDb, id: &str) {
    db.park_work_item_as_actor(id, false, None, "human").unwrap();
}

#[tokio::test]
async fn a_parked_in_review_row_whose_pr_merges_still_goes_to_done() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7101";
    let (_product, chore) = make_chore_in_review(&db, "C-parked-merged", pr);
    park(&db, &chore);
    let probe = StubProbe::new();
    probe.set_with_base_head(pr, PrLifecycleState::Merged, "base-1", "head-1");
    let publisher = Arc::new(RecordingPublisher::default());
    let host = RecordingHost::default();

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;

    assert_eq!(outcome.merged, 1, "a merge is a fact about the world, not upkeep");
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, crate::work::TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn a_parked_row_whose_pr_closes_unmerged_takes_the_closed_unmerged_path() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7102";
    let (_product, chore) = make_chore_in_review(&db, "C-parked-closed", pr);
    park(&db, &chore);
    let probe = StubProbe::new();
    probe.set(pr, PrLifecycleState::ClosedUnmerged);
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;

    assert_eq!(outcome.closed_unmerged, 1);
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, crate::work::TaskStatus::Done),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn a_parked_row_with_a_conflicting_pr_is_not_handed_to_the_host_until_unparked() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7103";
    let (_product, chore) = make_chore_in_review(&db, "C-parked-conflict", pr);
    park(&db, &chore);
    let probe = StubProbe::new();
    probe.set_with_base_head(
        pr,
        PrLifecycleState::Open(OpenPrStatus::conflict_only()),
        "base-1",
        "head-1",
    );
    let publisher = Arc::new(RecordingPublisher::default());
    let host = RecordingHost::default();

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;
    assert_eq!(outcome.conflict_flagged, 0);
    assert_eq!(
        host.calls(),
        Vec::new(),
        "no conflict handling, no moot-revision retirement"
    );

    unpark(&db, &chore);
    run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;
    assert_eq!(
        host.calls(),
        vec![HostCall::ConflictDetected {
            ladder_enabled: false,
            has_cube_client: false,
        }],
        "the same PR is handed to the host once the row is un-parked",
    );
}

#[tokio::test]
async fn merge_resumption_is_offered_only_for_clean_unparked_prs() {
    for (label, state, parked, expected) in [
        ("clean", PrLifecycleState::Open(OpenPrStatus::clean()), false, 1),
        (
            "conflicting",
            PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            false,
            0,
        ),
        ("parked", PrLifecycleState::Open(OpenPrStatus::clean()), true, 0),
    ] {
        let dir = tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
        let pr = "https://github.com/foo/bar/pull/7110";
        let (_product, chore) = make_chore_in_review(&db, "C-resume-gate", pr);
        if parked {
            park(&db, &chore);
            // Parked rows normally receive only a shallow lifecycle probe. A
            // still-live GitHub submission requires the full observation that
            // exercises the continuation hook, while parking still forbids
            // automatic conflict resumption.
            db.record_github_merge_intent(
                boss_work_db::GithubMergeIntentInsertInput::builder()
                    .work_item_id(&chore)
                    .pr_url(pr)
                    .head_sha("head-1")
                    .build(),
                &boss_engine_storage_values::merge_queue_section::queued_no_position_detail(),
            )
            .unwrap();
        }
        let probe = StubProbe::new();
        probe.set_with_base_head(pr, state.clone(), "base-1", "head-1");
        let publisher = Arc::new(RecordingPublisher::default());
        let host = RecordingHost::default();

        run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;

        assert_eq!(host.resumes.lock().unwrap().len(), expected, "{label}");
        assert_eq!(
            *host.waiting_probes.lock().unwrap(),
            [state],
            "waiting requests receive even conflict and parked observations: {label}"
        );
    }
}

#[tokio::test]
async fn a_parked_row_with_red_ci_gets_no_ci_fix_revision_until_unparked() {
    let dir = tempdir().unwrap();
    let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("boss.db")).unwrap();
    let pr = "https://github.com/foo/bar/pull/7104";
    let (_product, chore) = make_chore_in_review(&db, "C-parked-ci", pr);
    park(&db, &chore);
    let probe = StubProbe::new();
    probe
        .states
        .lock()
        .unwrap()
        .insert(pr.to_owned(), Ok(probe_ci_failing(pr, "head-1")));
    let publisher = Arc::new(RecordingPublisher::default());

    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(outcome.ci_flagged, 0, "CI remediation is upkeep");
    assert!(
        db.list_ci_remediations(None, &[], Some(&chore), None)
            .unwrap()
            .is_empty(),
        "no remediation attempt is recorded for a parked row",
    );
    match db.get_work_item(&chore).unwrap() {
        WorkItem::Chore(task) => assert_eq!(task.status, crate::work::TaskStatus::InReview),
        other => panic!("expected chore, got {other:?}"),
    }

    unpark(&db, &chore);
    let outcome = run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, None).await;
    assert_eq!(
        outcome.ci_flagged, 1,
        "the same red CI is remediated once the row is un-parked"
    );
    assert_eq!(db.list_ci_remediations(None, &[], Some(&chore), None).unwrap().len(), 1);
}

#[tokio::test]
async fn a_conflicting_probe_records_the_wait_for_conflict_resolution_durably() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("boss.db");
    let pr = "https://github.com/foo/bar/pull/7111";
    let chore = {
        let db = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
        let (_product, chore) = make_chore_in_review(&db, "C-conflict-deferral", pr);
        assert!(db.start_merge_conflict_resolution(&chore, pr, "main").unwrap());
        let probe = StubProbe::new();
        probe.set_with_base_head(
            pr,
            PrLifecycleState::Open(OpenPrStatus::conflict_only()),
            "base-1",
            "head-1",
        );
        let publisher = Arc::new(RecordingPublisher::default());
        let host = RecordingHost::default();

        run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;
        // A second pass with the same state must not repeat the event.
        run_one_pass(&db, probe.as_ref(), publisher.as_ref(), None, None, Some(&host)).await;
        assert!(
            host.resumes.lock().unwrap().is_empty(),
            "a conflicting probe never resumes the merge"
        );
        chore
    };

    let reopened = boss_work_db::test_support::open_with_cached_schema(path.clone()).unwrap();
    let deferrals: Vec<_> = reopened
        .list_task_field_audit(&chore)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .filter(|row| {
            row.new_value
                .as_deref()
                .is_some_and(|value| value.contains("\"deferred\""))
        })
        .collect();
    assert_eq!(deferrals.len(), 1, "{deferrals:?}");
    assert_eq!(
        deferrals[0].reason_code.as_deref(),
        Some("waiting_for_conflict_resolution")
    );
}
