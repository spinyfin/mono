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
        "UPDATE work_executions SET created_via = 'engine:revision-reconcile' WHERE id = '{}'",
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
