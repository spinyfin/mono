//! Text formatting for `boss cost experiment` readouts: family cost first,
//! then token classes, with unpriced-run notes and treatment-minus-control
//! deltas.

use std::collections::{BTreeMap, BTreeSet};

use boss_protocol::{KiroAllowanceSource, KiroQuotaShare, KiroQuotaShareDelta, QuotaShareDelta, QuotaShareLine};

use super::experiment_health;
use super::experiment_readout;
use super::{
    DisplayTz, format_epoch, format_optional_average, format_optional_share, format_tokens,
    format_unsigned_duration_secs, format_usd_estimate,
};

// ── `boss cost experiment` ────────────────────────────────────────────

/// The experiment listing and the outcomes of one experiment (or of every
/// family), as the lines `boss cost experiment` prints.
pub(super) fn experiment_outcome_lines(
    report: &boss_protocol::ExperimentOutcomesReport,
    tz: &DisplayTz,
) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "Token experiments (master switch `token_experiments` is {})",
        if report.master_switch_on {
            "on"
        } else {
            "off: every experiment is off"
        }
    ));
    if report.experiments.is_empty() {
        lines.push("  No experiments are registered.".to_owned());
    }
    let key_width = report
        .experiments
        .iter()
        .map(|entry| entry.key.len())
        .max()
        .unwrap_or(0);
    for entry in &report.experiments {
        let state = entry.state_label();
        let lane = entry
            .lane
            .as_deref()
            .map(|lane| format!("lane {lane}"))
            .unwrap_or_else(|| "no lane".to_owned());
        let split = if entry.splits { "splits" } else { "no split" };
        let scope = if entry.applicable_drivers.is_empty() {
            String::new()
        } else {
            format!(", drivers: {}", entry.applicable_drivers.join(", "))
        };
        lines.push(format!(
            "  {:<key_width$}  {state}  ({lane}, {split}{scope})",
            entry.key
        ));
        // The selected experiment's description heads its outcomes below.
        let repeated_below = report.outcomes.experiment_description.is_some()
            && report.outcomes.experiment.as_deref() == Some(entry.key.as_str());
        if !entry.description.is_empty() && !repeated_below {
            lines.push(format!("      {}", entry.description));
        }
    }

    if !report.finished_experiments.is_empty() {
        lines.push("Finished experiments (`boss cost experiment <key>` reads their results):".to_owned());
        for entry in &report.finished_experiments {
            lines.push(format!("  {}  {}", entry.key, entry.description));
        }
    }

    let outcomes = &report.outcomes;
    lines.push(String::new());
    match &outcomes.experiment {
        Some(key) => lines.push(format!("Outcomes of {key}:")),
        None => lines.push("Outcomes of every PR family:".to_owned()),
    }
    lines.extend(experiment_readout::context_lines(outcomes, tz));
    if !outcomes.applicable_drivers.is_empty() {
        lines.push(format!(
            "  Applicable drivers: {}",
            outcomes.applicable_drivers.join(", ")
        ));
    }
    if outcomes.reached_stage
        && let Some(stage) = outcomes.primary_stage.as_deref()
    {
        lines.push(format!("  Cohort: families that reached {stage}"));
    }
    match (outcomes.since_epoch_s, outcomes.until_epoch_s) {
        (Some(since), Some(until)) => {
            lines.push(format!(
                "  Window: {} .. {}",
                format_epoch(since, tz),
                format_epoch(until, tz)
            ));
        }
        (Some(since), None) => {
            lines.push(format!("  Window: since {}", format_epoch(since, tz)));
        }
        (None, Some(until)) => {
            lines.push(format!("  Window: until {}", format_epoch(until, tz)));
        }
        (None, None) => {}
    }
    let stage_ref = outcomes.primary_stage.as_deref();
    let has_run_predicate = outcomes.run_predicate_label.is_some();
    let run_prefix = affected_stage_run_deltas_prefix(has_run_predicate);
    let pricing_as_of = outcomes.pricing_table_as_of.as_deref();
    if let Some(as_of) = pricing_as_of {
        lines.push(format!(
            "  Estimated cost is API-equivalent list price from the engine pricing table (as of {as_of}), not billing."
        ));
    }
    if let Some(health) = &outcomes.health {
        lines.extend(experiment_health::verdict_lines(health));
        lines.extend(experiment_health::lines(health, tz));
    }
    lines.extend(experiment_readout::readout_lines(outcomes));
    let colliding_labels = colliding_allowance_labels(outcomes);
    for arm in &outcomes.arms {
        lines.push(format!(
            "  {}",
            family_outcome_line(
                &arm.arm,
                &arm.outcomes,
                outcomes.reached_stage,
                stage_ref,
                pricing_as_of
            )
        ));
        lines.push(format!("    {}", family_token_line(&arm.outcomes)));
        let m = &arm.outcomes;
        lines.push(format!(
            "  {}: worker-slot minutes/merged family {}; recorded run-time coverage {}/{} merged families; closed unmerged {}",
            arm.arm,
            format_optional_average(m.worker_slot_minutes_per_merged_family),
            m.worker_slot_measured_families.map_or_else(|| "unknown".to_owned(), |count| count.to_string()),
            m.merged_families,
            m.closed_unmerged_families.map_or_else(|| "unknown".to_owned(), |count| count.to_string()),
        ));
        if let Some(stage_runs) = arm.outcomes.affected_stage_runs.as_ref() {
            lines.push(format!(
                "    {}",
                affected_stage_runs_line(stage_runs, has_run_predicate)
            ));
        }
        if let Some(pm_line) = post_merge_review_line(&arm.outcomes, stage_ref) {
            lines.push(format!("    {pm_line}"));
        }
        if let Some(escapes) = escape_line(&arm.outcomes) {
            lines.push(format!("    {escapes}"));
        }
        if let Some(stages) = stage_tokens_line(&arm.outcomes) {
            lines.push(format!("    {stages}"));
        }
        if let Some(rounds) = review_round_tokens_line(&arm.outcomes) {
            lines.push(format!("    {rounds}"));
        }
        for line in &arm.quota_share {
            lines.push(format!("    {}", quota_share_line(line, tz, &colliding_labels)));
        }
        if let Some(kiro) = &arm.kiro_quota_share {
            lines.push(format!("    {}", kiro_quota_share_line(kiro)));
        }
        for driver in &arm.by_driver {
            lines.push(format!(
                "    first launch on {}",
                family_outcome_line(
                    &driver.driver,
                    &driver.outcomes,
                    outcomes.reached_stage,
                    stage_ref,
                    pricing_as_of
                )
            ));
            lines.push(format!("      {}", family_token_line(&driver.outcomes)));
            if let Some(stage_runs) = driver.outcomes.affected_stage_runs.as_ref() {
                lines.push(format!(
                    "      {}",
                    affected_stage_runs_line(stage_runs, has_run_predicate)
                ));
            }
            if let Some(pm_line) = post_merge_review_line(&driver.outcomes, stage_ref) {
                lines.push(format!("      {pm_line}"));
            }
            if let Some(escapes) = escape_line(&driver.outcomes) {
                lines.push(format!("      {escapes}"));
            }
        }
    }
    if outcomes.experiment.is_some() {
        if outcomes.comparable
            && let Some(deltas) = &outcomes.deltas
        {
            // The experiment's own stage first: a whole-family total hides a
            // real saving in the stage the treatment targets.
            if let Some(stage) = &outcomes.primary_stage {
                lines.push(format!("  {}", primary_stage_delta_line(stage, deltas)));
                if let Some(run_deltas) = deltas.affected_stage_runs.as_ref() {
                    lines.push(format!(
                        "  {}",
                        affected_stage_run_deltas_line(stage, run_deltas, has_run_predicate)
                    ));
                    if let Some(reason) = &run_deltas.estimated_usd_not_comparable_reason {
                        lines.push(format!("  {run_prefix} {stage} cost delta not comparable: {reason}."));
                    }
                }
            }
            if let Some(pm_delta) = post_merge_review_delta_line(deltas, stage_ref) {
                lines.push(format!("  {pm_delta}"));
            }
            lines.push(format!("  {}", experiment_delta_line(deltas)));
            if let Some(escapes) = &deltas.escapes {
                lines.push(format!("  {}", escape_delta_line(escapes)));
            }
            lines.push(format!("  {}", experiment_token_delta_line(deltas)));
            if let Some(stages) = stage_deltas_line(deltas) {
                lines.push(format!("  {stages}"));
            }
            if let Some(reason) = &outcomes.estimated_usd_not_comparable_reason {
                lines.push(format!("  Cost delta not comparable: {reason}."));
            }
        } else if let Some(reason) = &outcomes.not_comparable_reason {
            lines.push(format!("  Not comparable: {reason}."));
        }
        for line in &outcomes.quota_share_deltas {
            lines.push(format!("  {}", quota_share_delta_line(line, &colliding_labels)));
        }
        if let Some(kiro) = &outcomes.kiro_quota_share_delta {
            lines.push(format!("  {}", kiro_quota_share_delta_line(kiro)));
        }
        if !outcomes.by_driver.is_empty() {
            lines.push("  Stratified deltas by first-launch driver (treatment - control):".into());
        }
        for driver in &outcomes.by_driver {
            if driver.comparable
                && let Some(deltas) = &driver.deltas
            {
                if let Some(stage) = &outcomes.primary_stage
                    && let Some(run_deltas) = deltas.affected_stage_runs.as_ref()
                {
                    lines.push(format!(
                        "    first launch on {}: {}",
                        driver.driver,
                        affected_stage_run_deltas_line(stage, run_deltas, has_run_predicate)
                    ));
                    if let Some(reason) = &run_deltas.estimated_usd_not_comparable_reason {
                        lines.push(format!(
                            "    first launch on {}: {run_prefix} {stage} cost delta not comparable: {reason}.",
                            driver.driver
                        ));
                    }
                }
                if let Some(pm_delta) = post_merge_review_delta_line(deltas, stage_ref) {
                    lines.push(format!("    first launch on {}: {pm_delta}", driver.driver));
                }
                lines.push(format!(
                    "    first launch on {}: {}",
                    driver.driver,
                    experiment_delta_line(deltas)
                ));
                if let Some(escapes) = &deltas.escapes {
                    lines.push(format!(
                        "    first launch on {}: {}",
                        driver.driver,
                        escape_delta_line(escapes)
                    ));
                }
                lines.push(format!(
                    "    first launch on {}: {}",
                    driver.driver,
                    experiment_token_delta_line(deltas)
                ));
                if let Some(reason) = &driver.estimated_usd_not_comparable_reason {
                    lines.push(format!(
                        "    first launch on {}: Cost delta not comparable: {reason}.",
                        driver.driver
                    ));
                }
            } else if let Some(reason) = &driver.not_comparable_reason {
                lines.push(format!(
                    "    first launch on {}: Not comparable: {reason}.",
                    driver.driver
                ));
            }
        }
        lines.push(format!(
            "  Left out: {} mixed {}, {} stopped {}, {} not enrolled, {} not applicable, {} not recorded.",
            outcomes.mixed_families,
            if outcomes.mixed_families == 1 {
                "family"
            } else {
                "families"
            },
            outcomes.stopped_families,
            if outcomes.stopped_families == 1 {
                "family"
            } else {
                "families"
            },
            outcomes.not_enrolled_families,
            outcomes.not_applicable_families,
            outcomes.not_recorded_families,
        ));
    }
    lines.extend(outcomes.notes.iter().map(|note| format!("  {note}")));
    if let Some(duration) = &outcomes.execution_durations {
        lines.extend(super::experiment_duration::lines(duration, tz));
    }
    lines
}

