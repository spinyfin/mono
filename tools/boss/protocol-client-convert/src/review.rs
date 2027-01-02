//! Conversions for the merge review reads.

use boss_protocol::{
    DeltaRereviewBatchArm, MergeClick, MergeClickCoverage, MergeClickCoverageGap, MergeClickEvent,
    MergeClickHistoryFilter, MergeClickHistoryReport, MergeClickTotals, MergeEngineRequest, ProposalState, ReviewBatch,
    ReviewBatchMember, ReviewBatchMemberRole, ReviewBatchMemberStatus, ReviewBatchPhase, ReviewBatchStatus,
    ReviewClassification, ReviewComplexityFlag, ReviewDrivers, ReviewLanguageBucket, ReviewMetadataField,
    ReviewProfile, ReviewScopeAnswerCounts, ReviewScopeFindingRow, ReviewScopeProductStats, ReviewScopeStatsBucket,
    ReviewScopeStatsReport, ReviewScopeTriggerCounts, rpc,
};
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

proto_enum!(
    profile_to_proto,
    profile_from_proto,
    ReviewProfile,
    ReviewProfile,
    [Light, Standard, Deep]
);
proto_enum!(
    complexity_flag_to_proto,
    complexity_flag_from_proto,
    ReviewComplexityFlag,
    ReviewComplexityFlag,
    [
        DatabaseSchemaMigration,
        AuthPermissionsSandbox,
        SchedulerConcurrencyLifecycle,
        BuildReleaseDependency
    ]
);
proto_enum!(
    language_bucket_to_proto,
    language_bucket_from_proto,
    ReviewLanguageBucket,
    ReviewLanguageBucket,
    [Rust, Swift, Starlark, Shell, Web, Other]
);
proto_enum!(
    metadata_field_to_proto,
    metadata_field_from_proto,
    ReviewMetadataField,
    ReviewMetadataField,
    [Additions, Deletions, ChangedFiles]
);
proto_enum!(
    batch_phase_to_proto,
    batch_phase_from_proto,
    ReviewBatchPhase,
    ReviewBatchPhase,
    [PreMerge, PostMerge]
);
proto_enum!(
    batch_status_to_proto,
    batch_status_from_proto,
    ReviewBatchStatus,
    ReviewBatchStatus,
    [Collecting, Supervising, Applying, Completed, Failed]
);
proto_enum!(
    member_role_to_proto,
    member_role_from_proto,
    ReviewBatchMemberRole,
    ReviewBatchMemberRole,
    [
        AgyReviewer,
        ClaudeReviewer,
        CodexReviewer,
        GrokReviewer,
        Supervisor,
        PostMergeReviewer
    ]
);
proto_enum!(
    member_status_to_proto,
    member_status_from_proto,
    ReviewBatchMemberStatus,
    ReviewBatchMemberStatus,
    [Pending, Running, Reported, Failed]
);
proto_enum!(
    delta_rereview_arm_to_proto,
    delta_rereview_arm_from_proto,
    DeltaRereviewBatchArm,
    DeltaRereviewBatchArm,
    [Control, Treatment]
);
proto_enum!(
    proposal_state_to_proto,
    proposal_state_from_proto,
    ProposalState,
    ReviewProposalState,
    [Proposed, Applied, Rejected, Superseded, Expired]
);

fn classification_to_proto(value: &ReviewClassification) -> proto::ReviewClassification {
    proto::ReviewClassification {
        changed_files: value.changed_files.clone(),
        complexity_flags: value
            .complexity_flags
            .iter()
            .map(|flag| complexity_flag_to_proto(*flag).into())
            .collect(),
        has_production_code: value.has_production_code,
        metadata_missing: value
            .metadata_missing
            .iter()
            .map(|field| metadata_field_to_proto(*field).into())
            .collect(),
        production_languages: value
            .production_languages
            .iter()
            .map(|language| language_bucket_to_proto(*language).into())
            .collect(),
        profile: profile_to_proto(value.profile).into(),
        subsystem_buckets: value.subsystem_buckets.clone(),
        additions: value.additions,
        deletions: value.deletions,
    }
}

