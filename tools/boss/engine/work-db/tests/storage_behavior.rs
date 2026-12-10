//! Public WorkDb storage behavior, compiled independently of core unit tests.
//!
//! Module nesting mirrors `work::exec_tail::tests` so test names match the
//! paths used by existing filters and tooling.

use sha2::{Digest, Sha256};

/// Canonical SHA-256 used by WorkDb checksum columns: `title + "\n\n" + body`.
///
/// Matches the crate-private helper beside the checksum implementation so
/// public tests can still assert the stored hex without widening visibility.
fn content_checksum(title: &str, body: &str) -> String {
    let mut h = Sha256::new();
    h.update(title.as_bytes());
    h.update(b"\n\n");
    h.update(body.as_bytes());
    format!("{:x}", h.finalize())
}

mod work {
    mod exec_tail {
        mod tests {
            use serde_json::json;

            use boss_work_db::{WorkItem, WorkItemPatch};
            use storage_behavior_fixture::{
                create_ready_chore_execution, create_test_chore, create_test_product, open_db,
            };

            use crate::content_checksum;

            /// Unwrap the inner `Task` from a `WorkItem` returned by
            /// `get_task_with_external_ref`. Chores decode as `WorkItem::Chore`.
            fn item_task(item: WorkItem) -> boss_protocol::Task {
                match item {
                    WorkItem::Chore(t) | WorkItem::Task(t) => t,
                    other => panic!("expected a task/chore work item, got {other:?}"),
                }
            }

            /// `get_task_with_external_ref` surfaces the ref (including the
            /// unset-until-synced `synced_at`) on a linked work item. The
            /// `set_external_ref` -> `find_by_external_ref` round-trip itself (kind,
            /// canonical_id, raw blob, derived github `web_url`) is already covered by
            /// `t04::set_and_find_external_ref_round_trip` and
            /// `t04::derive_external_ref_web_url_github` — this test only exercises the
            /// net-new `get_task_with_external_ref` path.
            #[test]
            fn set_external_ref_links_and_is_findable() {
                let (_dir, db) = open_db();
                let product = create_test_product(&db);
                let chore = create_test_chore(&db, product.id.clone(), "Reconcile me");

                let raw = json!({ "issue_number": 560, "project_item_id": "PVTI_abc" });
                db.set_external_ref(&chore.id, "github", "spinyfin/mono#560", &raw)
                    .unwrap();

                let item = item_task(db.get_task_with_external_ref(&chore.id).unwrap());
                let ext = item
                    .external_ref
                    .expect("external_ref should be present on the work item");
                assert_eq!(ext.canonical_id, "spinyfin/mono#560");
                assert!(ext.synced_at.is_none(), "synced_at is unset until a reconcile tick");
            }

            /// `touch_external_ref_synced_at` stamps the sync marker without altering
            /// the rest of the binding.
            #[test]
            fn touch_synced_at_sets_marker() {
                let (_dir, db) = open_db();
                let product = create_test_product(&db);
                let chore = create_test_chore(&db, product.id.clone(), "Sync marker");
                db.set_external_ref(&chore.id, "github", "spinyfin/mono#561", &json!({}))
                    .unwrap();

                let before = db.find_by_external_ref("github", "spinyfin/mono#561").unwrap().unwrap();
                assert!(
                    before.external_ref.unwrap().synced_at.is_none(),
                    "synced_at starts unset"
                );

                db.touch_external_ref_synced_at(&chore.id).unwrap();

                let after = db.find_by_external_ref("github", "spinyfin/mono#561").unwrap().unwrap();
                let ext = after.external_ref.expect("external_ref should still be present");
                assert!(ext.synced_at.is_some(), "synced_at should be set after touch");
                assert_eq!(ext.canonical_id, "spinyfin/mono#561", "binding is otherwise unchanged");
            }

            /// `reconciler_update_name_and_description` overwrites the boss-side name and
            /// description and records fresh checksums, all visible via a later query.
            #[test]
            fn reconciler_update_name_and_description_reflected_in_query() {
                let (_dir, db) = open_db();
                let product = create_test_product(&db);
                let chore = create_test_chore(&db, product.id.clone(), "Original name");
                db.set_external_ref(&chore.id, "github", "spinyfin/mono#562", &json!({}))
                    .unwrap();

                let updated = db
                    .reconciler_update_name_and_description(
                        &chore.id,
                        "Synced name",
                        "Synced description",
                        "Upstream Title",
                        "Upstream body",
                    )
                    .unwrap();
                assert!(updated, "update should report a row was written");

                let item = item_task(db.get_task_with_external_ref(&chore.id).unwrap());
                assert_eq!(item.name, "Synced name", "name should reflect the upstream sync");
                assert_eq!(
                    item.description, "Synced description",
                    "description should reflect the sync"
                );

                // The recorded baseline matches the new name/description and upstream content.
                let (upstream, boss) = db.reconciler_get_content_checksums(&chore.id).unwrap().unwrap();
                assert_eq!(upstream, content_checksum("Upstream Title", "Upstream body"));
                assert_eq!(boss, content_checksum("Synced name", "Synced description"));
            }

