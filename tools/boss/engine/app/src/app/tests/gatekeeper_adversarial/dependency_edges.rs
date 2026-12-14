//! Background coordinator edge removal: audited, event-bound and scoped.
use super::*;
use boss_protocol::GatekeeperActionKind;

const REASON: &str = "The fix was gated on the review it repairs; the edge serves no purpose.";

fn insert_edge(state: &ServerState, dependent: &str, prerequisite: &str) {
    // Raw insert: no operator audit context, so the evaluating event is not superseded.
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '1')",
            params![dependent, prerequisite],
        )
        .unwrap();
}

fn edge_exists(state: &ServerState, dependent: &str, prerequisite: &str) -> bool {
    state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM work_item_dependencies
             WHERE dependent_id = ?1 AND prerequisite_id = ?2 AND relation = 'blocks')",
            params![dependent, prerequisite],
            |row| row.get(0),
        )
        .unwrap()
}

fn remove(dependent: &str, prerequisite: &str, reason: Option<&str>) -> Value {
    let mut input = json!({"dependent": dependent, "prerequisite": prerequisite});
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
    }
    json!({"type": "remove_dependency", "input": input})
}

fn action_detail(state: &ServerState, kind: GatekeeperActionKind) -> (String, Value) {
    let action = state
        .work_db
        .list_gatekeeper_actions_for_event("gk_test")
        .unwrap()
        .into_iter()
        .find(|action| action.action_kind == kind)
        .unwrap_or_else(|| panic!("no {kind} action recorded"));
    (action.target_id, serde_json::from_str(&action.detail_json).unwrap())
}

/// The asking item is a CI-fix revision; the fix it needs was gated on the
/// revision's chain root, so linking that fix is a cycle until the edge goes.
fn spurious_cycle_fixture() -> (Arc<ServerState>, tempfile::TempDir, Task, Task, Task) {
    let (state, dir, item) = fixture();
    let root = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Review owning the PR");
    let fix = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Fix the regression on main");
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
            params![item.id, root.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'dependency' WHERE id = ?1",
            [&fix.id],
        )
        .unwrap();
    }
    insert_edge(&state, &fix.id, &root.id);
    (state, dir, item, root, fix)
}

#[tokio::test]
async fn removing_a_spurious_edge_breaks_the_cycle_and_is_audited() {
    let (state, _dir, item, root, fix) = spurious_cycle_fixture();
    let link = json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": fix.id}});

    // The cycle check still applies to background links.
    let reply = request(&state, link.clone()).await;
    assert_eq!(reply["type"], "dependency_cycle_rejected", "{reply}");

    // A removal must say why.
    let before = snapshot(&state);
    let reply = request(&state, remove(&fix.id, &root.id, None)).await;
    assert_eq!(reply["reason"], "invalid_resolution", "{reply}");
    assert_eq!(snapshot(&state), before);

    let reply = request(&state, remove(&fix.id, &root.id, Some(REASON))).await;
    assert_eq!(reply["type"], "dependency_removed", "{reply}");
    assert_eq!(reply["removed"], true, "{reply}");
    assert!(!edge_exists(&state, &fix.id, &root.id));

    let (target, detail) = action_detail(&state, GatekeeperActionKind::RemoveDependency);
    assert_eq!(target, fix.id);
    assert_eq!(detail["dependent"], fix.id.as_str(), "{detail}");
    assert_eq!(detail["prerequisite"], root.id.as_str(), "{detail}");
    assert_eq!(detail["reason"], REASON, "{detail}");
    assert_eq!(detail["before"]["edge_present"], true, "{detail}");
    assert_eq!(detail["before"]["dependent_status"], "blocked", "{detail}");
    assert_eq!(detail["after"]["edge_present"], false, "{detail}");
    assert_eq!(detail["after"]["dependent_status"], "todo", "{detail}");
    let WorkItem::Chore(fix_after) = state.work_db.get_work_item(&fix.id).unwrap() else {
        panic!("expected chore")
    };
    assert_eq!(fix_after.last_status_actor, "bg_coordinator");

    // With the spurious edge gone, the needed prerequisite links and is audited too.
    let reply = request(&state, link).await;
    assert_eq!(reply["type"], "dependency_added", "{reply}");
    let (_, detail) = action_detail(&state, GatekeeperActionKind::AddDependency);
    assert_eq!(detail["before"]["edge_present"], false, "{detail}");
    assert_eq!(detail["after"]["edge_present"], true, "{detail}");
    let event = state.work_db.get_gatekeeper_event("gk_test").unwrap().unwrap();
    assert_eq!(event.state, GatekeeperEventState::Evaluating);
}

#[tokio::test]
async fn removal_without_an_active_event_is_refused() {
    let (state, _dir, _item, root, fix) = spurious_cycle_fixture();
    state.bind_gatekeeper_event(None);
    let before = snapshot(&state);
    let reply = request(&state, remove(&fix.id, &root.id, Some(REASON))).await;
    assert_eq!(reply["type"], "worker_tier_denied", "{reply}");
    assert_eq!(reply["denial"]["reason"], "background_event_required", "{reply}");
    assert!(edge_exists(&state, &fix.id, &root.id));
    assert_eq!(snapshot(&state), before);
}

