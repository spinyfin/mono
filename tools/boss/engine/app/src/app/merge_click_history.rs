//! `GetMergeClickHistory`: the macOS app's recorded Merge clicks joined with
//! the engine's `requested` merge receipts. Thin wiring over
//! [`boss_merge_click_history`]; this module only resolves the scope and
//! loads the receipts.

use super::*;

use std::collections::BTreeSet;

use boss_merge_click_history::{Scope, Sources, Window};
use boss_protocol::{MergeClickHistoryFilter, MergeClickHistoryReport, MergeEngineRequest};

/// Receipts are loaded for at most this many work items on an unscoped read.
const MAX_RECEIPT_ITEMS: usize = 200;

pub(super) async fn handle_get_merge_click_history(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::GetMergeClickHistory { filter } = req else {
        unreachable!()
    };
    if !ctx
        .server_state
        .feature_flags
        .is_enabled(boss_feature_flags::MERGE_CLICK_HISTORY_FLAG)
    {
        send_work_error(
            &ctx.sink,
            &ctx.request_id,
            "Merge click history is switched off (feature flag merge_click_history).",
        );
        return;
    }
    let item_id = match filter
        .work_item_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(selector) => match ctx.server_state.resolve_work_item_id(selector).await {
            Ok(id) => Some(id),
            Err(error) => {
                send_work_error(&ctx.sink, &ctx.request_id, error);
                return;
            }
        },
        None => None,
    };
    let work_db = ctx.work_db.clone();
    let legacy_ipc_dir = ctx.server_state.dispatch_event_root.join("ipc");
    let result = tokio::task::spawn_blocking(move || {
        build(
            &work_db,
            filter,
            item_id,
            &legacy_ipc_dir,
            boss_merge_click_history::global_journal_dir(),
        )
    })
    .await;
    match result {
        Ok(Ok(report)) => send_response(&ctx.sink, &ctx.request_id, FrontendEvent::MergeClickHistory { report }),
        Ok(Err(error)) => send_work_error(&ctx.sink, &ctx.request_id, error),
        Err(error) => send_work_error(
            &ctx.sink,
            &ctx.request_id,
            format!("merge click history failed: {error}"),
        ),
    }
}

fn build(
    work_db: &WorkDb,
    filter: MergeClickHistoryFilter,
    item_id: Option<String>,
    legacy_ipc_dir: &Path,
    journal_dir: Option<&Path>,
) -> anyhow::Result<MergeClickHistoryReport> {
    let scope = resolve_scope(work_db, item_id, filter.pr.as_deref())?;
    let window = Window {
        since_ms: filter.since_epoch_ms,
        until_ms: filter.until_epoch_ms,
    };
    let sources = Sources {
        journal_dir,
        legacy_ipc_dir: Some(legacy_ipc_dir),
    };
    let mut loaded = boss_merge_click_history::load(sources, window, &scope);
    if scope.is_unscoped() && loaded.work_item_ids().len() > MAX_RECEIPT_ITEMS {
        loaded.coverage.gaps.push(boss_protocol::MergeClickCoverageGap::builder()
            .kind("engine_requests_truncated")
            .detail(format!("Engine receipts limited to {MAX_RECEIPT_ITEMS} items; narrow by item or PR for complete receipt totals."))
            .build());
    }
    let receipt_items: BTreeSet<String> = if scope.is_unscoped() {
        loaded.work_item_ids().into_iter().take(MAX_RECEIPT_ITEMS).collect()
    } else {
        scope.work_item_ids.union(&loaded.work_item_ids()).cloned().collect()
    };
    let mut engine_requests: Vec<MergeEngineRequest> = Vec::new();
    for id in &receipt_items {
        let mut rows = work_db.list_task_field_audit(id)?;
        if scope.pr_exclusive && !scope.prs.is_empty() {
            rows.retain(|row| {
                row.new_value
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .and_then(|value| {
                        value
                            .get("pr_url")
                            .and_then(|url| url.as_str())
                            .and_then(boss_merge_click_history::pr_label)
                    })
                    .is_some_and(|pr| scope.prs.contains(&pr))
            });
        }
        engine_requests.extend(boss_merge_click_history::engine_requests_from_audit(id, &rows));
    }
    Ok(boss_merge_click_history::assemble(
        filter,
        &scope,
        loaded,
        engine_requests,
    ))
}

/// The work items and PRs a filter names. An item widens to its PR (and the
/// PR's other items) without dropping that item's presses on an earlier PR;
/// a PR query widens to every live item bound to it and keeps only that PR.
fn resolve_scope(work_db: &WorkDb, item_id: Option<String>, pr: Option<&str>) -> anyhow::Result<Scope> {
    let mut scope = Scope::default();
    let mut pr_refs: Vec<String> = Vec::new();
    if let Some(id) = item_id {
        if let Some(url) = work_item_pr_url(work_db, &id)? {
            pr_refs.push(url);
        }
        scope.work_item_ids.insert(id);
    }
    if let Some(pr) = pr.map(str::trim).filter(|pr| !pr.is_empty()) {
        pr_refs.push(pr.to_owned());
        scope.pr_exclusive = true;
    }
    for reference in pr_refs {
        let label = boss_merge_click_history::pr_label(&reference);
        let number = match &label {
            Some(label) => label.rsplit_once('#').and_then(|(_, n)| n.parse::<i64>().ok()),
            None => reference.trim_start_matches('#').parse::<i64>().ok(),
        };
        let Some(number) = number else {
            anyhow::bail!("`{reference}` is not a pull request URL, owner/repo#number, or PR number");
        };
        for (id, url) in work_db.merge_click_historical_pr_bindings(number)? {
            let found_label = boss_merge_click_history::pr_label(&url);
            if label.is_some() && found_label != label {
                continue;
            }
            scope.prs.extend(found_label);
            scope.work_item_ids.insert(id);
        }
        if label.is_none() && scope.work_item_ids.is_empty() {
            anyhow::bail!("No work item matches PR {number}; use owner/repo#number to query its journal directly.");
        }
        scope.prs.extend(label);
    }
    Ok(scope)
}