fn classification_from_proto(value: proto::ReviewClassification) -> Result<ReviewClassification, ConvertError> {
    Ok(ReviewClassification {
        changed_files: value.changed_files,
        complexity_flags: value
            .complexity_flags
            .into_iter()
            .map(complexity_flag_from_proto)
            .collect::<Result<_, _>>()?,
        has_production_code: value.has_production_code,
        metadata_missing: value
            .metadata_missing
            .into_iter()
            .map(metadata_field_from_proto)
            .collect::<Result<_, _>>()?,
        production_languages: value
            .production_languages
            .into_iter()
            .map(language_bucket_from_proto)
            .collect::<Result<_, _>>()?,
        profile: profile_from_proto(value.profile)?,
        subsystem_buckets: value.subsystem_buckets,
        additions: value.additions,
        deletions: value.deletions,
    })
}

pub fn review_batch_to_proto(value: &ReviewBatch) -> proto::ReviewBatch {
    proto::ReviewBatch {
        id: value.id.clone(),
        generation: value.generation,
        cycle_root_id: value.cycle_root_id.clone(),
        base_sha: value.base_sha.clone(),
        classification: Some(classification_to_proto(&value.classification)),
        created_at: value.created_at.clone(),
        phase: batch_phase_to_proto(value.phase).into(),
        pr_number: value.pr_number,
        pr_url: value.pr_url.clone(),
        status: batch_status_to_proto(value.status).into(),
        target_sha: value.target_sha.clone(),
        updated_at: value.updated_at.clone(),
        completed_at: value.completed_at.clone(),
        final_verdict_proposal_id: value.final_verdict_proposal_id.clone(),
        merge_sha: value.merge_sha.clone(),
        explicit: value.explicit,
        producing_work_item_id: value.producing_work_item_id.clone(),
        single_reviewer: value.single_reviewer,
        delta_rereview_arm: value
            .delta_rereview_arm
            .map(|arm| delta_rereview_arm_to_proto(arm).into()),
        quota_parked_reason: value.quota_parked_reason.clone(),
        quota_parked_until: value.quota_parked_until,
    }
}

pub fn review_batch_from_proto(value: proto::ReviewBatch) -> Result<ReviewBatch, ConvertError> {
    let classification = value
        .classification
        .ok_or(ConvertError::MissingField("classification"))?;
    Ok(ReviewBatch {
        id: value.id,
        generation: value.generation,
        cycle_root_id: value.cycle_root_id,
        base_sha: value.base_sha,
        classification: classification_from_proto(classification)?,
        created_at: value.created_at,
        phase: batch_phase_from_proto(value.phase)?,
        pr_number: value.pr_number,
        pr_url: value.pr_url,
        status: batch_status_from_proto(value.status)?,
        target_sha: value.target_sha,
        updated_at: value.updated_at,
        completed_at: value.completed_at,
        final_verdict_proposal_id: value.final_verdict_proposal_id,
        merge_sha: value.merge_sha,
        explicit: value.explicit,
        producing_work_item_id: value.producing_work_item_id,
        single_reviewer: value.single_reviewer,
        delta_rereview_arm: value
            .delta_rereview_arm
            .map(delta_rereview_arm_from_proto)
            .transpose()?,
        quota_parked_reason: value.quota_parked_reason,
        quota_parked_until: value.quota_parked_until,
    })
}

pub fn review_batch_member_to_proto(value: &ReviewBatchMember) -> proto::ReviewBatchMember {
    proto::ReviewBatchMember {
        id: value.id.clone(),
        batch_id: value.batch_id.clone(),
        attempt: value.attempt,
        created_at: value.created_at.clone(),
        provider_effort: value.provider_effort.clone(),
        requested_driver: value.requested_driver.clone(),
        resolved_model: value.resolved_model.clone(),
        role: member_role_to_proto(value.role).into(),
        status: member_status_to_proto(value.status).into(),
        updated_at: value.updated_at.clone(),
        execution_id: value.execution_id.clone(),
        report_proposal_id: value.report_proposal_id.clone(),
        terminal_at: value.terminal_at.clone(),
    }
}

