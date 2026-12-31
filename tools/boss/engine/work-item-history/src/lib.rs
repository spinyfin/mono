//! Pure assembly of unified chronological work-item history.
//!
//! Turns a [`WorkItemHistorySnapshot`] projected by `work-db` into a
//! [`WorkItemHistory`] payload ready for the macOS History timeline and CLI
//! callers. All timestamps are normalized without fabricating unknown legacy
//! values, events are deterministically ordered, and cost totals reuse
//! [`boss_cost_report::build_task_cost_report`].

use boss_engine_utils::iso8601::try_format_epoch_iso8601;
use std::collections::{BTreeMap, HashMap};

use boss_engine_storage_values::work_item_history::{
    HistoryAttentionGroupRecord, HistoryAttentionItemRecord, HistoryAuditRow, HistoryDecisionRecord,
    HistoryExecutionRecord, HistoryGuideFailedAttemptRecord, HistoryGuideVersionRecord, HistoryOperatorQuestionRecord,
    HistoryReviewVerdictRecord, HistoryRunRecord, HistoryTaskRecord, WorkItemHistorySnapshot,
};
use boss_protocol::{
    WorkItemHistory, WorkItemHistoryEvent, WorkItemHistoryEventKind, WorkItemHistoryLink, WorkItemHistoryLinkKind,
    WorkItemHistorySummary, WorkProvenance, WorkProvenanceSource, actor_subject, creation_sentence,
    legacy_created_via_sentence,
};
use serde_json::{Value, json};

pub use activity::{ACTIVITY_CURSOR_EPOCH, build_activity_feed};
pub use activity_actors::attach_activity_actors;

mod activity;
mod activity_actors;
mod attempts;
mod drafts;
mod merge;
mod timeline;
#[cfg(test)]
mod timeline_tests;

/// Options for [`build_work_item_history_with`]. The 3-argument builder
/// defaults `attempt_story` on so unit tests and CLI callers see the
/// attempt grouping; the RPC passes the kill switch.
#[derive(Debug, Clone, Copy)]
pub struct WorkItemHistoryBuildOptions {
    pub estimate_usd: bool,
    pub generated_at_epoch_s: i64,
    pub attempt_story: bool,
    /// Fold merge steps, keep recorded order, name PRs and publication times.
    pub plain_timeline: bool,
}

/// Assemble the unified chronological history for one work-item family.
pub fn build_work_item_history(
    snapshot: &WorkItemHistorySnapshot,
    estimate_usd: bool,
    generated_at_epoch_s: i64,
) -> WorkItemHistory {
    build_work_item_history_with(
        snapshot,
        WorkItemHistoryBuildOptions {
            estimate_usd,
            generated_at_epoch_s,
            attempt_story: true,
            plain_timeline: true,
        },
    )
}

/// Assemble history, honoring `attempt_story` so a kill switch can restore
/// pre-grouping titles and omit attempt metadata.
pub fn build_work_item_history_with(
    snapshot: &WorkItemHistorySnapshot,
    options: WorkItemHistoryBuildOptions,
) -> WorkItemHistory {
    let WorkItemHistoryBuildOptions {
        estimate_usd,
        generated_at_epoch_s,
        attempt_story,
        plain_timeline,
    } = options;
    let mut short_ids: HashMap<&str, Option<i64>> = HashMap::new();
    short_ids.insert(&snapshot.root.id, snapshot.root.short_id);
    for rev in &snapshot.revisions {
        short_ids.insert(&rev.id, rev.short_id);
    }

    let exec_by_id: HashMap<&str, &HistoryExecutionRecord> =
        snapshot.executions.iter().map(|e| (e.id.as_str(), e)).collect();

    let mut events: Vec<WorkItemHistoryEvent> = Vec::new();

    // 1. Creation with origin title/link.
    events.push(build_created_event(
        &snapshot.root,
        snapshot.source_automation_name.as_deref(),
    ));
    if let Some(origin) = &snapshot.origin {
        let created = &mut events[0];
        if snapshot.root.provenance.is_none() && created.metadata.contains_key("origin_task_short_id") {
            created.title = format!("Created from {}", origin.name);
        }
        let link = WorkItemHistoryLink {
            kind: WorkItemHistoryLinkKind::WorkItem,
            label: origin.name.clone(),
            target: origin.id.clone(),
        };
        if !created
            .links
            .iter()
            .any(|existing| existing.kind == link.kind && existing.target == link.target)
        {
            created.links.push(link);
        }
    }

    // 2. Actual run starts & finishes.
    for run in &snapshot.runs {
        let short_id = short_ids.get(run.work_item_id.as_str()).copied().flatten();
        let exec = exec_by_id.get(run.execution_id.as_str()).copied();
        append_run_events(&mut events, run, exec, short_id);
    }

    // 3. Revision creation & delivery.
    for rev in &snapshot.revisions {
        append_revision_events(&mut events, rev);
    }

    // 4. Audit rows (PR binding/head updates, CI results, merge-intent lifecycle,
    //    execution abandonments, review-guide views, archive/restore).
    let mut saw_pr_url_audit = false;
    let mut saw_pr_head_audit = false;
    let mut saw_ci_audit = false;
    let mut saw_root_archived_audit = false;
    let mut saw_root_deleted_audit = false;

    let mut merge_rows = Vec::new();
    let latest_archive_id = latest_archive_row_id(snapshot.audit_rows.iter(), &snapshot.root.id);
    for row in &snapshot.audit_rows {
        // A PR opened as a draft is shown as drafted, not also as opened.
        if drafts::is_drafted_binding(row, &snapshot.audit_rows) {
            saw_pr_url_audit = true;
            continue;
        }
        let short_id = short_ids.get(row.work_item_id.as_str()).copied().flatten();
        if let Some(mut ev) = build_audit_event(row, short_id, snapshot.root.pr_url.as_deref()) {
            if plain_timeline && row.property == "merge_intent" {
                merge_rows.push(ev);
                continue;
            }
            apply_latest_archived_reason(&mut ev, row, latest_archive_id, &snapshot.root);
            if plain_timeline
                && row.property == "pr_head_sha"
                && let Some(head) = row.new_value.as_deref()
            {
                describe_head_update(&mut ev, &snapshot.audit_rows, head, snapshot.root.pr_url.as_deref());
            }
            match row.property.as_str() {
                "pr_url" => saw_pr_url_audit = true,
                "pr_head_sha" => saw_pr_head_audit = true,
                "ci_required_state" => saw_ci_audit = true,
                "status"
                    if row.work_item_id == snapshot.root.id
                        && ev.kind == WorkItemHistoryEventKind::WorkItemArchived =>
                {
                    saw_root_archived_audit = true;
                }
                "deleted_at"
                    if row.work_item_id == snapshot.root.id && ev.kind == WorkItemHistoryEventKind::WorkItemDeleted =>
                {
                    saw_root_deleted_audit = true;
                }
                _ => {}
            }
            events.push(ev);
        }
    }

    events.extend(merge::fold(merge_rows, generated_at_epoch_s));

    // Legacy fallbacks (never fabricate timestamps!).
    if !saw_pr_url_audit
        && let Some(pr_url) = snapshot.root.pr_url.as_deref().filter(|s| !s.is_empty())
        && !drafts::was_drafted(&snapshot.audit_rows, pr_url)
    {
        let mut metadata = BTreeMap::new();
        metadata.insert("pr_url".into(), json!(pr_url));
        metadata.insert("legacy_inferred".into(), json!(true));
        let (ts, raw_bad) = match snapshot.pr_family_opened_at.as_deref() {
            Some(raw) => parse_timestamp_or_record_bad(raw),
            None => (None, None),
        };
        if let Some(bad) = raw_bad {
            metadata.insert("raw_timestamp".into(), json!(bad));
        }
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("legacy_pr_opened:{}", snapshot.root.id))
                .work_item_id(&snapshot.root.id)
                .maybe_work_item_short_id(snapshot.root.short_id)
                .kind(WorkItemHistoryEventKind::PrOpened)
                .title(format!("Pull request linked: {}", short_pr_label(pr_url)))
                .links(vec![pr_link(pr_url)])
                .metadata(metadata)
                .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
                .build(),
        );
    }

    if !saw_pr_head_audit {
        for exec in &snapshot.executions {
            let contributed = exec
                .revision_stop_contributed_head
                .as_deref()
                .or(exec.pr_head_after.as_deref())
                .filter(|s| !s.is_empty());
            if let Some(head) = contributed
                && exec.pr_head_before.as_deref() != Some(head)
            {
                let wid = exec.owner_task_id.as_deref().unwrap_or(&exec.work_item_id);
                let short_id = short_ids.get(wid).copied().flatten();
                let mut metadata = BTreeMap::new();
                metadata.insert("execution_id".into(), json!(exec.id));
                metadata.insert("head_sha".into(), json!(head));
                if let Some(before) = &exec.pr_head_before {
                    metadata.insert("previous_head_sha".into(), json!(before));
                }
                metadata.insert("legacy_inferred".into(), json!(true));
                let (ts, raw_bad) = match exec.pr_head_recorded_at.as_deref() {
                    Some(raw) => parse_timestamp_or_record_bad(raw),
                    None => (None, None),
                };
                if let Some(bad) = raw_bad {
                    metadata.insert("raw_timestamp".into(), json!(bad));
                }
                let mut links = Vec::new();
                if let Some(url) = exec.pr_url.as_deref().or(snapshot.root.pr_url.as_deref()) {
                    links.push(pr_link(url));
                }
                let mut event = WorkItemHistoryEvent::builder()
                    .id(format!("legacy_exec_head:{}", exec.id))
                    .work_item_id(wid)
                    .maybe_work_item_short_id(short_id)
                    .kind(WorkItemHistoryEventKind::PrHeadUpdated)
                    .title(format!("PR head updated to {}", short_sha(head)))
                    .links(links)
                    .metadata(metadata)
                    .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
                    .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
                    .build();
                if plain_timeline {
                    let pr_url = exec.pr_url.as_deref().or(snapshot.root.pr_url.as_deref());
                    describe_head_update(&mut event, &snapshot.audit_rows, head, pr_url);
                }
                events.push(event);
            }
        }
    }

    if !saw_ci_audit && let Some(ci_state) = snapshot.root.ci_required_state.as_deref().filter(|s| !s.is_empty()) {
        let mut metadata = BTreeMap::new();
        metadata.insert("ci_required_state".into(), json!(ci_state));
        metadata.insert("legacy_inferred".into(), json!(true));
        let mut links = Vec::new();
        if let Some(url) = snapshot.root.pr_url.as_deref() {
            links.push(pr_link(url));
        }
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("legacy_ci_state:{}", snapshot.root.id))
                .work_item_id(&snapshot.root.id)
                .maybe_work_item_short_id(snapshot.root.short_id)
                .kind(WorkItemHistoryEventKind::CiResult)
                .title(ci_state_sentence(ci_state))
                .maybe_detail(snapshot.root.ci_required_detail.clone())
                .outcome(ci_state)
                .links(links)
                .metadata(metadata)
                .build(),
        );
    }

    if !saw_root_archived_audit && snapshot.root.status == "archived" {
        let mut metadata = BTreeMap::new();
        metadata.insert("legacy_inferred".into(), json!(true));
        if let Some(reason) = &snapshot.root.archived_reason {
            metadata.insert("archived_reason".into(), json!(reason));
        }
        let (ts, raw_bad) = match snapshot.root.archived_at.as_deref() {
            Some(raw) => parse_timestamp_or_record_bad(raw),
            None => (None, None),
        };
        if let Some(bad) = raw_bad {
            metadata.insert("raw_timestamp".into(), json!(bad));
        }
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("legacy_archived:{}", snapshot.root.id))
                .work_item_id(&snapshot.root.id)
                .maybe_work_item_short_id(snapshot.root.short_id)
                .kind(WorkItemHistoryEventKind::WorkItemArchived)
                .maybe_actor(snapshot.root.archived_by.clone())
                .title(archive_provenance_title(snapshot.root.archived_by.as_deref()))
                .maybe_detail(snapshot.root.archived_reason.clone())
                .metadata(metadata)
                .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
                .build(),
        );
    }

    if !saw_root_deleted_audit && let Some(deleted_at) = snapshot.root.deleted_at.as_deref().filter(|s| !s.is_empty()) {
        let mut metadata = BTreeMap::new();
        metadata.insert("legacy_inferred".into(), json!(true));
        metadata.insert("soft_deleted".into(), json!(true));
        let (ts, raw_bad) = parse_timestamp_or_record_bad(deleted_at);
        if let Some(bad) = raw_bad {
            metadata.insert("raw_timestamp".into(), json!(bad));
        }
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("legacy_deleted:{}", snapshot.root.id))
                .work_item_id(&snapshot.root.id)
                .maybe_work_item_short_id(snapshot.root.short_id)
                .kind(WorkItemHistoryEventKind::WorkItemDeleted)
                .title("Work item deleted")
                .metadata(metadata)
                .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
                .build(),
        );
    }

    // 5. Automated reviews.
    for verdict in &snapshot.review_verdicts {
        let short_id = short_ids.get(verdict.work_item_id.as_str()).copied().flatten();
        events.push(build_review_event(verdict, short_id, snapshot.root.pr_url.as_deref()));
    }

    // 6. Review guide generations and failures.
    for version in &snapshot.guide_versions {
        events.push(build_guide_version_event(
            version,
            &snapshot.root.id,
            snapshot.root.short_id,
        ));
    }
    for attempt in &snapshot.guide_failed_attempts {
        events.push(build_guide_failed_event(
            attempt,
            &snapshot.root.id,
            snapshot.root.short_id,
        ));
    }

    // 7. Operator questions, attentions, and owner decisions.
    for question in &snapshot.operator_questions {
        let short_id = short_ids.get(question.work_item_id.as_str()).copied().flatten();
        append_operator_question_events(&mut events, question, short_id);
    }
    for item in &snapshot.attention_items {
        let short_id = short_ids.get(item.work_item_id.as_str()).copied().flatten();
        append_attention_item_events(&mut events, item, short_id);
    }
    for group in &snapshot.attention_groups {
        let short_id = short_ids.get(group.work_item_id.as_str()).copied().flatten();
        append_attention_group_events(&mut events, group, short_id);
    }
    for decision in &snapshot.decisions {
        let short_id = short_ids.get(decision.work_item_id.as_str()).copied().flatten();
        events.push(build_decision_event(decision, short_id));
    }

    timeline::mark_folded_run_starts(&mut events, !plain_timeline);
    if plain_timeline {
        timeline::sort(&mut events);
    } else {
        // Known timestamps ascending, unknown last, tie-broken by lifecycle
        // priority and stable event id.
        events.sort_by(|a, b| {
            (
                a.occurred_at_epoch_s.is_none(),
                a.occurred_at_epoch_s.unwrap_or(i64::MAX),
                kind_priority(a.kind),
                a.id.as_str(),
            )
                .cmp(&(
                    b.occurred_at_epoch_s.is_none(),
                    b.occurred_at_epoch_s.unwrap_or(i64::MAX),
                    kind_priority(b.kind),
                    b.id.as_str(),
                ))
        });
    }

    // Prefer recorded titles over numeric PR labels. Legacy records may not
    // have a PR title; the owning work item's title still identifies the work.
    let costs_by_run: HashMap<&str, _> = snapshot
        .cost_records
        .iter()
        .map(|row| (row.run_id.as_str(), row))
        .collect();
    for event in &mut events {
        if let Some(cost) = event
            .metadata
            .get("run_id")
            .and_then(Value::as_str)
            .and_then(|id| costs_by_run.get(id))
        {
            if let Some(effort) = cost.effort_value.as_ref().or(cost.effort_level.as_ref()) {
                event
                    .metadata
                    .entry("effort".to_owned())
                    .or_insert_with(|| json!(effort));
            }
            event.metadata.insert("input_tokens".into(), json!(cost.input_tokens));
            event.metadata.insert("output_tokens".into(), json!(cost.output_tokens));
            event
                .metadata
                .insert("cache_read_tokens".into(), json!(cost.cache_read_tokens));
            event
                .metadata
                .insert("cache_creation_tokens".into(), json!(cost.cache_creation_tokens));
        }
        for link in &mut event.links {
            if link.kind == WorkItemHistoryLinkKind::PullRequest {
                link.label = snapshot.pr_title.as_deref().unwrap_or(&snapshot.root.name).to_owned();
            }
        }
    }

    if attempt_story {
        attempts::apply_attempt_story(&mut events, snapshot);
    }

    // Summary & cost aggregation (reusing boss-cost-report).
    let created_at_epoch_s = parse_timestamp(&snapshot.root.created_at).map(|t| t.epoch_s);
    let completed_at_epoch_s = snapshot
        .root
        .completed_at
        .as_deref()
        .and_then(parse_timestamp)
        .map(|t| t.epoch_s);
    let elapsed_secs = created_at_epoch_s.map(|created| {
        let end = completed_at_epoch_s.unwrap_or(generated_at_epoch_s);
        end.saturating_sub(created).max(0)
    });

    let mut cost = boss_cost_report::build_task_cost_report(
        &snapshot.root.id,
        snapshot.root.short_id,
        &snapshot.root.name,
        &snapshot.cost_records,
        estimate_usd,
        generated_at_epoch_s,
    );
    cost.revisions_included = snapshot.cost_revisions_included;

    let summary = WorkItemHistorySummary::builder()
        .cost(cost)
        .current_status(&snapshot.root.status)
        .deleted(snapshot.root.deleted_at.is_some())
        .revision_count(snapshot.revisions.len() as u64)
        .run_count(snapshot.runs.len() as u64)
        .maybe_blocked_reason(snapshot.root.blocked_reason.clone())
        .maybe_completed_at_epoch_s(completed_at_epoch_s)
        .maybe_created_at_epoch_s(created_at_epoch_s)
        .maybe_elapsed_secs(elapsed_secs)
        .build();

    WorkItemHistory::builder()
        .work_item_id(&snapshot.requested_work_item_id)
        .root_work_item_id(&snapshot.root.id)
        .maybe_short_id(snapshot.root.short_id)
        .events(events)
        .generated_at_epoch_s(generated_at_epoch_s)
        .kind(&snapshot.root.kind)
        .name(&snapshot.root.name)
        .summary(summary)
        .maybe_pr_url(snapshot.root.pr_url.clone())
        .build()
}

