//! Wait-root walk: a 3-level chain ending at a mergeable PR, a chain ending
//! at a running run, multiple roots, and a cycle.
use super::*;
use crate::wait_root;
use crate::{PrOpenState, PrStateChecker};
use boss_protocol::{
    AddDependencyInput, CreateChoreInput, CreateExecutionInput, CreateProductInput, CreateRevisionInput, ExecutionKind,
    ExecutionStatus, NEXT_ACTOR_BOSS, NEXT_ACTOR_EXTERNAL, NEXT_ACTOR_HUMAN,
};

struct OpenPrChecker;
impl PrStateChecker for OpenPrChecker {
    fn check(&self, _pr_url: &str) -> Result<PrOpenState> {
        Ok(PrOpenState::Open)
    }
}

fn product(db: &WorkDb, name: &str) -> String {
    db.create_product(CreateProductInput {
        name: name.to_owned(),
        repo_remote_url: Some("https://github.com/spinyfin/mono.git".to_owned()),
        ..Default::default()
    })
    .unwrap()
    .id
}

fn chore(db: &WorkDb, product_id: &str, name: &str) -> Task {
    db.create_chore(
        CreateChoreInput::builder()
            .product_id(product_id)
            .name(name)
            .autostart(false)
            .build(),
    )
    .unwrap()
}

fn revision(db: &WorkDb, parent_id: &str, name: &str) -> Task {
    db.create_revision(
        CreateRevisionInput::builder()
            .parent_task_id(parent_id)
            .name(name)
            .description(name)
            .autostart(false)
            .build(),
        &OpenPrChecker,
    )
    .unwrap()
}

fn set_in_review(db: &WorkDb, id: &str, pr_url: &str, ci: &str, mergeable: &str) {
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, ci_required_state = ?3,
                    pr_mergeable_state = ?4, pr_head_sha = 'head' WHERE id = ?1",
            rusqlite::params![id, pr_url, ci, mergeable],
        )
        .unwrap();
}

fn block_on(db: &WorkDb, dependent: &str, prerequisite: &str) {
    db.add_dependency(AddDependencyInput {
        dependent: dependent.to_owned(),
        prerequisite: prerequisite.to_owned(),
        relation: Some("blocks".to_owned()),
    })
    .unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
            [dependent],
        )
        .unwrap();
}

fn findings_verdict(db: &WorkDb, owner: &str, revision_id: &str) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(owner)
                .kind(ExecutionKind::PrReview)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE work_executions SET status = 'completed' WHERE id = ?1",
            [&execution.id],
        )
        .unwrap();
        WorkDb::insert_review_verdict_in_tx(
            &conn,
            &execution.id,
            owner,
            &crate::ReviewVerdictInput {
                head_sha: Some("head".to_owned()),
                findings_count: 2,
                revision_warranted: true,
                gate_outcome: "completed_with_findings",
            },
        )
        .unwrap();
    }
    db.set_review_verdict_revision_task_id(&execution.id, revision_id)
        .unwrap();
}

fn runtime_of<'a>(tree: &'a boss_protocol::WorkTree, id: &str) -> &'a TaskRuntime {
    tree.task_runtimes
        .iter()
        .find(|rt| rt.work_item_id == id)
        .unwrap_or_else(|| panic!("{id} missing from board runtimes"))
}

fn card<'a>(tree: &'a boss_protocol::WorkTree, id: &str) -> &'a Task {
    tree.chores
        .iter()
        .chain(tree.tasks.iter())
        .find(|t| t.id == id)
        .unwrap_or_else(|| panic!("{id} missing from board"))
}

