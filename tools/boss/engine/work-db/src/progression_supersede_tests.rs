use super::*;

fn setup(status: ExecutionStatus) -> (Fx, String, String, String, String) {
    let f = fx();
    let root = f.pr_item("Conflicting PR", "success");
    f.sql(&format!(
        "UPDATE tasks SET pr_mergeable_state = 'conflicting' WHERE id = '{root}'"
    ));
    let revision = f.revision_of(&root, "Waiting automatic revision", "todo");
    f.sql(&format!("UPDATE tasks SET created_via = 'progression:old', description = 'Keep the original fix', last_status_actor = 'progression' WHERE id = '{revision}'"));
    let execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&revision)
                .kind(ExecutionKind::RevisionImplementation)
                .status(status)
                .build(),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE work_executions SET created_via = '{}' WHERE id = '{}'",
        boss_protocol::CREATED_VIA_ENGINE_REVISION_RECONCILE,
        execution.id
    ));
    let run = f.run(&root, FINGERPRINT, STUCK);
    (f, root, revision, execution.id, run)
}

fn proposal(revision: &str) -> serde_json::Value {
    json!({"revision":revision, "reason":"Queued rebase has made no progress"})
}

#[test]
fn supersedes_pending_automatic_work_atomically_with_audit_and_bound() {
    for status in [
        ExecutionStatus::Queued,
        ExecutionStatus::Ready,
        ExecutionStatus::WaitingDependency,
    ] {
        let (f, root, revision, execution, run) = setup(status);
        let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
        assert_eq!(
            f.db.get_execution(&execution).unwrap().status,
            ExecutionStatus::Abandoned
        );
        let conn = f.db.connect().unwrap();
        let archived: String = conn
            .query_row("SELECT archived_reason FROM tasks WHERE id = ?1", [&revision], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(archived.contains("Queued rebase has made no progress"));
        drop(conn);
        let new = f.task(&replacement);
        assert_eq!(new.parent_task_id.as_deref(), Some(root.as_str()));
        assert!(new.description.contains("Keep the original fix"));
        assert!(
            new.created_via
                .starts_with(boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX)
        );
        assert_eq!(
            f.db.list_executions(Some(&replacement)).unwrap()[0].status,
            ExecutionStatus::Ready
        );
        assert_eq!(f.actions(&root)[0].0, "supersede_revision");
        let run = f.run(&root, FINGERPRINT, STUCK);
        assert!(
            f.refused(&run, ProposalKind::SupersedeRevision, proposal(&replacement))
                .contains("already applied")
        );
    }
}

#[test]
fn refuses_claimed_running_started_owner_and_unknown_work_without_changes() {
    for mutation in [
        "status = 'claimed'",
        "status = 'running'",
        "status = 'waiting_human'",
        "started_at = '123'",
        "pr_head_after = 'advanced'",
        "cube_workspace_id = 'workspace'",
        "cube_lease_id = 'lease'",
        "workspace_path = '/tmp/work'",
        "created_via = 'explicit-start'",
        "created_via = NULL",
        "status = 'completed'",
    ] {
        let (f, root, revision, execution, run) = setup(ExecutionStatus::WaitingDependency);
        f.sql(&format!(
            "UPDATE work_executions SET {mutation} WHERE id = '{execution}'"
        ));
        assert!(
            f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
                .contains("execution history"),
            "{mutation}"
        );
        assert_eq!(f.task(&revision).status, TaskStatus::Todo);
        assert!(f.actions(&root).is_empty());
    }
}

#[test]
fn refuses_owner_revision_holds_and_unrelated_chain() {
    for mutation in [
        "created_via = 'cli'",
        "created_via = 'attention_conflict_recovery:task_x'",
        "deferred = 1",
        "human_driven = 1",
        "blocked_reason = 'question_dismissed'",
    ] {
        let (f, _, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
        f.sql(&format!("UPDATE tasks SET {mutation} WHERE id = '{revision}'"));
        f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision));
        assert_eq!(f.task(&revision).status, TaskStatus::Todo);
    }
    let (f, _, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
    let other = f.pr_item("Other PR", "success");
    f.sql(&format!(
        "UPDATE tasks SET parent_task_id = '{other}' WHERE id = '{revision}'"
    ));
    assert!(
        f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
            .contains("chain")
    );
}

#[test]
fn replacement_reorders_same_pr_wait_but_preserves_external_prerequisite() {
    for external in [false, true] {
        let (f, root, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
        let gate = if external {
            f.chore("Required external work")
        } else {
            f.revision_of(&root, "Queued review fix", "todo")
        };
        f.sql(&format!(
            "INSERT INTO work_item_dependencies VALUES ('{revision}', '{gate}', 'blocks', '1')"
        ));
        let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
        let conn = f.db.connect().unwrap();
        let gates = deps::gating_prereqs_for(&conn, &replacement).unwrap();
        assert_eq!(gates.contains(&gate), external);
        if !external {
            assert!(deps::gating_prereqs_for(&conn, &gate).unwrap().contains(&replacement));
        }
    }
}

#[test]
fn failed_replacement_rolls_back_retirement_and_create_budget_is_enforced() {
    let (mut f, _, revision, execution, run) = setup(ExecutionStatus::WaitingDependency);
    f.checker = FakePrStateChecker::always(PrOpenState::ClosedUnmerged);
    f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    assert_eq!(f.task(&revision).status, TaskStatus::Todo);
    assert_eq!(
        f.db.get_execution(&execution).unwrap().status,
        ExecutionStatus::WaitingDependency
    );
    f.checker = FakePrStateChecker::always(PrOpenState::Open);
    f.db.set_metadata("progression.max_creates_per_item_window", "0")
        .unwrap();
    assert!(
        f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
            .contains("budget")
    );
}

#[test]
fn satisfied_external_prerequisites_do_not_prevent_supersession() {
    for status in ["done", "archived"] {
        let (f, _, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
        let gate = f.chore("Finished prerequisite");
        f.sql(&format!(
            "INSERT INTO work_item_dependencies VALUES ('{revision}', '{gate}', 'blocks', '1')"
        ));
        f.sql(&format!("UPDATE tasks SET status = '{status}' WHERE id = '{gate}'"));
        let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
        assert!(f.db.gating_prereqs_for(&replacement).unwrap().is_empty());
        assert_eq!(
            f.db.list_executions(Some(&replacement)).unwrap()[0].status,
            ExecutionStatus::Ready
        );
    }
}

#[test]
fn refuses_to_interrupt_a_live_or_claimed_external_dependent() {
    for status in [
        ExecutionStatus::Claimed,
        ExecutionStatus::Running,
        ExecutionStatus::WaitingHuman,
    ] {
        let (f, _, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
        let dependent = f.chore("Active dependent");
        f.sql(&format!(
            "INSERT INTO work_item_dependencies VALUES ('{dependent}', '{revision}', 'blocks', '1')"
        ));
        f.sql(&format!("UPDATE tasks SET status = 'active' WHERE id = '{dependent}'"));
        let writer =
            f.db.create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(&dependent)
                    .kind(ExecutionKind::ChoreImplementation)
                    .status(status)
                    .build(),
            )
            .unwrap();
        assert!(
            f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
                .contains("dependent")
        );
        assert_eq!(f.db.get_execution(&writer.id).unwrap().status, writer.status);
        assert_eq!(f.task(&dependent).status, TaskStatus::Active);
        assert_eq!(f.task(&revision).status, TaskStatus::Todo);
    }
}

#[test]
fn actual_revision_mint_is_eligible_but_an_owner_restart_of_it_is_not() {
    for owner_start in [false, true] {
        let f = fx();
        let root = f.pr_item("Conflicting PR", "success");
        f.sql(&format!(
            "UPDATE tasks SET pr_mergeable_state = 'conflicting' WHERE id = '{root}'"
        ));
        let run = f.run(&root, FINGERPRINT, STUCK);
        let revision = f.applied(&run, ProposalKind::Revise, json!({"brief":"Rebase the PR"}));
        // The first packet predated this revision. A subsequent progression
        // run captures it in its neighbourhood.
        let next = f.run(&root, "next-fingerprint", STUCK);
        if owner_start {
            let conn = f.db.connect().unwrap();
            crate::dispatch_helpers::request_execution_in_tx_with_pr_checker(
                &mut PendingEvents::new(),
                &conn,
                RequestExecutionInput::builder()
                    .work_item_id(&revision)
                    .explicit_start(true)
                    .build(),
                |_| false,
                "human",
                &f.checker,
            )
            .unwrap();
            drop(conn);
            assert!(
                f.refused(&next, ProposalKind::SupersedeRevision, proposal(&revision))
                    .contains("execution history")
            );
        } else {
            f.applied(&next, ProposalKind::SupersedeRevision, proposal(&revision));
        }
    }
}

#[test]
fn retired_automatic_wait_stays_archived_during_reconciliation() {
    let (f, _, revision, execution, run) = setup(ExecutionStatus::Cancelled);
    f.sql(&format!(
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'deliberate_park' WHERE id = '{revision}'"
    ));
    f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    f.db.reconcile_product_executions(&f.product).unwrap();
    assert_eq!(f.db.list_executions(Some(&revision)).unwrap().len(), 1);
    assert_eq!(
        f.db.get_execution(&execution).unwrap().status,
        ExecutionStatus::Cancelled
    );
}

#[test]
fn superseding_does_not_release_external_dependents_before_work_finishes() {
    let (f, _, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
    let dependent = f.chore("Needs the revision's work");
    f.sql(&format!(
        "INSERT INTO work_item_dependencies VALUES ('{dependent}', '{revision}', 'blocks', '1')"
    ));
    let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    let conn = f.db.connect().unwrap();
    assert!(
        deps::gating_prereqs_for(&conn, &dependent)
            .unwrap()
            .contains(&replacement)
    );
}

#[test]
fn accepts_engine_created_work_and_waits_for_a_live_sibling_without_stopping_it() {
    let (f, root, revision, _, _) = setup(ExecutionStatus::WaitingDependency);
    f.sql(&format!(
        "UPDATE tasks SET created_via = 'merge-conflict:attempt' WHERE id = '{revision}'"
    ));
    let sibling = f.revision_of(&root, "Live writer", "active");
    let writer =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&sibling)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    let run = f.run(&root, FINGERPRINT, STUCK);
    let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    assert_eq!(f.db.get_execution(&writer.id).unwrap().status, ExecutionStatus::Running);
    assert_eq!(
        f.db.list_executions(Some(&replacement)).unwrap()[0].status,
        ExecutionStatus::WaitingDependency
    );
    assert!(
        deps::gating_prereqs_for(&f.db.connect().unwrap(), &replacement)
            .unwrap()
            .contains(&sibling)
    );
}

#[test]
fn refuses_to_reorder_an_owner_conflict_recovery_sibling() {
    let (f, root, revision, _, _) = setup(ExecutionStatus::WaitingDependency);
    let sibling = f.revision_of(&root, "Owner recovery", "todo");
    f.sql(&format!(
        "UPDATE tasks SET created_via = 'attention_conflict_recovery:task_x' WHERE id = '{sibling}'"
    ));
    let writer =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&sibling)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE work_executions SET created_via = '{}' WHERE id = '{}'",
        boss_protocol::CREATED_VIA_ENGINE_REVISION_RECONCILE,
        writer.id
    ));
    let run = f.run(&root, FINGERPRINT, STUCK);
    assert!(
        f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
            .contains("rebase ordering")
    );
    assert_eq!(f.task(&revision).status, TaskStatus::Todo);
}