pub fn review_batch_member_from_proto(value: proto::ReviewBatchMember) -> Result<ReviewBatchMember, ConvertError> {
    Ok(ReviewBatchMember {
        id: value.id,
        batch_id: value.batch_id,
        attempt: value.attempt,
        created_at: value.created_at,
        provider_effort: value.provider_effort,
        requested_driver: value.requested_driver,
        resolved_model: value.resolved_model,
        role: member_role_from_proto(value.role)?,
        status: member_status_from_proto(value.status)?,
        updated_at: value.updated_at,
        execution_id: value.execution_id,
        report_proposal_id: value.report_proposal_id,
        terminal_at: value.terminal_at,
    })
}

fn trigger_counts_to_proto(value: ReviewScopeTriggerCounts) -> proto::ReviewScopeTriggerCounts {
    proto::ReviewScopeTriggerCounts {
        a: value.a,
        b: value.b,
        c: value.c,
        d: value.d,
    }
}

fn trigger_counts_from_proto(value: proto::ReviewScopeTriggerCounts) -> ReviewScopeTriggerCounts {
    ReviewScopeTriggerCounts {
        a: value.a,
        b: value.b,
        c: value.c,
        d: value.d,
    }
}

fn answer_counts_to_proto(value: ReviewScopeAnswerCounts) -> proto::ReviewScopeAnswerCounts {
    proto::ReviewScopeAnswerCounts {
        in_scope: value.in_scope,
        dropped: value.dropped,
        follow_up: value.follow_up,
        unanswered: value.unanswered,
    }
}

fn answer_counts_from_proto(value: proto::ReviewScopeAnswerCounts) -> ReviewScopeAnswerCounts {
    ReviewScopeAnswerCounts {
        in_scope: value.in_scope,
        dropped: value.dropped,
        follow_up: value.follow_up,
        unanswered: value.unanswered,
    }
}

fn bucket_to_proto(value: &ReviewScopeStatsBucket) -> proto::ReviewScopeStatsBucket {
    let rate = |(key, value): (&String, &Option<f64>)| (key.clone(), proto::ReviewScopeRate { value: *value });
    proto::ReviewScopeStatsBucket {
        decisions_raised: value.decisions_raised,
        findings_held: value.findings_held,
        by_trigger: Some(trigger_counts_to_proto(value.by_trigger)),
        by_answer: Some(answer_counts_to_proto(value.by_answer)),
        by_trigger_answer: value
            .by_trigger_answer
            .iter()
            .map(|(key, counts)| (key.clone(), answer_counts_to_proto(*counts)))
            .collect(),
        median_time_to_answer_secs: value.median_time_to_answer_secs,
        trigger_rates: value.trigger_rates.iter().map(rate).collect(),
        answer_rates: value.answer_rates.iter().map(rate).collect(),
    }
}

fn bucket_from_proto(value: proto::ReviewScopeStatsBucket) -> Result<ReviewScopeStatsBucket, ConvertError> {
    Ok(ReviewScopeStatsBucket {
        decisions_raised: value.decisions_raised,
        findings_held: value.findings_held,
        by_trigger: trigger_counts_from_proto(value.by_trigger.ok_or(ConvertError::MissingField("by_trigger"))?),
        by_answer: answer_counts_from_proto(value.by_answer.ok_or(ConvertError::MissingField("by_answer"))?),
        by_trigger_answer: value
            .by_trigger_answer
            .into_iter()
            .map(|(key, counts)| (key, answer_counts_from_proto(counts)))
            .collect(),
        median_time_to_answer_secs: value.median_time_to_answer_secs,
        trigger_rates: value
            .trigger_rates
            .into_iter()
            .map(|(key, rate)| (key, rate.value))
            .collect(),
        answer_rates: value
            .answer_rates
            .into_iter()
            .map(|(key, rate)| (key, rate.value))
            .collect(),
    })
}