/// Review card waits on a findings revision that is itself blocked on a
/// mergeable PR: the card names the mergeable PR and says the person acts next.
#[test]
fn three_level_chain_ending_at_mergeable_pr_is_your_move() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root mergeable");
    let parent = chore(&db, &product_id, "Parent review card");
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/4323",
        "success",
        "mergeable",
    );
    let findings = revision(&db, &parent.id, "Fix review findings");
    let dep = chore(
        &db,
        &product_id,
        "Check design_investigation_model in effort compatibility test",
    );
    set_in_review(
        &db,
        &dep.id,
        "https://github.com/spinyfin/mono/pull/4339",
        "success",
        "mergeable",
    );
    block_on(&db, &findings.id, &dep.id);
    findings_verdict(&db, &parent.id, &findings.id);

    let tree = db.get_work_tree(&product_id).unwrap();
    let rt = runtime_of(&tree, &parent.id);
    assert_eq!(rt.dispatch_wait_reason.as_deref(), Some("revision_pending"));
    assert_eq!(
        rt.dispatch_wait_label.as_deref(),
        Some("Waiting for mono#4339 to merge. Your move, on that card: press Merge.")
    );
    assert_eq!(rt.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    let blocker = rt.dispatch_wait_blocker.as_ref().expect("root blocker");
    assert_eq!(blocker.work_item_id, dep.id);
    assert_eq!(blocker.pr_label.as_deref(), Some("mono#4339"));
    assert_eq!(blocker.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert!(
        rt.wait_chain.iter().any(|hop| hop.work_item_id == findings.id),
        "chain should name the findings revision hop: {:?}",
        rt.wait_chain
    );
    assert!(
        rt.wait_chain.iter().any(|hop| hop.work_item_id == dep.id),
        "chain should end at the mergeable PR: {:?}",
        rt.wait_chain
    );

    let parent_card = card(&tree, &parent.id);
    let rev_status = parent_card
        .in_progress_revision_status
        .as_ref()
        .expect("parent carries revision status");
    assert_eq!(rev_status.summary, "Waiting for mono#4339 to merge");
    assert_eq!(
        rev_status.next_step.as_deref(),
        Some("Your move, on that card: press Merge.")
    );
    assert_eq!(rev_status.detail.as_deref(), Some("Via: Fix review findings"));
    assert_eq!(rev_status.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
}

/// Review card waits on a findings revision that is actually running: name
/// that revision and say Boss acts next, not a generic "waiting for it to finish".
#[test]
fn chain_ending_at_running_run_is_boss() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root running");
    let parent = chore(&db, &product_id, "Parent review card");
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/4323",
        "success",
        "mergeable",
    );
    let findings = revision(&db, &parent.id, "Fix review findings");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&findings.id])
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&findings.id)
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();
    findings_verdict(&db, &parent.id, &findings.id);

    let tree = db.get_work_tree(&product_id).unwrap();
    let rt = runtime_of(&tree, &parent.id);
    assert_eq!(rt.dispatch_wait_reason.as_deref(), Some("revision_pending"));
    assert_eq!(
        rt.dispatch_wait_label.as_deref(),
        Some("Waiting for 'Fix review findings'")
    );
    assert_eq!(rt.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_eq!(
        rt.dispatch_wait_blocker.as_ref().map(|b| b.work_item_id.as_str()),
        Some(findings.id.as_str())
    );
}

/// Two independent mergeable prerequisites: the caption lists both roots.
#[test]
fn multiple_roots_are_listed() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root multi");
    let waiting = chore(&db, &product_id, "Needs two parsers");
    let first = chore(&db, &product_id, "Add parser support");
    let second = chore(&db, &product_id, "Add type checker");
    set_in_review(
        &db,
        &first.id,
        "https://github.com/spinyfin/mono/pull/4339",
        "success",
        "mergeable",
    );
    set_in_review(
        &db,
        &second.id,
        "https://github.com/spinyfin/mono/pull/4340",
        "success",
        "mergeable",
    );
    block_on(&db, &waiting.id, &first.id);
    db.add_dependency(AddDependencyInput {
        dependent: waiting.id.clone(),
        prerequisite: second.id.clone(),
        relation: Some("blocks".to_owned()),
    })
    .unwrap();

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &waiting.id).unwrap()
    };
    assert_eq!(resolved.roots.len(), 2, "roots={:?}", resolved.roots);
    let caption = resolved.caption();
    assert_eq!(caption, "Waiting for mono#4339 and mono#4340 to merge");
    assert_eq!(
        resolved.next_step().as_deref(),
        Some("Your move on those cards: review each item below.")
    );
    assert!(
        resolved
            .roots
            .iter()
            .all(|hop| hop.next_actor.as_deref() == Some(NEXT_ACTOR_HUMAN))
    );

    let tree = db.get_work_tree(&product_id).unwrap();
    let blocked = card(&tree, &waiting.id)
        .blocked_status_summary
        .as_ref()
        .expect("blocked summary");
    assert!(
        blocked.summary.contains("mono#4339") && blocked.summary.contains("mono#4340"),
        "summary={}",
        blocked.summary
    );
}

/// A two-node dependency cycle is reported as an error instead of looping.
#[test]
fn cycle_is_reported_as_error() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root cycle");
    let left = chore(&db, &product_id, "Left");
    let right = chore(&db, &product_id, "Right");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '1'), (?2, ?1, 'blocks', '1')",
            rusqlite::params![left.id, right.id],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO dependency_cycle_members (work_item_id) VALUES (?1), (?2)",
            rusqlite::params![left.id, right.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency'
             WHERE id IN (?1, ?2)",
            rusqlite::params![left.id, right.id],
        )
        .unwrap();
    }

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &left.id).unwrap()
    };
    let caption = resolved.caption();
    assert!(caption.starts_with("Wait cycle:"), "caption={caption}");
    assert!(
        caption.contains("'Left'") && caption.contains("'Right'"),
        "caption={caption}"
    );
    assert!(resolved.cycle.is_some());
    assert!(resolved.roots.is_empty());

    let tree = db.get_work_tree(&product_id).unwrap();
    let summary = card(&tree, &left.id)
        .blocked_status_summary
        .as_ref()
        .expect("blocked summary");
    assert!(
        summary.summary.starts_with("Wait cycle:"),
        "summary={}",
        summary.summary
    );
    assert_eq!(summary.tone, "attention");
}

/// `resolve_among` on an empty set runs no statements, so a board with no
/// revision-pending cards pays nothing for the walk.
#[test]
fn empty_resolve_among_is_a_no_op() {
    let db = WorkDb::open_in_memory().unwrap();
    let conn = db.connect().unwrap();
    let resolved = wait_root::resolve_among(&conn, &[]).unwrap();
    assert!(resolved.is_empty());
}

