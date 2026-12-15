use super::*;
use crate::test_support::{create_test_chore_manual, create_test_product};

const PR: &str = "https://github.com/example/repo/pull/42";

fn fixture(enabled: bool) -> (WorkDb, String) {
    let db = WorkDb::open(PathBuf::from(":memory:")).unwrap();
    db.set_attention_signal_clears(enabled).unwrap();
    let product = create_test_product(&db);
    let item = create_test_chore_manual(&db, product.id, "Signal clearing").id;
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, pr_head_sha = 'head' WHERE id = ?1",
            params![item, PR],
        )
        .unwrap();
    (db, item)
}

fn execution(db: &WorkDb, item: &str, kind: ExecutionKind) -> String {
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(item)
            .kind(kind)
            .status(ExecutionStatus::Ready)
            .build(),
    )
    .unwrap()
    .id
}

fn signal(db: &WorkDb, item: &str, kind: &str, execution_scoped: bool) -> String {
    let execution = execution_scoped.then(|| execution(db, item, ExecutionKind::ChoreImplementation));
    db.create_attention_item(
        CreateAttentionItemInput::builder()
            .maybe_work_item_id((!execution_scoped).then_some(item))
            .maybe_execution_id(execution)
            .kind(kind)
            .title("Signal")
            .body_markdown("Original evidence.")
            .build(),
    )
    .unwrap()
    .id
}

fn assert_signal(db: &WorkDb, id: &str, resolved: bool) -> String {
    let item = query_attention_item(&db.connect().unwrap(), id).unwrap().unwrap();
    assert_eq!(item.status, if resolved { "resolved" } else { "open" }, "{id}");
    assert_eq!(item.resolved_at.is_some(), resolved);
    assert!(item.body_markdown.starts_with("Original evidence."));
    item.body_markdown
}

fn start(db: &WorkDb, id: &str) {
    db.start_execution_run(id, "agent", "repo", "lease", "workspace", "/tmp/signal-clears")
        .unwrap();
}

#[test]
fn later_review_clears_both_scopes_across_the_revision_chain_only_when_enabled() {
    for enabled in [false, true] {
        let (db, root) = fixture(enabled);
        let product = query_task(&db.connect().unwrap(), &root).unwrap().unwrap().product_id;
        let revision = create_test_chore_manual(&db, product, "Revision").id;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
                params![revision, root],
            )
            .unwrap();
        let signals: Vec<_> = [false, true]
            .into_iter()
            .map(|scope| signal(&db, &revision, PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND, scope))
            .collect();
        let ci = signal(&db, &root, CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, false);
        let review = execution(&db, &root, ExecutionKind::PrReview);
        db.reconcile_stale_attention_signals().unwrap();
        for id in &signals {
            assert_signal(&db, id, false);
        }
        start(&db, &review);
        for id in &signals {
            assert_signal(&db, id, enabled);
        }
        assert_signal(&db, &ci, false);
    }
}

#[test]
fn review_evidence_must_postdate_the_last_raise_and_be_a_real_review() {
    let (db, item) = fixture(true);
    let id = signal(&db, &item, PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND, false);
    let implementation = execution(&db, &item, ExecutionKind::ChoreImplementation);
    start(&db, &implementation);
    db.reconcile_stale_attention_signals().unwrap();
    assert_signal(&db, &id, false);
    let review = execution(&db, &item, ExecutionKind::PrReview);
    // A previously started review cannot clear a re-raised hold.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_attention_items SET created_at = '1', last_raised_at = '9999999999' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    start(&db, &review);
    db.reconcile_stale_attention_signals().unwrap();
    assert_signal(&db, &id, false);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_attention_items SET last_raised_at = '1' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    // A bookkeeping run from a failure before launch supplies no evidence.
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET started_at = NULL WHERE id = ?1", [&review])
        .unwrap();
    db.reconcile_stale_attention_signals().unwrap();
    assert_signal(&db, &id, false);
    db.connect()
        .unwrap()
        .execute("UPDATE work_executions SET started_at = '2' WHERE id = ?1", [&review])
        .unwrap();
    assert_eq!(db.reconcile_stale_attention_signals().unwrap().attentions_resolved, 1);
    assert_signal(&db, &id, true);
    assert_eq!(db.reconcile_stale_attention_signals().unwrap().attentions_resolved, 0);
}

#[test]
fn item_end_clears_only_the_two_opted_in_kinds_and_preserves_flag_off_behavior() {
    for enabled in [false, true] {
        for ending in ["done", "archived", "deleted"] {
            for scoped in [false, true] {
                let (db, item) = fixture(enabled);
                let cycle = signal(&db, &item, PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND, scoped);
                let ci = signal(&db, &item, CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, scoped);
                let unrelated = signal(&db, &item, PR_REVIEW_BATCH_STALE_ATTENTION_KIND, scoped);
                if ending == "deleted" {
                    db.connect()
                        .unwrap()
                        .execute("UPDATE tasks SET deleted_at = '100' WHERE id = ?1", [&item])
                        .unwrap();
                } else {
                    db.connect()
                        .unwrap()
                        .execute("UPDATE tasks SET status = ?2 WHERE id = ?1", params![item, ending])
                        .unwrap();
                }
                assert_signal(&db, &cycle, enabled);
                assert_signal(&db, &ci, enabled);
                assert_signal(&db, &unrelated, false);
                db.reconcile_stale_attention_signals().unwrap();
                assert_signal(&db, &cycle, enabled);
                assert_signal(&db, &ci, enabled);
            }
        }
    }
}