pub(crate) struct NormalizedTimestamp {
    pub epoch_s: i64,
    pub rfc3339: String,
}

pub(crate) fn parse_timestamp(raw: &str) -> Option<NormalizedTimestamp> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<i64>() {
        if secs <= 0 {
            return None;
        }
        return Some(NormalizedTimestamp {
            epoch_s: secs,
            rfc3339: try_format_epoch_iso8601(secs)?,
        });
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        let secs = dt.timestamp();
        if secs <= 0 {
            return None;
        }
        return Some(NormalizedTimestamp {
            epoch_s: secs,
            rfc3339: try_format_epoch_iso8601(secs)?,
        });
    }
    None
}

fn parse_timestamp_or_record_bad(raw: &str) -> (Option<NormalizedTimestamp>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    match parse_timestamp(trimmed) {
        Some(ts) => (Some(ts), None),
        None => (None, Some(trimmed.to_owned())),
    }
}

fn kind_priority(kind: WorkItemHistoryEventKind) -> u8 {
    match kind {
        WorkItemHistoryEventKind::WorkItemCreated => 0,
        WorkItemHistoryEventKind::RevisionCreated => 1,
        WorkItemHistoryEventKind::RunStarted => 2,
        WorkItemHistoryEventKind::RunFinished => 3,
        WorkItemHistoryEventKind::ExecutionAbandoned => 4,
        WorkItemHistoryEventKind::PrOpened => 5,
        WorkItemHistoryEventKind::PrDrafted => 5,
        WorkItemHistoryEventKind::PrPublished => 16,
        WorkItemHistoryEventKind::PrReturnedToDraft => 16,
        WorkItemHistoryEventKind::PrHeadUpdated => 6,
        WorkItemHistoryEventKind::RevisionDelivered => 7,
        WorkItemHistoryEventKind::CiResult => 8,
        WorkItemHistoryEventKind::ReviewCompleted => 9,
        WorkItemHistoryEventKind::ReviewStarted => 9,
        WorkItemHistoryEventKind::ReviewGuideGenerated => 10,
        WorkItemHistoryEventKind::ReviewGuideFailed => 11,
        WorkItemHistoryEventKind::ReviewGuideViewed => 12,
        WorkItemHistoryEventKind::AttentionRaised => 13,
        WorkItemHistoryEventKind::DecisionRecorded => 14,
        WorkItemHistoryEventKind::AttentionResolved => 15,
        WorkItemHistoryEventKind::MergeRequested => 16,
        WorkItemHistoryEventKind::MergeCancelled => 18,
        WorkItemHistoryEventKind::MergeDeferred => 17,
        WorkItemHistoryEventKind::MergeDequeued => 17,
        WorkItemHistoryEventKind::MergeEnded => 18,
        WorkItemHistoryEventKind::MergeQueued => 16,
        WorkItemHistoryEventKind::MergeNote => 18,
        WorkItemHistoryEventKind::PrMerged => 19,
        WorkItemHistoryEventKind::WorkItemArchived => 20,
        WorkItemHistoryEventKind::WorkItemDeleted => 20,
        WorkItemHistoryEventKind::WorkItemFailed => 13,
        WorkItemHistoryEventKind::WorkItemResumed => 2,
        WorkItemHistoryEventKind::WorkItemRestored => 21,
        WorkItemHistoryEventKind::WorkItemStarted => 2,
        WorkItemHistoryEventKind::ParkScheduleChanged => 22,
    }
}

fn build_created_event(root: &HistoryTaskRecord, automation_name: Option<&str>) -> WorkItemHistoryEvent {
    let mut links = Vec::new();
    let mut metadata = BTreeMap::new();
    metadata.insert("kind".into(), json!(root.kind));
    metadata.insert("created_via".into(), json!(root.created_via));

    let external_upstream = root.external_ref_upstream_title.as_deref().filter(|s| !s.is_empty());
    let external_canonical = root.external_ref_canonical_id.as_deref().filter(|s| !s.is_empty());
    let external_web_url = root.external_ref_web_url.as_deref().filter(|s| !s.is_empty());

    let provenance_links = root
        .provenance
        .as_deref()
        .map(provenance_history_links)
        .unwrap_or_default();
    let title = if let Some(provenance) = root.provenance.as_deref() {
        metadata.insert(
            "creator_kind".into(),
            serde_json::to_value(provenance.creator_kind).unwrap_or(Value::Null),
        );
        if let Some(actor) = &provenance.creator_actor {
            metadata.insert("creator_actor".into(), json!(actor));
        }
        links.extend(provenance_links.clone());
        creation_sentence(provenance, &root.kind)
    } else if let Some(origin_label) = external_upstream.or(external_canonical) {
        if let Some(ref_kind) = &root.external_ref_kind {
            metadata.insert("external_ref_kind".into(), json!(ref_kind));
        }
        if let Some(canon) = external_canonical {
            metadata.insert("external_ref_canonical_id".into(), json!(canon));
        }
        if let Some(web_url) = external_web_url {
            links.push(WorkItemHistoryLink {
                kind: WorkItemHistoryLinkKind::Origin,
                label: origin_label.to_owned(),
                target: web_url.to_owned(),
            });
        }
        match external_upstream {
            Some(upstream) => format!("Created from origin: {upstream}"),
            None => format!("Created from {origin_label}"),
        }
    } else if let Some(aid) = root.source_automation_id.as_deref().filter(|s| !s.is_empty()) {
        metadata.insert("source_automation_id".into(), json!(aid));
        match automation_name {
            Some(name) => format!("Created by automation \"{name}\""),
            None => "Created by automation".to_owned(),
        }
    } else if let Some(pr_num) = root.origin_pr_number {
        metadata.insert("origin_pr_number".into(), json!(pr_num));
        format!("Created from PR #{pr_num}")
    } else if let Some(origin_short) = root.origin_task_short_id {
        metadata.insert("origin_task_short_id".into(), json!(origin_short));
        format!("Created from work item #{origin_short}")
    } else if let Some(doc_path) = root.doc_path.as_deref().filter(|s| !s.is_empty()) {
        metadata.insert("doc_path".into(), json!(doc_path));
        links.push(WorkItemHistoryLink {
            kind: WorkItemHistoryLinkKind::Document,
            label: doc_path.to_owned(),
            target: doc_path.to_owned(),
        });
        format!("Created for document {doc_path}")
    } else {
        human_created_via_sentence(&root.created_via)
    };

    let (ts, raw_bad) = parse_timestamp_or_record_bad(&root.created_at);
    if let Some(bad) = raw_bad {
        metadata.insert("raw_timestamp".into(), json!(bad));
    }

    WorkItemHistoryEvent::builder()
        .id(format!("created:{}", root.id))
        .work_item_id(&root.id)
        .maybe_work_item_short_id(root.short_id)
        .kind(WorkItemHistoryEventKind::WorkItemCreated)
        .title(title)
        .links(links)
        .metadata(metadata)
        .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
        .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
        .build()
}