fn hold_ready(db: &WorkDb, work_item_id: &str, reason: &str, source: &str, not_before: i64) {
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(work_item_id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.set_dispatch_wait_reason(&execution.id, reason).unwrap();
    db.connect()
        .unwrap()
        .execute(
            "UPDATE work_executions SET dispatch_not_before = ?2, dispatch_not_before_source = ?3 WHERE id = ?1",
            rusqlite::params![execution.id, not_before.to_string(), source],
        )
        .unwrap();
}

/// An earlier unfinished revision with a findings revision queued behind it
/// must not be reported as a wait cycle: revision edges belong on the owner.
#[test]
fn findings_revision_queued_behind_earlier_revision_is_not_a_cycle() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root no false cycle");
    let parent = chore(&db, &product_id, "Owner");
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/4401",
        "success",
        "mergeable",
    );
    let first = revision(&db, &parent.id, "First revision");
    let dep = chore(&db, &product_id, "External parser");
    set_in_review(
        &db,
        &dep.id,
        "https://github.com/spinyfin/mono/pull/4402",
        "success",
        "mergeable",
    );
    block_on(&db, &first.id, &dep.id);
    let findings = revision(&db, &parent.id, "Findings revision");
    findings_verdict(&db, &parent.id, &findings.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &parent.id).unwrap()
    };
    let caption = resolved.caption();
    assert!(
        !caption.starts_with("Wait cycle:"),
        "serialized revisions must not look like a cycle: {caption}"
    );
    assert!(caption.contains("mono#4402"), "caption={caption}");
    assert_eq!(resolved.cycle, None);
    assert_eq!(
        resolved.roots.first().map(|hop| hop.pr_label.as_deref()),
        Some(Some("mono#4402"))
    );

    let from_first = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &first.id).unwrap()
    };
    assert!(from_first.cycle.is_none(), "caption={}", from_first.caption());
    assert!(
        from_first.caption().contains("mono#4402"),
        "caption={}",
        from_first.caption()
    );
}

/// With no findings pointer, an outstanding CI-fix revision is still walked.
#[test]
fn owner_without_findings_pointer_walks_blocked_ci_fix() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root ci-fix family");
    let parent = chore(&db, &product_id, "Investigation owner");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET kind = 'investigation' WHERE id = ?1", [&parent.id])
        .unwrap();
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/4403",
        "fail",
        "mergeable",
    );
    let ci_fix = revision(&db, &parent.id, "Fix CI");
    let dep = chore(&db, &product_id, "Unblock CI tooling");
    set_in_review(
        &db,
        &dep.id,
        "https://github.com/spinyfin/mono/pull/4404",
        "success",
        "mergeable",
    );
    block_on(&db, &ci_fix.id, &dep.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &parent.id).unwrap()
    };
    let caption = resolved.caption();
    assert!(caption.contains("mono#4404"), "caption={caption}");
    assert!(!caption.contains("findings revision to finish"), "caption={caption}");

    let tree = db.get_work_tree(&product_id).unwrap();
    let rt = runtime_of(&tree, &parent.id);
    assert_eq!(rt.dispatch_wait_reason.as_deref(), Some("revision_pending"));
    assert!(
        rt.dispatch_wait_label
            .as_deref()
            .is_some_and(|label| label.contains("mono#4404")),
        "label={:?}",
        rt.dispatch_wait_label
    );
}

/// An in-review prerequisite whose CI is being fixed is Boss work, not "your move".
#[test]
fn prerequisite_with_running_ci_fix_is_boss() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root running ci-fix");
    let waiting = chore(&db, &product_id, "Needs the fix");
    let parent = chore(&db, &product_id, "Broken PR");
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/4405",
        "fail",
        "mergeable",
    );
    let ci_fix = revision(&db, &parent.id, "CI fix");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&ci_fix.id])
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&ci_fix.id)
            .kind(ExecutionKind::CiRemediation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();
    block_on(&db, &waiting.id, &parent.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &waiting.id).unwrap()
    };
    assert_eq!(
        resolved.roots.first().map(|hop| hop.id.as_str()),
        Some(ci_fix.id.as_str())
    );
    assert_eq!(
        resolved.roots.first().and_then(|hop| hop.next_actor.as_deref()),
        Some(NEXT_ACTOR_BOSS)
    );
    assert_eq!(
        resolved.roots.first().map(|hop| hop.state_label.as_str()),
        Some("running")
    );
    assert_eq!(resolved.next_step().as_deref(), Some("Nothing is needed from you."));
}

/// A provider rate-limit hold on a ready run is external, not Boss progress.
#[test]
fn rate_limited_ready_run_is_external() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root rate limit");
    let waiting = chore(&db, &product_id, "Waiting");
    let worker = chore(&db, &product_id, "Held worker");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&worker.id])
        .unwrap();
    hold_ready(
        &db,
        &worker.id,
        "provider_rate_limit",
        "provider_rate_limit",
        9_999_999_999,
    );
    block_on(&db, &waiting.id, &worker.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &waiting.id).unwrap()
    };
    let root = resolved.roots.first().expect("root");
    assert_eq!(root.id, worker.id);
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_EXTERNAL));
    assert!(
        root.state_label.contains("provider rate limit"),
        "state={}",
        root.state_label
    );
}

