//! Current-head review projection, including legacy revision-owned verdicts,
//! kind exclusions, failed attempts, and running/queued review precedence.

use super::*;

/// Legacy review verdicts belong to the producing revision. The root and
/// revision must both display that verdict when it covers the current head.
#[test]
fn ai_review_state_rolls_up_from_last_completed_revision_on_chain_root() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-rollup")).unwrap();
    let product_id = make_revision_product(&db, "rollup");
    let pr_url = "https://github.com/spinyfin/mono/pull/5001";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();

    // The revision itself finished its own push and was reviewed — mark it
    // `in_review` (a "completed" revision for rollup purposes; `done`
    // would also qualify).
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review' WHERE id = ?1",
            rusqlite::params![revision.id],
        )
        .unwrap();
    }

    // The revision's OWN pr_review pass recorded a verdict against its OWN
    // id, exactly as `finalize_pr_review_pass` does for a revision-
    // triggered review.
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let followup_id = "task_followup_findings_test";
    {
        let conn = db.connect().unwrap();
        // Real code (`pr_flow.rs`'s `record_worker_pr_completion`) always
        // finalizes the producing execution to `completed` in the same
        // transaction as the verdict it records — never leaves it `ready`.
        // Match that here so the row isn't mistaken for a still-queued pass.
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            &revision.id,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-findings".to_owned()),
                findings_count: 2,
                revision_warranted: true,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            },
        )
        .unwrap();
    }
    db.set_review_verdict_revision_task_id(&execution.id, followup_id)
        .unwrap();

    observe_badge_head(&db, &root_id, "sha-findings");
    let tree = db.get_work_tree(&product_id).unwrap();
    let root_card = tree
        .chores
        .iter()
        .find(|c| c.id == root_id)
        .expect("root chore present");
    assert_eq!(
        root_card.ai_review_state.as_deref(),
        Some("reviewed_with_findings"),
        "the chain root's card must reflect the last completed revision's own verdict"
    );
    assert_eq!(
        root_card.ai_review_findings_revision_id.as_deref(),
        Some(followup_id),
        "the reveal target must be the verdict's own revision_task_id"
    );

    // The revision's own row (were it ever rendered standalone) resolves
    // the same state directly from its own id — no rollup needed there.
    let revision_card = tree
        .tasks
        .iter()
        .find(|t| t.id == revision.id)
        .expect("revision present");
    assert_eq!(revision_card.ai_review_state.as_deref(), Some("reviewed_with_findings"));
}

/// A completed revision without its own verdict does not hide a root-owned
/// verdict covering the same current head.
#[test]
fn ai_review_state_uses_current_head_root_verdict_when_terminal_revision_has_none() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-fallback")).unwrap();
    let product_id = make_revision_product(&db, "fallback");
    let pr_url = "https://github.com/spinyfin/mono/pull/5101";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);

    // The root's own push was reviewed and got a verdict recorded against
    // the root's own id.
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let followup_id = "task_followup_fallback_test";
    {
        let conn = db.connect().unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            &root_id,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-root-findings".to_owned()),
                findings_count: 1,
                revision_warranted: true,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_WITH_FINDINGS,
            },
        )
        .unwrap();
    }
    db.set_review_verdict_revision_task_id(&execution.id, followup_id)
        .unwrap();

    // A later revision completed but never itself got an informative
    // verdict — it becomes the rollup target with nothing to report, so
    // the root must fall back to the verdict it already has. Both rows
    // are driven to `done` (rather than `in_review`) because the reported
    // defect is specifically Done-biased: it surfaces once a card reaches
    // Done and its terminal revision flips to `done` alongside it.
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'done' WHERE id IN (?1, ?2)",
            rusqlite::params![root_id, revision.id],
        )
        .unwrap();
    }

    observe_badge_head(&db, &root_id, "sha-root-findings");
    let tree = db.get_work_tree(&product_id).unwrap();
    let root_card = tree
        .chores
        .iter()
        .find(|c| c.id == root_id)
        .expect("root chore present");
    assert_eq!(
        root_card.ai_review_state.as_deref(),
        Some("reviewed_with_findings"),
        "the root must fall back to its own verdict when the terminal revision has none"
    );
    assert_eq!(
        root_card.ai_review_findings_revision_id.as_deref(),
        Some(followup_id),
        "the reveal target must be the root's own verdict's revision_task_id"
    );
}