#[test]
fn refuses_to_reorder_an_owner_started_sibling() {
    let (f, root, revision, _, _) = setup(ExecutionStatus::WaitingDependency);
    let sibling = f.revision_of(&root, "Owner's queued writer", "todo");
    let writer =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&sibling)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE work_executions SET created_via = 'explicit-start' WHERE id = '{}'",
        writer.id
    ));
    let run = f.run(&root, FINGERPRINT, STUCK);
    assert!(
        f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
            .contains("rebase ordering")
    );
    assert_eq!(f.db.get_execution(&writer.id).unwrap().status, ExecutionStatus::Ready);
    assert_eq!(f.task(&revision).status, TaskStatus::Todo);
}

#[test]
fn refuses_an_open_progression_revision_other_than_the_target() {
    let (f, root, revision, _, _) = setup(ExecutionStatus::WaitingDependency);
    f.sql(&format!(
        "UPDATE tasks SET created_via = 'merge-conflict:attempt' WHERE id = '{revision}'"
    ));
    let run = f.run(&root, "revise-first", STUCK);
    f.applied(&run, ProposalKind::Revise, json!({"brief":"Unstick the PR"}));
    let next = f.run(&root, FINGERPRINT, STUCK);
    assert!(
        f.refused(&next, ProposalKind::SupersedeRevision, proposal(&revision))
            .contains("open progression revision")
    );
    assert_eq!(f.task(&revision).status, TaskStatus::Todo);
}

