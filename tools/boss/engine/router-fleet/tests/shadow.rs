//! The policy router behind work-db's shadow decisions.

use std::sync::Arc;

use boss_engine_router_fleet::PolicyShadowRouter;
use boss_protocol::{CreateChoreInput, CreateExecutionInput, CreateProductInput, ExecutionKind, ExecutionStatus};
use boss_work_db::{ROUTE_MODE_SHADOW, WorkDb, WorkDbTestCreators, WorkItemPatch};

#[test]
fn the_current_policy_decides_every_execution_kind() {
    let db = WorkDb::open_in_memory().unwrap();
    db.install_shadow_router(Arc::new(PolicyShadowRouter::default()))
        .unwrap();

    for kind in ExecutionKind::ALL {
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name(kind.as_str())
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        let chore = db
            .create_chore(CreateChoreInput::builder().product_id(product.id).name("work").build())
            .unwrap();
        let execution = db
            .create_execution(
                CreateExecutionInput::builder()
                    .work_item_id(chore.id)
                    .kind(kind.clone())
                    .repo_remote_url("git@github.com:acme/widget.git")
                    .build(),
            )
            .unwrap();
        db.flush_route_shadow();

        let rows = db.list_route_decisions_for_execution(&execution.id).unwrap();
        assert_eq!(rows.len(), 1, "{kind:?}");
        let row = &rows[0];
        assert_eq!(row.mode, ROUTE_MODE_SHADOW);
        assert!(!row.work_class.is_empty() && !row.basis.is_empty(), "{kind:?}");
        // A decision either names a driver or says why it waits.
        assert_ne!(row.chosen_driver.is_some(), row.wait_reason.is_some(), "{kind:?}");
        let snapshot: serde_json::Value = serde_json::from_str(row.snapshot_json.as_deref().unwrap()).unwrap();
        assert!(snapshot["decision"].is_object(), "{kind:?}");
    }
}

/// Route one claimed chore with the current policy.
fn route_claimed_chore(product_driver: Option<&str>, row_driver: &str) -> boss_work_db::RouteDecision {
    let db = WorkDb::open_in_memory().unwrap();
    db.install_shadow_router(Arc::new(PolicyShadowRouter::default()))
        .unwrap();
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name("pinned")
                .repo_remote_url("git@github.com:acme/widget.git")
                .build(),
        )
        .unwrap();
    if let Some(driver) = product_driver {
        db.update_work_item(
            &product.id,
            WorkItemPatch {
                default_driver: Some(driver.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
    }
    let chore = db
        .create_chore(
            CreateChoreInput::builder()
                .product_id(product.id)
                .name("work")
                .driver(row_driver)
                .build(),
        )
        .unwrap();
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore.id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Claimed)
                .repo_remote_url("git@github.com:acme/widget.git")
                .build(),
        )
        .unwrap();
    db.flush_route_shadow();
    db.list_route_decisions_for_execution(&execution.id).unwrap().remove(0)
}

#[test]
fn the_row_driver_overrides_a_different_product_default_driver() {
    let row = route_claimed_chore(Some("claude"), "codex");
    assert_eq!(row.chosen_driver.as_deref(), Some("codex"), "{row:?}");
}

#[test]
fn a_claimed_row_can_fill_the_only_slot_it_holds() {
    // The Bedrock cap is one worker by default, and the claimed row holds it.
    let row = route_claimed_chore(None, "bedrock");
    assert_eq!(row.chosen_driver.as_deref(), Some("bedrock"), "{row:?}");
}