fn append_run_events(
    events: &mut Vec<WorkItemHistoryEvent>,
    run: &HistoryRunRecord,
    exec: Option<&HistoryExecutionRecord>,
    short_id: Option<i64>,
) {
    let driver_label = run.driver.as_deref().filter(|s| !s.is_empty()).unwrap_or("Worker");
    let kind_label = human_execution_kind(&run.execution_kind);

    let (start_ts, start_bad) = match run.started_at.as_deref() {
        Some(raw) => parse_timestamp_or_record_bad(raw),
        None => (None, None),
    };
    let mut start_meta = base_run_metadata(run, exec);
    if let Some(bad) = start_bad {
        start_meta.insert("raw_timestamp".into(), json!(bad));
    }
    let mut start_links = Vec::new();
    if let Some(path) = run.transcript_path.as_deref().filter(|s| !s.is_empty()) {
        start_links.push(WorkItemHistoryLink {
            kind: WorkItemHistoryLinkKind::Transcript,
            label: "Transcript".to_owned(),
            target: path.to_owned(),
        });
    }
    events.push(
        WorkItemHistoryEvent::builder()
            .id(format!("run_started:{}", run.id))
            .work_item_id(&run.work_item_id)
            .maybe_work_item_short_id(short_id)
            .kind(WorkItemHistoryEventKind::RunStarted)
            .actor(driver_label)
            .title(format!("{driver_label} {kind_label} run started"))
            .links(start_links.clone())
            .metadata(start_meta)
            .maybe_occurred_at_epoch_s(start_ts.as_ref().map(|t| t.epoch_s))
            .maybe_occurred_at_rfc3339(start_ts.as_ref().map(|t| t.rfc3339.clone()))
            .build(),
    );

    let is_terminal = run.finished_at.is_some()
        || matches!(
            run.status.as_str(),
            "completed" | "succeeded" | "failed" | "cancelled" | "abandoned" | "orphaned" | "timed_out" | "error"
        );
    if is_terminal {
        let (finish_ts, finish_bad) = match run.finished_at.as_deref() {
            Some(raw) => parse_timestamp_or_record_bad(raw),
            None => (None, None),
        };
        let duration_secs = match (&start_ts, &finish_ts) {
            (Some(s), Some(f)) if f.epoch_s >= s.epoch_s => Some(f.epoch_s - s.epoch_s),
            _ => None,
        };
        let outcome = exec
            .and_then(|e| e.run_done_outcome.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or(&run.status);
        let mut finish_meta = base_run_metadata(run, exec);
        if let Some(bad) = finish_bad {
            finish_meta.insert("raw_timestamp".into(), json!(bad));
        }
        let duration_suffix = duration_secs
            .map(|d| format!(", {}", format_duration(d)))
            .unwrap_or_default();
        let detail = run
            .error_text
            .clone()
            .or_else(|| run.result_summary.clone())
            .or_else(|| exec.and_then(|e| e.last_error.clone()));
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("run_finished:{}", run.id))
                .work_item_id(&run.work_item_id)
                .maybe_work_item_short_id(short_id)
                .kind(WorkItemHistoryEventKind::RunFinished)
                .actor(driver_label)
                .title(format!(
                    "{driver_label} {kind_label} run finished ({}{duration_suffix})",
                    humanize_code(outcome)
                ))
                .maybe_detail(detail)
                .outcome(outcome)
                .maybe_duration_secs(duration_secs)
                .links(start_links)
                .metadata(finish_meta)
                .maybe_occurred_at_epoch_s(finish_ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(finish_ts.map(|t| t.rfc3339))
                .build(),
        );
    }
}

fn base_run_metadata(run: &HistoryRunRecord, exec: Option<&HistoryExecutionRecord>) -> BTreeMap<String, Value> {
    let mut meta = BTreeMap::new();
    meta.insert("run_id".into(), json!(run.id));
    meta.insert("execution_id".into(), json!(run.execution_id));
    meta.insert("execution_kind".into(), json!(run.execution_kind));
    meta.insert("run_status".into(), json!(run.status));
    if let Some(driver) = &run.driver {
        meta.insert("driver".into(), json!(driver));
    }
    if let Some(model) = &run.model {
        meta.insert("model".into(), json!(model));
    }
    if let Some(path) = &run.transcript_path {
        meta.insert("transcript_path".into(), json!(path));
    }
    if let Some(exec) = exec {
        if let Some(outcome) = &exec.run_done_outcome {
            meta.insert("run_done_outcome".into(), json!(outcome));
        }
        if let Some(cause) = &exec.terminal_cause {
            meta.insert("terminal_cause".into(), json!(cause));
        }
    }
    meta
}

fn append_revision_events(events: &mut Vec<WorkItemHistoryEvent>, rev: &HistoryTaskRecord) {
    let mut create_meta = BTreeMap::new();
    create_meta.insert("revision_id".into(), json!(rev.id));
    create_meta.insert("created_via".into(), json!(rev.created_via));
    let (create_ts, create_bad) = parse_timestamp_or_record_bad(&rev.created_at);
    if let Some(bad) = create_bad {
        create_meta.insert("raw_timestamp".into(), json!(bad));
    }
    let rev_link = WorkItemHistoryLink {
        kind: WorkItemHistoryLinkKind::WorkItem,
        label: rev.name.clone(),
        target: rev.id.clone(),
    };
    events.push(
        WorkItemHistoryEvent::builder()
            .id(format!("revision_created:{}", rev.id))
            .work_item_id(&rev.id)
            .maybe_work_item_short_id(rev.short_id)
            .kind(WorkItemHistoryEventKind::RevisionCreated)
            .title(format!("Revision created: {}", rev.name))
            .links(vec![rev_link.clone()])
            .metadata(create_meta)
            .maybe_occurred_at_epoch_s(create_ts.as_ref().map(|t| t.epoch_s))
            .maybe_occurred_at_rfc3339(create_ts.map(|t| t.rfc3339))
            .build(),
    );

    if rev.revision_delivered_at.is_some() || matches!(rev.status.as_str(), "done" | "in_review") {
        let mut deliv_meta = BTreeMap::new();
        deliv_meta.insert("revision_id".into(), json!(rev.id));
        deliv_meta.insert("revision_status".into(), json!(rev.status));
        // Completion can record archival or a parent merge. Migration recovers
        // trustworthy legacy delivery times into the dedicated column.
        let (deliv_ts, deliv_bad) = match rev.revision_delivered_at.as_deref() {
            Some(raw) => parse_timestamp_or_record_bad(raw),
            None => (None, None),
        };
        if let Some(bad) = deliv_bad {
            deliv_meta.insert("raw_timestamp".into(), json!(bad));
        }
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("revision_delivered:{}", rev.id))
                .work_item_id(&rev.id)
                .maybe_work_item_short_id(rev.short_id)
                .kind(WorkItemHistoryEventKind::RevisionDelivered)
                .title(format!("Revision delivered: {}", rev.name))
                .outcome(&rev.status)
                .links(vec![rev_link])
                .metadata(deliv_meta)
                .maybe_occurred_at_epoch_s(deliv_ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(deliv_ts.map(|t| t.rfc3339))
                .build(),
        );
    }
}

/// Name the PR, and date the update by the worker's publication when one was
/// recorded; otherwise say the time is when Boss noticed the push.
fn describe_head_update(event: &mut WorkItemHistoryEvent, rows: &[HistoryAuditRow], head: &str, pr_url: Option<&str>) {
    if let Some(url) = pr_url {
        event.title = format!("{}: {}", event.title, short_pr_label(url));
    }
    // A head cannot have been published after Boss saw it: such a record came
    // from a command that pushed nothing.
    let noticed = event.occurred_at_epoch_s;
    let published = timeline::publication_of(rows, head)
        .and_then(|row| parse_timestamp_or_record_bad(&row.changed_at).0)
        .filter(|ts| noticed.is_none_or(|noticed| ts.epoch_s <= noticed));
    let note = match published {
        Some(ts) => {
            if let Some(noticed) = &event.occurred_at_rfc3339 {
                event.metadata.insert("noticed_at".into(), json!(noticed));
            }
            event.occurred_at_epoch_s = Some(ts.epoch_s);
            event.occurred_at_rfc3339 = Some(ts.rfc3339);
            event.timestamp_is_lower_bound = false;
            "The time is when the worker published this commit."
        }
        None if event.occurred_at_epoch_s.is_some() => {
            "The time is when Boss noticed this push; Boss has no record of when it was pushed."
        }
        None => return,
    };
    event.detail = Some(match event.detail.take() {
        Some(detail) => format!("{detail} {note}"),
        None => note.to_owned(),
    });
}

/// The id of the root's most recent move into `archived`.
pub(crate) fn latest_archive_row_id<'a>(rows: impl Iterator<Item = &'a HistoryAuditRow>, root_id: &str) -> Option<i64> {
    rows.filter(|row| {
        row.work_item_id == root_id
            && row.property == "status"
            && row.new_value.as_deref() == Some("archived")
            && row.old_value.as_deref() != Some("archived")
    })
    .map(|row| row.id)
    .max()
}

/// The task's stored `archived_reason` describes its latest archive only, so
/// both surfaces apply it there and nowhere else.
pub(crate) fn apply_latest_archived_reason(
    event: &mut WorkItemHistoryEvent,
    row: &HistoryAuditRow,
    latest_archive_id: Option<i64>,
    root: &HistoryTaskRecord,
) {
    if event.kind == WorkItemHistoryEventKind::WorkItemArchived
        && row.work_item_id == root.id
        && Some(row.id) == latest_archive_id
        && root.archived_reason.is_some()
    {
        event.detail = root.archived_reason.clone();
    }
}

pub(crate) fn plain_merge_reason(reason: &str) -> String {
    match reason {
        "" | "active" | "merged" | "dequeued" => String::new(),
        "new_request" | "superseded" => "a newer merge request replaced it".to_owned(),
        "task_deleted" => "the task was deleted".to_owned(),
        "pr_rebound" => "the pull request changed".to_owned(),
        "task_finished" => "the task was completed".to_owned(),
        "moved_out_of_review" => "the task left review".to_owned(),
        "parked" => "the task was parked".to_owned(),
        "changes_requested" => "changes were requested".to_owned(),
        "blocked" => "the task was blocked".to_owned(),
        "non_remediation_revision" => "a revision replaced the request".to_owned(),
        "failed_checks" | "checks_failed" | "test_failure" | "failed" => "required checks failed".to_owned(),
        "head_conflict" | "merge_conflict" => "the pull request has merge conflicts".to_owned(),
        "base_branch_mismatch" => "the target branch changed".to_owned(),
        "withdrawn_by_user" => "you withdrew the request".to_owned(),
        "removed_from_merge_queue" => "the pull request left the merge queue".to_owned(),
        "repair_outside_scope" => "the repair changed work outside its scope".to_owned(),
        "repair_reversed_owner_decision" => "the repair reversed an owner decision".to_owned(),
        "repair_missing_main_snapshot" => "the repair could not be compared with the main branch".to_owned(),
        "awaiting_owner_decision" => "an owner decision is needed".to_owned(),
        "awaiting_delta_review" => "the repair needs review".to_owned(),
        "owner_declined" => "the owner declined to continue".to_owned(),
        "resolution_stopped" => "conflict resolution was stopped".to_owned(),
        "ci_fix_declined" => "automatic check repairs will not continue".to_owned(),
        "ci_failure_exhausted" | "queue_ci_budget_exhausted" => {
            "automatic check repairs reached their limit".to_owned()
        }
        "changed_outside_remediation" => "the pull request changed outside an automatic repair".to_owned(),
        "waiting_for_review_fix" => "review findings need a fix".to_owned(),
        "attempt_ended" => "the merge attempt ended".to_owned(),
        "remerge_limit" => "automatic merge retries reached their limit".to_owned(),
        "github_retry_exhausted" | "remerge_unanswered" => {
            "GitHub could not be reached after repeated attempts".to_owned()
        }
        "remerge_refused" => "GitHub refused the merge".to_owned(),
        "no_decision" => "a decision is needed before merging again".to_owned(),
        _ => "no reason was recorded".to_owned(),
    }
}

pub(crate) fn merge_intent_title(event_name: &str, pr_label: Option<&str>, reason: &str) -> String {
    let label = pr_label.unwrap_or("pull request");
    let why = plain_merge_reason(reason);
    match event_name {
        "accepted" => format!("Set to merge: {label}"),
        "cleared" => {
            if why.is_empty() {
                format!("Merge cancelled: {label}")
            } else {
                format!("Merge cancelled: {label} — {why}")
            }
        }
        "dequeued" => {
            if why.is_empty() {
                format!("Removed from the merge queue: {label}")
            } else {
                format!("Removed from the merge queue: {label} — {why}")
            }
        }
        _ => label.to_owned(),
    }
}

fn archive_provenance_title(mechanism: Option<&str>) -> String {
    let actor = match mechanism {
        Some("manual_status_change" | "human") => Some("human"),
        Some("boss_status_change" | "boss") => Some("boss"),
        Some("bg_coordinator_status_change" | "bg_coordinator") => Some("bg_coordinator"),
        Some(
            "engine_status_change"
            | "engine"
            | "progression_archive_revision"
            | "ci_watch_supersession"
            | "conflict_watch_supersession"
            | "revision_parent_close_dispatch_reconciliation"
            | "revision_parent_close_sweep",
        ) => Some("engine"),
        _ => None,
    };
    archive_title(actor)
}

fn archive_title(actor: Option<&str>) -> String {
    match actor.map(str::trim).filter(|actor| !actor.is_empty()) {
        Some("human") => "You archived this work item".to_owned(),
        Some("engine" | "progression") => "Boss archived this work item".to_owned(),
        Some("boss") => "The Boss coordinator archived this work item".to_owned(),
        Some("bg_coordinator") => "The background coordinator archived this work item".to_owned(),
        Some("unknown") | None => "Work item archived".to_owned(),
        Some(actor) => format!("{actor} archived this work item"),
    }
}

fn actor_phrase(actor: &str) -> String {
    match actor {
        "human" => "you".to_owned(),
        "engine" => "the engine".to_owned(),
        "boss" => "the coordinator".to_owned(),
        "worker" => "an agent".to_owned(),
        "bg_coordinator" => "the background coordinator".to_owned(),
        "progression" => "progression".to_owned(),
        other => actor_subject(other),
    }
}

