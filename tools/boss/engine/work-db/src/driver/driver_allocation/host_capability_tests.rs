use super::*;
use crate::test_support::{
    create_ready_chore_execution, create_test_chore, create_test_product, insert_host_capability, open_db,
};
use boss_protocol::{DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, WorkItemPatch};

fn claude_bedrock_split() -> DriverTrafficSplit {
    DriverTrafficSplit {
        claude: 50,
        bedrock: 50,
        ..DriverTrafficSplit::new(0, 0, 0, 0)
    }
}

fn mark_local_probed(db: &WorkDb, drivers: &[&str]) {
    insert_host_capability(db, "local", "drivers-probed=true", "auto");
    for driver in drivers {
        insert_host_capability(db, "local", &format!("driver={driver}"), "auto");
    }
}

#[test]
fn split_skips_unhosted_driver_and_redistributes() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    mark_local_probed(&db, &[DRIVER_SLUG_CLAUDE]);
    let product = create_test_product(&db);
    for index in 0..24 {
        let task = create_test_chore(&db, &product.id, format!("unhosted bedrock {index}"));
        let execution = create_ready_chore_execution(&db, &task.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(
            decision.driver.as_deref(),
            Some(DRIVER_SLUG_CLAUDE),
            "item {index} must stay on a hosted driver"
        );
        assert_eq!(decision.reason, REASON_ALLOCATION, "item {index}");
    }
}

#[test]
fn kill_switch_off_restores_picking_an_unhosted_driver() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    db.set_metadata("traffic_split_host_capability", "false").unwrap();
    mark_local_probed(&db, &[DRIVER_SLUG_CLAUDE]);
    let product = create_test_product(&db);
    let mut saw_bedrock = false;
    for index in 0..24 {
        let task = create_test_chore(&db, &product.id, format!("kill switch off {index}"));
        let execution = create_ready_chore_execution(&db, &task.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        saw_bedrock |= decision.driver.as_deref() == Some(DRIVER_SLUG_BEDROCK);
    }
    assert!(
        saw_bedrock,
        "with the kill switch off, a 50/50 split must still land on unhosted bedrock"
    );
}

#[test]
fn unprobed_hosts_fail_open() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    let product = create_test_product(&db);
    let mut saw_bedrock = false;
    for index in 0..24 {
        let task = create_test_chore(&db, &product.id, format!("unprobed {index}"));
        let execution = create_ready_chore_execution(&db, &task.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        saw_bedrock |= decision.driver.as_deref() == Some(DRIVER_SLUG_BEDROCK);
    }
    assert!(
        saw_bedrock,
        "without drivers-probed=true the split must fail open rather than starve unhosted drivers"
    );
}

#[test]
fn all_funded_drivers_unhosted_names_the_host_capability_exclusion() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "unhosted funded split");
    // Product/chore fixtures stamp `driver=claude` on local. Replace after
    // that so every funded driver is missing from the probed host set.
    db.replace_auto_host_capabilities("local", &["drivers-probed=true".to_owned()])
        .unwrap();
    let execution = create_ready_chore_execution(&db, &task.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.reason, REASON_ALLOCATION_FAILED);
    assert_eq!(decision.driver, None);
    let err = db.claim_execution_for_dispatch(&execution.id).unwrap_err();
    let refusal = err
        .downcast_ref::<DriverAllocationRefused>()
        .expect("typed allocation refusal");
    assert!(
        refusal.message.contains(&host_capability_exclusion(DRIVER_SLUG_CLAUDE)),
        "{}",
        refusal.message
    );
    assert!(
        refusal
            .message
            .contains(&host_capability_exclusion(DRIVER_SLUG_BEDROCK)),
        "{}",
        refusal.message
    );
}

#[test]
fn pinned_unhosted_driver_still_records_explicit() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    mark_local_probed(&db, &[DRIVER_SLUG_CLAUDE]);
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "pinned bedrock");
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            driver: Some(DRIVER_SLUG_BEDROCK.to_owned()),
            ..Default::default()
        },
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, &task.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
    assert_eq!(decision.reason, REASON_EXPLICIT);
}

#[test]
fn driver_traffic_pane_names_the_unhosted_exclusion() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    mark_local_probed(&db, &[DRIVER_SLUG_CLAUDE]);
    let availability = db.driver_availability().unwrap();
    assert!(
        availability
            .exclusions
            .contains(&host_capability_exclusion(DRIVER_SLUG_BEDROCK)),
        "got {:?}",
        availability.exclusions
    );
    let effective = availability.effective.expect("claude remains routable");
    assert_eq!(effective.claude, 100);
    assert_eq!(effective.bedrock, 0);
}

#[test]
fn disabled_host_does_not_count_as_able_to_run_a_driver() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    db.add_host("anaplian", "anaplian", 1, &[]).unwrap();
    insert_host_capability(&db, "anaplian", "drivers-probed=true", "auto");
    insert_host_capability(&db, "anaplian", "driver=claude", "auto");
    db.set_host_enabled("anaplian", false).unwrap();
    let product = create_test_product(&db);
    let task = create_test_chore(&db, &product.id, "disabled remote claude");
    // Product/chore fixtures stamp `driver=claude` on local, so replace after.
    db.replace_auto_host_capabilities(
        "local",
        &["drivers-probed=true".to_owned(), "driver=bedrock".to_owned()],
    )
    .unwrap();
    let execution = create_ready_chore_execution(&db, &task.id);
    let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
    assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_BEDROCK));
    assert_eq!(decision.reason, REASON_ALLOCATION);
}

#[test]
fn split_skips_a_local_only_driver_reported_only_by_a_remote_host() {
    let (_dir, db) = open_db();
    db.set_driver_traffic_split(claude_bedrock_split()).unwrap();
    mark_local_probed(&db, &[DRIVER_SLUG_CLAUDE]);
    db.add_host("anaplian", "anaplian", 1, &[]).unwrap();
    insert_host_capability(&db, "anaplian", "drivers-probed=true", "auto");
    insert_host_capability(&db, "anaplian", "driver=bedrock", "auto");
    let product = create_test_product(&db);
    for index in 0..24 {
        let task = create_test_chore(&db, &product.id, format!("remote-only bedrock {index}"));
        let execution = create_ready_chore_execution(&db, &task.id);
        let decision = db.get_execution_driver_decision(&execution.id).unwrap().unwrap();
        assert_eq!(decision.driver.as_deref(), Some(DRIVER_SLUG_CLAUDE), "item {index}");
    }
    let availability = db.driver_availability().unwrap();
    assert!(
        availability
            .exclusions
            .contains(&host_capability_exclusion(DRIVER_SLUG_BEDROCK)),
        "got {:?}",
        availability.exclusions
    );
}