#[test]
fn refuses_superseding_a_rebase_replacement_from_a_run_on_the_revision() {
    let (f, _, revision, _, _) = setup(ExecutionStatus::WaitingDependency);
    let on_revision = f.run(&revision, FINGERPRINT, STUCK);
    let replacement = f.applied(&on_revision, ProposalKind::SupersedeRevision, proposal(&revision));
    assert!(
        f.task(&replacement)
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX)
    );
    let next = f.run(&replacement, "next-fingerprint", STUCK);
    assert!(
        f.refused(&next, ProposalKind::SupersedeRevision, proposal(&replacement))
            .contains("rebase replacement")
    );
}

#[test]
fn skips_archived_dependents_and_keeps_live_gates() {
    let (f, _, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
    let live = f.chore("Needs the revision's work");
    let dead = f.chore("Already archived dependent");
    f.sql(&format!(
        "INSERT INTO work_item_dependencies VALUES ('{live}', '{revision}', 'blocks', '1');
         INSERT INTO work_item_dependencies VALUES ('{dead}', '{revision}', 'blocks', '1');
         UPDATE tasks SET status = 'archived', deleted_at = '1' WHERE id = '{dead}'"
    ));
    let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    let conn = f.db.connect().unwrap();
    assert!(deps::gating_prereqs_for(&conn, &live).unwrap().contains(&replacement));
    assert!(!deps::gating_prereqs_for(&conn, &dead).unwrap().contains(&replacement));
}

#[test]
fn review_findings_follow_the_replacement_through_implementation() {
    let (f, root, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
    let pr_url = f.task(&root).pr_url.clone().unwrap();
    f.sql(&format!(
        "UPDATE tasks SET created_via = 'pr_review:exec_review', description = '### [high] Unchecked index
Keep the original fix' WHERE id = '{revision}'"
    ));
    let review =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&root)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE work_executions SET pr_url = '{pr_url}' WHERE id = '{}';
         INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, head_sha, findings_count, revision_warranted, gate_outcome, revision_task_id, created_at)
         VALUES ('verdict_supersede', '{}', '{root}', 'head-one', 1, 1, 'completed_with_findings', '{revision}', '1')",
        review.id, review.id
    ));
    let before = f.db.review_guide_findings(&root, &pr_url).unwrap().unwrap();
    assert!(before.addendum_markdown.contains("in progress"));
    let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    let linked: String =
        f.db.connect()
            .unwrap()
            .query_row(
                "SELECT revision_task_id FROM pr_review_verdicts WHERE id = 'verdict_supersede'",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert_eq!(linked, replacement);
    let after = f.db.review_guide_findings(&root, &pr_url).unwrap().unwrap();
    let label = boss_protocol::short_id_label(f.task(&replacement).short_id).unwrap();
    assert!(after.addendum_markdown.contains("in progress"));
    assert!(after.addendum_markdown.contains(&format!("ID {label}")));
    f.sql(&format!(
        "UPDATE tasks SET status = 'in_review' WHERE id = '{replacement}';
         INSERT INTO pr_review_guide_source_series
           (id, root_task_id, canonical_pr_url, latest_observation_sequence, created_at, updated_at)
           VALUES ('series_supersede', '{root}', '{pr_url}', 1, '1', '1');
         INSERT INTO pr_review_guide_source_comparisons
           (id, series_id, observation_sequence, observed_base_sha, merge_base_sha, head_sha,
            trigger, packet_hash, complete, captured_at)
           VALUES ('cmp_supersede', 'series_supersede', 1, 'base', 'base', 'head-one',
                   'creation', 'hash', 1, '1');
         INSERT INTO pr_review_guide_attempts
           (id, series_id, comparison_id, request_epoch, ordinal, status, prompt_version, created_at)
           VALUES ('att_supersede', 'series_supersede', 'cmp_supersede', 0, 1, 'succeeded', 'v1', '1');
         INSERT INTO pr_review_guide_versions
           (id, series_id, comparison_id, attempt_id, markdown, raw_output, content_hash,
            prompt_version, generated_at)
           VALUES ('ver_supersede', 'series_supersede', 'cmp_supersede', 'att_supersede',
                   '# Guide', 'raw', 'hash', 'v1', '1');
         UPDATE pr_review_guide_source_series SET readable_version_id = 'ver_supersede'
           WHERE id = 'series_supersede'"
    ));
    f.db.record_review_guide_revision_head(&root, &pr_url, "head-one", &replacement, 1)
        .unwrap();
    let resolved = f.db.review_guide_findings(&root, &pr_url).unwrap().unwrap();
    assert!(resolved.addendum_markdown.contains("resolved in published guide"));
}