/// Plain-language reason derived from a lifecycle row's recorded `reason_code`
/// or `basis` when no explicit `detail` text was stored.
pub(crate) fn lifecycle_reason(row: &HistoryAuditRow) -> Option<String> {
    let code = row
        .reason_code
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| (!row.basis.is_empty()).then_some(row.basis.as_str()))?;
    let text = match code {
        "task_deleted" | "delete_task" | "soft_delete" | "delete_work_item" => {
            return Some(format!("Deleted by {}", actor_phrase(&row.actor)));
        }
        "restore_task" | "restore_work_item" | "undelete" | "undelete_task" => {
            return Some(format!("Restored by {}", actor_phrase(&row.actor)));
        }
        "manual_status_change" => "Changed manually",
        "boss_status_change" => "Changed by a worker",
        "engine_status_change" => "Changed by the engine",
        "parent_close_sweep" | "revision_parent_close_sweep" => "Parent pull request closed",
        "revision_parent_close_dispatch_reconciliation" => "Parent pull request closed",
        "ci_watch_supersession" => "Superseded by a newer CI run",
        "conflict_watch_supersession" => "Superseded by a newer conflict check",
        "progression_archive_revision" => "Archived during progression",
        "test" | "unknown_legacy" | "unattributed_write" => return None,
        _ => match row.actor.as_str() {
            "human" => "Changed by a person",
            "engine" => "Changed by the engine",
            _ => return None,
        },
    };
    Some(text.to_owned())
}

fn build_audit_event(
    row: &HistoryAuditRow,
    short_id: Option<i64>,
    root_pr_url: Option<&str>,
) -> Option<WorkItemHistoryEvent> {
    let mut metadata = BTreeMap::new();
    metadata.insert("audit_id".into(), json!(row.id));
    metadata.insert("property".into(), json!(row.property));
    metadata.insert("basis".into(), json!(row.basis));
    if let Some(reason_code) = &row.reason_code {
        metadata.insert("reason_code".into(), json!(reason_code));
    }
    if let Some(op_id) = &row.operation_id {
        metadata.insert("operation_id".into(), json!(op_id));
    }
    if let Some(exec_id) = &row.execution_id {
        metadata.insert("execution_id".into(), json!(exec_id));
    }

    // Legacy backfill rows stamped with `unknown_legacy` carry migration time,
    // not the real event time: keep their timestamp unknown (never fabricated).
    let (ts, is_lower_bound) = if row.basis == "unknown_legacy" {
        metadata.insert("legacy_timestamp_unknown".into(), json!(true));
        (None, false)
    } else {
        let (parsed, raw_bad) = parse_timestamp_or_record_bad(&row.changed_at);
        if let Some(bad) = raw_bad {
            metadata.insert("raw_timestamp".into(), json!(bad));
        }
        (parsed, row.age_is_lower_bound)
    };

    let (kind, title, detail, outcome, links) = match row.property.as_str() {
        "pr_url" => {
            let new_url = row.new_value.as_deref().filter(|s| !s.is_empty())?;
            metadata.insert("pr_url".into(), json!(new_url));
            if let Some(old_url) = row.old_value.as_deref().filter(|s| !s.is_empty()) {
                metadata.insert("previous_pr_url".into(), json!(old_url));
            }
            let title = if row.old_value.is_some() {
                format!("Bound pull request changed to {}", short_pr_label(new_url))
            } else {
                format!("Pull request opened: {}", short_pr_label(new_url))
            };
            (
                WorkItemHistoryEventKind::PrOpened,
                title,
                row.detail.clone(),
                None,
                vec![pr_link(new_url)],
            )
        }
        boss_engine_storage_values::draft_publication::DRAFT_CREATED_PROPERTY
        | boss_engine_storage_values::draft_publication::DRAFT_PUBLISHED_PROPERTY
        | boss_engine_storage_values::draft_publication::DRAFT_RETURNED_PROPERTY => {
            let url = row.new_value.as_deref().filter(|s| !s.is_empty())?;
            metadata.insert("pr_url".into(), json!(url));
            let (kind, title) = drafts::describe(row, &short_pr_label(url));
            (kind, title, row.detail.clone(), None, vec![pr_link(url)])
        }
        "pr_head_sha" => {
            let new_sha = row.new_value.as_deref().filter(|s| !s.is_empty())?;
            metadata.insert("head_sha".into(), json!(new_sha));
            if let Some(old_sha) = row.old_value.as_deref().filter(|s| !s.is_empty()) {
                metadata.insert("previous_head_sha".into(), json!(old_sha));
            }
            let mut links = Vec::new();
            if let Some(url) = root_pr_url {
                links.push(pr_link(url));
            }
            (
                WorkItemHistoryEventKind::PrHeadUpdated,
                format!("PR head updated to {}", short_sha(new_sha)),
                row.detail.clone(),
                None,
                links,
            )
        }
        "ci_required_state" => {
            let state = row.new_value.as_deref().filter(|s| !s.is_empty())?;
            metadata.insert("ci_required_state".into(), json!(state));
            if let Some(old) = row.old_value.as_deref().filter(|s| !s.is_empty()) {
                metadata.insert("previous_ci_required_state".into(), json!(old));
            }
            let mut links = Vec::new();
            if let Some(url) = root_pr_url {
                links.push(pr_link(url));
            }
            (
                WorkItemHistoryEventKind::CiResult,
                ci_state_sentence(state),
                row.detail.clone(),
                Some(state.to_owned()),
                links,
            )
        }
        "review_batch" => {
            let payload: Value = row
                .detail
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let findings = payload.get("findings_count").and_then(Value::as_i64).unwrap_or(0);
            let revision = payload.get("revision_task_id").and_then(Value::as_str);
            if let Some(batch_id) = payload.get("batch_id").and_then(Value::as_str) {
                metadata.insert("batch_id".into(), json!(batch_id));
            }
            metadata.insert("findings_count".into(), json!(findings));
            if let Some(rev) = revision {
                metadata.insert("revision_task_id".into(), json!(rev));
            }
            let state = row.new_value.as_deref().unwrap_or_default();
            let mut links = Vec::new();
            if let Some(url) = root_pr_url {
                links.push(pr_link(url));
            }
            if let Some(rev) = revision {
                links.push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::WorkItem,
                    label: "Revision".to_owned(),
                    target: rev.to_owned(),
                });
            }
            let (kind, title, outcome) = match state {
                "started" => (
                    WorkItemHistoryEventKind::ReviewStarted,
                    "Review started".to_owned(),
                    "started",
                ),
                "failed" => (
                    WorkItemHistoryEventKind::ReviewCompleted,
                    "Review failed".to_owned(),
                    "failed",
                ),
                _ => {
                    let findings_label = match findings {
                        0 => "no findings".to_owned(),
                        1 => "1 finding".to_owned(),
                        n => format!("{n} findings"),
                    };
                    let mut title = format!("Review completed: {findings_label}");
                    if revision.is_some() {
                        title.push_str(", revision created");
                    }
                    (WorkItemHistoryEventKind::ReviewCompleted, title, "completed")
                }
            };
            (kind, title, None, Some(outcome.to_owned()), links)
        }
        "owner_question" => {
            let payload: Value = row
                .detail
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            if let Some(question_id) = payload.get("question_id").and_then(Value::as_str) {
                metadata.insert("question_id".into(), json!(question_id));
            }
            let (kind, title, outcome) = match row.new_value.as_deref() {
                Some("needed") => (
                    WorkItemHistoryEventKind::AttentionRaised,
                    "Needs your answer".to_owned(),
                    "needed",
                ),
                Some("answered") => (
                    WorkItemHistoryEventKind::DecisionRecorded,
                    "Owner answered".to_owned(),
                    "answered",
                ),
                // Withdrawn, superseded, or answered in the background. Do not
                // treat these as a new request for the owner.
                _ => return None,
            };
            (kind, title, None, Some(outcome.to_owned()), Vec::new())
        }
        "required_ci_failure" => {
            let payload: Value = row
                .detail
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            if let Some(pr_url) = payload.get("pr_url").and_then(Value::as_str) {
                metadata.insert("pr_url".into(), json!(pr_url));
            }
            if let Some(head) = payload.get("head_sha").and_then(Value::as_str) {
                metadata.insert("head_sha".into(), json!(head));
            }
            let mut links = Vec::new();
            if let Some(url) = payload.get("pr_url").and_then(Value::as_str).or(root_pr_url) {
                links.push(pr_link(url));
            }
            (
                WorkItemHistoryEventKind::CiResult,
                "Required CI checks failed".to_owned(),
                None,
                Some("failed".to_owned()),
                links,
            )
        }
        "execution_abandoned" => {
            let reason = row.reason_code.as_deref().unwrap_or("abandoned");
            let detail = row.detail.clone().or_else(|| row.failure_error.clone());
            (
                WorkItemHistoryEventKind::ExecutionAbandoned,
                format!("Execution abandoned ({})", humanize_code(reason)),
                detail,
                Some("abandoned".to_owned()),
                Vec::new(),
            )
        }
        "review_guide_viewed" => {
            let payload: Value = row
                .new_value
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let version_id = payload.get("version_id").and_then(Value::as_str);
            let pr_url = payload.get("pr_url").and_then(Value::as_str).or(root_pr_url);
            if let Some(vid) = version_id {
                metadata.insert("guide_version_id".into(), json!(vid));
            }
            if let Some(sid) = payload.get("series_id").and_then(Value::as_str) {
                metadata.insert("series_id".into(), json!(sid));
            }
            if let Some(cid) = payload.get("comparison_id").and_then(Value::as_str) {
                metadata.insert("comparison_id".into(), json!(cid));
            }
            if let Some(sha) = payload.get("head_sha").and_then(Value::as_str) {
                metadata.insert("head_sha".into(), json!(sha));
            }
            let mut links = Vec::new();
            if let Some(vid) = version_id {
                links.push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::ReviewGuide,
                    label: "Review guide".to_owned(),
                    target: vid.to_owned(),
                });
            }
            if let Some(url) = pr_url {
                links.push(pr_link(url));
            }
            (
                WorkItemHistoryEventKind::ReviewGuideViewed,
                "Review guide viewed".to_owned(),
                None,
                None,
                links,
            )
        }
        "merge_intent" => {
            let payload: Value = row
                .new_value
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let event_name = payload.get("event").and_then(Value::as_str).unwrap_or("unknown");
            let status_field = payload.get("status").and_then(Value::as_str);
            let pr_url = payload.get("pr_url").and_then(Value::as_str).or(root_pr_url);
            metadata.insert("merge_event".into(), json!(event_name));
            for field in [
                "intent_id",
                "classification",
                "head_sha",
                "surface",
                "origin",
                "decision_id",
                "policy_digest",
            ] {
                if let Some(val) = payload.get(field).filter(|v| !v.is_null()) {
                    metadata.insert(field.into(), val.clone());
                }
            }
            let reason = row.reason_code.as_deref().unwrap_or_default();
            let pr_label = pr_url.map(short_pr_label);
            let (kind, title, outcome) = match event_name {
                "accepted" => (
                    WorkItemHistoryEventKind::MergeRequested,
                    merge_intent_title("accepted", pr_label.as_deref(), reason),
                    "requested",
                ),
                "enqueued" => (
                    WorkItemHistoryEventKind::MergeRequested,
                    "Submitted to merge queue".to_owned(),
                    "enqueued",
                ),
                "attempt_recorded" | "queue_state" => (
                    WorkItemHistoryEventKind::MergeRequested,
                    "Merge queue state updated".to_owned(),
                    "queued",
                ),
                "deferred" => (
                    WorkItemHistoryEventKind::MergeDeferred,
                    "Merge deferred".to_owned(),
                    "deferred",
                ),
                "dequeued" => (
                    WorkItemHistoryEventKind::MergeDequeued,
                    merge_intent_title("dequeued", pr_label.as_deref(), reason),
                    "dequeued",
                ),
                "merged" => (
                    WorkItemHistoryEventKind::PrMerged,
                    "Pull request merged".to_owned(),
                    "merged",
                ),
                "cleared" => (
                    WorkItemHistoryEventKind::MergeCancelled,
                    merge_intent_title("cleared", pr_label.as_deref(), reason),
                    "cancelled",
                ),
                "attempt_ended" | "disarm_failed" => (
                    WorkItemHistoryEventKind::MergeEnded,
                    "Merge request ended".to_owned(),
                    "ended",
                ),
                "historical_state" => match status_field {
                    Some("merged") => (
                        WorkItemHistoryEventKind::PrMerged,
                        "Pull request merged".to_owned(),
                        "merged",
                    ),
                    Some("active") | Some("requested") => (
                        WorkItemHistoryEventKind::MergeRequested,
                        merge_intent_title("accepted", pr_label.as_deref(), reason),
                        "requested",
                    ),
                    _ => (
                        WorkItemHistoryEventKind::MergeEnded,
                        "Merge request ended".to_owned(),
                        "ended",
                    ),
                },
                _ => (
                    WorkItemHistoryEventKind::MergeEnded,
                    "Merge lifecycle updated".to_owned(),
                    event_name,
                ),
            };
            let mut links = Vec::new();
            if let Some(url) = pr_url {
                links.push(pr_link(url));
            }
            (kind, title, row.detail.clone(), Some(outcome.to_owned()), links)
        }
        "status" => {
            let old = row.old_value.as_deref();
            let new = row.new_value.as_deref();
            if new == Some("archived") && old != Some("archived") {
                (
                    WorkItemHistoryEventKind::WorkItemArchived,
                    format!("{} archived a task", actor_subject(&row.actor)),
                    row.detail.clone().or_else(|| lifecycle_reason(row)),
                    Some("archived".to_owned()),
                    Vec::new(),
                )
            } else if old == Some("archived") && new != Some("archived") {
                let target = new.unwrap_or("active");
                (
                    WorkItemHistoryEventKind::WorkItemRestored,
                    format!(
                        "{} restored a task to {}",
                        actor_subject(&row.actor),
                        humanize_code(target)
                    ),
                    row.detail.clone().or_else(|| lifecycle_reason(row)),
                    Some(target.to_owned()),
                    Vec::new(),
                )
            } else {
                return None;
            }
        }
        "deleted_at" => {
            let old = row.old_value.as_deref().filter(|s| !s.is_empty());
            let new = row.new_value.as_deref().filter(|s| !s.is_empty());
            if old.is_none() && new.is_some() {
                metadata.insert("soft_deleted".into(), json!(true));
                (
                    WorkItemHistoryEventKind::WorkItemDeleted,
                    format!("{} deleted a task", actor_subject(&row.actor)),
                    row.detail.clone().or_else(|| lifecycle_reason(row)),
                    Some("deleted".to_owned()),
                    Vec::new(),
                )
            } else if old.is_some() && new.is_none() {
                metadata.insert("restored_from_delete".into(), json!(true));
                (
                    WorkItemHistoryEventKind::WorkItemRestored,
                    format!("{} restored a task", actor_subject(&row.actor)),
                    row.detail.clone().or_else(|| lifecycle_reason(row)),
                    Some("restored".to_owned()),
                    Vec::new(),
                )
            } else {
                return None;
            }
        }
        "park_schedule" => {
            let payload: Value = row
                .new_value
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let event = payload.get("event").and_then(Value::as_str)?;
            let subject = actor_subject(&row.actor);
            let title = match event {
                "scheduled" => format!("{subject} parked a task until a date"),
                "changed" => format!("{subject} changed the wake time"),
                "removed" => format!("{subject} removed the wake time"),
                "woken" => format!("{subject} resumed a task at the scheduled time"),
                "started_early" => format!("{subject} started a parked task early"),
                "held_by_project" => "Wake time passed while the project is parked".to_owned(),
                "cancelled" => format!("{subject} cancelled the scheduled wake"),
                _ => return None,
            };
            metadata.insert("park_event".into(), json!(event));
            let mut detail = Vec::new();
            if let Some(wake_at) = payload.get("wake_at").and_then(Value::as_i64) {
                metadata.insert("wake_at_epoch_s".into(), json!(wake_at));
                if let Some(wake_at) = try_format_epoch_iso8601(wake_at) {
                    detail.push(format!("Wake time: {wake_at}"));
                }
            }
            if let Some(reason) = payload.get("reason").and_then(Value::as_str) {
                detail.push(format!("Reason: {reason}"));
            }
            (
                WorkItemHistoryEventKind::ParkScheduleChanged,
                title,
                (!detail.is_empty()).then(|| detail.join("\n")),
                None,
                Vec::new(),
            )
        }
        _ => return None,
    };

    // Wake events come from their own table, whose ids restart from one.
    let source = if row.property == "park_schedule" {
        "park"
    } else {
        "audit"
    };
    Some(
        WorkItemHistoryEvent::builder()
            .id(format!("{source}:{}", row.id))
            .work_item_id(&row.work_item_id)
            .maybe_work_item_short_id(short_id)
            .kind(kind)
            .maybe_actor((!drafts::on_github(row)).then(|| row.actor.clone()))
            .title(title)
            .maybe_detail(detail)
            .maybe_outcome(outcome)
            .links(links)
            .metadata(metadata)
            .timestamp_is_lower_bound(is_lower_bound)
            .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
            .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
            .build(),
    )
}