/// `design`/`design_postmortem`/`investigation` kinds never get an initial
/// AI review (`should_enqueue_reviewer_for_primary` excludes them) — the
/// badge must read `review_not_required` regardless of status or any PR
/// state, re-derived from `tasks.kind` via the shared predicate rather than
/// a duplicated kind list.
#[test]
fn ai_review_state_is_review_not_required_for_kind_excluded_investigation() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-kind-excluded")).unwrap();
    let product = create_test_product(&db);
    let investigation = db
        .create_investigation(
            boss_protocol::CreateInvestigationInput::builder()
                .product_id(product.id.clone())
                .name("Root-cause investigation")
                .build(),
        )
        .unwrap();

    // Even sitting in Review with an open PR, an investigation is never
    // reviewable — the badge must say so, not read blank as if a review
    // simply hasn't run yet.
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![investigation.id, "https://github.com/spinyfin/mono/pull/6001"],
        )
        .unwrap();
    }

    let tree = db.get_work_tree(&product.id).unwrap();
    let card = tree
        .tasks
        .iter()
        .find(|t| t.id == investigation.id)
        .expect("investigation present");
    assert_eq!(card.ai_review_state.as_deref(), Some("review_not_required"));
    assert!(card.ai_review_findings_revision_id.is_none());
}

/// A `pr_review_died_without_findings` attention left `open` (e.g. the
/// auto-resolve on the next completed pass hasn't run for whatever reason)
/// must never suppress or otherwise influence the badge. The resolver reads
/// `pr_review_verdicts` only — it never queries `work_attention_items` — so
/// a later genuinely completed pass's verdict wins regardless of what the
/// stale attention says.
#[test]
fn ai_review_state_ignores_a_stale_open_pr_review_died_attention() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-stale-attention")).unwrap();
    let product_id = make_revision_product(&db, "stale-attention");
    let pr_url = "https://github.com/spinyfin/mono/pull/7001";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    db.create_attention_item(CreateAttentionItemInput {
        execution_id: None,
        work_item_id: Some(chore_id.clone()),
        kind: boss_engine_storage_values::attention_kinds::PR_REVIEW_DIED_ATTENTION_KIND.to_owned(),
        status: None,
        title: "Automated review died without findings — auto-refired".to_owned(),
        body_markdown: "test".to_owned(),
        resolved_at: None,
    })
    .unwrap();

    // A later pass actually completed clean — the attention above is
    // deliberately left `open` (not resolved) to prove it plays no role.
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        // See the matching comment in
        // `ai_review_state_rolls_up_from_last_completed_revision_on_chain_root`:
        // real code always finalizes the producing execution to `completed`
        // in the same transaction as the verdict.
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            &chore_id,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-clean".to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }

    observe_badge_head(&db, &chore_id, "sha-clean");
    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).expect("chore present");
    assert_eq!(
        card.ai_review_state.as_deref(),
        Some("reviewed_all_clear"),
        "a stale open pr_review_died_without_findings attention must never override the badge"
    );
}

/// A card with no `pr_review_verdicts` row at all for its id — the pass
/// simply has not completed yet — must render not reviewed. Absence of evidence
/// must never be promoted to "reviewed all clear."
#[test]
fn ai_review_state_is_not_reviewed_when_no_verdict_exists_for_the_current_head() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-no-verdict")).unwrap();
    let product_id = make_revision_product(&db, "no-verdict");
    let pr_url = "https://github.com/spinyfin/mono/pull/8001";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).expect("chore present");
    assert!(
        card.ai_review_state.as_deref() == Some("not_reviewed"),
        "no informative verdict must render as not reviewed, never inferred as clean or reviewing"
    );
}