#[test]
fn owner_start_of_a_reused_progression_row_refuses_supersede() {
    let (f, _, revision, execution, run) = setup(ExecutionStatus::WaitingDependency);
    f.sql(&format!(
        "UPDATE work_executions SET created_via = 'progression:exec_prior' WHERE id = '{execution}'"
    ));
    let conn = f.db.connect().unwrap();
    crate::dispatch_helpers::request_execution_in_tx_with_pr_checker(
        &mut PendingEvents::new(),
        &conn,
        RequestExecutionInput::builder()
            .work_item_id(&revision)
            .explicit_start(true)
            .build(),
        |_| false,
        "human",
        &f.checker,
    )
    .unwrap();
    let (stamp, owner_started): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT created_via, owner_started_at FROM work_executions WHERE id = ?1",
            [&execution],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(conn);
    assert_eq!(stamp.as_deref(), Some("progression:exec_prior"));
    assert!(owner_started.is_some());
    assert!(
        f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
            .contains("execution history")
    );
    assert_eq!(f.task(&revision).status, TaskStatus::Todo);
    assert_eq!(f.db.get_execution(&execution).unwrap().status, ExecutionStatus::Ready);
}

#[test]
fn owner_start_of_a_reused_progression_sibling_refuses_rebase_ordering() {
    let (f, root, revision, _, _) = setup(ExecutionStatus::WaitingDependency);
    let sibling = f.revision_of(&root, "Owner's queued writer", "todo");
    f.sql(&format!(
        "UPDATE tasks SET created_via = 'progression:old', last_status_actor = 'progression' WHERE id = '{sibling}'"
    ));
    let writer =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&sibling)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE work_executions SET created_via = 'progression:exec_prior' WHERE id = '{}'",
        writer.id
    ));
    let conn = f.db.connect().unwrap();
    crate::dispatch_helpers::request_execution_in_tx_with_pr_checker(
        &mut PendingEvents::new(),
        &conn,
        RequestExecutionInput::builder()
            .work_item_id(&sibling)
            .explicit_start(true)
            .build(),
        |_| false,
        "human",
        &f.checker,
    )
    .unwrap();
    drop(conn);
    let run = f.run(&root, FINGERPRINT, STUCK);
    assert!(
        f.refused(&run, ProposalKind::SupersedeRevision, proposal(&revision))
            .contains("rebase ordering")
    );
    assert_eq!(f.db.get_execution(&writer.id).unwrap().status, ExecutionStatus::Ready);
    assert_eq!(f.task(&revision).status, TaskStatus::Todo);
}