fn build_review_event(
    verdict: &HistoryReviewVerdictRecord,
    short_id: Option<i64>,
    root_pr_url: Option<&str>,
) -> WorkItemHistoryEvent {
    let reviewer = verdict
        .reviewer_driver
        .as_deref()
        .or(verdict.reviewer_role.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or("automated reviewer");
    let findings_word = if verdict.findings_count == 1 {
        "1 finding"
    } else {
        "findings"
    };
    let findings_label = if verdict.findings_count == 1 {
        findings_word.to_owned()
    } else {
        format!("{} {findings_word}", verdict.findings_count)
    };
    let title = format!(
        "Review by {}: {} ({findings_label})",
        reviewer_display_name(reviewer),
        humanize_code(&verdict.gate_outcome)
    );

    let mut metadata = BTreeMap::new();
    metadata.insert("verdict_id".into(), json!(verdict.id));
    metadata.insert("execution_id".into(), json!(verdict.execution_id));
    metadata.insert("findings_count".into(), json!(verdict.findings_count));
    metadata.insert("revision_warranted".into(), json!(verdict.revision_warranted));
    metadata.insert("gate_outcome".into(), json!(verdict.gate_outcome));
    if let Some(batch_id) = &verdict.batch_id {
        metadata.insert("batch_id".into(), json!(batch_id));
    }
    if let Some(head_sha) = &verdict.head_sha {
        metadata.insert("head_sha".into(), json!(head_sha));
    }
    if let Some(role) = &verdict.reviewer_role {
        metadata.insert("reviewer_role".into(), json!(role));
    }
    if let Some(driver) = &verdict.reviewer_driver {
        metadata.insert("reviewer_driver".into(), json!(driver));
    }
    if let Some(model) = &verdict.reviewer_model {
        metadata.insert("reviewer_model".into(), json!(model));
    }
    if let Some(rev_id) = &verdict.revision_task_id {
        metadata.insert("revision_task_id".into(), json!(rev_id));
    }

    let (ts, raw_bad) = parse_timestamp_or_record_bad(&verdict.created_at);
    if let Some(bad) = raw_bad {
        metadata.insert("raw_timestamp".into(), json!(bad));
    }

    let mut links = Vec::new();
    if let Some(url) = root_pr_url {
        links.push(pr_link(url));
    }
    if let Some(rev_id) = &verdict.revision_task_id {
        links.push(WorkItemHistoryLink {
            kind: WorkItemHistoryLinkKind::WorkItem,
            label: "Revision".to_owned(),
            target: rev_id.clone(),
        });
    }

    WorkItemHistoryEvent::builder()
        .id(format!("review_verdict:{}", verdict.id))
        .work_item_id(&verdict.work_item_id)
        .maybe_work_item_short_id(short_id)
        .kind(WorkItemHistoryEventKind::ReviewCompleted)
        .actor(reviewer)
        .title(title)
        .outcome(&verdict.gate_outcome)
        .links(links)
        .metadata(metadata)
        .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
        .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
        .build()
}

fn reviewer_display_name(reviewer: &str) -> String {
    match reviewer {
        "codex" => "Codex".to_owned(),
        "claude" => "Claude".to_owned(),
        "grok" => "Grok".to_owned(),
        "agy" => "Antigravity".to_owned(),
        "agy-3p" => "Antigravity (Claude)".to_owned(),
        "kiro" => "Kiro".to_owned(),
        "bedrock" => "Bedrock".to_owned(),
        other => humanize_code(other),
    }
}

fn build_guide_version_event(
    version: &HistoryGuideVersionRecord,
    root_id: &str,
    short_id: Option<i64>,
) -> WorkItemHistoryEvent {
    let mut metadata = BTreeMap::new();
    metadata.insert("guide_version_id".into(), json!(version.id));
    metadata.insert("series_id".into(), json!(version.series_id));
    metadata.insert("comparison_id".into(), json!(version.comparison_id));
    metadata.insert("attempt_id".into(), json!(version.attempt_id));
    metadata.insert("prompt_version".into(), json!(version.prompt_version));
    if let Some(sha) = &version.head_sha {
        metadata.insert("head_sha".into(), json!(sha));
    }
    if let Some(driver) = &version.driver {
        metadata.insert("driver".into(), json!(driver));
    }
    if let Some(model) = &version.model {
        metadata.insert("model".into(), json!(model));
    }
    if let Some(exec_id) = &version.execution_id {
        metadata.insert("execution_id".into(), json!(exec_id));
    }

    let (ts, raw_bad) = parse_timestamp_or_record_bad(&version.generated_at);
    if let Some(bad) = raw_bad {
        metadata.insert("raw_timestamp".into(), json!(bad));
    }

    let title = match version.head_sha.as_deref() {
        Some(sha) => format!("Review guide generated for {}", short_sha(sha)),
        None => "Review guide generated".to_owned(),
    };
    let links = vec![
        WorkItemHistoryLink {
            kind: WorkItemHistoryLinkKind::ReviewGuide,
            label: "Review guide".to_owned(),
            target: version.id.clone(),
        },
        pr_link(&version.pr_url),
    ];

    WorkItemHistoryEvent::builder()
        .id(format!("guide_version:{}", version.id))
        .work_item_id(root_id)
        .maybe_work_item_short_id(short_id)
        .kind(WorkItemHistoryEventKind::ReviewGuideGenerated)
        .maybe_actor(version.driver.clone())
        .title(title)
        .outcome("generated")
        .links(links)
        .metadata(metadata)
        .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
        .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
        .build()
}

fn build_guide_failed_event(
    attempt: &HistoryGuideFailedAttemptRecord,
    root_id: &str,
    short_id: Option<i64>,
) -> WorkItemHistoryEvent {
    let mut metadata = BTreeMap::new();
    metadata.insert("attempt_id".into(), json!(attempt.id));
    metadata.insert("series_id".into(), json!(attempt.series_id));
    metadata.insert("comparison_id".into(), json!(attempt.comparison_id));
    metadata.insert("status".into(), json!(attempt.status));
    if let Some(sha) = &attempt.head_sha {
        metadata.insert("head_sha".into(), json!(sha));
    }
    if let Some(exec_id) = &attempt.execution_id {
        metadata.insert("execution_id".into(), json!(exec_id));
    }

    let (ts, raw_bad) = match attempt.finished_at.as_deref() {
        Some(raw) => parse_timestamp_or_record_bad(raw),
        None => (None, None),
    };
    if let Some(bad) = raw_bad {
        metadata.insert("raw_timestamp".into(), json!(bad));
    }

    WorkItemHistoryEvent::builder()
        .id(format!("guide_attempt:{}", attempt.id))
        .work_item_id(root_id)
        .maybe_work_item_short_id(short_id)
        .kind(WorkItemHistoryEventKind::ReviewGuideFailed)
        .maybe_actor(attempt.driver.clone())
        .title(format!("Review guide generation {}", humanize_code(&attempt.status)))
        .maybe_detail(attempt.error.clone())
        .outcome(&attempt.status)
        .links(vec![pr_link(&attempt.pr_url)])
        .metadata(metadata)
        .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
        .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
        .build()
}

fn append_operator_question_events(
    events: &mut Vec<WorkItemHistoryEvent>,
    q: &HistoryOperatorQuestionRecord,
    short_id: Option<i64>,
) {
    let prompt = extract_json_text(&q.question_json, &["question", "prompt", "summary", "title"]);
    let mut raised_meta = BTreeMap::new();
    raised_meta.insert("question_id".into(), json!(q.id));
    raised_meta.insert("status".into(), json!(q.status));
    if let Some(exec_id) = &q.execution_id {
        raised_meta.insert("execution_id".into(), json!(exec_id));
    }
    let (raised_ts, raised_bad) = parse_timestamp_or_record_bad(&q.created_at);
    if let Some(bad) = raised_bad {
        raised_meta.insert("raw_timestamp".into(), json!(bad));
    }
    let raised_title = match prompt.as_deref() {
        Some(text) => format!("Owner decision requested: {}", truncate_inline(text, 120)),
        None => "Owner decision requested".to_owned(),
    };
    events.push(
        WorkItemHistoryEvent::builder()
            .id(format!("question_raised:{}", q.id))
            .work_item_id(&q.work_item_id)
            .maybe_work_item_short_id(short_id)
            .kind(WorkItemHistoryEventKind::AttentionRaised)
            .title(raised_title)
            .metadata(raised_meta)
            .maybe_occurred_at_epoch_s(raised_ts.as_ref().map(|t| t.epoch_s))
            .maybe_occurred_at_rfc3339(raised_ts.map(|t| t.rfc3339))
            .build(),
    );

    if q.status == "answered" || q.status == "withdrawn" {
        let mut resolved_meta = BTreeMap::new();
        resolved_meta.insert("question_id".into(), json!(q.id));
        resolved_meta.insert("status".into(), json!(q.status));
        if let Some(exec_id) = &q.execution_id {
            resolved_meta.insert("execution_id".into(), json!(exec_id));
        }
        let resolved_at = if q.status == "withdrawn" {
            q.withdrawn_at.as_deref()
        } else {
            q.answered_at.as_deref()
        };
        let (resolved_ts, resolved_bad) = match resolved_at {
            Some(raw) => parse_timestamp_or_record_bad(raw),
            None => (None, None),
        };
        if let Some(bad) = resolved_bad {
            resolved_meta.insert("raw_timestamp".into(), json!(bad));
        }
        let (kind, title, detail) = if q.status == "answered" {
            let ans = q
                .answer_json
                .as_deref()
                .and_then(|raw| extract_json_text(raw, &["answer", "choice", "text", "value"]));
            let title = match ans.as_deref() {
                Some(text) => format!("Owner answered: {}", truncate_inline(text, 120)),
                None => "Owner answered question".to_owned(),
            };
            (WorkItemHistoryEventKind::DecisionRecorded, title, ans)
        } else {
            (
                WorkItemHistoryEventKind::AttentionResolved,
                "Question withdrawn".to_owned(),
                q.withdrawn_reason.clone(),
            )
        };
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("question_resolved:{}", q.id))
                .work_item_id(&q.work_item_id)
                .maybe_work_item_short_id(short_id)
                .kind(kind)
                .maybe_actor(q.answered_by.clone())
                .title(title)
                .maybe_detail(detail)
                .outcome(&q.status)
                .metadata(resolved_meta)
                .maybe_occurred_at_epoch_s(resolved_ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(resolved_ts.map(|t| t.rfc3339))
                .build(),
        );
    }
}

