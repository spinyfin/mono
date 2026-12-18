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
            let input = crate::work::ReviewBatchCreateInput::builder()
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
            let crate::work::ReviewBatchDispatch::Created { batch, executions } = self
                .db
                .create_pre_merge_review_batch(input, "https://github.com/spinyfin/mono")
                .unwrap()
            else {
                panic!("HEAD_B batch must be admitted");
            };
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
                .submit_worker_proposal(crate::work::SubmitWorkerProposalInput {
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
    let dir = tempdir().unwrap();
    let db = Arc::new(WorkDb::open(dir.path().join("boss.db")).unwrap());
    let (_product_id, root) = make_chore_in_review(&db, "PR owner", PR_URL);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = ?2 WHERE id = ?1", [&root, HEAD_B])
        .unwrap();

    let publisher = Arc::new(RecordingPublisher::default());
    let handler = WorkerCompletionHandler::new(
        db.clone(),
        Arc::new(FixedPrDetector(None)),
        Arc::new(NoopCubeClient),
        publisher.clone(),
        Arc::new(NoopPaneReleaser),
        Arc::new(NoopProbeQueuer),
        crate::completion_adapters::completion_collaborators(),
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
        Some(HEAD_B),
        "stale probe for HEAD_A must not overwrite pr_head_sha"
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