/// Exact pre-change (base-commit) token-first experiment readout for the
/// same engine-built outcomes: base arm-line field order (stage counts, CI
/// and revision metrics, inline total / output / cache-read tokens with no
/// input or cache-creation classes), pre-change affected-stage run lines,
/// tokens-only primary-stage delta, and the single base `Delta (treatment -
/// control)` line. Used to pin the before/after readout from the same
/// engine-built outcomes.
#[cfg(test)]
pub(super) fn token_first_readout_lines(report: &boss_protocol::ExperimentOutcomesReport) -> Vec<String> {
    let outcomes = &report.outcomes;
    let stage_ref = outcomes.primary_stage.as_deref();
    let mut lines = Vec::new();
    for arm in &outcomes.arms {
        let m = &arm.outcomes;
        let tokens = format_tokens_per_merged(m.tokens_per_merged_family, m.merged_families_tokens_unmeasured);
        let output_tokens = format_tokens_per_merged(
            m.output_tokens_per_merged_family,
            m.merged_families_output_tokens_unmeasured,
        );
        let cache_read_tokens = format_tokens_per_merged(
            m.cache_read_tokens_per_merged_family,
            m.merged_families_cache_read_tokens_unmeasured,
        );
        let family_counts = match (m.enrolled_families, m.qualifying_families, outcomes.reached_stage) {
            (Some(enrolled), Some(_), true) => format!("{} of {enrolled} enrolled families", m.families),
            (Some(_), Some(qualifying), false) => match stage_ref {
                Some(stage) => format!("{} families ({qualifying} reached {stage})", m.families),
                None => format!("{} families ({qualifying} qualifying)", m.families),
            },
            _ => format!("{} families", m.families),
        };
        lines.push(format!(
            "  {}: {family_counts}, {} merged ({}); first CI passes {}/{} ({}); CI-fix loops/family {} (median {}); median time to merge {}; median time to ready {}; revisions/family {}; revisions/merged PR {}; review batches/PR {}; findings/PR {}; findings/review {}; post-merge follow-ups/merged PR {}; tokens/merged family {tokens} (median {}, trimmed mean {}); output tokens/merged family {output_tokens}; cache-read tokens/merged family {cache_read_tokens}; tokens/CI-fix run {}; median CI-fix wall {}; next-CI green {}; band-aid {}; CI-fix attempts {}; CI-fix unobserved {}; band-aid measured {}; band-aid unavailable {}; CI-fix retriggers {}; CI-fix rebases {}; CI-fix no-push {}; CI-fix fallbacks {}",
            arm.arm,
            m.merged_families,
            format_optional_share(m.merge_rate),
            m.first_attempt_ci_passes,
            m.ci_observed_families,
            format_optional_share(m.first_attempt_ci_pass_rate),
            format_optional_average(m.ci_fix_loops_per_family),
            format_optional_average(m.median_ci_fix_loops_per_family),
            format_optional_duration_secs(m.median_time_to_merge_secs),
            format_optional_duration_secs(m.median_time_to_ready_secs),
            format_optional_average(m.revisions_per_family),
            format_optional_average(m.revisions_per_merged_pr),
            format_optional_average(m.review_batches_per_pr),
            format_optional_average(m.review_findings_per_pr),
            format_optional_average(m.review_findings_per_review),
            format_optional_average(m.post_merge_followups_per_merged_pr),
            format_optional_tokens_f64(m.median_tokens_per_merged_family),
            format_optional_tokens_f64(m.trimmed_mean_tokens_per_merged_family),
            format_optional_tokens_f64(m.tokens_per_ci_fix_run),
            format_optional_duration_secs(m.median_ci_fix_wall_secs),
            format_optional_share(m.next_ci_green_rate),
            format_optional_share(m.ci_fix_bandaid_rate),
            m.ci_fix_attempts,
            m.ci_fix_unobserved,
            m.ci_fix_bandaid_measured,
            m.ci_fix_bandaid_unavailable,
            m.ci_fix_retriggers,
            m.ci_fix_rebases,
            m.ci_fix_no_push,
            m.ci_fix_fallbacks,
        ));
        if let Some(stats) = m.affected_stage_runs.as_ref() {
            let scope = match stats.predicate_label.as_deref() {
                Some(predicate) => format!("{} ({predicate})", stats.stage),
                None => stats.stage.clone(),
            };
            let measured_note = if stats.runs_unmeasured > 0 {
                format!(" ({}/{} measured)", stats.runs_measured, stats.runs)
            } else {
                String::new()
            };
            lines.push(format!(
                "    affected stage {scope} runs: {}{measured_note}; mean tokens/run {}; median tokens/run {}; runs/qualifying family {}",
                stats.runs,
                format_optional_tokens_f64(stats.mean_tokens_per_run),
                format_optional_tokens_f64(stats.median_tokens_per_run),
                format_optional_average(stats.runs_per_qualifying_family),
            ));
        }
        if let Some(stages) = stage_tokens_line(m) {
            lines.push(format!("    {stages}"));
        }
        if let Some(rounds) = review_round_tokens_line(m) {
            lines.push(format!("    {rounds}"));
        }
    }
    if let Some(deltas) = &outcomes.deltas {
        if let Some(stage) = &outcomes.primary_stage {
            match deltas.stage_tokens.iter().find(|entry| entry.stage == *stage) {
                Some(entry) => lines.push(format!(
                    "  Primary stage {stage} (treatment - control): tokens/merged family {} (median {})",
                    format_optional_signed_tokens(entry.mean_tokens_per_merged_family),
                    format_optional_signed_tokens(entry.median_tokens_per_merged_family),
                )),
                None => lines.push(format!(
                    "  Primary stage {stage} (treatment - control): no run in this stage up to the merge in either arm (see `boss cost rows` for stages that run after it)"
                )),
            }
            if let Some(run_deltas) = deltas.affected_stage_runs.as_ref() {
                lines.push(format!(
                    "  Affected stage {stage} per run (treatment - control): mean tokens/run {}; median tokens/run {}; runs/qualifying family {}",
                    format_optional_signed_tokens(run_deltas.mean_tokens_per_run),
                    format_optional_signed_tokens(run_deltas.median_tokens_per_run),
                    format_optional_signed_average(run_deltas.runs_per_qualifying_family),
                ));
            }
        }
        lines.push(format!(
            "  Delta (treatment - control): merge rate {}; first CI {}; CI-fix loops/family {} (median {}); median time to merge {}; median time to ready {}; revisions/family {}; revisions/merged PR {}; review batches/PR {}; findings/PR {}; findings/review {}; post-merge follow-ups/merged PR {}; tokens/merged family {} (median {}, trimmed mean {}); output tokens/merged family {}; cache-read tokens/merged family {}; tokens/CI-fix run {}; median CI-fix wall {}; next-CI green {}; band-aid {}",
            format_optional_pp_delta(deltas.merge_rate),
            format_optional_pp_delta(deltas.first_attempt_ci_pass_rate),
            format_optional_signed_average(deltas.ci_fix_loops_per_family),
            format_optional_signed_average(deltas.median_ci_fix_loops_per_family),
            format_optional_signed_duration_secs(deltas.median_time_to_merge_secs),
            format_optional_signed_duration_secs(deltas.median_time_to_ready_secs),
            format_optional_signed_average(deltas.revisions_per_family),
            format_optional_signed_average(deltas.revisions_per_merged_pr),
            format_optional_signed_average(deltas.review_batches_per_pr),
            format_optional_signed_average(deltas.review_findings_per_pr),
            format_optional_signed_average(deltas.review_findings_per_review),
            format_optional_signed_average(deltas.post_merge_followups_per_merged_pr),
            format_optional_signed_tokens(deltas.tokens_per_merged_family),
            format_optional_signed_tokens(deltas.median_tokens_per_merged_family),
            format_optional_signed_tokens(deltas.trimmed_mean_tokens_per_merged_family),
            format_optional_signed_tokens(deltas.output_tokens_per_merged_family),
            format_optional_signed_tokens(deltas.cache_read_tokens_per_merged_family),
            format_optional_signed_tokens(deltas.tokens_per_ci_fix_run),
            format_optional_signed_duration_secs(deltas.median_ci_fix_wall_secs),
            format_optional_pp_delta(deltas.next_ci_green_rate),
            format_optional_pp_delta(deltas.ci_fix_bandaid_rate),
        ));
        if let Some(stages) = stage_deltas_line(deltas) {
            lines.push(format!("  {stages}"));
        }
    }
    lines
}

