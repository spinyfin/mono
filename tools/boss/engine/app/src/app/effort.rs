//! Effort audit/escalation request handlers and historical effort-provenance
//! recovery.
//!
//! The `FrontendRequest` handlers are dispatched from
//! `handle_frontend_connection`; see [`super::Dispatch`] for their per-request
//! context. The module also owns the one-time startup backfill that
//! reconstructs `work_executions.(effort_value, effort_source)` from exact
//! durable `pane_spawned` evidence.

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

/// Extract exact `(effort_value, effort_source)` from a durable `pane_spawned`
/// event's `details.spawn_config`. Never guesses `effort_value` from
/// `effort_level`: returns `None` when exact spawn evidence is absent or
/// ambiguous.
pub(crate) fn extract_spawn_effort_from_event(
    event: &boss_dispatch_events::DispatchEvent,
    execution_kind: &str,
    registry: &boss_engine_driver::DriverRegistry,
) -> Option<(Option<String>, String)> {
    if event.stage != boss_dispatch_events::Stage::PaneSpawned.as_str()
        || event.outcome != boss_dispatch_events::Outcome::Ok.as_str()
    {
        return None;
    }
    let spawn = event.details.get("spawn_config")?.as_object()?;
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

    // Case 2: an event without effort_source still carries an exact
    // `effort_value`. Recover it under the historical-dispatch source.
    if let Some(value) = raw_effort_value {
        let source = if execution_kind == "pr_review_guide" {
            boss_engine_effort::EffortResolutionSource::ReviewGuideProfile
        } else {
            boss_engine_effort::EffortResolutionSource::HistoricalDispatchEvent
        };
        return Some((Some(value.to_owned()), source.as_str().to_owned()));
    }

    // Case 3: an event without effort_source recorded `effort_value` as
    // explicitly null.
    // Only reconstruct when the key is present as null AND the registered
    // driver/model unambiguously identifies `no_effort_knob` vs `driver_default`.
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

/// Idempotent startup backfill for `work_executions.(effort_value, effort_source)`
/// from durable `pane_spawned` events (`executions/<id>/dispatch.jsonl` first,
/// then `dispatch-events/current.jsonl*` for any remaining candidates).
/// Spawns the startup backfill as a background task and logs its outcome.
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

fn is_successful_pane_spawn(event: &boss_dispatch_events::DispatchEvent) -> bool {
    event.stage == boss_dispatch_events::Stage::PaneSpawned.as_str()
        && event.outcome == boss_dispatch_events::Outcome::Ok.as_str()
}

fn latest_successful_pane_spawn(
    events: &[boss_dispatch_events::DispatchEvent],
) -> Option<&boss_dispatch_events::DispatchEvent> {
    events.iter().rev().find(|event| is_successful_pane_spawn(event))
}

/// Exact identity check against the row's last recorded launch. An event from
/// an earlier run with a different driver/model is not evidence for this row.
fn spawn_config_matches_candidate(
    event: &boss_dispatch_events::DispatchEvent,
    candidate: &boss_work_db::ExecutionEffortBackfillCandidate,
) -> bool {
    let Some(spawn) = event.details.get("spawn_config").and_then(|value| value.as_object()) else {
        return false;
    };
    spawn.get("driver").and_then(|value| value.as_str()) == Some(candidate.driver.as_str())
        && spawn.get("model").and_then(|value| value.as_str()) == candidate.model.as_deref()
}

/// Returns `(backfilled_count, remaining_unknown_count)`.
///
/// Uses the latest successful `pane_spawned` event for each execution, and
/// only accepts it when its recorded driver/model exactly match the row. A
/// completed pass is recorded in the database so later engine starts do not
/// rescan rows whose exact evidence is absent.
pub(crate) fn backfill_execution_effort_from_dispatch_events(
    work_db: &WorkDb,
    dispatch_event_root: &Path,
) -> Result<(usize, usize)> {
    if work_db.execution_effort_backfill_complete()? {
        return Ok((0, 0));
    }

    let candidates = work_db.list_executions_for_effort_backfill()?;
    if candidates.is_empty() {
        work_db.mark_execution_effort_backfill_complete()?;
        return Ok((0, 0));
    }

    let registry = boss_engine_driver::DriverRegistry::default();
    let mut updated = 0usize;
    let mut remaining_unknown = 0usize;
    let mut unresolved: HashMap<String, boss_work_db::ExecutionEffortBackfillCandidate> = HashMap::new();

    for candidate in candidates {
        let matched = {
            let read = boss_dispatch_reader::read_execution(dispatch_event_root, &candidate.execution_id)?;
            latest_successful_pane_spawn(&read.events)
                .filter(|event| spawn_config_matches_candidate(event, &candidate))
                .and_then(|event| extract_spawn_effort_from_event(event, &candidate.kind, &registry))
        };
        if let Some((effort_value, effort_source)) = matched {
            if work_db.backfill_execution_effort(&candidate.execution_id, effort_value.as_deref(), &effort_source)? {
                updated += 1;
            }
        } else {
            unresolved.insert(candidate.execution_id.clone(), candidate);
        }
    }

    if !unresolved.is_empty() {
        let current = boss_dispatch_reader::read_current(dispatch_event_root)?;
        for event in current.events.iter().rev() {
            if !is_successful_pane_spawn(event) {
                continue;
            }
            let Some(candidate) = unresolved.remove(&event.execution_id) else {
                continue;
            };
            let matched = if spawn_config_matches_candidate(event, &candidate) {
                extract_spawn_effort_from_event(event, &candidate.kind, &registry)
            } else {
                None
            };
            if let Some((effort_value, effort_source)) = matched {
                if work_db.backfill_execution_effort(
                    &candidate.execution_id,
                    effort_value.as_deref(),
                    &effort_source,
                )? {
                    updated += 1;
                }
            } else {
                remaining_unknown += 1;
            }
        }
        remaining_unknown += unresolved.len();
    }

    work_db.mark_execution_effort_backfill_complete()?;
    Ok((updated, remaining_unknown))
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
        let db = WorkDb::open(dir.path().join("state.db")).unwrap();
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
        // 1. Per-execution mirror with two launches. The row records the later
        // claude/sonnet launch, so the older codex launch must not win.
        write_jsonl(
            &boss_dispatch_reader::execution_path(&root, "exec_mirror"),
            &[
                DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec_mirror").with_details(serde_json::json!({
                    "spawn_config": {
                        "effort_level": "medium",
                        "effort_value": "low",
                        "driver": "codex",
                        "model": "gpt-6-astra"
                    }
                })),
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

        assert!(db.execution_effort_backfill_complete().unwrap());

        // A completed pass is not repeated on later engine starts.
        let (updated_again, remaining_again) = backfill_execution_effort_from_dispatch_events(&db, &root).unwrap();
        assert_eq!(updated_again, 0);
        assert_eq!(remaining_again, 0);
    }

    #[test]
    fn backfill_does_not_use_an_older_event_when_the_latest_config_differs_from_the_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = WorkDb::open(dir.path().join("state.db")).unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at)
               VALUES ('p1', 'P', 'p', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
               VALUES ('t1', 'p1', 'chore', 'T', 'done', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver, model)
               VALUES ('exec_rerouted', 't1', 'chore_implementation', 'completed', 'u', '100', 'claude', 'sonnet');",
        )
        .unwrap();
        drop(conn);

        let root = dir.path().join("state");
        write_jsonl(
            &root.join("dispatch-events").join("current.jsonl"),
            &[
                DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec_rerouted").with_details(serde_json::json!({
                    "spawn_config": {
                        "effort_level": "medium",
                        "effort_value": "high",
                        "driver": "claude",
                        "model": "sonnet"
                    }
                })),
                DispatchEvent::new(Stage::PaneSpawned, Outcome::Ok, "exec_rerouted").with_details(serde_json::json!({
                    "spawn_config": {
                        "effort_level": "small",
                        "effort_value": "medium",
                        "driver": "codex",
                        "model": "gpt-6-astra"
                    }
                })),
            ],
        );

        let (updated, remaining) = backfill_execution_effort_from_dispatch_events(&db, &root).unwrap();
        assert_eq!(updated, 0);
        assert_eq!(remaining, 1);
        let row: (Option<String>, Option<String>) = db
            .connect()
            .unwrap()
            .query_row(
                "SELECT effort_value, effort_source FROM work_executions WHERE id = 'exec_rerouted'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (None, None),
            "the matching older run is not evidence for the row's later config"
        );
    }
}