pub fn review_scope_stats_to_proto(report: &ReviewScopeStatsReport) -> proto::GetReviewScopeStatsResponse {
    proto::GetReviewScopeStatsResponse {
        since_epoch_s: report.since_epoch_s,
        until_epoch_s: report.until_epoch_s,
        products: report
            .products
            .iter()
            .map(|product| proto::ReviewScopeProductStats {
                product_id: product.product_id.clone(),
                product_name: product.product_name.clone(),
                product_slug: product.product_slug.clone(),
                stats: Some(bucket_to_proto(&product.stats)),
            })
            .collect(),
        totals: Some(bucket_to_proto(&report.totals)),
        rows: report
            .rows
            .iter()
            .map(|row| proto::ReviewScopeFindingRow {
                id: row.id.clone(),
                product_id: row.product_id.clone(),
                work_item_id: row.work_item_id.clone(),
                work_item_name: row.work_item_name.clone(),
                pr_url: row.pr_url.clone(),
                finding_id: row.finding_id.clone(),
                finding_title: row.finding_title.clone(),
                scope_reason: row.scope_reason.clone(),
                answer: row.answer.clone(),
                raised_at: row.raised_at,
                time_to_answer_secs: row.time_to_answer_secs,
            })
            .collect(),
    }
}

pub fn review_scope_stats_from_proto(
    response: proto::GetReviewScopeStatsResponse,
) -> Result<ReviewScopeStatsReport, ConvertError> {
    Ok(ReviewScopeStatsReport {
        since_epoch_s: response.since_epoch_s,
        until_epoch_s: response.until_epoch_s,
        products: response
            .products
            .into_iter()
            .map(|product| {
                Ok(ReviewScopeProductStats {
                    product_id: product.product_id,
                    product_name: product.product_name,
                    product_slug: product.product_slug,
                    stats: bucket_from_proto(product.stats.ok_or(ConvertError::MissingField("stats"))?)?,
                })
            })
            .collect::<Result<_, ConvertError>>()?,
        totals: bucket_from_proto(response.totals.ok_or(ConvertError::MissingField("totals"))?)?,
        rows: response
            .rows
            .into_iter()
            .map(|row| ReviewScopeFindingRow {
                id: row.id,
                product_id: row.product_id,
                work_item_id: row.work_item_id,
                work_item_name: row.work_item_name,
                pr_url: row.pr_url,
                finding_id: row.finding_id,
                finding_title: row.finding_title,
                scope_reason: row.scope_reason,
                answer: row.answer,
                raised_at: row.raised_at,
                time_to_answer_secs: row.time_to_answer_secs,
            })
            .collect(),
    })
}

pub fn review_drivers_to_proto(drivers: &ReviewDrivers) -> proto::ReviewDrivers {
    proto::ReviewDrivers {
        first: drivers.drivers[0].clone(),
        second: drivers.drivers[1].clone(),
    }
}

pub fn review_drivers_from_proto(drivers: proto::ReviewDrivers) -> Result<ReviewDrivers, ConvertError> {
    if drivers.first.is_empty() {
        return Err(ConvertError::MissingField("drivers.first"));
    }
    if drivers.second.is_empty() {
        return Err(ConvertError::MissingField("drivers.second"));
    }
    Ok(ReviewDrivers::new(drivers.first, drivers.second))
}

pub fn merge_click_history_filter_to_proto(filter: &MergeClickHistoryFilter) -> proto::MergeClickHistoryFilter {
    proto::MergeClickHistoryFilter {
        work_item_id: filter.work_item_id.clone(),
        pr: filter.pr.clone(),
        since_epoch_ms: filter.since_epoch_ms,
        until_epoch_ms: filter.until_epoch_ms,
        limit: filter.limit,
    }
}

pub fn merge_click_history_filter_from_proto(filter: proto::MergeClickHistoryFilter) -> MergeClickHistoryFilter {
    MergeClickHistoryFilter {
        work_item_id: filter.work_item_id,
        pr: filter.pr,
        since_epoch_ms: filter.since_epoch_ms,
        until_epoch_ms: filter.until_epoch_ms,
        limit: filter.limit,
    }
}

fn merge_click_event_to_proto(event: &MergeClickEvent) -> proto::MergeClickEvent {
    proto::MergeClickEvent {
        ts_epoch_ms: event.ts_epoch_ms,
        event: event.event.clone(),
        request_id: event.request_id.clone(),
        reason: event.reason.clone(),
        detail: event.detail.clone(),
    }
}

fn merge_click_event_from_proto(event: proto::MergeClickEvent) -> MergeClickEvent {
    MergeClickEvent {
        ts_epoch_ms: event.ts_epoch_ms,
        event: event.event,
        request_id: event.request_id,
        reason: event.reason,
        detail: event.detail,
    }
}