fn format_tokens_per_merged(value: Option<f64>, unmeasured: u64) -> String {
    let tokens = value
        .map(|tokens| format_tokens(tokens.round() as i64))
        .unwrap_or_else(|| "unknown".to_owned());
    if unmeasured == 0 {
        tokens
    } else {
        format!("{tokens} ({unmeasured} merged unmeasured)")
    }
}

pub(super) fn family_outcome_line(
    label: &str,
    metrics: &boss_protocol::FamilyOutcomeMetrics,
    reached_stage: bool,
    primary_stage: Option<&str>,
    pricing_as_of: Option<&str>,
) -> String {
    let family_counts = match (metrics.enrolled_families, metrics.qualifying_families, reached_stage) {
        (Some(enrolled), Some(_), true) => format!("{} of {enrolled} enrolled families", metrics.families),
        (Some(_), Some(qualifying), false) => match primary_stage {
            Some(stage) => format!("{} families ({qualifying} reached {stage})", metrics.families),
            None => format!("{} families ({qualifying} qualifying)", metrics.families),
        },
        _ => format!("{} families", metrics.families),
    };
    format!(
        "{label}: {family_counts}, {} merged ({}); {}; first CI passes {}/{} ({}); CI-fix loops/family {} (median {}); median time to merge {}; median time to ready {}; revisions/family {}; revisions/merged PR {}; review batches/PR {}; findings/PR {}; findings/review {}; post-merge follow-ups/merged PR {}; tokens/CI-fix run {}; median CI-fix wall {}; next-CI green {}; band-aid {}; CI-fix attempts {}; CI-fix unobserved {}; band-aid measured {}; band-aid unavailable {}; CI-fix retriggers {}; CI-fix rebases {}; CI-fix no-push {}; CI-fix fallbacks {}",
        metrics.merged_families,
        format_optional_share(metrics.merge_rate),
        format_family_cost(metrics, pricing_as_of),
        metrics.first_attempt_ci_passes,
        metrics.ci_observed_families,
        format_optional_share(metrics.first_attempt_ci_pass_rate),
        format_optional_average(metrics.ci_fix_loops_per_family),
        format_optional_average(metrics.median_ci_fix_loops_per_family),
        format_optional_duration_secs(metrics.median_time_to_merge_secs),
        format_optional_duration_secs(metrics.median_time_to_ready_secs),
        format_optional_average(metrics.revisions_per_family),
        format_optional_average(metrics.revisions_per_merged_pr),
        format_optional_average(metrics.review_batches_per_pr),
        format_optional_average(metrics.review_findings_per_pr),
        format_optional_average(metrics.review_findings_per_review),
        format_optional_average(metrics.post_merge_followups_per_merged_pr),
        format_optional_tokens_f64(metrics.tokens_per_ci_fix_run),
        format_optional_duration_secs(metrics.median_ci_fix_wall_secs),
        format_optional_share(metrics.next_ci_green_rate),
        format_optional_share(metrics.ci_fix_bandaid_rate),
        metrics.ci_fix_attempts,
        metrics.ci_fix_unobserved,
        metrics.ci_fix_bandaid_measured,
        metrics.ci_fix_bandaid_unavailable,
        metrics.ci_fix_retriggers,
        metrics.ci_fix_rebases,
        metrics.ci_fix_no_push,
        metrics.ci_fix_fallbacks,
    )
}