#[test]
fn terminal_item_backstop_handles_existing_rows_after_enable() {
    let (db, item) = fixture(false);
    let id = signal(&db, &item, CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, true);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&item])
        .unwrap();
    db.reconcile_stale_attention_signals().unwrap();
    assert_signal(&db, &id, false);
    db.set_attention_signal_clears(true).unwrap();
    assert_eq!(db.reconcile_stale_attention_signals().unwrap().attentions_resolved, 1);
    assert_signal(&db, &id, true);
}

#[test]
fn pr_merge_and_close_clear_cycle_holds_with_the_flag_on() {
    for enabled in [false, true] {
        for merged in [false, true] {
            for human_driven in [false, true] {
                let (db, item) = fixture(enabled);
                db.connect()
                    .unwrap()
                    .execute(
                        "UPDATE tasks SET human_driven = ?2 WHERE id = ?1",
                        params![item, human_driven],
                    )
                    .unwrap();
                let ids: Vec<_> = [false, true]
                    .into_iter()
                    .map(|scope| signal(&db, &item, PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND, scope))
                    .collect();
                if merged {
                    db.mark_chore_pr_merged(&item, PR).unwrap();
                } else {
                    db.mark_chore_pr_closed_unmerged(&item, PR).unwrap();
                }
                if human_driven {
                    assert_eq!(
                        query_task(&db.connect().unwrap(), &item).unwrap().unwrap().status,
                        TaskStatus::InReview
                    );
                }
                for id in ids {
                    assert_signal(&db, &id, enabled);
                }
            }
        }
    }
}

#[test]
fn owner_budget_retry_clears_exhaustion_and_records_actor_only_when_enabled() {
    for enabled in [false, true] {
        let (db, item) = fixture(enabled);
        for _ in 0..3 {
            db.increment_ci_attempts_used(&item).unwrap();
        }
        db.mark_chore_blocked_ci_failure_exhausted(&item, PR).unwrap();
        let ids: Vec<_> = [false, true]
            .into_iter()
            .map(|scope| signal(&db, &item, CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, scope))
            .collect();
        let (budget, was_exhausted) = db.retry_ci_remediation_for_work_item(&item).unwrap().unwrap();
        assert_eq!(budget.used, 0);
        assert!(was_exhausted);
        for id in ids {
            let body = assert_signal(&db, &id, enabled);
            assert_eq!(body.contains("CI retried by owner."), enabled);
        }
    }
}

#[test]
fn an_observation_of_another_pr_does_not_clear_the_current_cycle_hold() {
    let (db, item) = fixture(true);
    let id = signal(&db, &item, PR_REVIEW_CYCLE_BOUND_ATTENTION_KIND, false);
    db.mark_chore_pr_merged(&item, "https://github.com/example/repo/pull/99")
        .unwrap();
    assert_signal(&db, &id, false);
    db.mark_chore_pr_closed_unmerged(&item, "https://github.com/example/repo/pull/99")
        .unwrap();
    assert_signal(&db, &id, false);
}

#[test]
fn current_head_green_clears_exhaustion_without_resetting_the_budget() {
    for enabled in [false, true] {
        let (db, item) = fixture(enabled);
        db.increment_ci_attempts_used(&item).unwrap();
        let id = signal(&db, &item, CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, true);
        for state in ["failure", "in_progress", "unknown", "success"] {
            db.update_task_pr_poll_state(
                &item,
                PrPollStateInput {
                    ci_required_state: state,
                    pr_head_sha: Some("head"),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_signal(&db, &id, enabled && state == "success");
        }
        assert_eq!(db.get_ci_attempts_used(&item).unwrap(), 1);
    }
}

#[test]
fn old_or_unknown_head_green_is_not_clearing_evidence() {
    let (db, item) = fixture(true);
    db.update_task_pr_poll_state(
        &item,
        PrPollStateInput {
            ci_required_state: "success",
            pr_head_sha: Some("old"),
            ..Default::default()
        },
    )
    .unwrap();
    let id = signal(&db, &item, CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, false);
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET pr_head_sha = 'new' WHERE id = ?1", [&item])
        .unwrap();
    assert_eq!(
        ci_green(&db.connect().unwrap(), &item, Some("old"), "success").unwrap(),
        0
    );
    db.update_task_pr_poll_state(
        &item,
        PrPollStateInput {
            ci_required_state: "success",
            ..Default::default()
        },
    )
    .unwrap();
    assert_signal(&db, &id, false);
}

#[test]
fn item_end_migration_upgrades_without_clearing_until_enabled() {
    let (db, item) = fixture(false);
    db.connect()
        .unwrap()
        .execute_batch("DROP TRIGGER attention_signal_item_ended")
        .unwrap();
    let id = signal(&db, &item, CI_REMEDIATION_EXHAUSTED_ATTENTION_KIND, false);
    migrate(&db.connect().unwrap()).unwrap();
    migrate(&db.connect().unwrap()).unwrap();
    assert_signal(&db, &id, false);
    db.set_attention_signal_clears(true).unwrap();
    let conn = db.connect().unwrap();
    conn.execute_batch("BEGIN").unwrap();
    conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&item])
        .unwrap();
    assert_eq!(query_attention_item(&conn, &id).unwrap().unwrap().status, "resolved");
    conn.execute_batch("ROLLBACK").unwrap();
    drop(conn);
    assert_signal(&db, &id, false);
}
