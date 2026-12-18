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
    let result = tokio::task::spawn_blocking(move || build(&work_db, filter, item_id, &legacy_ipc_dir)).await;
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
) -> anyhow::Result<MergeClickHistoryReport> {
    let scope = resolve_scope(work_db, item_id, filter.pr.as_deref())?;
    let window = Window {
        since_ms: filter.since_epoch_ms,
        until_ms: filter.until_epoch_ms,
    };
    let sources = Sources {
        journal_dir: boss_merge_click_history::global_journal_dir(),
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
        scope.work_item_ids.clone()
    };
    let mut engine_requests: Vec<MergeEngineRequest> = Vec::new();
    for id in &receipt_items {
        let rows = work_db.list_task_field_audit(id)?;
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
/// PR's other items); a PR widens to every live item bound to it.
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
        for found in work_db.find_work_items_by_pr(number)? {
            let found_label = found
                .owner
                .pr_url
                .as_deref()
                .and_then(boss_merge_click_history::pr_label);
            if label.is_some() && found_label != label {
                continue;
            }
            scope.prs.extend(found_label);
            scope.work_item_ids.insert(found.owner.id.clone());
            scope
                .work_item_ids
                .extend(found.revisions.iter().map(|revision| revision.id.clone()));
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