fn format_family_cost(metrics: &boss_protocol::FamilyOutcomeMetrics, pricing_as_of: Option<&str>) -> String {
    let estimate = format!(
        "estimated cost/merged family {} (median {}, trimmed mean {})",
        format_optional_usd(metrics.estimated_usd_per_merged_family),
        format_optional_usd(metrics.median_estimated_usd_per_merged_family),
        format_optional_usd(metrics.trimmed_mean_estimated_usd_per_merged_family),
    );
    let as_of = pricing_as_of
        .map(|date| format!(" [ESTIMATE, API list price as of {date}, not billing]"))
        .unwrap_or_else(|| " [ESTIMATE, API list price, not billing]".to_owned());
    let mut notes = Vec::new();
    if metrics.unpriced_runs > 0 || metrics.merged_families_cost_unpriced > 0 {
        notes.push(format!(
            "{} unpriced runs, {} merged unpriced",
            metrics.unpriced_runs, metrics.merged_families_cost_unpriced
        ));
    }
    // Outside the priced share on purpose, so say so next to it.
    if metrics.credit_billed_runs > 0 {
        notes.push(format!(
            "{} credit-billed runs and {} merged credit-billed left out, no dollar price",
            metrics.credit_billed_runs, metrics.merged_families_credit_billed
        ));
    }
    if metrics.never_launched_runs > 0 {
        notes.push(format!("{} runs never launched", metrics.never_launched_runs));
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join("; "))
    };
    format!("{estimate}{as_of}{notes}")
}