fn merge_click_to_proto(click: &MergeClick) -> proto::MergeClick {
    proto::MergeClick {
        click_id: click.click_id.clone(),
        source: click.source.clone(),
        certainty: click.certainty.clone(),
        kind: click.kind.clone(),
        pressed_at_epoch_ms: click.pressed_at_epoch_ms,
        work_item_id: click.work_item_id.clone(),
        pr_url: click.pr_url.clone(),
        reviewed_head_sha: click.reviewed_head_sha.clone(),
        surface: click.surface.clone(),
        input: click.input.clone(),
        outcome: click.outcome.clone(),
        request_ids: click.request_ids.clone(),
        engine_receipts: click.engine_receipts.clone(),
        events: click.events.iter().map(merge_click_event_to_proto).collect(),
    }
}

fn merge_click_from_proto(click: proto::MergeClick) -> MergeClick {
    MergeClick {
        click_id: click.click_id,
        source: click.source,
        certainty: click.certainty,
        kind: click.kind,
        pressed_at_epoch_ms: click.pressed_at_epoch_ms,
        work_item_id: click.work_item_id,
        pr_url: click.pr_url,
        reviewed_head_sha: click.reviewed_head_sha,
        surface: click.surface,
        input: click.input,
        outcome: click.outcome,
        request_ids: click.request_ids,
        engine_receipts: click.engine_receipts,
        events: click.events.into_iter().map(merge_click_event_from_proto).collect(),
    }
}

fn merge_engine_request_to_proto(request: &MergeEngineRequest) -> proto::MergeEngineRequest {
    proto::MergeEngineRequest {
        received_at_epoch_ms: request.received_at_epoch_ms,
        work_item_id: request.work_item_id.clone(),
        surface: request.surface.clone(),
        request_id: request.request_id.clone(),
        head_sha: request.head_sha.clone(),
        click_id: request.click_id.clone(),
    }
}

fn merge_engine_request_from_proto(request: proto::MergeEngineRequest) -> MergeEngineRequest {
    MergeEngineRequest {
        received_at_epoch_ms: request.received_at_epoch_ms,
        work_item_id: request.work_item_id,
        surface: request.surface,
        request_id: request.request_id,
        head_sha: request.head_sha,
        click_id: request.click_id,
    }
}

pub fn merge_click_history_report_to_proto(report: &MergeClickHistoryReport) -> proto::MergeClickHistoryReport {
    proto::MergeClickHistoryReport {
        filter: Some(merge_click_history_filter_to_proto(&report.filter)),
        work_item_ids: report.work_item_ids.clone(),
        prs: report.prs.clone(),
        clicks: report.clicks.iter().map(merge_click_to_proto).collect(),
        engine_requests: report
            .engine_requests
            .iter()
            .map(merge_engine_request_to_proto)
            .collect(),
        totals: Some(proto::MergeClickTotals {
            clicks: report.totals.clicks,
            blocked_presses: report.totals.blocked_presses,
            legacy_clicks: report.totals.legacy_clicks,
            requests_sent: report.totals.requests_sent,
            engine_requests: report.totals.engine_requests,
            engine_requests_linked: report.totals.engine_requests_linked,
        }),
        coverage: Some(proto::MergeClickCoverage {
            journal_starts_at_epoch_ms: report.coverage.journal_starts_at_epoch_ms,
            journal_files_scanned: report.coverage.journal_files_scanned,
            legacy_files_scanned: report.coverage.legacy_files_scanned,
            unparseable_lines: report.coverage.unparseable_lines,
            gaps: report
                .coverage
                .gaps
                .iter()
                .map(|gap| proto::MergeClickCoverageGap {
                    kind: gap.kind.clone(),
                    from_epoch_ms: gap.from_epoch_ms,
                    until_epoch_ms: gap.until_epoch_ms,
                    detail: gap.detail.clone(),
                })
                .collect(),
        }),
        matching_clicks: report.matching_clicks,
        truncated: report.truncated,
    }
}