/// A paused ready run is a manual clearance, not Boss progress.
#[test]
fn paused_run_is_your_move() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root pause");
    let waiting = chore(&db, &product_id, "Waiting");
    let worker = chore(&db, &product_id, "Paused worker");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&worker.id])
        .unwrap();
    hold_ready(&db, &worker.id, "dispatch_paused", "dispatch_paused", 0);
    block_on(&db, &waiting.id, &worker.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &waiting.id).unwrap()
    };
    let root = resolved.roots.first().expect("root");
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_eq!(root.state_label, "dispatch paused");
}

/// An active task with no live run is awaiting redispatch, not "in progress".
#[test]
fn active_task_with_no_run_is_awaiting_redispatch() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root idle active");
    let waiting = chore(&db, &product_id, "Waiting");
    let worker = chore(&db, &product_id, "Idle active");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&worker.id])
        .unwrap();
    block_on(&db, &waiting.id, &worker.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &waiting.id).unwrap()
    };
    let root = resolved.roots.first().expect("root");
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_BOSS));
    assert_ne!(root.state_label, "in progress");
    assert!(
        root.state_label.contains("engine will start a new run"),
        "state={}",
        root.state_label
    );
}

/// A required GitHub review with green CI is not "ready to merge".
#[test]
fn required_review_with_green_ci_is_human_review() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root required review");
    let waiting = chore(&db, &product_id, "Waiting");
    let pr = chore(&db, &product_id, "Needs review");
    set_in_review(
        &db,
        &pr.id,
        "https://github.com/spinyfin/mono/pull/4406",
        "success",
        "mergeable",
    );
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET review_required_state = 'required' WHERE id = ?1",
            [&pr.id],
        )
        .unwrap();
    block_on(&db, &waiting.id, &pr.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &waiting.id).unwrap()
    };
    let root = resolved.roots.first().expect("root");
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_ne!(root.state_label, "ready to merge");
    assert!(root.state_label.contains("human review"), "state={}", root.state_label);
}

/// Unpolled CI is not treated as success, so a mergeable PR is not "ready to merge".
#[test]
fn unpolled_ci_is_not_ready_to_merge() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root unpolled ci");
    let waiting = chore(&db, &product_id, "Waiting");
    let pr = chore(&db, &product_id, "Unpolled");
    set_in_review(
        &db,
        &pr.id,
        "https://github.com/spinyfin/mono/pull/4407",
        "success",
        "mergeable",
    );
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET ci_required_state = NULL WHERE id = ?1", [&pr.id])
        .unwrap();
    block_on(&db, &waiting.id, &pr.id);

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &waiting.id).unwrap()
    };
    let root = resolved.roots.first().expect("root");
    assert_ne!(root.state_label, "ready to merge");
    assert_eq!(root.state_label, "in review");
}

/// A chain longer than the old 16-hop cutoff still reaches the real blocker.
#[test]
fn chain_longer_than_sixteen_hops_reaches_the_real_root() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root deep chain");
    let mut ids = Vec::new();
    for i in 0..18 {
        ids.push(chore(&db, &product_id, &format!("Hop {i}")).id);
    }
    set_in_review(
        &db,
        ids.last().unwrap(),
        "https://github.com/spinyfin/mono/pull/4418",
        "success",
        "mergeable",
    );
    for i in 0..17 {
        block_on(&db, &ids[i], &ids[i + 1]);
    }

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &ids[0]).unwrap()
    };
    assert!(resolved.cycle.is_none(), "caption={}", resolved.caption());
    assert!(
        resolved.caption().contains("mono#4418"),
        "caption={}",
        resolved.caption()
    );
    assert_eq!(
        resolved.roots.first().map(|hop| hop.id.as_str()),
        Some(ids[17].as_str())
    );
}

/// A cycle longer than 16 hops is still reported as a cycle.
#[test]
fn cycle_longer_than_sixteen_hops_is_reported() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root deep cycle");
    let ids: Vec<String> = (0..18)
        .map(|i| chore(&db, &product_id, &format!("Cycle {i}")).id)
        .collect();
    {
        let conn = db.connect().unwrap();
        for i in 0..18 {
            let next = &ids[(i + 1) % 18];
            conn.execute(
                "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
                 VALUES (?1, ?2, 'blocks', '1')",
                rusqlite::params![ids[i], next],
            )
            .unwrap();
        }
        for id in &ids {
            conn.execute(
                "INSERT OR IGNORE INTO dependency_cycle_members (work_item_id) VALUES (?1)",
                [id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
                [id],
            )
            .unwrap();
        }
    }

    let resolved = {
        let conn = db.connect().unwrap();
        wait_root::resolve(&conn, &ids[0]).unwrap()
    };
    assert!(resolved.cycle.is_some());
    assert!(
        resolved.caption().starts_with("Wait cycle:"),
        "caption={}",
        resolved.caption()
    );
}