fn family_token_line(metrics: &boss_protocol::FamilyOutcomeMetrics) -> String {
    let credit_billed = match metrics.merged_families_tokens_credit_billed {
        0 => String::new(),
        families => format!(" ({families} merged credit-billed, left out)"),
    };
    let cache_creation_not_provided = match metrics.merged_families_cache_creation_tokens_not_provided {
        0 => String::new(),
        families => format!(" ({families} merged include a driver that does not provide it)"),
    };
    format!(
        "tokens/merged family {} (median {}, trimmed mean {}){credit_billed}; input {}; output {}; cache-creation {}{cache_creation_not_provided}; cache-read {}",
        format_tokens_per_merged(
            metrics.tokens_per_merged_family,
            metrics.merged_families_tokens_unmeasured,
        ),
        format_optional_tokens_f64(metrics.median_tokens_per_merged_family),
        format_optional_tokens_f64(metrics.trimmed_mean_tokens_per_merged_family),
        format_tokens_per_merged(
            metrics.input_tokens_per_merged_family,
            metrics.merged_families_input_tokens_unmeasured,
        ),
        format_tokens_per_merged(
            metrics.output_tokens_per_merged_family,
            metrics.merged_families_output_tokens_unmeasured,
        ),
        format_tokens_per_merged(
            metrics.cache_creation_tokens_per_merged_family,
            metrics.merged_families_cache_creation_tokens_unmeasured,
        ),
        format_tokens_per_merged(
            metrics.cache_read_tokens_per_merged_family,
            metrics.merged_families_cache_read_tokens_unmeasured,
        ),
    )
}

fn affected_stage_runs_line(stats: &boss_protocol::AffectedStageRunStats, has_run_predicate: bool) -> String {
    // `predicate_label` remains on the wire type for compatibility with older
    // servers that sent predicate-scoped per-run stats; current engines emit
    // stage-wide figures (leaving `predicate_label` unset), which we label as
    // "primary stage" whenever the experiment has a narrower run predicate so
    // non-matching runs in the stage are not mislabelled as "affected".
    let (prefix, scope) = match stats.predicate_label.as_deref() {
        Some(predicate) => ("affected stage", format!("{} ({predicate})", stats.stage)),
        None if has_run_predicate => ("primary stage", stats.stage.clone()),
        None => ("affected stage", stats.stage.clone()),
    };
    let measured_note = if stats.runs_unmeasured > 0 {
        format!(" ({}/{} measured)", stats.runs_measured, stats.runs)
    } else {
        String::new()
    };
    let mut unpriced_note = String::new();
    for (runs, label) in [
        (stats.runs_unpriced, "unpriced"),
        (stats.runs_credit_billed, "credit-billed, left out"),
        (stats.runs_never_launched, "never launched"),
    ] {
        if runs > 0 {
            unpriced_note.push_str(&format!(" ({runs} {label})"));
        }
    }
    format!(
        "{prefix} {scope} runs: {}{measured_note}; estimated cost/run {} (median {}){unpriced_note}; mean tokens/run {}; median tokens/run {}; runs/qualifying family {}",
        stats.runs,
        format_optional_usd(stats.mean_estimated_usd_per_run),
        format_optional_usd(stats.median_estimated_usd_per_run),
        format_optional_tokens_f64(stats.mean_tokens_per_run),
        format_optional_tokens_f64(stats.median_tokens_per_run),
        format_optional_average(stats.runs_per_qualifying_family),
    )
}

fn affected_stage_run_deltas_prefix(has_run_predicate: bool) -> &'static str {
    if has_run_predicate {
        "Primary stage"
    } else {
        "Affected stage"
    }
}

fn affected_stage_run_deltas_line(
    stage: &str,
    deltas: &boss_protocol::AffectedStageRunDeltas,
    has_run_predicate: bool,
) -> String {
    let prefix = affected_stage_run_deltas_prefix(has_run_predicate);
    format!(
        "{prefix} {stage} per run (treatment - control): estimated cost/run {} (median {}); mean tokens/run {}; median tokens/run {}; runs/qualifying family {}",
        format_optional_signed_usd(deltas.mean_estimated_usd_per_run),
        format_optional_signed_usd(deltas.median_estimated_usd_per_run),
        format_optional_signed_tokens(deltas.mean_tokens_per_run),
        format_optional_signed_tokens(deltas.median_tokens_per_run),
        format_optional_signed_average(deltas.runs_per_qualifying_family),
    )
}