/// A failed reviewer attempt is operational history, not a verdict. Once a
/// later pass completes, its durable verdict must still drive the card badge.
/// This specifically protects retry/recovery after reviewer-pool contention:
/// the failed execution remains queryable for diagnosis without hiding the
/// completed review from the board.
#[test]
fn ai_review_state_shows_completed_review_after_an_earlier_failed_attempt() {
    let db =
        crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-failed-then-completed")).unwrap();
    let product_id = make_revision_product(&db, "failed-then-completed");
    let chore_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/8101");

    let failed = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let completed = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
            rusqlite::params![failed.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![completed.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &completed.id,
            &chore_id,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-completed-after-retry".to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }

    observe_badge_head(&db, &chore_id, "sha-completed-after-retry");
    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).expect("chore present");
    assert_eq!(
        card.ai_review_state.as_deref(),
        Some("reviewed_all_clear"),
        "a completed review must show even when an earlier pr_review execution failed"
    );
}

/// A terminal failure does not itself establish that a review occurred. The
/// card remains not reviewed until a reviewer produces an informative verdict.
#[test]
fn ai_review_state_is_not_reviewed_when_every_review_attempt_failed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-only-failed")).unwrap();
    let product_id = make_revision_product(&db, "only-failed");
    let chore_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/8102");

    let failed = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'failed' WHERE id = ?1",
            rusqlite::params![failed.id],
        )
        .unwrap();
    }

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).expect("chore present");
    assert!(
        card.ai_review_state.as_deref() == Some("not_reviewed"),
        "failed pr_review executions must not be inferred as completed reviews"
    );
}

/// The "reviewing" state must track the existing `ai_reviewing` flag exactly
/// — this is a thin remap, not a second independent computation.
#[test]
fn ai_review_state_reviewing_matches_ai_reviewing_flag() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-reviewing")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "Has PR under review");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![chore.id, "https://github.com/spinyfin/mono/pull/9101"],
        )
        .unwrap();
    }
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &review.id,
        "worker-rev",
        "mono",
        "lease-rev",
        "mono-agent-001",
        "/tmp/mono-agent-001",
    )
    .unwrap();

    let tree = db.get_work_tree(&product.id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore.id).expect("chore present");
    assert!(
        card.ai_reviewing,
        "precondition: ai_reviewing must be set by the running pr_review"
    );
    assert_eq!(card.ai_review_state.as_deref(), Some("reviewing"));
}

#[test]
fn ai_review_state_marks_a_queued_reviewer_distinctly() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-queued")).unwrap();
    let product = create_test_product(&db);
    let chore = create_test_chore_manual(&db, product.id.clone(), "Queued AI review");
    db.update_work_item(
        &chore.id,
        WorkItemPatch {
            status: Some("active".to_owned()),
            pr_url: Some("https://github.com/spinyfin/mono/pull/9102".to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(chore.id.clone())
            .kind(ExecutionKind::PrReview)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap();

    let tree = db.get_work_tree(&product.id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore.id).expect("chore present");
    assert!(!card.ai_reviewing, "a queued reviewer has not started yet");
    assert_eq!(card.ai_review_state.as_deref(), Some("review_queued"));
}

/// A give-up supplies no review evidence, so a bound PR must explicitly
/// remain not reviewed rather than being treated as clean.
#[test]
fn ai_review_state_treats_gave_up_verdict_as_not_reviewed() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-gave-up")).unwrap();
    let product_id = make_revision_product(&db, "gave-up");
    let pr_url = "https://github.com/spinyfin/mono/pull/9201";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        // See the matching comment in
        // `ai_review_state_rolls_up_from_last_completed_revision_on_chain_root`:
        // real code always finalizes the producing execution to `completed`
        // in the same transaction as the verdict.
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            &chore_id,
            &crate::ReviewVerdictInput {
                head_sha: None,
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_GAVE_UP,
            },
        )
        .unwrap();
    }

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).expect("chore present");
    assert!(
        card.ai_review_state.as_deref() == Some("not_reviewed"),
        "gave_up must render as not reviewed, never as a clean pass"
    );
}