/// Start-node memos must not leak into inner visits (and the reverse).
#[test]
fn resolve_among_memo_does_not_depend_on_start_order() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root memo order");
    let leaf = chore(&db, &product_id, "Leaf");
    let waiting = chore(&db, &product_id, "Waiting on leaf");
    block_on(&db, &waiting.id, &leaf.id);

    let conn = db.connect().unwrap();
    let leaf_first = wait_root::resolve_among(&conn, &[leaf.id.as_str(), waiting.id.as_str()]).unwrap();
    let waiting_first = wait_root::resolve_among(&conn, &[waiting.id.as_str(), leaf.id.as_str()]).unwrap();

    assert!(leaf_first.get(&leaf.id).expect("leaf").roots.is_empty());
    assert!(waiting_first.get(&leaf.id).expect("leaf").roots.is_empty());
    let from_waiting = leaf_first.get(&waiting.id).expect("waiting");
    let from_waiting_alt = waiting_first.get(&waiting.id).expect("waiting");
    assert_eq!(
        from_waiting.roots.first().map(|hop| hop.id.as_str()),
        Some(leaf.id.as_str())
    );
    assert_eq!(from_waiting.caption(), from_waiting_alt.caption());
}

/// A missing prerequisite still gates dispatch but is not named as a walk root.
#[test]
fn dangling_prerequisite_gates_but_is_not_a_named_root() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root dangling");
    let waiting = chore(&db, &product_id, "Waiting on ghost");
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, 'task_missing', 'blocks', '1')",
            [&waiting.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
            [&waiting.id],
        )
        .unwrap();
        assert_eq!(
            crate::work_dependencies::gating_prereqs_for(&conn, &waiting.id).unwrap(),
            vec!["task_missing".to_owned()]
        );
        let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
        assert!(resolved.roots.is_empty(), "roots={:?}", resolved.roots);
        assert!(resolved.cycle.is_none());
        assert!(resolved.caption().is_empty());
    }
}

#[test]
fn non_owner_review_card_walks_its_siblings_external_prerequisite() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Revision card");
    let owner = chore(&db, &product_id, "Owner");
    set_in_review(
        &db,
        &owner.id,
        "https://github.com/spinyfin/mono/pull/4401",
        "success",
        "mergeable",
    );
    let card = revision(&db, &owner.id, "Finished revision");
    set_in_review(
        &db,
        &card.id,
        "https://github.com/spinyfin/mono/pull/4401",
        "success",
        "mergeable",
    );
    let sibling = revision(&db, &owner.id, "Outstanding revision");
    let external = chore(&db, &product_id, "External prerequisite");
    set_in_review(
        &db,
        &external.id,
        "https://github.com/spinyfin/mono/pull/4402",
        "success",
        "mergeable",
    );
    block_on(&db, &sibling.id, &external.id);
    findings_verdict(&db, &owner.id, &sibling.id);
    let tree = db.get_work_tree(&product_id).unwrap();
    let runtime = runtime_of(&tree, &card.id);
    assert_eq!(runtime.dispatch_wait_reason.as_deref(), Some("revision_pending"));
    assert!(runtime.dispatch_wait_label.as_deref().unwrap().contains("mono#4402"));
    assert_eq!(
        runtime.dispatch_wait_blocker.as_ref().unwrap().work_item_id,
        external.id
    );
}

#[test]
fn idle_root_holds_use_the_dispatch_classifier() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Idle holds");
    let waiting = chore(&db, &product_id, "Waiting");
    let held = chore(&db, &product_id, "Held");
    block_on(&db, &waiting.id, &held.id);
    for (column, value, expected) in [
        ("human_driven", "1", "human"),
        ("parked_at", "'1'", "parked"),
        ("dispatch_failed_reason", "'failed'", "dispatch"),
        ("deferred", "1", "deferred"),
    ] {
        let conn = db.connect().unwrap();
        conn.execute(
            &format!("UPDATE tasks SET status = 'active', {column} = {value} WHERE id = ?1"),
            [&held.id],
        )
        .unwrap();
        let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
        let root = resolved.roots.first().unwrap();
        assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
        assert!(
            root.state_label.to_lowercase().contains(expected),
            "{}",
            root.state_label
        );
        conn.execute(
            &format!(
                "UPDATE tasks SET {column} = {} WHERE id = ?1",
                if matches!(column, "human_driven" | "deferred") {
                    "0"
                } else {
                    "NULL"
                }
            ),
            [&held.id],
        )
        .unwrap();
    }
}

#[test]
fn todo_root_with_dispatch_pause_and_future_host_lease_names_the_hold() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Queued holds");
    let waiting = chore(&db, &product_id, "Waiting");
    let held = chore(&db, &product_id, "Held");
    block_on(&db, &waiting.id, &held.id);
    hold_ready(&db, &held.id, "dispatch_paused", "dispatch_paused", 0);
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET autostart = 1 WHERE id = ?1", [&held.id])
        .unwrap();
    let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
    let root = resolved.roots.first().unwrap();
    assert_eq!(root.state_label, "dispatch paused");
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    conn.execute("UPDATE work_executions SET dispatch_wait_reason = NULL, dispatch_not_before = '9999999999', dispatch_not_before_source = 'host_lease_park' WHERE work_item_id = ?1", [&held.id]).unwrap();
    let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
    let root = resolved.roots.first().unwrap();
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_EXTERNAL));
    assert_eq!(
        root.state_label,
        boss_engine_storage_values::dispatch_wait::dispatch_wait_phrase("host_lease_park")
    );
}