fn post_merge_review_line(
    metrics: &boss_protocol::FamilyOutcomeMetrics,
    primary_stage: Option<&str>,
) -> Option<String> {
    if primary_stage != Some("post_merge_review")
        && metrics.post_merge_reviews == 0
        && metrics.post_merge_followups == 0
    {
        return None;
    }
    let open = metrics
        .post_merge_followups
        .saturating_sub(metrics.post_merge_followups_confirmed + metrics.post_merge_followups_rejected);
    Some(format!(
        "post-merge review quality: {} reviews, {} findings ({}/review); follow-ups {} ({} confirmed [{}/merged PR], {} rejected [{}/merged PR], {} open)",
        metrics.post_merge_reviews,
        metrics.post_merge_findings,
        format_optional_average(metrics.post_merge_findings_per_review),
        metrics.post_merge_followups,
        metrics.post_merge_followups_confirmed,
        format_optional_average(metrics.post_merge_followups_confirmed_per_merged_pr),
        metrics.post_merge_followups_rejected,
        format_optional_average(metrics.post_merge_followups_rejected_per_merged_pr),
        open,
    ))
}

fn post_merge_review_delta_line(
    deltas: &boss_protocol::ExperimentOutcomeDeltas,
    primary_stage: Option<&str>,
) -> Option<String> {
    if primary_stage != Some("post_merge_review")
        && deltas.post_merge_findings_per_review.is_none()
        && deltas.post_merge_followups_confirmed_per_merged_pr.is_none()
        && deltas.post_merge_followups_rejected_per_merged_pr.is_none()
    {
        return None;
    }
    Some(format!(
        "Post-merge review quality (treatment - control): findings/review {}; confirmed follow-ups/merged PR {}; rejected follow-ups/merged PR {}",
        format_optional_signed_average(deltas.post_merge_findings_per_review),
        format_optional_signed_average(deltas.post_merge_followups_confirmed_per_merged_pr),
        format_optional_signed_average(deltas.post_merge_followups_rejected_per_merged_pr),
    ))
}

/// What reached main despite review.
fn escape_line(metrics: &boss_protocol::FamilyOutcomeMetrics) -> Option<String> {
    let escapes = metrics.escapes.as_ref()?;
    Some(format!(
        "escapes: post-merge high/critical in {}/{} reviewed families ({}), {} findings; revert on the same files within 7d {}/{} ({}); CI repair on the same files within 7d {}/{} ({}); {} unmeasured",
        escapes.post_merge_high_families,
        escapes.post_merge_reviewed_families,
        format_optional_share(escapes.post_merge_high_family_rate),
        escapes.post_merge_high_findings,
        escapes.followup_revert_families,
        escapes.followup_observed_families,
        format_optional_share(escapes.followup_revert_rate),
        escapes.followup_ci_repair_families,
        escapes.followup_observed_families,
        format_optional_share(escapes.followup_ci_repair_rate),
        escapes.followup_unmeasured_families,
    ))
}

fn escape_delta_line(deltas: &boss_protocol::EscapeOutcomeDeltas) -> String {
    format!(
        "Escapes (treatment - control): families with a post-merge high/critical finding {}; families followed by a revert {}; by a CI repair {}",
        format_optional_pp_delta(deltas.post_merge_high_family_rate),
        format_optional_pp_delta(deltas.followup_revert_rate),
        format_optional_pp_delta(deltas.followup_ci_repair_rate),
    )
}

