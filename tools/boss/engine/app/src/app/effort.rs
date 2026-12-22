//! Effort auditing, escalation recording, and historical effort backfill.
//!
//! The `FrontendRequest` handlers are dispatched from
//! `handle_frontend_connection`; see [`super::Dispatch`] for the per-request
//! context they receive. This module also owns the one-time startup backfill
//! that reconstructs historical execution effort from durable dispatch events.

use super::*;

pub(super) async fn handle_audit_product_effort(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::AuditProductEffort {
        product_id,
        window_days,
    } = req
    else {
        unreachable!()
    };
    {
        // Read-only diagnostic surface for `boss product
        // audit-effort`. No auth gate — the rows are the
        // chore corpus the caller can already enumerate
        // via `boss chore list`, and the escalation events
        // are coordinator-emitted facts about that corpus.
        let result = build_effort_audit_report(&work_db, &product_id, window_days);
        match result {
            Ok(report) => send_response(&sink, &request_id, FrontendEvent::EffortAuditReport { report }),
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
    }
}

pub(super) async fn handle_record_effort_escalation(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::RecordEffortEscalation {
        work_item_id,
        original_level,
        new_level,
        markers,
        rule_id,
    } = req
    else {
        unreachable!()
    };
    // A bare short id must resolve to a canonical id before it is
    // recorded, or the escalation event is filed against a raw `T<n>`
    // string that no later reader's exact-match lookup will ever find.
    let work_item_id = match server_state.resolve_work_item_id(&work_item_id).await {
        Ok(id) => id,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    {
        // Coordinator-only RPC in practice (the sibling
        // escalation-handler task is the only caller in
        // v1), but the engine doesn't gate it — the row
        // is opaque diagnostic data and a forged event is
        // bounded to one false-positive in the audit
        // report.
        match work_db.record_effort_escalation(&work_item_id, original_level, new_level, &markers, rule_id.as_deref()) {
            Ok(event) => send_response(&sink, &request_id, FrontendEvent::EffortEscalationRecorded { event }),
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
    }
}

/// A successful spawn event is the only event that carries authoritative
/// launch configuration. A later `pane_spawned` error does not describe a
/// configuration the row could have been written from.
fn is_successful_pane_spawn(event: &boss_dispatch_events::DispatchEvent) -> bool {
    event.stage == boss_dispatch_events::Stage::PaneSpawned.as_str()
        && event.outcome == boss_dispatch_events::Outcome::Ok.as_str()
}

fn spawn_config_object(
    event: &boss_dispatch_events::DispatchEvent,
) -> Option<&serde_json::Map<String, serde_json::Value>> {
    if !is_successful_pane_spawn(event) {
        return None;
    }
    event.details.get("spawn_config")?.as_object()
}

/// `record_execution_launch` preserves the first launch's driver/model,
/// so only a spawn event with that exact pair is evidence for the
/// row's persisted configuration. Missing model values match only missing
/// model values; a different string never does.
fn spawn_matches_execution(
    event: &boss_dispatch_events::DispatchEvent,
    execution_driver: &str,
    execution_model: Option<&str>,
) -> bool {
    let Some(spawn) = spawn_config_object(event) else {
        return false;
    };
    let driver = spawn.get("driver").and_then(|value| value.as_str());
    let model = spawn.get("model").and_then(|value| value.as_str());
    driver == Some(execution_driver) && model == execution_model
}

/// Extract exact `(effort_value, effort_source)` from a durable `pane_spawned`
/// event's `details.spawn_config`. Never guesses `effort_value` from
/// `effort_level`: returns `None` when exact spawn evidence is absent or
/// ambiguous.
pub(crate) fn extract_spawn_effort_from_event(
    event: &boss_dispatch_events::DispatchEvent,
    execution_kind: &str,
    registry: &boss_engine_driver::DriverRegistry,
) -> Option<(Option<String>, String)> {
    let spawn = spawn_config_object(event)?;
    let explicit_source = spawn
        .get("effort_source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let raw_effort_value = spawn
        .get("effort_value")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Case 1: the event records effort_source directly (written by run.rs /
    // progression_spawn.rs).
    if let Some(source) = explicit_source {
        let value = match (raw_effort_value, source) {
            (Some(v), _) => Some(v.to_owned()),
            (None, "driver_default") => Some("default".to_owned()),
            (None, _) => None,
        };
        return Some((value, source.to_owned()));
    }

    // Case 2: event without `effort_source` but with an exact recorded
    // `effort_value`.
    if let Some(value) = raw_effort_value {
        let source = if execution_kind == "pr_review_guide" {
            boss_engine_effort::EffortResolutionSource::ReviewGuideProfile.as_str()
        } else {
            boss_engine_effort::EffortResolutionSource::HistoricalDispatchEvent.as_str()
        };
        return Some((Some(value.to_owned()), source.to_owned()));
    }

    // Case 3: event without `effort_source` where `effort_value` was explicitly
    // `null`. Only reconstruct when the key is present as null AND the
    // registered driver/model unambiguously identifies `no_effort_knob` vs
    // `driver_default`.
    if !matches!(spawn.get("effort_value"), Some(serde_json::Value::Null)) {
        return None;
    }
    let driver = spawn
        .get("driver")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let model = spawn
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let descriptor = registry.get(driver)?.descriptor();
    if !boss_engine_effort::model_supports_effort_knob(&descriptor.model_menu, model) {
        return Some((
            None,
            boss_engine_effort::EffortResolutionSource::NoEffortKnob
                .as_str()
                .to_owned(),
        ));
    }
    let effort_level_absent = spawn
        .get("effort_level")
        .is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()));
    if effort_level_absent {
        return Some((
            Some("default".to_owned()),
            boss_engine_effort::EffortResolutionSource::DriverDefault
                .as_str()
                .to_owned(),
        ));
    }
    None
}

/// One-time startup backfill for `work_executions.(effort_value, effort_source)`
/// from durable `pane_spawned` events (`executions/<id>/dispatch.jsonl` first,
/// then `dispatch-events/current.jsonl*` for candidates with no mirror event).
/// A work-DB completion marker keeps rows without evidence from being
/// rescanned on every engine start.
pub(super) fn spawn_execution_effort_backfill(work_db: Arc<WorkDb>, dispatch_event_root: PathBuf) {
    boss_task_scope::spawn(async move {
        match boss_work_db::db_diagnostics::spawn_blocking(move || {
            backfill_execution_effort_from_dispatch_events(&work_db, &dispatch_event_root)
        })
        .await
        {
            Ok(Ok((0, remaining))) => {
                tracing::debug!(
                    remaining_unknown = remaining,
                    "execution effort backfill: no historical rows updated",
                );
            }
            Ok(Ok((updated, remaining))) => {
                tracing::info!(
                    updated,
                    remaining_unknown = remaining,
                    "execution effort backfill: reconstructed historical effort values from dispatch events",
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(?err, "execution effort backfill: failed; skipping");
            }
            Err(err) => {
                tracing::warn!(?err, "execution effort backfill: blocking task failed; skipping");
            }
        }
    });
}

/// Returns `(backfilled_count, remaining_unknown_count)`. On the first full
/// pass, rows still lacking exact evidence stay NULL and a completion marker is
/// recorded so later engine starts do not rescan the dispatch logs for them.
/// Read errors leave the marker unset so the next startup retries those rows.
pub(crate) fn backfill_execution_effort_from_dispatch_events(
    work_db: &WorkDb,
    dispatch_event_root: &Path,
) -> Result<(usize, usize)> {
    if work_db.execution_effort_backfill_completed()? {
        return Ok((0, 0));
    }
    let candidates = work_db.list_executions_for_effort_backfill()?;
    let candidate_count = candidates.len();
    if candidates.is_empty() {
        work_db.mark_execution_effort_backfill_completed()?;
        return Ok((0, 0));
    }
    let registry = boss_engine_driver::DriverRegistry::default();
    let mut updated = 0usize;
    // Candidates with no matching successful pane_spawned in their per-execution
    // mirror, keyed by execution id: (kind, driver, model).
    let mut remaining: HashMap<String, (String, String, Option<String>)> = HashMap::new();

    let mut read_errors = false;
    for candidate in candidates {
        let read = match boss_dispatch_reader::read_execution(dispatch_event_root, &candidate.execution_id) {
            Ok(read) => read,
            Err(err) => {
                read_errors = true;
                tracing::warn!(execution_id = %candidate.execution_id, ?err, "execution effort backfill: could not read mirror");
                continue;
            }
        };
        // The persisted tuple belongs to the first successful matching launch.
        let first_spawn = read
            .events
            .iter()
            .find(|event| spawn_matches_execution(event, &candidate.driver, candidate.model.as_deref()));
        if let Some(event) = first_spawn {
            if let Some((effort_value, effort_source)) =
                extract_spawn_effort_from_event(event, &candidate.kind, &registry)
                && work_db.backfill_execution_effort(
                    &candidate.execution_id,
                    effort_value.as_deref(),
                    &effort_source,
                )?
            {
                updated += 1;
            }
        } else {
            remaining.insert(
                candidate.execution_id,
                (candidate.kind, candidate.driver, candidate.model),
            );
        }
    }

    if !remaining.is_empty() {
        let current = match boss_dispatch_reader::read_current(dispatch_event_root) {
            Ok(read) => read,
            Err(err) => {
                read_errors = true;
                tracing::warn!(?err, "execution effort backfill: could not read flat stream");
                boss_dispatch_reader::StreamRead::default()
            }
        };
        // Rotated segments and the live stream are read oldest-first.
        for event in &current.events {
            let Some((kind, driver, model)) = remaining.get(&event.execution_id) else {
                continue;
            };
            if !spawn_matches_execution(event, driver, model.as_deref()) {
                continue;
            }
            if let Some((effort_value, effort_source)) = extract_spawn_effort_from_event(event, kind, &registry)
                && work_db.backfill_execution_effort(&event.execution_id, effort_value.as_deref(), &effort_source)?
            {
                updated += 1;
            }
            remaining.remove(&event.execution_id);
            if remaining.is_empty() {
                break;
            }
        }
    }

    if !read_errors {
        work_db.mark_execution_effort_backfill_completed()?;
    }
    Ok((updated, candidate_count.saturating_sub(updated)))
}

#[cfg(test)]
mod effort_backfill_tests {
    use super::*;
    use boss_dispatch_events::{DispatchEvent, Outcome, Stage};

    fn write_jsonl(path: &Path, events: &[DispatchEvent]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body: String = events
            .iter()
            .map(|e| format!("{}\n", serde_json::to_string(e).unwrap()))
            .collect();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn backfills_from_mirrors_and_current_stream_and_leaves_unknown_rows_null() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at)
               VALUES ('p1', 'P', 'p', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
               VALUES ('t1', 'p1', 'chore', 'T', 'done', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver, model, effort_level)
               VALUES ('exec_mirror', 't1', 'chore_implementation', 'completed', 'u', '100', 'claude', 'sonnet', 'medium'),
                      ('exec_current', 't1', 'chore_implementation', 'completed', 'u', '101', 'codex', 'gpt-6-astra', 'small'),
                      ('exec_ergo', 't1', 'chore_implementation', 'completed', 'u', '102', 'kiro', 'amazon-ergo', 'large'),
                      ('exec_default', 't1', 'automation_triage', 'completed', 'u', '103', 'claude', 'opus', NULL),
                      ('exec_unknown', 't1', 'chore_implementation', 'completed', 'u', '104', 'claude', 'sonnet', 'large'),
                      ('exec_no_driver', 't1', 'chore_implementation', 'failed', 'u', '105', NULL, NULL, 'medium');",
        )
        .unwrap();
        drop(conn);

        let root = dir.path().join("state");
        // 1. Per-execution mirror with historical spawn_config (no effort_source).
        write_jsonl(
            &boss_dispatch_reader::execution_path(&root, "exec_mirror"),
            &[
                DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec_mirror").with_details(serde_json::json!({
                    "spawn_config": {
                        "effort_level": "medium",
                        "effort_value": "high",
                        "driver": "claude",
                        "model": "sonnet"
                    }
                })),
            ],
        );
        // 2. Rotated current.jsonl.<ts> segment for exec_current (explicit effort_source) + exec_ergo + exec_default.
        write_jsonl(
            &root.join("dispatch-events").join("current.jsonl.1700000000"),
            &[
                DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec_current").with_details(serde_json::json!({
                    "spawn_config": {
                        "effort_level": "small",
                        "effort_value": "medium",
                        "effort_source": "review_profile",
                        "driver": "codex",
                        "model": "gpt-6-astra"
                    }
                })),
                DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec_ergo").with_details(serde_json::json!({
                    "spawn_config": {
                        "effort_level": "large",
                        "effort_value": null,
                        "driver": "kiro",
                        "model": "amazon-ergo"
                    }
                })),
                DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec_default").with_details(serde_json::json!({
                    "spawn_config": {
                        "effort_level": null,
                        "effort_value": null,
                        "driver": "claude",
                        "model": "opus"
                    }
                })),
            ],
        );

        let (updated, remaining) = backfill_execution_effort_from_dispatch_events(&db, &root).unwrap();
        assert_eq!(updated, 4);
        assert_eq!(remaining, 1, "exec_unknown has no spawn event");

        let conn = db.connect().unwrap();
        let read = |id: &str| -> (Option<String>, Option<String>) {
            conn.query_row(
                "SELECT effort_value, effort_source FROM work_executions WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(
            read("exec_mirror"),
            (Some("high".to_owned()), Some("dispatch_event".to_owned()))
        );
        assert_eq!(
            read("exec_current"),
            (Some("medium".to_owned()), Some("review_profile".to_owned()))
        );
        assert_eq!(read("exec_ergo"), (None, Some("no_effort_knob".to_owned())));
        assert_eq!(
            read("exec_default"),
            (Some("default".to_owned()), Some("driver_default".to_owned()))
        );
        // Never guessed from effort_level = 'large'.
        assert_eq!(read("exec_unknown"), (None, None));
        assert_eq!(read("exec_no_driver"), (None, None));
        drop(conn);

        // The completion marker makes the next pass a no-op instead of rescanning
        // every mirror and rotated segment for rows that have no evidence.
        assert!(db.execution_effort_backfill_completed().unwrap());
        let (updated_again, remaining_again) = backfill_execution_effort_from_dispatch_events(&db, &root).unwrap();
        assert_eq!(updated_again, 0);
        assert_eq!(remaining_again, 0);
    }

    #[test]
    fn backfill_preserves_first_launch_effort_across_later_launches() {
        for mirror in [true, false] {
            for later_model in ["sonnet", "opus"] {
                let dir = tempfile::tempdir().unwrap();
                let db = backfill_test_db(dir.path());
                for model in ["sonnet", later_model] {
                    db.record_execution_launch_config("exec_good", "claude", model, None)
                        .unwrap();
                }
                assert_eq!(db.get_execution("exec_good").unwrap().model.as_deref(), Some("sonnet"));
                let root = dir.path().join("state");
                let events = [
                    spawn("exec_good", "sonnet", "low"),
                    spawn("exec_good", later_model, "xhigh"),
                ];
                if mirror {
                    write_jsonl(&boss_dispatch_reader::execution_path(&root, "exec_good"), &events);
                } else {
                    write_jsonl(&root.join("dispatch-events/current.jsonl.1700000000"), &events[..1]);
                    write_jsonl(&boss_dispatch_reader::current_path(&root), &events[1..]);
                }
                assert_eq!(
                    backfill_execution_effort_from_dispatch_events(&db, &root).unwrap(),
                    (1, 1)
                );
                assert_eq!(stored_effort(&db, "exec_good").as_deref(), Some("low"));
            }
        }
    }

    fn backfill_test_db(path: &Path) -> WorkDb {
        let db = boss_work_db::test_support::open_with_cached_schema(path.join("state.db")).unwrap();
        db.connect()
            .unwrap()
            .execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
               VALUES ('p1', 'P', 'p', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
               VALUES ('t1', 'p1', 'chore', 'T', 'done', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
               VALUES ('exec_good', 't1', 'chore_implementation', 'completed', 'u', '100'),
                      ('exec_bad', 't1', 'chore_implementation', 'completed', 'u', '101');",
            )
            .unwrap();
        db.record_execution_launch_config("exec_bad", "claude", "sonnet", None)
            .unwrap();
        db
    }

    fn stored_effort(db: &WorkDb, id: &str) -> Option<String> {
        db.connect()
            .unwrap()
            .query_row("SELECT effort_value FROM work_executions WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn spawn(id: &str, model: &str, value: &str) -> DispatchEvent {
        DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, id).with_details(serde_json::json!({
            "spawn_config": {"driver": "claude", "model": model, "effort_value": value}
        }))
    }

    #[test]
    fn backfill_continues_after_read_errors_and_retries_before_marking_complete() {
        for bad_mirror in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let db = backfill_test_db(dir.path());
            db.record_execution_launch_config("exec_good", "claude", "sonnet", None)
                .unwrap();
            let root = dir.path().join("state");
            write_jsonl(
                &boss_dispatch_reader::execution_path(&root, "exec_good"),
                &[spawn("exec_good", "sonnet", "low")],
            );
            let bad_path = if bad_mirror {
                boss_dispatch_reader::execution_path(&root, "exec_bad")
            } else {
                root.join("dispatch-events/current.jsonl.1700000000")
            };
            std::fs::create_dir_all(bad_path.parent().unwrap()).unwrap();
            std::fs::write(&bad_path, [0xff, b'\n']).unwrap();
            assert_eq!(
                backfill_execution_effort_from_dispatch_events(&db, &root).unwrap(),
                (1, 1)
            );
            assert!(!db.execution_effort_backfill_completed().unwrap());
            assert_eq!(stored_effort(&db, "exec_good").as_deref(), Some("low"));
            write_jsonl(&bad_path, &[spawn("exec_bad", "sonnet", "high")]);
            assert_eq!(
                backfill_execution_effort_from_dispatch_events(&db, &root).unwrap(),
                (1, 0)
            );
            assert!(db.execution_effort_backfill_completed().unwrap());
            assert_eq!(stored_effort(&db, "exec_bad").as_deref(), Some("high"));
        }
    }
}