#[test]
fn todo_root_paused_before_minting_an_execution_is_your_move() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Pause before dispatch");
    let waiting = chore(&db, &product_id, "Waiting");
    let held = chore(&db, &product_id, "Held");
    block_on(&db, &waiting.id, &held.id);
    let conn = db.connect().unwrap();
    conn.execute("UPDATE tasks SET autostart = 1 WHERE id = ?1", [&held.id])
        .unwrap();
    conn.execute("INSERT INTO metadata(key, value) VALUES ('dispatch_paused', '1'), ('dispatch_paused_origin', 'operator'), ('dispatch_paused_scope', 'new_work')", []).unwrap();
    let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
    let root = resolved.roots.first().unwrap();
    assert_eq!(root.state_label, "dispatch paused");
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
}

#[test]
fn blocked_root_ci_labels_and_actors_share_status_reason() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Blocked CI");
    let waiting = chore(&db, &product_id, "Waiting");
    let held = chore(&db, &product_id, "CI blocker");
    block_on(&db, &waiting.id, &held.id);
    for (reason, label, actor) in [
        (
            "ci_flaky_retriggered",
            "CI re-run after flaky failure",
            NEXT_ACTOR_EXTERNAL,
        ),
        ("ci_failure_exhausted", "CI auto-fix exhausted", NEXT_ACTOR_HUMAN),
        ("ci_failure", "CI failed", NEXT_ACTOR_BOSS),
    ] {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = ?2 WHERE id = ?1",
            rusqlite::params![held.id, reason],
        )
        .unwrap();
        let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
        let root = resolved.roots.first().unwrap();
        assert_eq!(root.state_label, label);
        assert_eq!(root.next_actor.as_deref(), Some(actor));
    }
}

#[test]
fn stale_dependency_execution_does_not_overlay_a_running_card() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Stale dependency");
    let task = chore(&db, &product_id, "Running task");
    let prerequisite = chore(&db, &product_id, "Old prerequisite");
    block_on(&db, &task.id, &prerequisite.id);
    let stale = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(&task.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.connect().unwrap().execute("UPDATE work_executions SET status = 'waiting_dependency', dispatch_wait_reason = 'waiting_dependency' WHERE id = ?1", [&stale.id]).unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&task.id)
            .kind(ExecutionKind::ChoreImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();
    let direct = db.get_task_runtime(&task.id).unwrap();
    let tree = db.get_work_tree(&product_id).unwrap();
    let board = runtime_of(&tree, &task.id);
    assert_eq!(board.execution_status, Some(ExecutionStatus::Running));
    assert_eq!(board.dispatch_wait_label, direct.dispatch_wait_label);
    assert!(board.dispatch_wait_blocker.is_none());
    assert!(board.wait_chain.is_empty());
}

#[test]
fn heartbeat_revision_pending_statements_do_not_grow_with_walk_depth() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Heartbeat revision pending");
    let owner = chore(&db, &product_id, "Owner");
    set_in_review(
        &db,
        &owner.id,
        "https://github.com/spinyfin/mono/pull/4401",
        "success",
        "mergeable",
    );
    let findings = revision(&db, &owner.id, "Findings");
    let prerequisite = chore(&db, &product_id, "Prerequisite");
    block_on(&db, &findings.id, &prerequisite.id);
    findings_verdict(&db, &owner.id, &findings.id);
    let (_, before) = db.list_unexplained_dispatch_waits_measured().unwrap();
    let mut tail = prerequisite.id;
    for index in 0..8 {
        let next = chore(&db, &product_id, &format!("Prerequisite {index}"));
        block_on(&db, &tail, &next.id);
        tail = next.id;
    }
    let (_, after) = db.list_unexplained_dispatch_waits_measured().unwrap();
    assert!(before.classified.review.cards > 0);
    assert_eq!(before.statements, after.statements);
    assert_eq!(before.classified.review.statements, after.classified.review.statements);
}

