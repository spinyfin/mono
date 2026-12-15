use super::*;

// -----------------------------------------------------------
// Deferred-scope records come from `boss propose deferred-scope`.
// Transcript `[deferred-scope]` markers are not scanned.
// -----------------------------------------------------------

#[tokio::test]
async fn deferred_scope_proposal_records_once_even_when_transcript_repeats_the_marker() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(boss_engine_runtime::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::DeferredScope,
        payload_json: r#"{"category":"later","summary":"notifications wiring","reason":"needs new data plumbing, not just wiring"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "[deferred-scope] category=\"later\" summary=\"notifications wiring\" reason=\"needs new data plumbing, not just wiring\"\n",
    );

    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, .. } = engine_harness(db.clone(), detector);

    handler.on_stop(&execution_id).await;

    let followups: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE created_via LIKE 'deferred-scope:%'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(followups, 0, "later deferred-scope proposals never auto-create tasks");
    let candidates = db.list_candidates(&product_id).unwrap();
    assert_eq!(
        candidates.len(),
        1,
        "the proposal's synchronous apply created one candidate; a leftover transcript marker must not create another"
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(
            t.description.matches("[deferred-scope]").count(),
            1,
            "the proposal apply pipeline already appended the audit line; a leftover \
             transcript marker must not append a second one; got: {}",
            t.description,
        ),
        other => panic!("expected chore, got {other:?}"),
    }
}

#[tokio::test]
async fn deferred_scope_transcript_marker_is_not_recorded() {
    let workspace = tempdir().unwrap();
    let (_dir, db, _product_id, chore_id, execution_id) = fixture(workspace.path());
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "[deferred-scope] summary=\"notifications wiring\" reason=\"needs new data plumbing\"\n",
    );

    let detector = StubPrDetector::ok(None);
    let TestHarness { handler, .. } = engine_harness(db.clone(), detector);

    handler.on_stop(&execution_id).await;

    let items = db.list_attention_items(&execution_id).unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|i| i.kind == boss_engine_runtime::deferred_scope::DEFERRED_SCOPE_ATTENTION_KIND)
            .count(),
        0,
        "transcript [deferred-scope] markers must not be recorded; got {items:?}",
    );
    match db.get_work_item(&chore_id).unwrap() {
        WorkItem::Chore(t) => assert_eq!(
            t.description.matches("[deferred-scope]").count(),
            0,
            "transcript markers must not append an audit line; got: {}",
            t.description,
        ),
        other => panic!("expected chore, got {other:?}"),
    }
}

fn write_followups_artifact(dir: &Path, execution_id: &str, payload: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        boss_engine_runtime::structured_output::path_for(
            dir,
            execution_id,
            boss_engine_runtime::structured_output::StructuredOutputKind::Followups,
        ),
        payload,
    )
    .unwrap();
}

// -----------------------------------------------------------
// Follow-ups come from `boss propose followup-task` and, as a counted
// fallback, the engine-owned structured-output artifact. Transcript
// `FOLLOWUPS:` blocks are not scanned. Reconcile runs at PR completion.
// -----------------------------------------------------------

#[tokio::test]
async fn followup_artifact_dedupes_the_proposal_covered_item_but_still_lands_a_new_entry() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    db.submit_worker_proposal(boss_engine_runtime::work::SubmitWorkerProposalInput {
        execution_id: &execution_id,
        work_item_id: &chore_id,
        kind: ProposalKind::FollowupTask,
        payload_json: r#"{"proposed_name":"Add retry to the X client","proposed_description":"bounded retry with jitter","rationale":"observed flakes during this task"}"#,
        idempotency_key: "key-1",
    })
    .unwrap()
    .unwrap();
    let out_dir = tempdir().unwrap();
    write_followups_artifact(
        out_dir.path(),
        &execution_id,
        r#"[{"proposed_name":"Add retry to the X client","proposed_description":"duplicate of the staged proposal"},{"proposed_name":"A second, distinct follow-up","proposed_description":"never made it through boss propose"}]"#,
    );

    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(boss_engine_runtime::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags.set("worker_proposals", true).unwrap();
    flags.set("followup_proposals_seam", true).unwrap();
    flags.set("pr_inference_recovery_only", false).unwrap();
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);

    let detector = StubPrDetector::ok(Some("https://github.com/foo/bar/pull/42"));
    let TestHarness { handler, .. } = engine_harness(db.clone(), detector);
    let handler = handler
        .with_feature_flags(flags)
        .with_metrics(metrics.clone())
        .with_structured_output_dir(out_dir.path().to_path_buf());

    handler.on_stop(&execution_id).await;

    let groups = db
        .list_attention_groups(&product_id, None, Some(&chore_id), Some("followup"), None)
        .unwrap();
    assert_eq!(groups.len(), 1, "expected exactly one followup group; got {groups:?}");
    let mut names: Vec<Option<String>> = db
        .list_attentions_for_group(&groups[0].id)
        .unwrap()
        .into_iter()
        .map(|a| a.proposed_name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            Some("A second, distinct follow-up".to_owned()),
            Some("Add retry to the X client".to_owned()),
        ],
        "the proposal-covered item must not duplicate, but the genuinely new artifact entry must \
         still land",
    );
    assert_eq!(
        metrics.counter_value("worker_proposals.fallback_hit.followup_task"),
        Some(1),
        "one genuinely new follow-up came from the artifact, so the fallback-hit counter \
         must count exactly that one",
    );
}