pub fn merge_click_history_report_from_proto(
    report: proto::MergeClickHistoryReport,
) -> Result<MergeClickHistoryReport, ConvertError> {
    let totals = report.totals.unwrap_or_default();
    let coverage = report.coverage.unwrap_or_default();
    Ok(MergeClickHistoryReport {
        filter: merge_click_history_filter_from_proto(report.filter.ok_or(ConvertError::MissingField("filter"))?),
        work_item_ids: report.work_item_ids,
        prs: report.prs,
        clicks: report.clicks.into_iter().map(merge_click_from_proto).collect(),
        engine_requests: report
            .engine_requests
            .into_iter()
            .map(merge_engine_request_from_proto)
            .collect(),
        totals: MergeClickTotals {
            clicks: totals.clicks,
            blocked_presses: totals.blocked_presses,
            legacy_clicks: totals.legacy_clicks,
            requests_sent: totals.requests_sent,
            engine_requests: totals.engine_requests,
            engine_requests_linked: totals.engine_requests_linked,
        },
        coverage: MergeClickCoverage {
            journal_starts_at_epoch_ms: coverage.journal_starts_at_epoch_ms,
            journal_files_scanned: coverage.journal_files_scanned,
            legacy_files_scanned: coverage.legacy_files_scanned,
            unparseable_lines: coverage.unparseable_lines,
            gaps: coverage
                .gaps
                .into_iter()
                .map(|gap| MergeClickCoverageGap {
                    kind: gap.kind,
                    from_epoch_ms: gap.from_epoch_ms,
                    until_epoch_ms: gap.until_epoch_ms,
                    detail: gap.detail,
                })
                .collect(),
        },
        matching_clicks: report.matching_clicks,
        truncated: report.truncated,
    })
}

pub fn trigger_pr_review_to_proto(value: &rpc::replies::PrReviewTriggered) -> proto::TriggerPrReviewResponse {
    proto::TriggerPrReviewResponse {
        execution: Some(crate::work_execution_to_proto(&value.execution)),
        work_item_id: value.work_item_id.clone(),
        pr_url: value.pr_url.clone(),
        batch_id: value.batch_id.clone(),
        batch_generation: value.batch_generation,
        batch_execution_ids: value.batch_execution_ids.clone(),
        already_active: value.already_active,
    }
}