#[test]
fn active_project_root_does_not_claim_to_be_awaiting_dispatch() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Project prerequisite");
    let project = db
        .create_project(CreateProjectInput {
            product_id: product_id.clone(),
            name: "Project".into(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let waiting = chore(&db, &product_id, "Waiting");
    db.connect()
        .unwrap()
        .execute("UPDATE projects SET status = 'active' WHERE id = ?1", [&project.id])
        .unwrap();
    block_on(&db, &waiting.id, &project.id);
    let conn = db.connect().unwrap();
    let resolved = wait_root::resolve(&conn, &waiting.id).unwrap();
    let root = resolved.roots.first().unwrap();
    assert_eq!(root.state_label, "active");
    assert_eq!(root.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
}

#[test]
fn extra_change_outside_scope_uses_short_headline_and_shared_merge_popover_copy() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root extra change");
    let title = "Gatekeeper cannot bind an owner-approved CI re-run to a worker multiple-choice card that offers a retry_ci option";
    let dep = chore(&db, &product_id, title);
    let dep_pr = "https://github.com/spinyfin/mono/pull/5436";
    set_in_review(&db, &dep.id, dep_pr, "success", "mergeable");
    {
        let conn = db.connect().unwrap();
        let detail = "Merge request ended: an automatic fix also changed 1 file outside this PR’s scope — review and merge again";
        conn.execute(
            "INSERT INTO merge_intents (id, work_item_id, pr_url, status, reason, detail, created_at)
             VALUES ('intent_5436', ?1, ?2, 'invalidated', 'repair_outside_scope', ?3, '1')",
            rusqlite::params![dep.id, dep_pr, detail],
        )
        .unwrap();
    }

    let parent = chore(&db, &product_id, "Waiting parent PR");
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/5480",
        "success",
        "mergeable",
    );
    let rev = revision(&db, &parent.id, "Fix review findings");
    block_on(&db, &rev.id, &dep.id);
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET blocked_detail = ?2 WHERE id = ?1",
            rusqlite::params![rev.id, format!("Answered · waits for {title}")],
        )
        .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let parent_card = card(&tree, &parent.id);
    let rev_status = parent_card.in_progress_revision_status.as_ref().expect("rev status");
    assert_eq!(rev_status.summary, "Waiting for mono#5436 to merge");
    assert_eq!(
        rev_status.next_step.as_deref(),
        Some("Your move, on that card: review its extra change and press Merge again.")
    );
    assert_eq!(rev_status.next_actor.as_deref(), Some(NEXT_ACTOR_HUMAN));
    assert_eq!(rev_status.detail.as_deref(), Some("Via: Fix review findings"));
    assert!(
        !rev_status
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("Answered · waits for")
    );
    assert_eq!(rev_status.blockers.len(), 1);
    let blocker = &rev_status.blockers[0];
    assert_eq!(blocker.title, title);
    assert_eq!(
        blocker.state_label.as_deref(),
        Some("its merge request ended: an automatic fix also changed 1 file outside its scope")
    );
    assert!(
        !blocker.state_label.as_deref().unwrap_or_default().contains("this PR"),
        "{:?}",
        blocker.state_label
    );

    let merge_popover = parent_card.merge_popover_status.as_ref().expect("merge popover");
    assert_eq!(
        merge_popover.detail,
        "Waiting for mono#5436 to merge\nYour move, on that card: review its extra change and press Merge again.\nVia: Fix review findings"
    );
    assert!(!merge_popover.detail.contains("Answered · waits for"));
    assert!(!merge_popover.detail.contains("this PR"));
    assert_eq!(merge_popover.blockers, rev_status.blockers);
}

#[test]
fn waiting_on_ci_running_and_merge_queue_say_nothing_needed_from_you() {
    for (ci_state, mq_state, mq_detail, expected_state) in [
        ("in_progress", None, None, "CI running"),
        (
            "success",
            Some("queued"),
            Some(r#"{"position": 3}"#),
            "in merge queue, position 3",
        ),
    ] {
        let db = WorkDb::open_in_memory().unwrap();
        let product_id = product(&db, expected_state);
        let dep = chore(&db, &product_id, "Upstream PR");
        set_in_review(
            &db,
            &dep.id,
            "https://github.com/spinyfin/mono/pull/5437",
            ci_state,
            "mergeable",
        );
        if let Some(mq) = mq_state {
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET merge_queue_state = ?2, merge_queue_detail = ?3 WHERE id = ?1",
                    rusqlite::params![dep.id, mq, mq_detail],
                )
                .unwrap();
        }
        let parent = chore(&db, &product_id, "Downstream PR");
        set_in_review(
            &db,
            &parent.id,
            "https://github.com/spinyfin/mono/pull/5481",
            "success",
            "mergeable",
        );
        let rev = revision(&db, &parent.id, "Follow-up");
        block_on(&db, &rev.id, &dep.id);

        let tree = db.get_work_tree(&product_id).unwrap();
        let rev_status = card(&tree, &parent.id)
            .in_progress_revision_status
            .as_ref()
            .expect("rev status");
        assert_eq!(rev_status.summary, "Waiting for mono#5437 to merge");
        assert_eq!(rev_status.next_step.as_deref(), Some("Nothing is needed from you."));
        assert_eq!(rev_status.blockers[0].state_label.as_deref(), Some(expected_state));
        let merge_popover = card(&tree, &parent.id)
            .merge_popover_status
            .as_ref()
            .expect("merge popover");
        assert_eq!(merge_popover.detail, "Waiting for mono#5437 to merge\nVia: Follow-up");
        assert_eq!(merge_popover.summary, "Merge: waiting on another change");
        assert_eq!(merge_popover.next_actor, rev_status.next_actor);
        assert_eq!(merge_popover.action, None);
        assert_eq!(
            merge_popover.next_step.as_deref(),
            Some(if rev_status.next_actor.as_deref() == Some("boss") {
                "Waiting on Boss. Nothing is needed from you."
            } else {
                "Waiting on the revision's dispatch hold. Nothing is needed from you."
            })
        );
        assert_eq!(merge_popover.blockers, rev_status.blockers);
    }
}