fn format_optional_tokens_f64(value: Option<f64>) -> String {
    value
        .map(|tokens| format_tokens(tokens.round() as i64))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Mean tokens per merged family by pipeline stage; they add up to the mean.
fn stage_tokens_line(metrics: &boss_protocol::FamilyOutcomeMetrics) -> Option<String> {
    if metrics.stage_tokens.is_empty() {
        return None;
    }
    let stages: Vec<String> = metrics
        .stage_tokens
        .iter()
        .map(|stage| {
            format!(
                "{} {} (median {})",
                stage.stage,
                format_optional_tokens_f64(stage.mean_tokens_per_merged_family),
                format_optional_tokens_f64(stage.median_tokens_per_merged_family),
            )
        })
        .collect();
    Some(format!("tokens/merged family by stage: {}", stages.join("; ")))
}

/// Mean tokens per merged family by pre-merge review round: the reviewers'
/// spend, then the spend on implementing that round's findings.
fn review_round_tokens_line(metrics: &boss_protocol::FamilyOutcomeMetrics) -> Option<String> {
    if metrics.review_round_tokens.is_empty() {
        return None;
    }
    let rounds: Vec<String> = metrics
        .review_round_tokens
        .iter()
        .map(|row| {
            format!(
                "{} review {}, revision {}",
                row.round.as_str(),
                format_tokens(row.mean_review_tokens_per_merged_family.round() as i64),
                format_tokens(row.mean_revision_tokens_per_merged_family.round() as i64),
            )
        })
        .collect();
    Some(format!("tokens/merged family by review round: {}", rounds.join("; ")))
}

fn primary_stage_delta_line(stage: &str, deltas: &boss_protocol::ExperimentOutcomeDeltas) -> String {
    match deltas.stage_tokens.iter().find(|entry| entry.stage == stage) {
        Some(entry) => format!(
            "Primary stage {stage} (treatment - control): estimated cost/merged family {} (median {}); tokens/merged family {} (median {})",
            format_optional_signed_usd(entry.mean_estimated_usd_per_merged_family),
            format_optional_signed_usd(entry.median_estimated_usd_per_merged_family),
            format_optional_signed_tokens(entry.mean_tokens_per_merged_family),
            format_optional_signed_tokens(entry.median_tokens_per_merged_family),
        ),
        None => format!(
            "Primary stage {stage} (treatment - control): no run in this stage up to the merge in either arm (see `boss cost rows` for stages that run after it)"
        ),
    }
}

fn stage_deltas_line(deltas: &boss_protocol::ExperimentOutcomeDeltas) -> Option<String> {
    if deltas.stage_tokens.is_empty() {
        return None;
    }
    let stages: Vec<String> = deltas
        .stage_tokens
        .iter()
        .map(|stage| {
            format!(
                "{} {} (median {})",
                stage.stage,
                format_optional_signed_tokens(stage.mean_tokens_per_merged_family),
                format_optional_signed_tokens(stage.median_tokens_per_merged_family),
            )
        })
        .collect();
    Some(format!("Delta by stage, tokens/merged family: {}", stages.join("; ")))
}

fn experiment_delta_line(deltas: &boss_protocol::ExperimentOutcomeDeltas) -> String {
    format!(
        "Delta (treatment - control): estimated cost/merged family {} (median {}, trimmed mean {}); merge rate {}; first CI {}; CI-fix loops/family {} (median {}); median time to merge {}; median time to ready {}; revisions/family {}; revisions/merged PR {}; review batches/PR {}; findings/PR {}; findings/review {}; post-merge follow-ups/merged PR {}; tokens/CI-fix run {}; median CI-fix wall {}; next-CI green {}; band-aid {}",
        format_optional_signed_usd(deltas.estimated_usd_per_merged_family),
        format_optional_signed_usd(deltas.median_estimated_usd_per_merged_family),
        format_optional_signed_usd(deltas.trimmed_mean_estimated_usd_per_merged_family),
        format_optional_pp_delta(deltas.merge_rate),
        format_optional_pp_delta(deltas.first_attempt_ci_pass_rate),
        format_optional_signed_average(deltas.ci_fix_loops_per_family),
        format_optional_signed_average(deltas.median_ci_fix_loops_per_family),
        format_optional_signed_duration_secs(deltas.median_time_to_merge_secs),
        format_optional_signed_duration_secs(deltas.median_time_to_ready_secs),
        format_optional_signed_average(deltas.revisions_per_family),
        format_optional_signed_average(deltas.revisions_per_merged_pr),
        format_optional_signed_average(deltas.review_batches_per_pr),
        format_optional_signed_average(deltas.review_findings_per_pr),
        format_optional_signed_average(deltas.review_findings_per_review),
        format_optional_signed_average(deltas.post_merge_followups_per_merged_pr),
        format_optional_signed_tokens(deltas.tokens_per_ci_fix_run),
        format_optional_signed_duration_secs(deltas.median_ci_fix_wall_secs),
        format_optional_pp_delta(deltas.next_ci_green_rate),
        format_optional_pp_delta(deltas.ci_fix_bandaid_rate),
    )
}

fn experiment_token_delta_line(deltas: &boss_protocol::ExperimentOutcomeDeltas) -> String {
    format!(
        "Delta tokens/merged family (treatment - control): {} (median {}, trimmed mean {}); input {}; output {}; cache-creation {}; cache-read {}",
        format_optional_signed_tokens(deltas.tokens_per_merged_family),
        format_optional_signed_tokens(deltas.median_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.trimmed_mean_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.input_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.output_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.cache_creation_tokens_per_merged_family),
        format_optional_signed_tokens(deltas.cache_read_tokens_per_merged_family),
    )
}

fn format_optional_usd(value: Option<f64>) -> String {
    value.map(format_usd_estimate).unwrap_or_else(|| "unknown".to_owned())
}

fn format_optional_signed_usd(value: Option<f64>) -> String {
    match value {
        Some(v) => {
            let sign = if v > 0.0 {
                "+"
            } else if v < 0.0 {
                "-"
            } else {
                ""
            };
            format!("{sign}{}", format_usd_estimate(v.abs()))
        }
        None => "unknown".to_owned(),
    }
}

fn format_optional_duration_secs(value: Option<f64>) -> String {
    match value {
        Some(secs) if secs >= 0.0 => format_unsigned_duration_secs(secs.round() as u64),
        _ => "unknown".to_owned(),
    }
}

pub(super) fn format_optional_signed_duration_secs(value: Option<f64>) -> String {
    match value {
        Some(secs) => {
            let rounded = secs.round() as i64;
            if rounded == 0 {
                "0s".to_owned()
            } else {
                let sign = if rounded > 0 { "+" } else { "-" };
                format!("{sign}{}", format_unsigned_duration_secs(rounded.unsigned_abs()))
            }
        }
        None => "unknown".to_owned(),
    }
}

fn format_optional_pp_delta(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{:+.1}pp", v * 100.0),
        None => "unknown".to_owned(),
    }
}

fn quota_share_line(line: &QuotaShareLine, tz: &DisplayTz, colliding_labels: &BTreeSet<(String, String)>) -> String {
    let mut text = format!(
        "estimated % of {} weekly quota per merged family{}{}: {}",
        line.driver,
        allowance_suffix(
            line.limit_label.as_deref(),
            line.limit_id.as_deref(),
            label_collides(&line.driver, line.limit_label.as_deref(), colliding_labels),
        ),
        model_scope_note(line.covers_all_models, line.model_group.as_deref()),
        quota_share_value(
            line.percent_per_merged_family,
            line.standard_error,
            line.not_calibrated_reason.as_deref()
        )
    );
    text.push_str(&excluded_classes_note(&line.excluded_classes));
    if line.percent_per_merged_family.is_some() {
        text.push_str("  ");
        text.push_str(&estimate_tag(
            line.fitted_at_epoch_s,
            line.r_squared,
            line.active_blocks,
            tz,
        ));
    }
    text
}