#[test]
fn self_supersede_charges_the_chain_root_after_the_target_is_archived() {
    let (f, root, revision, _, _) = setup(ExecutionStatus::WaitingDependency);
    let on_revision = f.run(&revision, FINGERPRINT, STUCK);
    let replacement = f.applied(&on_revision, ProposalKind::SupersedeRevision, proposal(&revision));
    assert_eq!(f.actions(&root)[0].0, "supersede_revision");
    assert!(f.actions(&revision).is_empty());
    f.sql(&format!(
        "UPDATE tasks SET status = 'archived', deleted_at = '1' WHERE id = '{replacement}'"
    ));
    let next = f.revision_of(&root, "Later automatic revision", "todo");
    f.sql(&format!(
        "UPDATE tasks SET created_via = 'progression:old', last_status_actor = 'progression' WHERE id = '{next}'"
    ));
    let next_execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&next)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE work_executions SET created_via = '{}' WHERE id = '{}'",
        boss_protocol::CREATED_VIA_ENGINE_REVISION_RECONCILE,
        next_execution.id
    ));
    let same_fp = f.run(&next, FINGERPRINT, STUCK);
    assert!(
        f.refused(&same_fp, ProposalKind::SupersedeRevision, proposal(&next))
            .contains("already applied")
    );
    f.sql(&format!(
        "UPDATE tasks SET status = 'archived', deleted_at = '1' WHERE id = '{next}'"
    ));
    f.db.set_metadata("progression.max_creates_per_item_window", "1")
        .unwrap();
    let other = f.revision_of(&root, "Third automatic revision", "todo");
    f.sql(&format!(
        "UPDATE tasks SET created_via = 'merge-conflict:attempt', last_status_actor = 'progression' WHERE id = '{other}'"
    ));
    let other_execution =
        f.db.create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&other)
                .kind(ExecutionKind::RevisionImplementation)
                .status(ExecutionStatus::WaitingDependency)
                .build(),
        )
        .unwrap();
    f.sql(&format!(
        "UPDATE work_executions SET created_via = '{}' WHERE id = '{}'",
        boss_protocol::CREATED_VIA_ENGINE_REVISION_RECONCILE,
        other_execution.id
    ));
    let other_run = f.run(&other, "other-fingerprint", STUCK);
    assert!(
        f.refused(&other_run, ProposalKind::SupersedeRevision, proposal(&other))
            .contains("budget")
    );
}