/// A revision held `active` pending its cycle root's review pass has NO
/// `pr_review` execution of its own — batch leaves are created against the
/// cycle root — so it must attribute the root's running pass to itself:
/// `ai_reviewing = true` / `ai_review_state = "reviewing"`. Without this a
/// held revision's Doing card shows no reviewing indicator at all while
/// reviewer workers run against its parent (observed live: a held revision
/// returned `ai_reviewing: null, ai_review_state: null` while three
/// `pr_review` workers ran against its parent).
#[test]
fn ai_reviewing_attributes_cycle_root_running_review_to_held_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-reviewing-held-revision")).unwrap();
    let product_id = make_revision_product(&db, "held-revision");
    let pr_url = "https://github.com/spinyfin/mono/pull/6001";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);

    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();
    // Simulate the revision's worker completing and the engine holding it
    // `active` pending review: `pr_flow.rs`'s `PendingReview` completion
    // target stamps the cycle root's `pr_url` onto the revision too.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![revision.id, pr_url],
        )
        .unwrap();

    // The cycle root's own `pr_review` execution is running — there is NO
    // execution against the revision itself.
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &review.id,
        "review-worker",
        "review-repo",
        "review-lease",
        "review-workspace",
        "/tmp/review-workspace",
    )
    .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let revision_card = tree
        .tasks
        .iter()
        .find(|t| t.id == revision.id)
        .expect("revision present");
    assert!(
        revision_card.ai_reviewing,
        "a held revision must attribute its cycle root's running review to itself"
    );
    assert_eq!(revision_card.ai_review_state.as_deref(), Some("reviewing"));
}

/// A held revision can also own a legacy reviewer. Its own running execution
/// must light the same badge even when the cycle root has no reviewer.
#[test]
fn ai_reviewing_attributes_own_running_review_to_held_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-reviewing-own-held-revision")).unwrap();
    let product_id = make_revision_product(&db, "own-held-revision");
    let pr_url = "https://github.com/spinyfin/mono/pull/6003";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);
    let checker = FakePrStateChecker::always(PrOpenState::Open);
    let revision = db.create_revision(revision_input(&root_id), &checker).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![revision.id, pr_url],
        )
        .unwrap();
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(revision.id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &review.id,
        "review-worker",
        "review-repo",
        "review-lease",
        "review-workspace",
        "/tmp/review-workspace",
    )
    .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.tasks.iter().find(|task| task.id == revision.id).unwrap();
    assert!(card.ai_reviewing);
    assert_eq!(card.ai_review_state.as_deref(), Some("reviewing"));
}

/// Same attribution as above, but for a residual pre-flatten-migration
/// nested revision (R2 -> R1 -> root) rather than a direct child of the
/// cycle root. `review_execution_target_id` must walk the FULL chain to the
/// true root — attributing R2's badge to its direct parent R1 (which has no
/// `pr_review` execution of its own either) would silently drop the
/// "reviewing" signal even while the root's reviewer is actually running.
#[test]
fn ai_reviewing_attributes_cycle_root_running_review_to_nested_held_revision() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-reviewing-nested-held-revision")).unwrap();
    let product_id = make_revision_product(&db, "nested-held-revision");
    let pr_url = "https://github.com/spinyfin/mono/pull/6002";
    let root_id = make_in_review_chore(&db, &product_id, pr_url);

    // R1: an ordinary direct child, not itself held for review (just the
    // intermediate hop the residual-nesting case requires).
    let r1_id = insert_revision_row(&db, &product_id, &root_id);
    // R2: nested under R1, not under the root — the pre-flatten-migration
    // shape. Held `active` pending review, exactly as the direct-child case
    // above.
    let r2_id = insert_revision_row(&db, &product_id, &r1_id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
            rusqlite::params![r2_id, pr_url],
        )
        .unwrap();

    // The cycle root's own `pr_review` execution is running — there is NO
    // execution against either revision.
    let review = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(root_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &review.id,
        "review-worker",
        "review-repo",
        "review-lease",
        "review-workspace",
        "/tmp/review-workspace",
    )
    .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let revision_card = tree
        .tasks
        .iter()
        .find(|t| t.id == r2_id)
        .expect("nested revision present");
    assert!(
        revision_card.ai_reviewing,
        "a nested held revision must attribute its review cycle root's running review to itself, \
         not just a direct child of the root"
    );
    assert_eq!(revision_card.ai_review_state.as_deref(), Some("reviewing"));
}