#[tokio::test]
async fn removal_on_an_unrelated_item_is_refused() {
    let (state, _dir, item) = fixture();
    let shared = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Shared prerequisite");
    let other = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Other dependent");
    let unrelated = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Unrelated");
    insert_edge(&state, &item.id, &shared.id);
    // Neither endpoint is the asking item or on its chain, even though one is
    // the asking item's prerequisite.
    insert_edge(&state, &other.id, &shared.id);
    insert_edge(&state, &unrelated.id, &other.id);
    for (dependent, prerequisite) in [(&other.id, &shared.id), (&unrelated.id, &other.id)] {
        let before = snapshot(&state);
        let reply = request(&state, remove(dependent, prerequisite, Some(REASON))).await;
        assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
        assert_eq!(reply["reason"], "scope", "{reply}");
        assert!(edge_exists(&state, dependent, prerequisite));
        assert_eq!(snapshot(&state), before);
    }
}

#[tokio::test]
async fn a_wait_an_open_card_offers_to_remove_stays_the_owners_choice() {
    let (state, _dir, item) = fixture();
    let prerequisite = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Awaited work");
    insert_edge(&state, &item.id, &prerequisite.id);
    question(
        &state,
        &item,
        json!({"kind": "multiple_choice", "choices": ["Remove the wait", "Keep waiting"], "options": [
            {"label": "Remove the wait", "disposition": "remove_dependency", "target": prerequisite.id},
            {"label": "Keep waiting", "disposition": "resume"}
        ]}),
    );
    let before = snapshot(&state);
    let reply = request(&state, remove(&item.id, &prerequisite.id, Some(REASON))).await;
    assert_eq!(reply["reason"], "human_only", "{reply}");
    assert!(edge_exists(&state, &item.id, &prerequisite.id));
    assert_eq!(snapshot(&state), before);
}

#[tokio::test]
async fn the_kill_switch_closes_background_removal() {
    let (state, _dir, _item, root, fix) = spurious_cycle_fixture();
    state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_DEPENDENCY_REMOVAL_FLAG, false)
        .unwrap();
    let before = snapshot(&state);
    let reply = request(&state, remove(&fix.id, &root.id, Some(REASON))).await;
    assert_eq!(reply["reason"], "human_only", "{reply}");
    assert!(edge_exists(&state, &fix.id, &root.id));
    assert_eq!(snapshot(&state), before);
}

#[tokio::test]
async fn friendly_prerequisite_selectors_work_for_remove_and_add_and_refuse_cross_product() {
    let (state, _dir, item, root, fix) = spurious_cycle_fixture();
    let product = state.work_db.get_product(&item.product_id).unwrap().unwrap();
    // Create a second product with a colliding short_id to verify bare short ids
    // scope to `event.product_id` rather than failing as globally ambiguous.
    let other_product = state
        .work_db
        .create_product(boss_protocol::CreateProductInput {
            name: "Other Product".to_owned(),
            description: None,
            repo_remote_url: Some("https://github.com/spinyfin/other.git".to_owned()),
            design_repo: None,
            docs_repo: None,
            worker_branch_prefix: None,
            merge_mechanism: None,
        })
        .unwrap();
    let other_item = create_test_chore_manual(&state.work_db, other_product.id.clone(), "Other product item");
    assert_eq!(other_item.short_id, item.short_id);
    let other_root = create_test_chore_manual(&state.work_db, other_product.id.clone(), "Other product root");
    assert_eq!(other_root.short_id, root.short_id);

    // Cross-product slug selector is refused with Scope on both add and remove.
    let cross_selector = format!("{}/{}", other_product.slug, other_root.short_id.unwrap());
    let reply = request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": cross_selector}}),
    )
    .await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "scope", "{reply}");

    let reply = request(&state, remove(&fix.id, &cross_selector, Some(REASON))).await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "scope", "{reply}");
    assert!(edge_exists(&state, &fix.id, &root.id));

    // Bare short id (`T<n>`) resolves within `event.product_id` for `remove_dependency`.
    let root_short = format!("T{}", root.short_id.unwrap());
    let reply = request(&state, remove(&fix.id, &root_short, Some(REASON))).await;
    assert_eq!(reply["type"], "dependency_removed", "{reply}");
    assert_eq!(reply["prerequisite_id"], root.id.as_str(), "{reply}");
    assert!(!edge_exists(&state, &fix.id, &root.id));

    // Product-qualified selector (`slug/n`) resolves for `add_dependency` and records canonical ids.
    let fix_qualified = format!("{}/{}", product.slug, fix.short_id.unwrap());
    let reply = request(
        &state,
        json!({"type": "add_dependency", "input": {"dependent": item.id, "prerequisite": fix_qualified}}),
    )
    .await;
    assert_eq!(reply["type"], "dependency_added", "{reply}");
    assert!(edge_exists(&state, &item.id, &fix.id));
    let (_, detail) = action_detail(&state, GatekeeperActionKind::AddDependency);
    assert_eq!(detail["dependent"], item.id.as_str(), "{detail}");
    assert_eq!(detail["prerequisite"], fix.id.as_str(), "{detail}");
}

#[tokio::test]
async fn removing_an_edge_to_a_tombstoned_prerequisite_succeeds() {
    let (state, _dir, item) = fixture();
    let prereq = create_test_chore_manual(&state.work_db, item.product_id.clone(), "Deleted prereq");
    insert_edge(&state, &item.id, &prereq.id);
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute("UPDATE tasks SET deleted_at = '100' WHERE id = ?1", [&prereq.id])
            .unwrap();
    }
    let prereq_short = format!("T{}", prereq.short_id.unwrap());
    let reply = request(&state, remove(&item.id, &prereq_short, Some(REASON))).await;
    assert_eq!(reply["type"], "dependency_removed", "{reply}");
    assert_eq!(reply["removed"], true, "{reply}");
    assert!(!edge_exists(&state, &item.id, &prereq.id));
}