#[test]
fn replacement_keeps_effort_model_driver_and_reasoning() {
    let (f, _, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
    f.sql(&format!(
        "UPDATE tasks SET effort_level = 'large', model_override = 'grok-4', driver = 'codex', reasoning = 'investigation' WHERE id = '{revision}'"
    ));
    let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    let new = f.task(&replacement);
    assert_eq!(new.effort_level, Some(EffortLevel::Large));
    assert_eq!(new.model_override.as_deref(), Some("grok-4"));
    assert_eq!(new.driver.as_deref(), Some("codex"));
    assert_eq!(new.reasoning, Some(ReasoningMode::Investigation));
}

fn open_revisions_with_prefix(f: &Fx, root: &str, prefix: &str) -> i64 {
    let glob = format!("{prefix}*");
    f.db.connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks
              WHERE parent_task_id = ?1 AND kind = 'revision'
                AND deleted_at IS NULL
                AND status NOT IN ('done', 'archived')
                AND created_via GLOB ?2",
            rusqlite::params![root, glob],
            |row| row.get(0),
        )
        .unwrap()
}

fn linked_conflict_revision(f: &Fx, id: &str) -> String {
    f.db.connect()
        .unwrap()
        .query_row(
            "SELECT revision_task_id FROM conflict_resolutions WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
}

fn linked_ci_revision(f: &Fx, id: &str) -> String {
    f.db.connect()
        .unwrap()
        .query_row(
            "SELECT revision_task_id FROM ci_remediations WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn conflict_trigger_ledger_follows_the_replacement() {
    let (f, root, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
    let pr_url = f.task(&root).pr_url.clone().unwrap();
    f.sql(&format!(
        "UPDATE tasks SET created_via = '{}crz_seed' WHERE id = '{revision}'",
        boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX
    ));
    let attempt =
        f.db.insert_conflict_resolution(
            crate::ConflictResolutionInsertInput::builder()
                .product_id(&f.product)
                .work_item_id(&root)
                .pr_url(&pr_url)
                .pr_number(100)
                .head_branch("feature")
                .base_branch("main")
                .build(),
        )
        .unwrap()
        .expect("pending conflict attempt");
    f.sql(&format!(
        "UPDATE conflict_resolutions SET revision_task_id = '{revision}' WHERE id = '{}'",
        attempt.id
    ));
    let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    assert_eq!(linked_conflict_revision(&f, &attempt.id), replacement);
    assert!(f.db.is_conflict_revision_running_or_queued(&replacement).unwrap());
    assert!(!f.db.is_conflict_revision_running_or_queued(&revision).unwrap());
    assert!(f.db.has_live_conflict_revision_for_pr(&pr_url).unwrap());
    assert_eq!(
        open_revisions_with_prefix(&f, &root, boss_protocol::CREATED_VIA_MERGE_CONFLICT_PREFIX),
        0
    );
    assert!(
        f.task(&replacement)
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX)
    );
}

#[test]
fn ci_trigger_ledger_follows_the_replacement() {
    let (f, root, revision, _, run) = setup(ExecutionStatus::WaitingDependency);
    let pr_url = f.task(&root).pr_url.clone().unwrap();
    f.sql(&format!(
        "UPDATE tasks SET created_via = '{}cir_seed' WHERE id = '{revision}'",
        boss_protocol::CREATED_VIA_CI_FIX_PREFIX
    ));
    let attempt =
        f.db.insert_ci_remediation(
            crate::CiRemediationInsertInput::builder()
                .product_id(&f.product)
                .work_item_id(&root)
                .pr_url(&pr_url)
                .pr_number(100)
                .head_branch("feature")
                .head_sha_at_trigger("head-one")
                .attempt_kind("fix")
                .consumes_budget(1)
                .failed_checks("[]")
                .failure_kind("pr_branch_ci")
                .build(),
        )
        .unwrap()
        .expect("pending ci attempt");
    f.sql(&format!(
        "UPDATE ci_remediations SET revision_task_id = '{revision}' WHERE id = '{}'",
        attempt.id
    ));
    let replacement = f.applied(&run, ProposalKind::SupersedeRevision, proposal(&revision));
    assert_eq!(linked_ci_revision(&f, &attempt.id), replacement);
    let live =
        f.db.active_ci_remediation_for_work_item(&root)
            .unwrap()
            .expect("pending ci attempt stays active");
    assert_eq!(live.revision_task_id.as_deref(), Some(replacement.as_str()));
    assert!(f.db.is_conflict_revision_running_or_queued(&replacement).unwrap());
    assert!(!f.db.is_conflict_revision_running_or_queued(&revision).unwrap());
    assert_eq!(
        open_revisions_with_prefix(&f, &root, boss_protocol::CREATED_VIA_CI_FIX_PREFIX),
        0
    );
    assert!(
        f.task(&replacement)
            .created_via
            .starts_with(boss_protocol::CREATED_VIA_PROGRESSION_REBASE_PREFIX)
    );
}