/// A parent already `in_review` with a completed (stale) verdict on record
/// AND a fresh `pr_review` execution running against it must report the
/// live `reviewing` state, not the stale verdict — a live pass in flight is
/// more relevant than history, exactly as already holds for an Active row
/// (see the `Active` arm's "any older verdict is ignored" rule).
#[test]
fn ai_review_state_prefers_live_reviewing_over_stale_verdict_when_in_review() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-in-review-live-over-stale"))
        .unwrap();
    let product_id = make_revision_product(&db, "in-review-live-over-stale");
    let pr_url = "https://github.com/spinyfin/mono/pull/6101";
    let chore_id = make_in_review_chore(&db, &product_id, pr_url);

    // An earlier pass already completed clean.
    let old_execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            rusqlite::params![old_execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &old_execution.id,
            &chore_id,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-old".to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }

    // A revision pushed a fresh commit; a new review pass is now running.
    let fresh = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.start_execution_run(
        &fresh.id,
        "review-worker",
        "review-repo",
        "review-lease",
        "review-workspace",
        "/tmp/review-workspace",
    )
    .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).expect("chore present");
    assert_eq!(
        card.status,
        TaskStatus::InReview,
        "starting the fresh pr_review must not move the row"
    );
    assert_eq!(
        card.ai_review_state.as_deref(),
        Some("reviewing"),
        "a live running pass must win over an older completed verdict"
    );
}

fn observe_badge_head(db: &WorkDb, root: &str, sha: &str) {
    db.connect().unwrap().execute(
        "UPDATE tasks SET pr_head_sha = ?2, ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
        rusqlite::params![root, sha],
    ).unwrap();
}

#[test]
fn ai_review_state_is_review_not_required_for_human_push_without_boss_producer() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-human-push")).unwrap();
    let product_id = make_revision_product(&db, "human-push");
    let chore_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/9301");
    let first = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&first.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &first.id,
            &chore_id,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-boss-1".to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }
    observe_badge_head(&db, &chore_id, "sha-human-2");

    let tree = db.get_work_tree(&product_id).unwrap();
    let card = tree.chores.iter().find(|c| c.id == chore_id).expect("chore present");
    assert_eq!(card.ai_review_state.as_deref(), Some("review_not_required"));
}