#[test]
fn waiting_on_previous_revision_uses_short_headline_and_nothing_needed() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root prev revision");
    let parent = chore(&db, &product_id, "Parent PR");
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/5482",
        "success",
        "mergeable",
    );
    let first = revision(&db, &parent.id, "First revision");
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET status = 'active' WHERE id = ?1", [&first.id])
        .unwrap();
    db.create_execution(
        CreateExecutionInput::builder()
            .work_item_id(&first.id)
            .kind(ExecutionKind::RevisionImplementation)
            .status(ExecutionStatus::Running)
            .build(),
    )
    .unwrap();
    let second = revision(&db, &parent.id, "Second revision");
    block_on(&db, &second.id, &first.id);

    let tree = db.get_work_tree(&product_id).unwrap();
    let blocked = card(&tree, &second.id)
        .blocked_status_summary
        .as_ref()
        .expect("blocked summary");
    assert_eq!(blocked.summary, "Waiting for 'First revision'");
    assert_eq!(blocked.next_step.as_deref(), Some("Nothing is needed from you."));
    assert!(blocked.detail.is_none(), "detail={:?}", blocked.detail);
}

#[test]
fn two_prerequisites_with_one_needing_you_names_that_card() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root mixed multi");
    let waiting = chore(&db, &product_id, "Needs two PRs");
    let ready = chore(&db, &product_id, "Add parser support");
    let running = chore(&db, &product_id, "Add type checker");
    set_in_review(
        &db,
        &ready.id,
        "https://github.com/spinyfin/mono/pull/4339",
        "success",
        "mergeable",
    );
    set_in_review(
        &db,
        &running.id,
        "https://github.com/spinyfin/mono/pull/4340",
        "in_progress",
        "mergeable",
    );
    block_on(&db, &waiting.id, &ready.id);
    db.add_dependency(AddDependencyInput {
        dependent: waiting.id.clone(),
        prerequisite: running.id.clone(),
        relation: Some("blocks".to_owned()),
    })
    .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let blocked = card(&tree, &waiting.id)
        .blocked_status_summary
        .as_ref()
        .expect("blocked summary");
    assert_eq!(blocked.summary, "Waiting for mono#4339 and mono#4340 to merge");
    assert_eq!(
        blocked.next_step.as_deref(),
        Some("Your move, on mono#4339: press Merge.")
    );
    assert!(blocked.detail.is_none(), "detail={:?}", blocked.detail);
    assert_eq!(blocked.blockers.len(), 2);
}

#[test]
fn merge_popover_with_two_prerequisites_needing_you_lists_both() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root two human");
    let parent = chore(&db, &product_id, "Downstream PR");
    set_in_review(
        &db,
        &parent.id,
        "https://github.com/spinyfin/mono/pull/5490",
        "success",
        "mergeable",
    );
    let rev = revision(&db, &parent.id, "Follow-up");
    for (title, number) in [("Add parser support", 4339), ("Add type checker", 4340)] {
        let dep = chore(&db, &product_id, title);
        let url = format!("https://github.com/spinyfin/mono/pull/{number}");
        set_in_review(&db, &dep.id, &url, "success", "mergeable");
        block_on(&db, &rev.id, &dep.id);
    }

    let tree = db.get_work_tree(&product_id).unwrap();
    let popover = card(&tree, &parent.id)
        .merge_popover_status
        .as_ref()
        .expect("merge popover");
    assert!(
        popover
            .detail
            .contains("Your move on those cards: review each item below."),
        "{}",
        popover.detail
    );
    let mut titles: Vec<&str> = popover.blockers.iter().map(|b| b.title.as_str()).collect();
    titles.sort_unstable();
    assert_eq!(titles, ["Add parser support", "Add type checker"]);
}

#[test]
fn a_parked_blocker_says_to_unpark_it() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root parked");
    let dep = chore(&db, &product_id, "Parked PR");
    let dep_pr = "https://github.com/spinyfin/mono/pull/5491";
    set_in_review(&db, &dep.id, dep_pr, "success", "mergeable");
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO merge_intents (id, work_item_id, pr_url, status, reason, created_at)
             VALUES ('intent_5491', ?1, ?2, 'invalidated', 'parked', '1')",
            rusqlite::params![dep.id, dep_pr],
        )
        .unwrap();
    let waiting = chore(&db, &product_id, "Waiting on parked PR");
    block_on(&db, &waiting.id, &dep.id);

    let tree = db.get_work_tree(&product_id).unwrap();
    let blocked = card(&tree, &waiting.id)
        .blocked_status_summary
        .as_ref()
        .expect("blocked summary");
    assert_eq!(
        blocked.next_step.as_deref(),
        Some("Your move, on that card: unpark it and merge again when it is ready.")
    );
}

#[test]
fn answered_waiting_detail_is_kept_when_it_is_the_only_explanation() {
    let db = WorkDb::open_in_memory().unwrap();
    let product_id = product(&db, "Wait root answered only");
    let waiting = chore(&db, &product_id, "Orphaned answered wait");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency',
                    blocked_detail = 'Answered · waits for Old gate'
             WHERE id = ?1",
            [&waiting.id],
        )
        .unwrap();

    let tree = db.get_work_tree(&product_id).unwrap();
    let blocked = card(&tree, &waiting.id)
        .blocked_status_summary
        .as_ref()
        .expect("blocked summary");
    assert!(
        blocked.summary.contains("Answered · waits for Old gate"),
        "summary={}",
        blocked.summary
    );
}

#[path = "wait_root_actor_tests.rs"]
mod actors;