fn append_attention_item_events(
    events: &mut Vec<WorkItemHistoryEvent>,
    item: &HistoryAttentionItemRecord,
    short_id: Option<i64>,
) {
    let mut raised_meta = BTreeMap::new();
    raised_meta.insert("attention_item_id".into(), json!(item.id));
    raised_meta.insert("attention_kind".into(), json!(item.kind));
    if let Some(exec_id) = &item.execution_id {
        raised_meta.insert("execution_id".into(), json!(exec_id));
    }
    let (raised_ts, raised_bad) = parse_timestamp_or_record_bad(&item.created_at);
    if let Some(bad) = raised_bad {
        raised_meta.insert("raw_timestamp".into(), json!(bad));
    }
    events.push(
        WorkItemHistoryEvent::builder()
            .id(format!("attention_item_raised:{}", item.id))
            .work_item_id(&item.work_item_id)
            .maybe_work_item_short_id(short_id)
            .kind(WorkItemHistoryEventKind::AttentionRaised)
            .title(format!("Attention raised: {}", item.title))
            .metadata(raised_meta)
            .maybe_occurred_at_epoch_s(raised_ts.as_ref().map(|t| t.epoch_s))
            .maybe_occurred_at_rfc3339(raised_ts.map(|t| t.rfc3339))
            .build(),
    );

    if item.resolved_at.is_some() || item.status != "open" {
        let mut res_meta = BTreeMap::new();
        res_meta.insert("attention_item_id".into(), json!(item.id));
        res_meta.insert("attention_kind".into(), json!(item.kind));
        res_meta.insert("status".into(), json!(item.status));
        if let Some(exec_id) = &item.execution_id {
            res_meta.insert("execution_id".into(), json!(exec_id));
        }
        if let Some(converted) = &item.converted_task_id {
            res_meta.insert("converted_task_id".into(), json!(converted));
        }
        let (res_ts, res_bad) = match item.resolved_at.as_deref() {
            Some(raw) => parse_timestamp_or_record_bad(raw),
            None => (None, None),
        };
        if let Some(bad) = res_bad {
            res_meta.insert("raw_timestamp".into(), json!(bad));
        }
        let mut links = Vec::new();
        if let Some(converted) = &item.converted_task_id {
            links.push(WorkItemHistoryLink {
                kind: WorkItemHistoryLinkKind::WorkItem,
                label: "Created work item".to_owned(),
                target: converted.clone(),
            });
        }
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("attention_item_resolved:{}", item.id))
                .work_item_id(&item.work_item_id)
                .maybe_work_item_short_id(short_id)
                .kind(WorkItemHistoryEventKind::AttentionResolved)
                .title(format!("Attention {}: {}", humanize_code(&item.status), item.title))
                .outcome(&item.status)
                .links(links)
                .metadata(res_meta)
                .maybe_occurred_at_epoch_s(res_ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(res_ts.map(|t| t.rfc3339))
                .build(),
        );
    }
}

fn append_attention_group_events(
    events: &mut Vec<WorkItemHistoryEvent>,
    group: &HistoryAttentionGroupRecord,
    short_id: Option<i64>,
) {
    let mut raised_meta = BTreeMap::new();
    raised_meta.insert("attention_group_id".into(), json!(group.id));
    raised_meta.insert("attention_kind".into(), json!(group.kind));
    raised_meta.insert("member_count".into(), json!(group.member_count));
    if let Some(sid) = group.short_id {
        raised_meta.insert("attention_group_short_id".into(), json!(sid));
    }
    let (raised_ts, raised_bad) = parse_timestamp_or_record_bad(&group.created_at);
    if let Some(bad) = raised_bad {
        raised_meta.insert("raw_timestamp".into(), json!(bad));
    }
    events.push(
        WorkItemHistoryEvent::builder()
            .id(format!("attention_group_raised:{}", group.id))
            .work_item_id(&group.work_item_id)
            .maybe_work_item_short_id(short_id)
            .kind(WorkItemHistoryEventKind::AttentionRaised)
            .title(format!(
                "Attention group raised: {} ({} items)",
                humanize_code(&group.kind),
                group.member_count
            ))
            .metadata(raised_meta)
            .maybe_occurred_at_epoch_s(raised_ts.as_ref().map(|t| t.epoch_s))
            .maybe_occurred_at_rfc3339(raised_ts.map(|t| t.rfc3339))
            .build(),
    );

    if matches!(group.state.as_str(), "actioned" | "dismissed")
        || group.actioned_at.is_some()
        || group.dismissed_at.is_some()
    {
        let mut res_meta = BTreeMap::new();
        res_meta.insert("attention_group_id".into(), json!(group.id));
        res_meta.insert("state".into(), json!(group.state));
        res_meta.insert("answered_count".into(), json!(group.answered_count));
        if let Some(art_kind) = &group.produced_artifact_kind {
            res_meta.insert("produced_artifact_kind".into(), json!(art_kind));
        }
        if let Some(art_ref) = &group.produced_artifact_ref {
            res_meta.insert("produced_artifact_ref".into(), json!(art_ref));
        }
        let raw_ts = if group.state == "dismissed" {
            group.dismissed_at.as_deref()
        } else {
            group.actioned_at.as_deref().or(group.dismissed_at.as_deref())
        };
        let (res_ts, res_bad) = match raw_ts {
            Some(raw) => parse_timestamp_or_record_bad(raw),
            None => (None, None),
        };
        if let Some(bad) = res_bad {
            res_meta.insert("raw_timestamp".into(), json!(bad));
        }
        events.push(
            WorkItemHistoryEvent::builder()
                .id(format!("attention_group_resolved:{}", group.id))
                .work_item_id(&group.work_item_id)
                .maybe_work_item_short_id(short_id)
                .kind(WorkItemHistoryEventKind::AttentionResolved)
                .title(format!(
                    "Attention group {}: {}",
                    humanize_code(&group.state),
                    humanize_code(&group.kind)
                ))
                .maybe_detail(group.dismissed_reason.clone())
                .outcome(&group.state)
                .metadata(res_meta)
                .maybe_occurred_at_epoch_s(res_ts.as_ref().map(|t| t.epoch_s))
                .maybe_occurred_at_rfc3339(res_ts.map(|t| t.rfc3339))
                .build(),
        );
    }
}

fn build_decision_event(decision: &HistoryDecisionRecord, short_id: Option<i64>) -> WorkItemHistoryEvent {
    let mut metadata = BTreeMap::new();
    metadata.insert("decision_id".into(), json!(decision.id));
    metadata.insert("decision_source".into(), json!(decision.source));
    metadata.insert("decision_kind".into(), json!(decision.kind));
    metadata.insert("status".into(), json!(decision.status));
    if let Some(sid) = decision.short_id {
        metadata.insert("decision_short_id".into(), json!(sid));
    }

    let is_unanswered_scope = decision.source == "review_scope_decision" && decision.status == "unanswered";
    let raw_ts = if decision.source == "review_scope_decision" && !is_unanswered_scope {
        decision.answered_at.as_deref()
    } else {
        Some(decision.created_at.as_str())
    };
    let (ts, raw_bad) = match raw_ts {
        Some(raw) => parse_timestamp_or_record_bad(raw),
        None => (None, None),
    };
    if let Some(bad) = raw_bad {
        metadata.insert("raw_timestamp".into(), json!(bad));
    }

    let (kind, title) = if is_unanswered_scope {
        (
            WorkItemHistoryEventKind::AttentionRaised,
            format!("Review scope decision requested: {}", decision.title),
        )
    } else if decision.source == "review_scope_decision" {
        (
            WorkItemHistoryEventKind::DecisionRecorded,
            format!(
                "Review scope decision ({}): {}",
                humanize_code(&decision.status),
                decision.title
            ),
        )
    } else if decision.source == "gatekeeper_routed_followup" {
        (WorkItemHistoryEventKind::DecisionRecorded, decision.title.clone())
    } else {
        (
            WorkItemHistoryEventKind::DecisionRecorded,
            format!("Decision recorded: {}", decision.title),
        )
    };

    WorkItemHistoryEvent::builder()
        .id(format!("decision:{}", decision.id))
        .work_item_id(&decision.work_item_id)
        .maybe_work_item_short_id(short_id)
        .kind(kind)
        .maybe_actor(decision.actor.clone())
        .title(title)
        .maybe_detail(decision.detail.clone())
        .outcome(&decision.status)
        .metadata(metadata)
        .maybe_occurred_at_epoch_s(ts.as_ref().map(|t| t.epoch_s))
        .maybe_occurred_at_rfc3339(ts.map(|t| t.rfc3339))
        .build()
}

fn pr_link(pr_url: &str) -> WorkItemHistoryLink {
    WorkItemHistoryLink {
        kind: WorkItemHistoryLinkKind::PullRequest,
        label: short_pr_label(pr_url),
        target: pr_url.to_owned(),
    }
}

fn short_pr_label(pr_url: &str) -> String {
    if let Some((_, num)) = pr_url.rsplit_once("/pull/") {
        let digits = num.split(['/', '?', '#']).next().unwrap_or(num);
        if !digits.is_empty() {
            return format!("PR #{digits}");
        }
    }
    pr_url.to_owned()
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn ci_state_sentence(state: &str) -> String {
    match state {
        "passed" | "green" | "success" => "Required CI checks passed".to_owned(),
        "failed" | "red" | "failure" => "Required CI checks failed".to_owned(),
        "pending" | "running" => "Required CI checks running".to_owned(),
        other => format!("Required CI checks: {}", humanize_code(other)),
    }
}

pub(crate) fn human_execution_kind(kind: &str) -> String {
    match kind {
        "task_implementation" | "chore_implementation" => "implementation".to_owned(),
        "revision_implementation" => "revision".to_owned(),
        "pr_review" => "review".to_owned(),
        "pr_review_guide" => "review guide".to_owned(),
        "ci_remediation" => "CI repair".to_owned(),
        "conflict_resolution" => "conflict resolution".to_owned(),
        other => humanize_code(other),
    }
}

fn provenance_history_links(provenance: &WorkProvenance) -> Vec<WorkItemHistoryLink> {
    let mut links = Vec::new();
    let mut push = |link: WorkItemHistoryLink| {
        if !links.contains(&link) {
            links.push(link);
        }
    };
    for source in &provenance.sources {
        match source {
            WorkProvenanceSource::WorkItem {
                id,
                short_id,
                name,
                unavailable,
                ..
            } => {
                if !unavailable {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::WorkItem,
                        label: name
                            .clone()
                            .filter(|name| !name.trim().is_empty())
                            .or_else(|| boss_protocol::short_id_label(*short_id))
                            .unwrap_or_else(|| "Work item".to_owned()),
                        target: id.clone(),
                    });
                }
            }
            WorkProvenanceSource::Project { id, name, .. } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: name.clone().unwrap_or_else(|| "Project".to_owned()),
                    target: id.clone(),
                });
            }
            WorkProvenanceSource::PullRequest { url, number, repo } => {
                let target = url.clone().or_else(|| {
                    let repo = repo.as_deref()?;
                    let number = (*number)?;
                    Some(format!("https://github.com/{repo}/pull/{number}"))
                });
                if let Some(target) = target {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::PullRequest,
                        label: number.map_or_else(|| "Pull request".to_owned(), |n| format!("PR #{n}")),
                        target,
                    });
                }
            }
            WorkProvenanceSource::PrComment { url, .. } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: "PR comment".to_owned(),
                    target: url.clone(),
                });
            }
            WorkProvenanceSource::DigestEvent {
                handled_work_item_id: Some(id),
                handled_work_item_name,
                handled_work_item_unavailable,
                ..
            } if !handled_work_item_unavailable => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::WorkItem,
                    label: handled_work_item_name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| "Handled work item".to_owned()),
                    target: id.clone(),
                });
            }
            WorkProvenanceSource::SplitFollowup {
                origin_work_item_id: Some(id),
                origin_name,
                unavailable,
                ..
            } if !unavailable => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::WorkItem,
                    label: origin_name
                        .clone()
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| "Origin work item".to_owned()),
                    target: id.clone(),
                });
            }
            WorkProvenanceSource::CoordinatorChat {
                session_id,
                generation_id,
                message_id,
                sent_at,
                transport,
            } => {
                let target = serde_json::json!({
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "message_id": message_id,
                    "sent_at": sent_at,
                    "transport": transport,
                })
                .to_string();
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::CoordinatorChat,
                    label: "Coordinator chat".to_owned(),
                    target,
                });
            }
            WorkProvenanceSource::WorkerExecution {
                execution_id,
                work_item_id,
            } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Transcript,
                    label: "Agent run".to_owned(),
                    target: execution_id.clone(),
                });
                if let Some(id) = work_item_id {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::WorkItem,
                        label: "Agent task".to_owned(),
                        target: id.clone(),
                    });
                }
            }
            WorkProvenanceSource::ExternalTracker {
                canonical_id,
                web_url: Some(url),
                ..
            } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: canonical_id.clone(),
                    target: url.clone(),
                });
            }
            WorkProvenanceSource::DesignDoc { path, web_url, .. } => {
                if let Some(url) = web_url {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::Origin,
                        label: path.clone(),
                        target: url.clone(),
                    });
                } else {
                    push(WorkItemHistoryLink {
                        kind: WorkItemHistoryLinkKind::Document,
                        label: path.clone(),
                        target: path.clone(),
                    });
                }
            }
            WorkProvenanceSource::CiBuild { number, url: Some(url) } => {
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Origin,
                    label: number.map_or_else(|| "CI build".to_owned(), |n| format!("Build {n}")),
                    target: url.clone(),
                });
            }
            WorkProvenanceSource::Thread {
                thread_id,
                message_id,
                label,
            } => {
                let target = serde_json::json!({
                    "thread_id": thread_id,
                    "message_id": message_id,
                })
                .to_string();
                push(WorkItemHistoryLink {
                    kind: WorkItemHistoryLinkKind::Thread,
                    label: label.clone().unwrap_or_else(|| "Thread".to_owned()),
                    target,
                });
            }
            _ => {}
        }
    }
    links
}