#[tokio::test]
async fn followup_artifact_lands_when_no_proposal_exists_and_counts_the_hit() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    let out_dir = tempdir().unwrap();
    write_followups_artifact(
        out_dir.path(),
        &execution_id,
        r#"[{"proposed_name":"Add retry to the X client","proposed_description":"bounded retry with jitter"}]"#,
    );

    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(boss_engine_runtime::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    flags.set("worker_proposals", true).unwrap();
    flags.set("followup_proposals_seam", true).unwrap();
    flags.set("pr_inference_recovery_only", false).unwrap();
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);

    let detector = StubPrDetector::ok(Some("https://github.com/foo/bar/pull/42"));
    let TestHarness { handler, .. } = engine_harness(db.clone(), detector);
    let handler = handler
        .with_feature_flags(flags)
        .with_metrics(metrics.clone())
        .with_structured_output_dir(out_dir.path().to_path_buf());

    handler.on_stop(&execution_id).await;

    let groups = db
        .list_attention_groups(&product_id, None, Some(&chore_id), Some("followup"), None)
        .unwrap();
    assert_eq!(groups.len(), 1, "expected exactly one followup group; got {groups:?}");
    let members = db.list_attentions_for_group(&groups[0].id).unwrap();
    assert_eq!(
        members.len(),
        1,
        "no proposal existed, so the structured-output artifact must still be reconciled; \
         got {members:?}",
    );
    assert_eq!(
        metrics.counter_value("worker_proposals.fallback_hit.followup_task"),
        Some(1),
        "the artifact path fired, so the seam's fallback-hit counter must increment",
    );
}

#[tokio::test]
async fn followup_artifact_lands_with_seam_off_without_counting_fallback_hit() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    let out_dir = tempdir().unwrap();
    write_followups_artifact(
        out_dir.path(),
        &execution_id,
        r#"[{"proposed_name":"Add retry to the X client","proposed_description":"bounded retry with jitter"}]"#,
    );

    let flags_dir = tempdir().unwrap();
    let flags = Arc::new(boss_engine_runtime::feature_flags::FeatureFlagsStore::new(
        flags_dir.path().join("feature-flags.toml"),
    ));
    flags.load().unwrap();
    // This suite exercises artifact reconciliation, not the new
    // declaration-versus-recovery authority.
    flags.set("pr_inference_recovery_only", false).unwrap();
    let metrics = Arc::new(Registry::new());
    register_metrics(&metrics);

    let detector = StubPrDetector::ok(Some("https://github.com/foo/bar/pull/42"));
    let TestHarness { handler, .. } = engine_harness(db.clone(), detector);
    let handler = handler
        .with_feature_flags(flags)
        .with_metrics(metrics.clone())
        .with_structured_output_dir(out_dir.path().to_path_buf());

    handler.on_stop(&execution_id).await;

    let groups = db
        .list_attention_groups(&product_id, None, Some(&chore_id), Some("followup"), None)
        .unwrap();
    assert_eq!(groups.len(), 1, "expected exactly one followup group; got {groups:?}");
    let members = db.list_attentions_for_group(&groups[0].id).unwrap();
    assert_eq!(
        members.len(),
        1,
        "with the seam off, the structured-output artifact must still be reconciled; \
         got {members:?}",
    );
    assert_eq!(
        metrics.counter_value("worker_proposals.fallback_hit.followup_task"),
        Some(0),
        "with the seam off, reconciling the artifact must not increment the fallback-hit counter",
    );
}

#[tokio::test]
async fn followup_transcript_sentinel_is_not_reconciled() {
    let workspace = tempdir().unwrap();
    let (_dir, db, product_id, chore_id, execution_id) = fixture(workspace.path());
    write_assistant_transcript(
        &db,
        workspace.path(),
        &execution_id,
        "Done.\n\nFOLLOWUPS:\n```json\n[{\"proposed_name\": \"Add retry to the X client\", \"proposed_description\": \"bounded retry with jitter\"}]\n```\n",
    );

    let detector = StubPrDetector::ok(Some("https://github.com/foo/bar/pull/42"));
    let TestHarness { handler, .. } = engine_harness(db.clone(), detector);

    handler.on_stop(&execution_id).await;

    let groups = db
        .list_attention_groups(&product_id, None, Some(&chore_id), Some("followup"), None)
        .unwrap();
    assert!(
        groups.is_empty(),
        "a FOLLOWUPS: transcript block must not create a followup group; got {groups:?}"
    );
}