#[test]
fn ai_review_state_treats_gave_up_as_due_only_while_recovery_will_refire_it() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("ai-review-state-fresh-vs-exhausted-gave-up"))
        .unwrap();
    let product_id = make_revision_product(&db, "fresh-vs-exhausted-gave-up");
    let chore_id = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/9302");
    observe_badge_head(&db, &chore_id, "sha-gave-up");

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let insert_gave_up = |created_at: i64| {
        let exec = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore_id.clone())
                    .kind(ExecutionKind::PrReview)
                    .status(ExecutionStatus::Ready)
                    .build(),
            )
            .unwrap();
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed', created_at = ?2 WHERE id = ?1",
            rusqlite::params![exec.id, created_at.to_string()],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &exec.id,
            &chore_id,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-gave-up".to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_GAVE_UP,
            },
        )
        .unwrap();
    };

    // Fresh gave-up: under ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD -> recovery will re-fire.
    insert_gave_up(now);
    let fresh_tree = db.get_work_tree(&product_id).unwrap();
    let fresh_card = fresh_tree
        .chores
        .iter()
        .find(|c| c.id == chore_id)
        .expect("chore present");
    assert_eq!(fresh_card.ai_review_state.as_deref(), Some("not_reviewed"));

    // Exhausted gave-up: reaches ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD -> recovery will not re-fire.
    for offset in 1..crate::ORPHAN_REDISPATCH_CHURN_GUARD_THRESHOLD {
        insert_gave_up(now + offset);
    }
    let exhausted_tree = db.get_work_tree(&product_id).unwrap();
    let exhausted_card = exhausted_tree
        .chores
        .iter()
        .find(|c| c.id == chore_id)
        .expect("chore present");
    assert_eq!(exhausted_card.ai_review_state.as_deref(), Some("review_not_required"));
}

#[test]
fn mixed_board_with_empty_head_and_headless_owners_does_not_abort_fetch() {
    let db = crate::test_support::open_with_cached_schema(temp_db_path("mixed-board-headless-empty")).unwrap();
    let product_id = make_revision_product(&db, "mixed-board");
    let normal_owner = make_in_review_chore(&db, &product_id, "https://github.com/spinyfin/mono/pull/9303");
    observe_badge_head(&db, &normal_owner, "sha-normal");
    let clean_exec = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(normal_owner.clone())
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&clean_exec.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &clean_exec.id,
            &normal_owner,
            &crate::ReviewVerdictInput {
                head_sha: Some("sha-normal".to_owned()),
                findings_count: 0,
                revision_warranted: false,
                gate_outcome: crate::REVIEW_GATE_OUTCOME_COMPLETED_CLEAN,
            },
        )
        .unwrap();
    }

    let empty_head_owner = create_test_chore_manual(&db, product_id.clone(), "Empty head owner").id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = 'https://github.com/spinyfin/mono/pull/9304'
             WHERE id = ?1",
            [&empty_head_owner],
        )
        .unwrap();
    let headless_revision = create_test_chore_manual(&db, product_id.clone(), "Headless revision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = NULL, status = 'in_review',
                              pr_url = 'https://github.com/spinyfin/mono/pull/9305', pr_head_sha = ''
             WHERE id = ?1",
            [&headless_revision.id],
        )
        .unwrap();

    let caches = crate::board_caches::BoardCaches::default();
    let mut trace = boss_metrics::population_timing::PopulationTrace::new(
        product_id.clone(),
        "mixed-board",
        None,
        std::time::Instant::now(),
    );
    let cached = db.get_work_tree_cached(&product_id, &mut trace, &caches).unwrap();
    let uncached = db.get_work_tree(&product_id).unwrap();

    assert_eq!(
        uncached
            .chores
            .iter()
            .find(|c| c.id == normal_owner)
            .unwrap()
            .ai_review_state
            .as_deref(),
        Some("reviewed_all_clear")
    );
    assert_eq!(
        uncached
            .chores
            .iter()
            .find(|c| c.id == empty_head_owner)
            .unwrap()
            .ai_review_state
            .as_deref(),
        Some("not_reviewed")
    );
    assert_eq!(
        cached
            .chores
            .iter()
            .find(|c| c.id == normal_owner)
            .unwrap()
            .ai_review_state,
        uncached
            .chores
            .iter()
            .find(|c| c.id == normal_owner)
            .unwrap()
            .ai_review_state
    );
    assert_eq!(
        cached
            .chores
            .iter()
            .find(|c| c.id == empty_head_owner)
            .unwrap()
            .ai_review_state,
        uncached
            .chores
            .iter()
            .find(|c| c.id == empty_head_owner)
            .unwrap()
            .ai_review_state
    );
}
