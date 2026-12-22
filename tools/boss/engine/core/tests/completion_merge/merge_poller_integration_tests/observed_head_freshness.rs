//! Regression tests for PR head freshness ordering across merge-poller poll-state
//! writes and observed-head review supersession.

use super::*;

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/42";
const HEAD_A: &str = "head-a";
const HEAD_B: &str = "head-b";

struct OverlappingHeadBAdmissionProbe {
    db: Arc<WorkDb>,
    root: String,
    pr_url: String,
    admitted: std::sync::Mutex<Option<(String, String, String)>>,
}

#[async_trait]
impl boss_observation_contracts::MergeProbe for OverlappingHeadBAdmissionProbe {
    async fn probe(&self, pr_url: &str) -> Result<boss_observation_contracts::PrLifecycleProbe> {
        // While this sweep's probe for HEAD_A is in flight, a push lands HEAD_B
        // and an independent admission starts a review batch + pending verdict for HEAD_B.
        let mut guard = self.admitted.lock().unwrap();
        if guard.is_none() {
            let input = boss_engine_runtime::work::ReviewBatchCreateInput::builder()
                .cycle_root_id(&self.root)
                .base_sha("base")
                .target_sha(HEAD_B)
                .pr_url(&self.pr_url)
                .pr_number(42)
                .phase(boss_protocol::ReviewBatchPhase::PreMerge)
                .single_reviewer_light(true)
                .classification(
                    boss_protocol::ReviewClassification::builder()
                        .changed_files(vec!["src/lib.rs".into()])
                        .complexity_flags(vec![])
                        .has_production_code(true)
                        .metadata_missing(vec![])
                        .production_languages(vec![boss_protocol::ReviewLanguageBucket::Rust])
                        .profile(boss_protocol::ReviewProfile::Standard)
                        .subsystem_buckets(vec!["engine".into()])
                        .additions(10)
                        .deletions(1)
                        .build(),
                )
                .build();
            let before_admission = self.db.pr_head_observation_generation(&self.root).unwrap();
            let boss_engine_runtime::work::ReviewBatchDispatch::Created { batch, executions } = self
                .db
                .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
                .unwrap()
            else {
                panic!("HEAD_B batch must be admitted");
            };
            if self.db.get_metadata("review_batch_head_freshness").unwrap().as_deref() == Some("false") {
                assert_eq!(
                    self.db.pr_head_observation_generation(&self.root).unwrap(),
                    before_admission
                );
            }
            let exec_id = executions[0].id.clone();
            let _ = self
                .db
                .start_execution_run_on_host_with_tmux_hosting(
                    &exec_id,
                    "review-1",
                    "repo-1",
                    "lease-b",
                    "ws-b",
                    "/tmp/ws-b",
                    "local",
                    true,
                )
                .unwrap();
            let payload = serde_json::json!({
                "batch_id": batch.id,
                "verdict": {
                    "batch_id": batch.id,
                    "pr_url": self.pr_url,
                    "target_sha": HEAD_B,
                    "phase": "pre_merge",
                    "summary": "Clean",
                    "revision_warranted": false,
                    "findings": [],
                    "contradictions": [],
                }
            })
            .to_string();
            let submitted = self
                .db
                .submit_worker_proposal(boss_engine_runtime::work::SubmitWorkerProposalInput {
                    execution_id: &exec_id,
                    work_item_id: &self.root,
                    kind: boss_protocol::ProposalKind::ReviewVerdict,
                    payload_json: &payload,
                    idempotency_key: "verdict-head-b",
                })
                .unwrap()
                .unwrap();
            *guard = Some((batch.id, exec_id, submitted.proposal.id));
        }
        if self.db.get_metadata("review_batch_head_freshness").unwrap().as_deref() == Some("false") {
            self.db.connect().unwrap().execute(
                "UPDATE tasks SET pr_head_observation_generation = pr_head_observation_generation + 1 WHERE id = ?1",
                [&self.root],
            ).unwrap();
        }
        // Return the stale probe observation for HEAD_A.
        Ok(boss_observation_contracts::PrLifecycleProbe::builder()
            .url(pr_url)
            .state(boss_observation_contracts::PrLifecycleState::Open(
                boss_observation_contracts::OpenPrStatus::clean(),
            ))
            .base_ref_oid("base")
            .head_ref_oid(HEAD_A)
            .labels(vec![])
            .review(boss_observation_contracts::PrReviewState::Unknown)
            .build())
    }
}