            /// `reconciler_update_name_and_description` is idempotent-safe: it returns
            /// `false` for an unknown work item instead of erroring.
            #[test]
            fn reconciler_update_name_and_description_missing_row_is_noop() {
                let (_dir, db) = open_db();
                let updated = db
                    .reconciler_update_name_and_description("task_does_not_exist", "n", "d", "t", "b")
                    .unwrap();
                assert!(!updated, "updating a missing row should report no change");
            }

            /// `reconciler_attach_pr_url` writes the URL only when the column is empty,
            /// preserving any pre-existing (more-trusted) value.
            #[test]
            fn reconciler_attach_pr_url_only_when_empty() {
                let (_dir, db) = open_db();
                let product = create_test_product(&db);
                let chore = create_test_chore(&db, product.id.clone(), "Attach PR");

                // First attach writes the URL.
                let wrote = db
                    .reconciler_attach_pr_url(&chore.id, "https://github.com/spinyfin/mono/pull/1")
                    .unwrap();
                assert!(wrote, "should write pr_url onto an empty column");
                let item = item_task(db.get_task_with_external_ref(&chore.id).unwrap());
                assert_eq!(item.pr_url.as_deref(), Some("https://github.com/spinyfin/mono/pull/1"));

                // Second attach is a no-op — the existing URL is preserved.
                let wrote_again = db
                    .reconciler_attach_pr_url(&chore.id, "https://github.com/spinyfin/mono/pull/999")
                    .unwrap();
                assert!(!wrote_again, "should not overwrite an already-set pr_url");
                let item = item_task(db.get_task_with_external_ref(&chore.id).unwrap());
                assert_eq!(
                    item.pr_url.as_deref(),
                    Some("https://github.com/spinyfin/mono/pull/1"),
                    "the original pr_url must be preserved"
                );
            }

            /// `clear_external_ref` retains the canonical id (for future re-binding)
            /// while stamping `unbound_at` and clearing `synced_at`. The
            /// find_by_external_ref-drops-the-row half of unbinding is already covered
            /// by `t04::clear_external_ref_hides_from_find`; this test targets the
            /// net-new retention/synced_at assertions visible via
            /// `get_task_with_external_ref`.
            #[test]
            fn clear_external_ref_unbinds_but_retains_canonical_id() {
                let (_dir, db) = open_db();
                let product = create_test_product(&db);
                let chore = create_test_chore(&db, product.id.clone(), "Unbind me");
                db.set_external_ref(&chore.id, "github", "spinyfin/mono#563", &json!({}))
                    .unwrap();
                db.touch_external_ref_synced_at(&chore.id).unwrap();

                db.clear_external_ref(&chore.id).unwrap();

                // The canonical id is retained (for re-binding) and synced_at is cleared.
                let item = item_task(db.get_task_with_external_ref(&chore.id).unwrap());
                let ext = item.external_ref.expect("ref columns are retained after clear");
                assert_eq!(ext.canonical_id, "spinyfin/mono#563", "canonical id is retained");
                assert!(ext.unbound_at.is_some(), "unbound_at should be stamped");
                assert!(ext.synced_at.is_none(), "synced_at should be cleared on unbind");
            }

            /// `clear_external_ref` on a missing row surfaces an error rather than
            /// silently succeeding.
            #[test]
            fn clear_external_ref_missing_row_errors() {
                let (_dir, db) = open_db();
                assert!(
                    db.clear_external_ref("task_does_not_exist").is_err(),
                    "clearing a non-existent work item should error"
                );
            }

            mod event_bus_tests {
                use boss_event_bus::{Event, TopicFilter};
                use boss_protocol::{CreateExecutionInput, ExecutionKind, ExecutionStatus};

                use super::*;

