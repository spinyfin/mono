use super::*;

#[derive(Default)]
struct RecordingLabelApi {
    calls: Mutex<Vec<(String, String, String)>>,
    fail_add: std::sync::atomic::AtomicBool,
}

impl RecordingLabelApi {
    fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    fn calls_for(&self, operation: &str, pr_url: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(op, url, _)| op == operation && url == pr_url)
            .count()
    }
}

#[async_trait]
impl boss_engine_merge_priority_label::MergePriorityLabelApi for RecordingLabelApi {
    async fn add_label(&self, pr_url: &str, label: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(("add".into(), pr_url.into(), label.into()));
        if self.fail_add.load(Ordering::SeqCst) {
            anyhow::bail!("HTTP 503");
        }
        Ok(())
    }

    async fn remove_label(&self, pr_url: &str, label: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(("remove".into(), pr_url.into(), label.into()));
        Ok(())
    }
}

#[tokio::test]
async fn direct_merge_press_calls_add_label_and_still_succeeds_when_add_fails() {
    for (pr_number, fail_add) in [(511u64, false), (512u64, true)] {
        let pr_url = format!("https://github.com/spinyfin/mono/pull/{pr_number}");
        let labels = Arc::new(RecordingLabelApi::default());
        labels.fail_add.store(fail_add, Ordering::SeqCst);
        let executor = Arc::new(FakeDirectMergeExecutor::returning("head"));
        let probe = ScriptedMergeProbe::new(clean_probe(&pr_url, "head"), false);
        let (state, _temp) = test_server_with_label_api(
            trunk_client_for("http://unused.invalid".into()),
            executor,
            RebaseCube::clean_pushed(),
            probe,
            Some(labels.clone()),
        );
        let product =
            create_test_product_with_repo(&state.work_db, "press-label", Some("git@github.com:spinyfin/mono.git"));
        let chore = create_test_chore_manual(&state.work_db, product.id, "press-label".to_owned());
        state
            .work_db
            .update_work_item(
                &chore.id,
                WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some(pr_url.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        state
            .work_db
            .update_task_pr_poll_state(
                &chore.id,
                PrPollStateInput {
                    caller: "label_wiring_test",
                    ci_required_state: "success",
                    review_required_state: "approved",
                    pr_mergeable_state: "mergeable",
                    pr_head_sha: Some("head"),
                    ..Default::default()
                },
            )
            .unwrap();
        let sink = make_session_sink();
        handle_merge_when_ready(dispatch_ctx(&state, &sink), merge_when_ready_request(chore.id.clone())).await;
        let reply = next_reply(&sink, "merge press reply").await;
        assert!(
            matches!(reply.payload, FrontendEvent::MergeWhenReadyAccepted { .. }),
            "merge reply must succeed even when the label call fails: {:?}",
            reply.payload
        );
        wait_until("merge press adds label", || labels.calls_for("add", &pr_url) == 1).await;
    }
}

#[tokio::test]
async fn ci_blocked_rebase_path_calls_add_label() {
    let pr_url = "https://github.com/spinyfin/mono/pull/513";
    let labels = Arc::new(RecordingLabelApi::default());
    let executor = Arc::new(FakeDirectMergeExecutor::returning("head-rebased"));
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server_with_label_api(
        trunk_client_for("http://unused.invalid".into()),
        executor,
        RebaseCube::clean_pushed(),
        probe,
        Some(labels.clone()),
    );
    let (_product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "label-rebase", pr_url, false, false);
    let sink = make_session_sink();
    handle_merge_when_ready(dispatch_ctx(&state, &sink), merge_when_ready_request(chore_id)).await;
    expect_rebasing_reply(&sink).await;
    wait_until("ci rebase path adds label", || labels.calls_for("add", pr_url) == 1).await;
}

#[tokio::test]
async fn ci_blocked_rebase_marks_the_pr_before_pushing_with_the_phone_flag_off() {
    let pr_url = "https://github.com/spinyfin/mono/pull/515";
    let labels = Arc::new(RecordingLabelApi::default());
    let (cube, entered, release) = RebaseCube::clean_pushed_gated();
    let probe = ScriptedMergeProbe::new(failing_probe(pr_url, "head-old", "BEHIND"), true)
        .with_after_rebase_head("head-rebased");
    let (state, _temp) = test_server_with_label_api(
        trunk_client_for("http://unused.invalid".into()),
        Arc::new(FakeDirectMergeExecutor::returning("head-rebased")),
        cube,
        probe,
        Some(labels.clone()),
    );
    state
        .feature_flags
        .set(boss_feature_flags::CLIENT_MERGE_WHEN_READY_FLAG, false)
        .unwrap();
    let (product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "label-flag-off", pr_url, false, false);
    let sink = make_session_sink();
    handle_merge_when_ready(dispatch_ctx(&state, &sink), merge_when_ready_request(chore_id.clone())).await;
    expect_rebasing_reply(&sink).await;

    // The rebase has not pushed yet.
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("rebase_workspace should have started");
    wait_until("label added before the push", || labels.calls_for("add", pr_url) == 1).await;
    let facts = state
        .work_db
        .load_board_merge_facts(&product_id, std::slice::from_ref(&chore_id))
        .unwrap();
    assert!(
        facts.preparations.is_empty(),
        "the label-only request must not surface as merge state"
    );
    release.notify_one();
}

#[tokio::test]
async fn trunk_conflict_resume_press_adds_label() {
    let pr_url = "https://github.com/spinyfin/mono/pull/516";
    let labels = Arc::new(RecordingLabelApi::default());
    let (state, _temp) = test_server_with_label_api(
        trunk_client_for("http://unused.invalid".into()),
        Arc::new(FakeDirectMergeExecutor::returning("head")),
        RebaseCube::clean_pushed(),
        ScriptedMergeProbe::new(clean_probe(pr_url, "head"), false),
        Some(labels.clone()),
    );
    let (product_id, chore_id) = seed_ci_blocked_chore(&state.work_db, "label-resume", pr_url, false, true);
    let sink = make_session_sink();
    crate::app::review_conflict_merge::resume_trunk_conflict_resolution(
        &state,
        &state.work_db,
        &sink,
        "resume-press",
        (&product_id, chore_id, pr_url.to_owned()),
        false,
    )
    .await;
    wait_until("resume press adds label", || labels.calls_for("add", pr_url) == 1).await;
}

#[tokio::test]
async fn full_pass_and_targeted_reconcile_reach_host_label_sync() {
    let pr_url = "https://github.com/spinyfin/mono/pull/514";
    let labels = Arc::new(RecordingLabelApi::default());
    let probe = ScriptedMergeProbe::new(clean_probe(pr_url, "head"), false);
    let (state, _temp) = test_server_with_label_api(
        trunk_client_for("http://unused.invalid".into()),
        Arc::new(FakeDirectMergeExecutor::returning("head")),
        RebaseCube::clean_pushed(),
        probe.clone(),
        Some(labels.clone()),
    );
    let product =
        create_test_product_with_repo(&state.work_db, "poller-label", Some("git@github.com:spinyfin/mono.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id, "poller-label".to_owned());
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..Default::default()
            },
        )
        .unwrap();
    state
        .work_db
        .begin_merge_preparation(&chore.id, pr_url, "Rebasing onto main")
        .unwrap();
    let host = state.sweep_host.as_ref() as &dyn boss_engine_merge_poller::SweepHost;
    boss_engine_merge_poller::run_one_pass(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(host),
    )
    .await;
    wait_until("full pass adds label", || labels.calls_for("add", pr_url) == 1).await;
    // Let the background reconcile finish and clear its in-progress marker.
    tokio::time::sleep(Duration::from_millis(20)).await;

    state.work_db.finish_merge_preparation(&chore.id, pr_url).unwrap();
    labels.clear_calls();
    boss_engine_merge_poller::reconcile_one(
        &state.work_db,
        probe.as_ref(),
        state.publisher.as_ref(),
        None,
        None,
        Some(host),
        pr_url,
    )
    .await;
    wait_until("targeted reconcile removes label", || {
        labels.calls_for("remove", pr_url) == 1
    })
    .await;
    assert!(state.work_db.merge_priority_label_record(pr_url).unwrap().is_none());
}