#[tokio::test]
async fn stale_poll_for_head_a_cannot_retire_newer_batch_b_or_its_pending_verdict() {
    overlapping_admission_poll(false).await;
}

#[tokio::test]
async fn flag_off_admission_does_not_fence_poll_after_generation_advances() {
    overlapping_admission_poll(true).await;
}

async fn overlapping_admission_poll(flag_off: bool) {
    let dir = tempdir().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("boss.db")).unwrap());
    let (_product_id, root) = make_chore_in_review(&db, "PR owner", PR_URL);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", [&root, HEAD_B])
        .unwrap();

    if flag_off {
        db.set_metadata("review_batch_head_freshness", "false").unwrap();
    }
    let publisher = Arc::new(RecordingPublisher::default());
    let handler = WorkerCompletionHandler::new(
        db.clone(),
        Arc::new(FixedPrDetector(None)),
        Arc::new(NoopCubeClient),
        publisher.clone(),
        Arc::new(NoopPaneReleaser),
        Arc::new(NoopProbeQueuer),
        boss_engine_runtime::completion_adapters::completion_collaborators(),
    );
    let probe = OverlappingHeadBAdmissionProbe {
        db: db.clone(),
        root: root.clone(),
        pr_url: PR_URL.to_owned(),
        admitted: std::sync::Mutex::new(None),
    };
    let state = PassState::default();
    run_one_pass_tracked(
        db.as_ref(),
        &probe,
        publisher.as_ref(),
        SweepHandlers {
            cube_client: None,
            completion_handler: Some(&handler),
            host: None,
            parked_ids: None,
        },
        &state,
        Duration::MAX,
    )
    .await;

    let (batch_b_id, exec_b_id, proposal_b_id) = probe
        .admitted
        .lock()
        .unwrap()
        .clone()
        .expect("probe must have admitted HEAD_B");
    let stored_head: Option<String> = db
        .connect()
        .unwrap()
        .query_row("SELECT pr_head_sha FROM tasks WHERE id = ?1", [&root], |row| row.get(0))
        .unwrap();
    assert_eq!(
        stored_head.as_deref(),
        Some(if flag_off { HEAD_A } else { HEAD_B }),
        "only the enabled freshness fence rejects an older poll"
    );
    assert_eq!(
        db.review_batch(&batch_b_id).unwrap().unwrap().status,
        boss_protocol::ReviewBatchStatus::Applying,
        "stale probe for HEAD_A must not retire newer HEAD_B review batch"
    );
    assert_eq!(
        db.get_execution(&exec_b_id).unwrap().status,
        ExecutionStatus::Running,
        "stale probe for HEAD_A must not abandon HEAD_B reviewer"
    );
    assert_eq!(
        db.worker_proposal(&proposal_b_id).unwrap().unwrap().state,
        boss_protocol::ProposalState::Proposed,
        "stale probe for HEAD_A must not supersede HEAD_B pending verdict"
    );
}

#[tokio::test]
async fn failing_ci_persists_poll_observation_in_the_same_pass() {
    for budget in [0, 3] {
        let dir = tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("boss.db")).unwrap();
        let (_, root) = make_chore_in_review(&db, "Failing PR", PR_URL);
        db.set_ci_attempt_budget(&root, Some(budget)).unwrap();
        let probe = StubProbe::new();
        probe
            .states
            .lock()
            .unwrap()
            .insert(PR_URL.to_owned(), Ok(probe_ci_failing(PR_URL, HEAD_A)));
        let publisher = RecordingPublisher::default();
        let outcome = run_one_pass(&db, probe.as_ref(), &publisher, None, None, Some(&core_host())).await;
        assert_eq!(outcome.ci_flagged, 1);
        assert!(
            publisher
                .runtime_reasons()
                .await
                .iter()
                .any(|reason| reason == "pr_poll_state_updated")
        );
        let (head, detail, mergeable, reason): (Option<String>, Option<String>, Option<String>, Option<String>) = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT pr_head_sha, ci_required_detail, pr_mergeable_state, blocked_reason FROM tasks WHERE id = ?1",
                [&root],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(head.as_deref(), Some(HEAD_A));
        assert!(
            detail.as_deref().is_some_and(|text| text.contains("ci/test")),
            "{detail:?}"
        );
        assert_eq!(mergeable.as_deref(), Some("mergeable"));
        if budget > 0 {
            assert!(db.active_ci_remediation_for_work_item(&root).unwrap().is_some());
        }
        assert_eq!(
            reason.as_deref(),
            if budget == 0 {
                Some("ci_failure_exhausted")
            } else {
                None
            }
        );
    }
}