fn quota_share_delta_line(line: &QuotaShareDelta, colliding_labels: &BTreeSet<(String, String)>) -> String {
    let mut text = format!(
        "estimated % of {} weekly quota per merged family{}{} (treatment - control): {}",
        line.driver,
        allowance_suffix(
            line.limit_label.as_deref(),
            line.limit_id.as_deref(),
            label_collides(&line.driver, line.limit_label.as_deref(), colliding_labels),
        ),
        model_scope_note(line.covers_all_models, line.model_group.as_deref()),
        quota_share_value(
            line.percent_per_merged_family,
            line.standard_error,
            line.not_calibrated_reason.as_deref()
        )
    );
    text.push_str(&excluded_classes_note(&line.excluded_classes));
    text
}

fn kiro_quota_share_line(share: &KiroQuotaShare) -> String {
    let mut text = format!(
        "% of Kiro credit allowance per merged family: {}",
        match share.percent_per_merged_family {
            Some(percent) => quota_points(percent),
            None => "allowance not set".to_owned(),
        }
    );
    if let Some(source) = share.allowance_source {
        text.push_str(match source {
            KiroAllowanceSource::Setting => "  (from the \"kiro.credit_allowance\" setting)",
            KiroAllowanceSource::ProviderReport => "  (plan total Kiro reported)",
        });
    }
    if share.lower_bound {
        text.push_str("  [lower bound]");
    }
    text
}

fn kiro_quota_share_delta_line(delta: &KiroQuotaShareDelta) -> String {
    format!(
        "% of Kiro credit allowance per merged family (treatment - control): {}",
        match delta.percent_per_merged_family {
            Some(percent) => signed_quota_points(percent),
            None => delta
                .not_comparable_reason
                .clone()
                .unwrap_or_else(|| "allowance not set".to_owned()),
        }
    )
}

fn allowance_suffix(label: Option<&str>, limit_id: Option<&str>, collides: bool) -> String {
    let label = label.filter(|label| !label.is_empty());
    if collides && let Some(limit_id) = limit_id.filter(|limit_id| !limit_id.is_empty()) {
        return format!(" ({limit_id})");
    }
    match label {
        Some(label) => format!(" ({label})"),
        None => String::new(),
    }
}

/// A non-all-models allowance is scoped to one model group, and its weights
/// are an average over the driver's model mix, so it must say so.
fn model_scope_note(covers_all_models: bool, model_group: Option<&str>) -> String {
    if covers_all_models {
        return String::new();
    }
    match model_group.filter(|group| !group.is_empty()) {
        Some(group) => format!(" [model group: {group}; weights average over the driver's model mix]"),
        None => String::new(),
    }
}

fn label_collides(driver: &str, label: Option<&str>, colliding: &BTreeSet<(String, String)>) -> bool {
    label.is_some_and(|label| colliding.contains(&(driver.to_owned(), label.to_owned())))
}

/// Labels shared by distinct allowances of one driver. The provider's label
/// alone is then ambiguous, so the readout falls back to the limit id.
fn colliding_allowance_labels(outcomes: &boss_protocol::ExperimentOutcomes) -> BTreeSet<(String, String)> {
    let mut ids_by_label: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut record = |driver: &str, label: Option<&str>, limit_id: Option<&str>| {
        if let Some(label) = label.filter(|label| !label.is_empty())
            && let Some(limit_id) = limit_id.filter(|limit_id| !limit_id.is_empty())
        {
            ids_by_label
                .entry((driver.to_owned(), label.to_owned()))
                .or_default()
                .insert(limit_id.to_owned());
        }
    };
    for line in outcomes.arms.iter().flat_map(|arm| &arm.quota_share) {
        record(&line.driver, line.limit_label.as_deref(), line.limit_id.as_deref());
    }
    for delta in &outcomes.quota_share_deltas {
        record(&delta.driver, delta.limit_label.as_deref(), delta.limit_id.as_deref());
    }
    ids_by_label
        .into_iter()
        .filter(|(_, limit_ids)| limit_ids.len() > 1)
        .map(|(key, _)| key)
        .collect()
}

fn quota_share_value(percent: Option<f64>, standard_error: Option<f64>, reason: Option<&str>) -> String {
    match percent {
        Some(percent) => {
            let se = standard_error
                .map(|se| format!(" ± {}", quota_points(se)))
                .unwrap_or_default();
            format!("{}{se}", quota_points(percent))
        }
        None => match reason {
            Some(reason) => format!("not calibrated ({reason})"),
            None => "not calibrated".to_owned(),
        },
    }
}

fn excluded_classes_note(classes: &[String]) -> String {
    if classes.is_empty() {
        String::new()
    } else {
        format!("; estimate excludes {}", classes.join(", "))
    }
}

fn estimate_tag(fitted_at: Option<i64>, r_squared: Option<f64>, active_blocks: Option<u32>, tz: &DisplayTz) -> String {
    let mut parts = vec!["ESTIMATE".to_owned()];
    if let Some(fitted_at) = fitted_at {
        parts.push(format!("fitted {}", format_epoch(fitted_at, tz)));
    }
    if let Some(r_squared) = r_squared {
        parts.push(format!("R² {r_squared:.3}"));
    }
    if let Some(active_blocks) = active_blocks {
        parts.push(format!("{active_blocks} active blocks"));
    }
    format!("[{}]", parts.join(", "))
}

/// Three significant digits without scientific notation, matching
/// `boss cost quota-weights`.
fn quota_points(value: f64) -> String {
    super::quota_weights::significant(value)
}

fn signed_quota_points(value: f64) -> String {
    if !value.is_finite() {
        return "unknown".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let body = quota_points(value.abs());
    if value > 0.0 {
        format!("+{body}")
    } else {
        format!("-{body}")
    }
}

fn format_optional_signed_average(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{v:+.2}"),
        None => "unknown".to_owned(),
    }
}

fn format_optional_signed_tokens(value: Option<f64>) -> String {
    match value {
        Some(v) => {
            let rounded = v.round() as i64;
            let sign = if rounded > 0 { "+" } else { "" };
            format!("{sign}{}", format_tokens(rounded))
        }
        None => "unknown".to_owned(),
    }
}