pub fn trigger_pr_review_from_proto(
    response: proto::TriggerPrReviewResponse,
) -> Result<rpc::replies::PrReviewTriggered, ConvertError> {
    Ok(rpc::replies::PrReviewTriggered {
        execution: crate::work_execution_from_proto(
            response.execution.ok_or(ConvertError::MissingField("execution"))?,
        )?,
        work_item_id: response.work_item_id,
        pr_url: response.pr_url,
        batch_id: response.batch_id,
        batch_generation: response.batch_generation,
        batch_execution_ids: response.batch_execution_ids,
        already_active: response.already_active,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_enum_round_trips;
    use boss_protocol::WorkExecution;

    #[test]
    fn every_enum_value_round_trips() {
        assert_enum_round_trips(profile_from_proto, profile_to_proto);
        assert_enum_round_trips(complexity_flag_from_proto, complexity_flag_to_proto);
        assert_enum_round_trips(language_bucket_from_proto, language_bucket_to_proto);
        assert_enum_round_trips(metadata_field_from_proto, metadata_field_to_proto);
        assert_enum_round_trips(batch_phase_from_proto, batch_phase_to_proto);
        assert_enum_round_trips(batch_status_from_proto, batch_status_to_proto);
        assert_enum_round_trips(member_role_from_proto, member_role_to_proto);
        assert_enum_round_trips(member_status_from_proto, member_status_to_proto);
        assert_enum_round_trips(delta_rereview_arm_from_proto, delta_rereview_arm_to_proto);
        assert_enum_round_trips(proposal_state_from_proto, proposal_state_to_proto);
    }

    #[test]
    fn a_batch_and_its_member_round_trip_with_every_field_set() {
        let batch = ReviewBatch {
            id: "rb_1".into(),
            generation: 2,
            cycle_root_id: "task_1".into(),
            base_sha: "base".into(),
            classification: ReviewClassification {
                changed_files: vec!["src/lib.rs".into()],
                complexity_flags: vec![ReviewComplexityFlag::AuthPermissionsSandbox],
                has_production_code: true,
                metadata_missing: vec![ReviewMetadataField::Deletions],
                production_languages: vec![ReviewLanguageBucket::Rust, ReviewLanguageBucket::Swift],
                profile: ReviewProfile::Deep,
                subsystem_buckets: vec!["engine".into()],
                additions: Some(12),
                deletions: Some(0),
            },
            created_at: "1".into(),
            phase: ReviewBatchPhase::PostMerge,
            pr_number: 77,
            pr_url: "https://github.com/a/b/pull/77".into(),
            status: ReviewBatchStatus::Applying,
            target_sha: "target".into(),
            updated_at: "2".into(),
            completed_at: Some("3".into()),
            final_verdict_proposal_id: Some("wp_1".into()),
            merge_sha: Some("merge".into()),
            explicit: true,
            producing_work_item_id: Some("task_2".into()),
            single_reviewer: true,
            delta_rereview_arm: Some(DeltaRereviewBatchArm::Treatment),
            quota_parked_reason: Some("quota".into()),
            quota_parked_until: Some(4),
        };
        assert_eq!(review_batch_from_proto(review_batch_to_proto(&batch)).unwrap(), batch);

        let member = ReviewBatchMember {
            id: "rbm_1".into(),
            batch_id: "rb_1".into(),
            attempt: 3,
            created_at: "1".into(),
            provider_effort: "high".into(),
            requested_driver: "codex".into(),
            resolved_model: "model".into(),
            role: ReviewBatchMemberRole::CodexReviewer,
            status: ReviewBatchMemberStatus::Reported,
            updated_at: "2".into(),
            execution_id: Some("exec_1".into()),
            report_proposal_id: Some("wp_2".into()),
            terminal_at: Some("3".into()),
        };
        assert_eq!(
            review_batch_member_from_proto(review_batch_member_to_proto(&member)).unwrap(),
            member
        );
    }

    #[test]
    fn scope_stats_keep_absent_and_present_rates() {
        let bucket = ReviewScopeStatsBucket {
            decisions_raised: 2,
            findings_held: 3,
            by_trigger: ReviewScopeTriggerCounts { a: 1, b: 2, c: 3, d: 4 },
            by_answer: ReviewScopeAnswerCounts {
                in_scope: 1,
                dropped: 2,
                follow_up: 3,
                unanswered: 4,
            },
            by_trigger_answer: [("a".to_owned(), ReviewScopeAnswerCounts::default())].into(),
            median_time_to_answer_secs: Some(9),
            trigger_rates: [("a".to_owned(), Some(0.25)), ("b".to_owned(), None)].into(),
            answer_rates: [("in_scope".to_owned(), Some(1.0 / 3.0))].into(),
        };
        let report = ReviewScopeStatsReport {
            since_epoch_s: Some(1),
            until_epoch_s: None,
            products: vec![ReviewScopeProductStats {
                product_id: "prod_1".into(),
                product_name: "Boss".into(),
                product_slug: "boss".into(),
                stats: bucket.clone(),
            }],
            totals: bucket,
            rows: vec![ReviewScopeFindingRow {
                id: "rsd_1".into(),
                product_id: "prod_1".into(),
                work_item_id: "task_1".into(),
                work_item_name: "Chore".into(),
                pr_url: None,
                finding_id: "f1".into(),
                finding_title: "Title".into(),
                scope_reason: "Reason".into(),
                answer: "dropped".into(),
                raised_at: 5,
                time_to_answer_secs: Some(6),
            }],
        };
        assert_eq!(
            review_scope_stats_from_proto(review_scope_stats_to_proto(&report)).unwrap(),
            report
        );
    }

    #[test]
    fn review_drivers_round_trip_and_reject_empty_slots() {
        let original = ReviewDrivers::new("claude", "codex");
        assert_eq!(
            review_drivers_from_proto(review_drivers_to_proto(&original)).unwrap(),
            original
        );
        assert_eq!(
            review_drivers_from_proto(proto::ReviewDrivers {
                first: String::new(),
                second: "codex".into(),
            }),
            Err(ConvertError::MissingField("drivers.first"))
        );
    }

    #[test]
    fn merge_click_history_report_round_trips_nested_rows() {
        let original = MergeClickHistoryReport {
            filter: MergeClickHistoryFilter::builder()
                .work_item_id("task_1")
                .pr("spinyfin/mono#42")
                .since_epoch_ms(1)
                .until_epoch_ms(2)
                .limit(10)
                .build(),
            work_item_ids: vec!["task_1".into()],
            prs: vec!["spinyfin/mono#42".into()],
            clicks: vec![
                MergeClick::builder()
                    .click_id("click_1")
                    .source("journal")
                    .certainty("recorded")
                    .kind("press")
                    .pressed_at_epoch_ms(3)
                    .work_item_id("task_1")
                    .pr_url("https://github.com/spinyfin/mono/pull/42")
                    .reviewed_head_sha("abc")
                    .surface("board_card")
                    .input("pointer")
                    .outcome("reply:accepted")
                    .request_ids(vec!["req_1".into()])
                    .engine_receipts(vec!["req_1".into()])
                    .events(vec![
                        MergeClickEvent::builder()
                            .ts_epoch_ms(3)
                            .event("press")
                            .request_id("req_1")
                            .reason("ok")
                            .detail("detail")
                            .build(),
                    ])
                    .build(),
            ],
            engine_requests: vec![
                MergeEngineRequest::builder()
                    .received_at_epoch_ms(4)
                    .work_item_id("task_1")
                    .surface("app_button")
                    .request_id("req_1")
                    .head_sha("abc")
                    .click_id("click_1")
                    .build(),
            ],
            totals: MergeClickTotals::builder()
                .clicks(1)
                .blocked_presses(0)
                .legacy_clicks(0)
                .requests_sent(1)
                .engine_requests(1)
                .engine_requests_linked(1)
                .build(),
            coverage: MergeClickCoverage {
                journal_starts_at_epoch_ms: Some(1),
                journal_files_scanned: 2,
                legacy_files_scanned: 1,
                unparseable_lines: 0,
                gaps: vec![
                    MergeClickCoverageGap::builder()
                        .kind("before_journal")
                        .from_epoch_ms(0)
                        .until_epoch_ms(1)
                        .detail("started later")
                        .build(),
                ],
            },
            matching_clicks: 1,
            truncated: false,
        };
        assert_eq!(
            merge_click_history_report_from_proto(merge_click_history_report_to_proto(&original)).unwrap(),
            original
        );
        let empty = MergeClickHistoryReport::default();
        assert_eq!(
            merge_click_history_report_from_proto(merge_click_history_report_to_proto(&empty)).unwrap(),
            empty
        );
    }

    #[test]
    fn trigger_pr_review_round_trips_execution_and_batch() {
        let execution = WorkExecution::builder()
            .id("exec-one")
            .work_item_id("chore-example")
            .repo_remote_url("https://github.com/example/repo")
            .kind(boss_protocol::ExecutionKind::PrReview)
            .status(boss_protocol::ExecutionStatus::Ready)
            .created_at("1700000000")
            .branch_naming(boss_protocol::BranchNaming::BossExecPrefix)
            .build();
        let original = rpc::replies::PrReviewTriggered {
            execution,
            work_item_id: "chore-example".into(),
            pr_url: "https://github.com/example/repo/pull/42".into(),
            batch_id: Some("batch-example".into()),
            batch_generation: Some(2),
            batch_execution_ids: vec!["exec-one".into(), "exec-two".into()],
            already_active: true,
        };
        let decoded = trigger_pr_review_from_proto(trigger_pr_review_to_proto(&original)).unwrap();
        assert_eq!(decoded.execution.id, original.execution.id);
        assert_eq!(decoded.execution.work_item_id, original.execution.work_item_id);
        assert_eq!(decoded.execution.kind, original.execution.kind);
        assert_eq!(decoded.execution.status, original.execution.status);
        assert_eq!(decoded.execution.repo_remote_url, original.execution.repo_remote_url);
        assert_eq!(decoded.work_item_id, "chore-example");
        assert_eq!(decoded.pr_url, "https://github.com/example/repo/pull/42");
        assert_eq!(decoded.batch_id.as_deref(), Some("batch-example"));
        assert_eq!(decoded.batch_generation, Some(2));
        assert_eq!(decoded.batch_execution_ids, vec!["exec-one", "exec-two"]);
        assert!(decoded.already_active);
    }
}