fn work_item_pr_url(work_db: &WorkDb, id: &str) -> anyhow::Result<Option<String>> {
    Ok(match work_db.get_work_item(id)? {
        WorkItem::Task(task) | WorkItem::Chore(task) => task.pr_url,
        WorkItem::Product(_) | WorkItem::Project(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_runtime::test_support::{create_test_chore_manual, create_test_product};
    use boss_protocol::WorkItemPatch;
    use serde_json::json;

    #[test]
    fn deleted_and_rebound_owners_keep_historical_receipts_and_legacy_clicks() {
        for deleted in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let db = WorkDb::open(dir.path().join("history.db")).unwrap();
            let product = create_test_product(&db);
            let task = create_test_chore_manual(&db, product.id.clone(), "historical merge");
            let revision = create_test_chore_manual(&db, product.id, "historical revision");
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET kind = 'revision', parent_task_id = ?1, deleted_at = '1797514295' WHERE id = ?2",
                    rusqlite::params![task.id, revision.id],
                )
                .unwrap();
            let old_pr = "https://github.com/example/repo/pull/42";
            let new_pr = "https://github.com/example/repo/pull/43";
            db.update_work_item(
                &task.id,
                WorkItemPatch {
                    pr_url: Some(old_pr.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            let conn = db.connect().unwrap();
            for (request, url) in [("old-request", old_pr), ("new-request", new_pr)] {
                conn.execute(
                    "INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis)
                    VALUES (?1, 'merge_intent', ?2, 'human', '1797514294', ?3)",
                    rusqlite::params![
                        task.id,
                        json!({"event": "requested", "pr_url": url}).to_string(),
                        format!("request={request}")
                    ],
                )
                .unwrap();
            }
            if deleted {
                conn.execute("UPDATE tasks SET deleted_at = '1797514295' WHERE id = ?1", [&task.id])
                    .unwrap();
            }
            drop(conn);
            if !deleted {
                db.update_work_item(
                    &task.id,
                    WorkItemPatch {
                        pr_url: Some(new_pr.into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let journal_dir = dir.path().join("journal");
            let ipc = dir.path().join("ipc");
            std::fs::create_dir_all(&journal_dir).unwrap();
            std::fs::create_dir_all(&ipc).unwrap();
            let ts = 1_797_514_294_000_i64;
            let journal = [
                json!({"ts_epoch_ms": ts, "click_id": "old-click", "event": "press", "work_item_id": task.id, "pr_url": old_pr}),
                json!({"ts_epoch_ms": ts + 1, "click_id": "old-click", "event": "sent", "request_id": "old-request"}),
                json!({"ts_epoch_ms": ts + 2, "click_id": "other-pr", "event": "press", "work_item_id": task.id, "pr_url": new_pr}),
            ];
            std::fs::write(
                journal_dir.join("merge-clicks-2026-12-17.jsonl"),
                journal.iter().map(|v| format!("{v}\n")).collect::<String>(),
            )
            .unwrap();
            let legacy =
                json!({"ts_epoch_ms": ts + 3, "kind": "merge_button_clicked", "body": {"work_item_id": task.id}});
            let revision_legacy =
                json!({"ts_epoch_ms": ts + 4, "kind": "merge_button_clicked", "body": {"work_item_id": revision.id}});
            std::fs::write(
                ipc.join("ipc-2026-12-17.jsonl"),
                format!("{legacy}\n{revision_legacy}\n"),
            )
            .unwrap();
            let filter = MergeClickHistoryFilter::builder().pr(old_pr).build();
            let report = build(&db, filter, None, &ipc, Some(&journal_dir)).unwrap();
            assert_eq!(report.totals.clicks, 1);
            assert_eq!(report.totals.legacy_clicks, 2);
            assert_eq!(report.totals.engine_requests, 1);
            assert_eq!(report.totals.engine_requests_linked, 1);
            assert_eq!(report.engine_requests[0].request_id.as_deref(), Some("old-request"));
            assert_eq!(report.engine_requests[0].click_id.as_deref(), Some("old-click"));
            assert!(!report.clicks.iter().any(|click| click.click_id == "other-pr"));

            if !deleted {
                let item_filter = MergeClickHistoryFilter::builder().work_item_id(task.id.clone()).build();
                let item_report = build(&db, item_filter, Some(task.id.clone()), &ipc, Some(&journal_dir)).unwrap();
                assert!(
                    item_report.clicks.iter().any(|click| click.click_id == "old-click"),
                    "an item query keeps presses on an earlier PR"
                );
                assert!(
                    item_report.clicks.iter().any(|click| click.click_id == "other-pr"),
                    "an item query keeps the item's later PR presses"
                );
                let receipt_ids: Vec<_> = item_report
                    .engine_requests
                    .iter()
                    .filter_map(|request| request.request_id.as_deref())
                    .collect();
                assert!(receipt_ids.contains(&"old-request"));
                assert!(receipt_ids.contains(&"new-request"));
            }
        }
    }
}
