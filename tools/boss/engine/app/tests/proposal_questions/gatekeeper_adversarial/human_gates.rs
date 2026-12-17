//! Background coordinator human gates: wired through the socket, behind a kill switch.
use super::*;

fn gate(item: &Task) -> Value {
    json!({
        "type": "add_gatekeeper_human_gate",
        "event_id": "gk_test",
        "work_item_id": item.id,
        "name": "Sign the vendor contract",
        "brief": "A person signs the contract and marks this done."
    })
}

fn blocks_edge(state: &ServerState, dependent: &str, prerequisite: &str) -> bool {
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

#[tokio::test]
async fn the_bound_coordinator_adds_a_human_gate_to_the_asking_item() {
    let (state, _dir, item) = fixture();
    let reply = request(&state, gate(&item)).await;
    assert_eq!(reply["type"], "work_item_created", "{reply}");
    let gate_id = reply["item"]["id"].as_str().expect("gate id").to_owned();
    let gate = match state.work_db.get_work_item(&gate_id).unwrap() {
        boss_protocol::WorkItem::Task(task) | boss_protocol::WorkItem::Chore(task) => task,
        other => panic!("gate is not a task: {other:?}"),
    };
    assert!(gate.human_driven && !gate.autostart, "{gate:?}");
    assert_eq!(gate.name, "Sign the vendor contract");
    assert!(blocks_edge(&state, &item.id, &gate.id));
}

#[tokio::test]
async fn the_kill_switch_refuses_human_gates_and_changes_nothing() {
    let (state, _dir, item) = fixture();
    state
        .feature_flags
        .set(boss_feature_flags::BG_COORDINATOR_HUMAN_GATES_FLAG, false)
        .unwrap();
    let before = snapshot(&state);
    let reply = request(&state, gate(&item)).await;
    assert_eq!(reply["type"], "gatekeeper_rejected", "{reply}");
    assert_eq!(reply["reason"], "human_only", "{reply}");
    assert_eq!(snapshot(&state), before);
}