                /// `cancel_running_execution` publishes `ExecutionTerminal` when it
                /// actually cancels a non-terminal execution — mirrors
                /// `cancel_execution_publishes_execution_terminal` in
                /// `executions_runs.rs`'s `event_bus_tests`.
                #[tokio::test]
                async fn cancel_running_execution_publishes_execution_terminal() {
                    let (_dir, db) = open_db();
                    let product = create_test_product(&db);
                    let chore = create_test_chore(&db, product.id.clone(), "Backlog-drag chore");
                    let execution = create_ready_chore_execution(&db, chore.id.clone());
                    let mut sub = db
                        .event_bus()
                        .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));

                    let cancelled = db.cancel_running_execution(&execution.id).unwrap();
                    assert!(cancelled, "a non-terminal execution must be cancelled");

                    let event = sub
                        .recv()
                        .await
                        .expect("ExecutionTerminal published after cancel_running_execution");
                    assert_eq!(
                        event,
                        Event::ExecutionTerminal {
                            execution_id: execution.id.clone(),
                            task_id: execution.work_item_id.clone(),
                            host_id: "local".to_owned(),
                            pool_claim: None,
                        }
                    );
                }

                /// `cancel_running_execution_and_demote_task` publishes
                /// `ExecutionTerminal` when it actually cancels a non-terminal
                /// execution (the `bossctl agents stop` / force-stop path).
                #[tokio::test]
                async fn cancel_running_execution_and_demote_task_publishes_execution_terminal() {
                    let (_dir, db) = open_db();
                    let product = create_test_product(&db);
                    let chore = create_test_chore(&db, product.id.clone(), "Force-stopped chore");
                    db.update_work_item(
                        &chore.id,
                        WorkItemPatch {
                            status: Some("active".to_owned()),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                    let execution = db
                        .create_execution(
                            CreateExecutionInput::builder()
                                .work_item_id(chore.id.clone())
                                .kind(ExecutionKind::ChoreImplementation)
                                .status(ExecutionStatus::Running)
                                .build(),
                        )
                        .unwrap();
                    let mut sub = db
                        .event_bus()
                        .subscribe(TopicFilter::kind(boss_event_bus::EventKind::ExecutionTerminal));

                    let (cancelled, demoted) = db.cancel_running_execution_and_demote_task(&execution.id).unwrap();
                    assert!(cancelled, "a non-terminal execution must be cancelled");
                    assert!(demoted, "the active task must be demoted to todo");

                    let event = sub
                        .recv()
                        .await
                        .expect("ExecutionTerminal published after cancel_running_execution_and_demote_task");
                    assert_eq!(
                        event,
                        Event::ExecutionTerminal {
                            execution_id: execution.id.clone(),
                            task_id: execution.work_item_id.clone(),
                            host_id: "local".to_owned(),
                            pool_claim: None,
                        }
                    );
                }

                /// Integration test compiled outside `boss_work_db` linking `:work-db`
                /// as an `.rlib`: proves build-generated `src/migrations/*.rs` modules
                /// survive archive linking and run during `WorkDb::open`.
                #[test]
                fn generated_migration_modules_survive_rlib_linking_on_open() {
                    let (_dir, db) = open_db();
                    let conn = rusqlite::Connection::open(db.path()).unwrap();
                    let applied: std::collections::BTreeSet<String> = conn
                        .prepare("SELECT id FROM schema_migrations")
                        .unwrap()
                        .query_map([], |row| row.get(0))
                        .unwrap()
                        .collect::<rusqlite::Result<_>>()
                        .unwrap();
                    for expected_module_id in [
                        "20261118_0258_execution_launch_failed",
                        "20261118_1200_backfill_progression_launch_failed",
                        "20261118_1200_execution_force_launched",
                        "20261127_2052_run_context_shape",
                        "20261127_2200_review_batch_single_reviewer",
                        "20261128_2019_run_tool_classes",
                        "20261130_1630_review_scope_decisions",
                        "20261203_0721_pr_head_observation_generation",
                        "20261203_1945_conflict_declared_blocker",
                        "20261204_1729_execution_guardrails",
                        "20261204_1815_launch_evidence_instructions_and_options",
                        "20261204_2230_review_batch_driver_park",
                        "20261206_0408_host_timing",
                        "20261206_0515_ci_failure_classifications",
                        "20261207_0045_ci_coordinator_judgement",
                    ] {
                        assert!(
                            applied.contains(expected_module_id),
                            "generated migration module {expected_module_id} missing when :work-db is linked as an rlib"
                        );
                    }
                    assert!(
                        boss_work_db::table_exists(&conn, "ci_coordinator_extra_attempts").unwrap(),
                        "expected table created by generated migration module"
                    );
                }
            }
        }
    }
}