fn human_created_via_sentence(created_via: &str) -> String {
    legacy_created_via_sentence(created_via)
}

pub(crate) fn humanize_code(code: &str) -> String {
    code.replace('_', " ")
}

pub(crate) fn format_duration(secs: i64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 { format!("{m}m") } else { format!("{m}m {s}s") }
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        if m == 0 { format!("{h}h") } else { format!("{h}h {m}m") }
    }
}

fn extract_json_text(raw: &str, keys: &[&str]) -> Option<String> {
    let val: Value = serde_json::from_str(raw).ok()?;
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(obj) = val.as_object() {
        for key in keys {
            if let Some(s) = obj.get(*key).and_then(Value::as_str) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        let prefix: String = single_line.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_engine_storage_values::CostRunRecord;

    fn base_root() -> HistoryTaskRecord {
        HistoryTaskRecord::builder()
            .id("wrk_root")
            .short_id(42)
            .name("Ship timeline")
            .kind("task")
            .status("in_review")
            .created_at("1790000000")
            .updated_at("1790003600")
            .created_via("cli")
            .pr_url("https://github.com/spinyfin/mono/pull/999")
            .external_ref_kind("github")
            .external_ref_canonical_id("spinyfin/mono#12")
            .external_ref_raw(r#"{"issue_number":12,"project_item_id":"PVTI_1"}"#)
            .external_ref_web_url("https://github.com/spinyfin/mono/issues/12")
            .external_ref_upstream_title("Add history timeline")
            .build()
    }

    #[test]
    fn resolved_origin_preserves_tracker_automation_and_pr_precedence() {
        let mut root = base_root();
        root.origin_task_short_id = Some(7);
        let mut snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root)
            .origin(HistoryTaskRecord {
                name: "Parent work".into(),
                id: "parent".into(),
                ..Default::default()
            })
            .build();
        let created = |snapshot: &WorkItemHistorySnapshot| {
            build_work_item_history(snapshot, false, 1_790_003_600)
                .events
                .into_iter()
                .find(|event| event.kind == WorkItemHistoryEventKind::WorkItemCreated)
                .unwrap()
        };
        let tracker = created(&snapshot);
        assert_eq!(tracker.title, "Created from origin: Add history timeline");
        assert!(tracker.links.iter().any(|link| link.target == "parent"));
        assert!(
            tracker
                .links
                .iter()
                .any(|link| link.target == "https://github.com/spinyfin/mono/issues/12")
        );
        snapshot.root.external_ref_upstream_title = None;
        snapshot.root.external_ref_canonical_id = None;
        snapshot.root.source_automation_id = Some("automation".into());
        snapshot.source_automation_name = Some("Daily review".into());
        assert_eq!(created(&snapshot).title, "Created by automation \"Daily review\"");
        snapshot.root.source_automation_id = None;
        snapshot.root.origin_pr_number = Some(12);
        assert_eq!(created(&snapshot).title, "Created from PR #12");
        snapshot.root.origin_pr_number = None;
        assert_eq!(created(&snapshot).title, "Created from Parent work");
    }

    #[test]
    fn review_role_is_human_readable() {
        let verdict = HistoryReviewVerdictRecord {
            reviewer_role: Some("security_reviewer".into()),
            gate_outcome: "approved".into(),
            ..Default::default()
        };
        assert_eq!(
            build_review_event(&verdict, None, None).title,
            "Review by security reviewer: approved (0 findings)"
        );

        let agy_verdict = HistoryReviewVerdictRecord {
            reviewer_driver: Some("agy-3p".into()),
            gate_outcome: "approved".into(),
            ..Default::default()
        };
        assert_eq!(
            build_review_event(&agy_verdict, None, None).title,
            "Review by Antigravity (Claude): approved (0 findings)"
        );

        let kiro_verdict = HistoryReviewVerdictRecord {
            reviewer_driver: Some("kiro".into()),
            gate_outcome: "approved".into(),
            ..Default::default()
        };
        assert_eq!(
            build_review_event(&kiro_verdict, None, None).title,
            "Review by Kiro: approved (0 findings)"
        );
    }

    #[test]
    fn missing_cost_effort_does_not_create_a_null_detail() {
        let mut snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(base_root())
            .runs(vec![HistoryRunRecord {
                id: "run".into(),
                work_item_id: "wrk_root".into(),
                ..Default::default()
            }])
            .cost_records(vec![
                CostRunRecord::builder()
                    .run_id("run")
                    .execution_id("exec")
                    .work_item_id("wrk_root")
                    .work_item_name("Ship timeline")
                    .execution_kind("task_implementation")
                    .execution_status("completed")
                    .run_status("completed")
                    .created_at_epoch_s(1_790_000_100)
                    .build(),
            ])
            .build();
        let run_event = |snapshot: &WorkItemHistorySnapshot| {
            build_work_item_history(snapshot, false, 1_790_003_600)
                .events
                .into_iter()
                .find(|event| event.kind == WorkItemHistoryEventKind::RunStarted)
                .unwrap()
        };
        assert!(!run_event(&snapshot).metadata.contains_key("effort"));
        snapshot.cost_records[0].effort_level = Some("medium".into());
        assert_eq!(run_event(&snapshot).metadata["effort"], json!("medium"));
        snapshot.cost_records[0].effort_value = Some("high".into());
        assert_eq!(run_event(&snapshot).metadata["effort"], json!("high"));
    }

    #[test]
    fn tracker_origin_uses_title_or_canonical_id_and_derived_web_url_never_raw_json() {
        let with_title = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(base_root())
            .build();
        let history = build_work_item_history(&with_title, true, 1_790_003_600);
        let created = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::WorkItemCreated)
            .unwrap();
        assert_eq!(created.title, "Created from origin: Add history timeline");
        assert_eq!(
            created.links,
            vec![WorkItemHistoryLink {
                kind: WorkItemHistoryLinkKind::Origin,
                label: "Add history timeline".into(),
                target: "https://github.com/spinyfin/mono/issues/12".into(),
            }]
        );

        let mut without_title = base_root();
        without_title.external_ref_upstream_title = None;
        without_title.external_ref_raw = Some("null".into());
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(without_title)
            .build();
        let history = build_work_item_history(&snapshot, true, 1_790_003_600);
        let created = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::WorkItemCreated)
            .unwrap();
        assert_eq!(created.title, "Created from spinyfin/mono#12");
        assert!(!created.title.contains("null"));
        assert_eq!(
            created.links,
            vec![WorkItemHistoryLink {
                kind: WorkItemHistoryLinkKind::Origin,
                label: "spinyfin/mono#12".into(),
                target: "https://github.com/spinyfin/mono/issues/12".into(),
            }]
        );

        let mut without_url = base_root();
        without_url.external_ref_kind = Some("jira".into());
        without_url.external_ref_canonical_id = Some("BOSS-42".into());
        without_url.external_ref_upstream_title = None;
        without_url.external_ref_web_url = None;
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(without_url)
            .build();
        let history = build_work_item_history(&snapshot, true, 1_790_003_600);
        let created = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::WorkItemCreated)
            .unwrap();
        assert_eq!(created.title, "Created from BOSS-42");
        assert!(created.links.is_empty());
    }

    #[test]
    fn origin_and_pr_links_use_titles_without_changing_event_times() {
        let mut origin = base_root();
        origin.id = "origin".into();
        origin.name = "Improve keyboard routing".into();
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(base_root())
            .origin(origin)
            .pr_title("Make keyboard navigation consistent")
            .pr_family_opened_at("1790000100")
            .build();
        let history = build_work_item_history(&snapshot, true, 1_790_003_600);
        let created = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::WorkItemCreated)
            .unwrap();
        assert_eq!(created.title, "Created from origin: Add history timeline");
        assert_eq!(created.occurred_at_epoch_s, Some(1_790_000_000));
        assert!(
            created
                .links
                .iter()
                .any(|link| link.target == "origin" && link.label == "Improve keyboard routing")
        );
        let opened = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::PrOpened)
            .unwrap();
        assert_eq!(opened.links[0].label, "Make keyboard navigation consistent");
    }

    #[test]
    fn each_retry_run_has_its_own_start_and_real_finish() {
        let run = |id: &str, exec: &str, status: &str, start: &str, finish: Option<&str>| {
            HistoryRunRecord::builder()
                .id(id)
                .execution_id(exec)
                .work_item_id("wrk_root")
                .execution_kind("chore_implementation")
                .status(status)
                .created_at(start)
                .started_at(start)
                .maybe_finished_at(finish)
                .build()
        };
        let mut snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(base_root())
            .runs(vec![
                run("first", "exec_first", "orphaned", "1790000000", Some("1790000480")),
                run("retry", "exec_retry", "active", "1790000500", None),
            ])
            .build();
        let history = build_work_item_history(&snapshot, false, 1_790_000_600);
        assert!(history.events.iter().any(|e| e.id == "run_started:retry"));
        assert!(!history.events.iter().any(|e| e.id == "run_finished:retry"));
        snapshot.runs[1].status = "completed".into();
        snapshot.runs[1].finished_at = Some("1790004100".into());
        let history = build_work_item_history(&snapshot, false, 1_790_004_100);
        for (id, outcome, duration) in [("first", "orphaned", 480), ("retry", "completed", 3600)] {
            assert_eq!(
                history
                    .events
                    .iter()
                    .filter(|e| e.id == format!("run_started:{id}"))
                    .count(),
                1
            );
            let finishes: Vec<_> = history
                .events
                .iter()
                .filter(|e| e.id == format!("run_finished:{id}"))
                .collect();
            assert_eq!(finishes.len(), 1);
            assert_eq!(finishes[0].outcome.as_deref(), Some(outcome));
            assert_eq!(finishes[0].duration_secs, Some(duration));
        }
    }

    #[test]
    fn behavioral_ordering_and_full_lifecycle_events() {
        let rev = HistoryTaskRecord::builder()
            .id("wrk_rev_1")
            .short_id(43)
            .name("Address review findings")
            .kind("revision")
            .status("done")
            .parent_task_id("wrk_root")
            .created_at("1790001500")
            .updated_at("1790002000")
            .completed_at("1790002000")
            .revision_delivered_at("1790002000")
            .created_via("review")
            .build();

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_rev_1")
            .root(base_root())
            .revisions(vec![rev])
            .executions(vec![
                HistoryExecutionRecord::builder()
                    .id("exec_1")
                    .work_item_id("wrk_root")
                    .kind("task_implementation")
                    .status("completed")
                    .driver("claude")
                    .model("claude-opus-4-6")
                    .run_done_outcome("delivered")
                    .created_at("1790000100")
                    .started_at("1790000100")
                    .finished_at("1790000400")
                    .build(),
            ])
            .runs(vec![
                HistoryRunRecord::builder()
                    .id("run_1")
                    .execution_id("exec_1")
                    .work_item_id("wrk_root")
                    .execution_kind("task_implementation")
                    .status("completed")
                    .driver("claude")
                    .model("claude-opus-4-6")
                    .transcript_path("/tmp/transcript-1.jsonl")
                    .created_at("1790000100")
                    .started_at("1790000100")
                    .finished_at("1790000400")
                    .build(),
            ])
            .audit_rows(vec![
                HistoryAuditRow::builder()
                    .id(1)
                    .work_item_id("wrk_root")
                    .property("pr_url")
                    .new_value("https://github.com/spinyfin/mono/pull/999")
                    .actor("engine")
                    .changed_at("1790000500")
                    .basis("bind_pr")
                    .build(),
                HistoryAuditRow::builder()
                    .id(2)
                    .work_item_id("wrk_root")
                    .property("pr_head_sha")
                    .new_value("abcdef1234567890")
                    .actor("engine")
                    .changed_at("1790000500")
                    .basis("bind_pr")
                    .build(),
                HistoryAuditRow::builder()
                    .id(3)
                    .work_item_id("wrk_root")
                    .property("ci_required_state")
                    .new_value("passed")
                    .actor("engine")
                    .changed_at("1790000800")
                    .basis("merge_poller")
                    .build(),
                HistoryAuditRow::builder()
                    .id(4)
                    .work_item_id("wrk_root")
                    .property("review_guide_viewed")
                    .new_value(r#"{"version_id":"rgv_1","pr_url":"https://github.com/spinyfin/mono/pull/999","head_sha":"abcdef1234567890"}"#)
                    .actor("human")
                    .changed_at("1790001200")
                    .basis("handle_get_review_guide_content")
                    .build(),
                HistoryAuditRow::builder()
                    .id(5)
                    .work_item_id("wrk_root")
                    .property("merge_intent")
                    .new_value(r#"{"event":"accepted","intent_id":"mi_1","pr_url":"https://github.com/spinyfin/mono/pull/999","head_sha":"abcdef1234567890"}"#)
                    .actor("human")
                    .changed_at("1790002500")
                    .basis("record_merge_intent_in_tx")
                    .reason_code("active")
                    .build(),
                HistoryAuditRow::builder()
                    .id(6)
                    .work_item_id("wrk_root")
                    .property("merge_intent")
                    .new_value(r#"{"event":"deferred","intent_id":"mi_1","pr_url":"https://github.com/spinyfin/mono/pull/999"}"#)
                    .actor("engine")
                    .changed_at("1790002600")
                    .basis("record_waiting_merge_intent")
                    .reason_code("waiting_for_checks")
                    .detail("Required CI checks still running")
                    .build(),
                HistoryAuditRow::builder()
                    .id(7)
                    .work_item_id("wrk_root")
                    .property("merge_intent")
                    .new_value(r#"{"event":"merged","intent_id":"mi_1","pr_url":"https://github.com/spinyfin/mono/pull/999"}"#)
                    .actor("engine")
                    .changed_at("1790003000")
                    .basis("end_merge_intent")
                    .reason_code("merged")
                    .build(),
                HistoryAuditRow::builder()
                    .id(8)
                    .work_item_id("wrk_root")
                    .property("status")
                    .old_value("done")
                    .new_value("archived")
                    .actor("human")
                    .changed_at("1790003400")
                    .basis("archive_work_item")
                    .build(),
                HistoryAuditRow::builder()
                    .id(9)
                    .work_item_id("wrk_root")
                    .property("status")
                    .old_value("archived")
                    .new_value("done")
                    .actor("human")
                    .changed_at("1790003500")
                    .basis("restore_work_item")
                    .build(),
            ])
            .review_verdicts(vec![
                HistoryReviewVerdictRecord::builder()
                    .id("rv_1")
                    .execution_id("exec_rev")
                    .work_item_id("wrk_root")
                    .head_sha("abcdef1234567890")
                    .findings_count(2)
                    .revision_warranted(true)
                    .gate_outcome("changes_requested")
                    .revision_task_id("wrk_rev_1")
                    .reviewer_driver("codex")
                    .created_at("1790001000")
                    .build(),
            ])
            .guide_versions(vec![
                HistoryGuideVersionRecord::builder()
                    .id("rgv_1")
                    .series_id("rgs_1")
                    .comparison_id("rgc_1")
                    .attempt_id("rga_1")
                    .pr_url("https://github.com/spinyfin/mono/pull/999")
                    .head_sha("abcdef1234567890")
                    .driver("claude")
                    .prompt_version("v1")
                    .generated_at("1790001100")
                    .build(),
            ])
            .operator_questions(vec![
                HistoryOperatorQuestionRecord::builder()
                    .id("oq_1")
                    .work_item_id("wrk_root")
                    .status("answered")
                    .question_json(r#"{"question":"Should we keep legacy fallback?"}"#)
                    .answer_json(r#"{"answer":"Yes, keep unknown times as None"}"#)
                    .answered_by("human")
                    .created_at("1790001300")
                    .answered_at("1790001400")
                    .build(),
            ])
            .build();

        let history = build_work_item_history(&snapshot, true, 1_790_004_000);
        assert_eq!(history.work_item_id, "wrk_rev_1");
        assert_eq!(history.root_work_item_id, "wrk_root");
        assert_eq!(history.summary.revision_count, 1);
        assert_eq!(history.summary.run_count, 1);
        assert_eq!(history.summary.elapsed_secs, Some(4_000));

        let kinds: Vec<WorkItemHistoryEventKind> = history.events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                WorkItemHistoryEventKind::WorkItemCreated,
                WorkItemHistoryEventKind::RunStarted,
                WorkItemHistoryEventKind::RunFinished,
                WorkItemHistoryEventKind::PrOpened,
                WorkItemHistoryEventKind::PrHeadUpdated,
                WorkItemHistoryEventKind::CiResult,
                WorkItemHistoryEventKind::ReviewCompleted,
                WorkItemHistoryEventKind::ReviewGuideGenerated,
                WorkItemHistoryEventKind::ReviewGuideViewed,
                WorkItemHistoryEventKind::AttentionRaised,
                WorkItemHistoryEventKind::DecisionRecorded,
                WorkItemHistoryEventKind::RevisionCreated,
                WorkItemHistoryEventKind::RevisionDelivered,
                WorkItemHistoryEventKind::MergeRequested,
                WorkItemHistoryEventKind::MergeDeferred,
                WorkItemHistoryEventKind::PrMerged,
                WorkItemHistoryEventKind::WorkItemArchived,
                WorkItemHistoryEventKind::WorkItemRestored,
            ]
        );

        // Verify origin link, transcript link, review finding count, guide link, merge deferral reason.
        let created = &history.events[0];
        assert!(created.title.contains("Add history timeline"));
        assert_eq!(created.links[0].kind, WorkItemHistoryLinkKind::Origin);

        let finished = &history.events[2];
        assert_eq!(finished.duration_secs, Some(300));
        assert_eq!(finished.outcome.as_deref(), Some("completed"));
        assert_eq!(finished.metadata.get("run_done_outcome"), Some(&json!("delivered")));
        assert_eq!(finished.links[0].kind, WorkItemHistoryLinkKind::Transcript);

        let review = &history.events[6];
        assert!(review.title.contains("Codex"));
        assert!(review.title.contains("2 findings"));

        let guide_viewed = &history.events[8];
        assert_eq!(guide_viewed.links[0].kind, WorkItemHistoryLinkKind::ReviewGuide);
        assert_eq!(guide_viewed.links[0].target, "rgv_1");

        let deferred = &history.events[14];
        assert!(
            deferred.title.ends_with("for required checks: PR #999"),
            "{}",
            deferred.title
        );
        assert_eq!(deferred.detail.as_deref(), Some("Required CI checks still running"));
    }

    #[test]
    fn unknown_and_malformed_legacy_timestamps_are_never_fabricated() {
        let root = HistoryTaskRecord::builder()
            .id("wrk_legacy")
            .name("Legacy item")
            .kind("chore")
            .status("archived")
            .created_at("not-a-timestamp")
            .updated_at("also-bad")
            .created_via("unknown")
            .pr_url("https://github.com/spinyfin/mono/pull/7")
            .ci_required_state("passed")
            .build();

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_legacy")
            .root(root)
            .audit_rows(vec![
                HistoryAuditRow::builder()
                    .id(10)
                    .work_item_id("wrk_legacy")
                    .property("ci_required_state")
                    .new_value("passed")
                    .actor("engine")
                    .changed_at("1790099999")
                    .basis("unknown_legacy")
                    .age_is_lower_bound(true)
                    .build(),
            ])
            .build();

        let history = build_work_item_history(&snapshot, false, 1_790_100_000);
        // Elapsed duration cannot be fabricated when created_at is malformed.
        assert_eq!(history.summary.created_at_epoch_s, None);
        assert_eq!(history.summary.elapsed_secs, None);

        // Every event has unknown timestamp (None), never fabricated from now or migration time.
        for ev in &history.events {
            assert_eq!(ev.occurred_at_epoch_s, None, "event {} fabricated timestamp", ev.id);
            assert_eq!(ev.occurred_at_rfc3339, None);
        }

        // Malformed created_at is preserved in technical metadata for debugging.
        let created = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::WorkItemCreated)
            .unwrap();
        assert_eq!(created.metadata.get("raw_timestamp"), Some(&json!("not-a-timestamp")));
    }

    #[test]
    fn reuses_cost_report_builder_for_usd_and_token_aggregation() {
        let run_a = CostRunRecord::builder()
            .run_id("run_a")
            .execution_id("exec_a")
            .work_item_id("wrk_root")
            .work_item_name("Ship timeline")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1_790_000_100)
            .driver("claude")
            .model("claude-sonnet-5-5")
            .input_tokens(1_000_000)
            .output_tokens(100_000)
            .cache_creation_tokens(0)
            .cache_read_tokens(0)
            .build();
        let run_unmeasured = CostRunRecord::builder()
            .run_id("run_b")
            .execution_id("exec_b")
            .work_item_id("wrk_rev")
            .work_item_name("Rev")
            .execution_kind("revision_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1_790_000_200)
            .driver("claude")
            .model("claude-sonnet-5-5")
            .build();

        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(base_root())
            .cost_records(vec![run_a, run_unmeasured])
            .cost_revisions_included(1)
            .build();

        let history = build_work_item_history(&snapshot, true, 1_790_001_000);
        assert_eq!(history.summary.cost.revisions_included, 1);
        assert_eq!(history.summary.cost.overall.runs_measured, 1);
        assert_eq!(history.summary.cost.overall.runs_unmeasured, 1);
        assert_eq!(history.summary.cost.overall.total_tokens, 1_100_000);
        assert!(
            history.summary.cost.overall.estimated_usd.is_some_and(|usd| usd > 0.0),
            "expected positive USD estimate for priced model"
        );
    }

    #[test]
    fn created_via_and_interpolated_codes_emit_plain_language_without_ids() {
        for (created_via, expected) in [
            ("cli", "Work item created from the command line"),
            ("bossctl", "Work item created from the command line"),
            ("mac_app", "Work item created in the Boss app"),
            ("idea-graduation:idea_42", "Work item created from an idea"),
            ("deferred-scope:ds_99", "Work item created from deferred scope"),
            ("custom_source:id_123", "Work item created via custom source"),
        ] {
            let root = HistoryTaskRecord::builder()
                .id("wrk_plain")
                .name("Plain item")
                .kind("task")
                .status("todo")
                .created_at("1790000000")
                .updated_at("1790000000")
                .created_via(created_via)
                .build();
            let snapshot = WorkItemHistorySnapshot::builder()
                .requested_work_item_id("wrk_plain")
                .root(root)
                .build();
            let history = build_work_item_history(&snapshot, false, 1_790_000_100);
            assert_eq!(history.events[0].title, expected);
        }

        let root = HistoryTaskRecord::builder()
            .id("wrk_codes")
            .name("Fix P99 latency in task_status_audit")
            .kind("task")
            .status("active")
            .created_at("1790000000")
            .updated_at("1790000000")
            .created_via("unknown")
            .source_automation_id("auto_123")
            .build();
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_codes")
            .root(root)
            .runs(vec![
                HistoryRunRecord::builder()
                    .id("run_1")
                    .execution_id("exec_1")
                    .work_item_id("wrk_codes")
                    .execution_kind("task_implementation")
                    .status("timed_out")
                    .driver("codex")
                    .created_at("1790000100")
                    .started_at("1790000100")
                    .finished_at("1790000400")
                    .build(),
            ])
            .audit_rows(vec![
                HistoryAuditRow::builder()
                    .id(1)
                    .work_item_id("wrk_codes")
                    .property("execution_abandoned")
                    .actor("engine")
                    .changed_at("1790000500")
                    .basis("watchdog")
                    .reason_code("worker_exited")
                    .build(),
            ])
            .guide_failed_attempts(vec![
                HistoryGuideFailedAttemptRecord::builder()
                    .id("rga_1")
                    .series_id("rgs_1")
                    .comparison_id("rgc_1")
                    .pr_url("https://github.com/spinyfin/mono/pull/1")
                    .status("timed_out")
                    .created_at("1790000600")
                    .finished_at("1790000700")
                    .build(),
            ])
            .build();

        let history = build_work_item_history(&snapshot, false, 1_790_000_800);
        let title_of = |kind| {
            history
                .events
                .iter()
                .find(|e| e.kind == kind)
                .map(|e| e.title.as_str())
                .unwrap()
        };
        assert_eq!(
            title_of(WorkItemHistoryEventKind::WorkItemCreated),
            "Created by automation"
        );
        assert_eq!(
            title_of(WorkItemHistoryEventKind::RunFinished),
            "codex implementation run finished (timed out, 5m)"
        );
        assert_eq!(
            title_of(WorkItemHistoryEventKind::ExecutionAbandoned),
            "Execution abandoned (worker exited)"
        );
        assert_eq!(
            title_of(WorkItemHistoryEventKind::ReviewGuideFailed),
            "Review guide generation timed out"
        );
    }
}

#[cfg(test)]
mod timestamp_tests;

#[cfg(test)]
mod activity_actors_tests;
#[cfg(test)]
mod activity_tests;
