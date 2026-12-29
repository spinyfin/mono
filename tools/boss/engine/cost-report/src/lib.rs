//! Pure aggregation logic behind `boss cost` — turns a flat list of
//! per-`work_runs`-row cost records into the three report shapes the CLI
//! renders (`TaskCostReport`, `WindowCostReport`, `TopCostReport`).
//!
//! Mirrors the engine's `audit_effort` split: the `work` DB layer projects
//! rows into [`CostRunRecord`], and every report is a pure function of
//! that slice — easy to unit test without a database, and the caller
//! (`app/cost.rs`) stays a thin fetch-then-build shim.
//!
//! See `boss_protocol::CostMeasurement`'s doc comment for the NULL-vs-zero
//! contract every builder here upholds: a run with no recorded token
//! category is *unmeasured*, never folded into a sum as zero. A run with
//! some categories present is measured even when others are unknown.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_protocol::{
    CostBucket, CostCreditTopRow, CostTopRow, CostUnmeasuredCoordinatorRow, DriverQuotaHistory,
    DriverQuotaHistoryInterval, DriverQuotaOutcome, DriverQuotaWindow, ExecutionCostRow, RunCoverage, RunHistoryRow,
    RunProviderCredits, RunToolCalls, RunsListReport, TaskCostReport, ToolClassBreakdown, TopCostReport, UsageCaveat,
    WindowCostReport, reported_effort_value,
};

use boss_usage_report::{
    CaveatInput, CreditUsd, DriverCoverageFold, DriverRun, LaunchEvidence, PricingNotes, RunFold, RunSample, RunTokens,
    UsdOutcome, cause,
    classify::{effective_usage_unavailable, is_credit_billed_run, is_driver_unpriced_cause},
    credit_usd_derivation, effective_run_model,
    fold::CreditFold,
    input_convention, never_launched, normalise_run_tokens, price_run_tokens, priceable_run_model, pricing_gap_label,
    refine_model_cause, run_caveats, tool_class_breakdown,
};

use boss_cost_pricing as cost_pricing;

/// Placeholder model Claude stamps on locally synthesized assistant records;
/// it never priced anything, so it is not an observed model.
pub const SYNTHETIC_MODEL: &str = "<synthetic>";

pub mod duration_outcomes;
pub mod outcomes;

pub mod sol {
    //! PR-family aggregation. Retried and revised work stays in its enrollment arm.
    use super::{RunFold, fold_record};
    use boss_protocol::{SolArmReport, SolComparisonReport};
    use std::collections::BTreeSet;

    pub use boss_engine_storage_values::SolPrRecord;

    pub fn build_sol_report(prs: &[SolPrRecord]) -> SolComparisonReport {
        let arms = ["sol", "astra"]
            .into_iter()
            .map(|arm| {
                let cohort: Vec<_> = prs.iter().filter(|pr| pr.arm == arm).collect();
                let count = cohort.len() as u64;
                let observed = cohort.iter().filter(|pr| pr.first_ci.is_some()).count() as u64;
                let passes = cohort.iter().filter(|pr| pr.first_ci == Some(true)).count() as u64;
                let merged = cohort.iter().filter(|pr| pr.merged).count() as u64;
                let revisions = cohort.iter().filter(|pr| pr.merged).map(|pr| pr.revisions).sum();
                let findings = cohort.iter().map(|pr| pr.findings).sum();
                let mut cost = RunFold::default();
                let mut gaps = BTreeSet::new();
                let (mut measured_tokens, mut measured_prs) = (0u64, 0u64);
                for pr in cohort.iter().filter(|pr| pr.merged) {
                    let mut family = RunFold::default();
                    for run in &pr.runs {
                        fold_record(&mut cost, run, false, boss_cost_pricing::KIRO_USD_PER_CREDIT, &mut gaps);
                        fold_record(
                            &mut family,
                            run,
                            false,
                            boss_cost_pricing::KIRO_USD_PER_CREDIT,
                            &mut gaps,
                        );
                    }
                    let family = family.finish();
                    if !pr.runs.is_empty() && family.runs_unmeasured == 0 && family.runs_excluded_credit_billed == 0 {
                        measured_tokens += family.total_tokens as u64;
                        measured_prs += 1;
                    }
                }
                let measured = cost.finish();
                let tokens_per_pr = ratio(measured_tokens, measured_prs);
                // Family records are loaded without runs; the Sol path already
                // holds each PR's runs, so fold token metrics from those.
                let owned_families: Vec<_> = cohort
                    .iter()
                    .filter_map(|pr| {
                        pr.family.as_ref().map(|family| {
                            let mut family = family.clone();
                            family.runs = pr.runs.clone();
                            family
                        })
                    })
                    .collect();
                let family_records: Vec<_> = owned_families.iter().collect();
                let all_families_recorded = family_records.len() == cohort.len();
                let outcomes = all_families_recorded.then(|| super::outcomes::metrics(&family_records));
                let by_driver = if all_families_recorded {
                    super::outcomes::by_driver(&family_records)
                } else {
                    Vec::new()
                };
                let mut calls = boss_usage_report::CallFold::default();
                for run in cohort.iter().flat_map(|pr| &pr.runs) {
                    let tokens = super::run_tokens(run);
                    calls.add(&boss_usage_report::RunCalls {
                        rounds: run.rounds,
                        known_tokens: tokens.is_measured().then(|| tokens.known_total()),
                        first_call_context: run.first_call_context_tokens,
                        peak_context: run.peak_context_tokens,
                        compactions: run.compactions,
                    });
                }
                SolArmReport::builder()
                    .maybe_outcomes(outcomes)
                    .by_driver(by_driver)
                    .calls(calls.finish())
                    .arm(arm)
                    .ci_observed_prs(observed)
                    .first_attempt_ci_passes(passes)
                    .merged_prs(merged)
                    .maybe_merge_rate(ratio(merged, count))
                    .prs(count)
                    .review_findings(findings)
                    .revisions_before_merge(revisions)
                    .merged_pr_cost(measured)
                    .maybe_first_attempt_ci_pass_rate(ratio(passes, observed))
                    .maybe_findings_per_pr(ratio(findings, count))
                    .maybe_revisions_per_merged_pr(ratio(revisions, merged))
                    .maybe_tokens_per_merged_pr(tokens_per_pr)
                    .merged_prs_tokens_unmeasured(merged - measured_prs)
                    .build()
            })
            .collect();
        SolComparisonReport {
            arms,
            notes: vec![
                "PRs enroll in the arm of their first launched Sol-eligible execution; later revisions and Astra retries remain charged to that arm. Families without a recorded eligible assignment are excluded.".into(),
                "CI is the first terminal observation on the first published head after enrollment. Unknown observations are excluded from the rate, with the denominator shown.".into(),
                "Revision counts include launched revision work items before merge. Findings sum accepted automated review verdicts before merge (or all verdicts for open PRs).".into(),
                "Token cost includes all recorded runs in the merged PR family, including follow-up revisions and escalated retries. Tokens per merged PR average only the merged families whose every run was measured, with the excluded count reported; unmeasured runs are never priced as zero. No unverified dollar prices are assumed.".into(),
            ],
            excluded_not_applicable_reason: Some(
                "No stopped or mixed exclusions; families without a recorded eligible assignment are not enrolled and not counted.".into(),
            ),
        }
    }

    fn ratio(numerator: u64, denominator: u64) -> Option<f64> {
        (denominator != 0).then(|| numerator as f64 / denominator as f64)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use boss_engine_storage_values::CostRunRecord;

        fn run(model: &str, tokens: Option<i64>) -> CostRunRecord {
            CostRunRecord::builder()
                .run_id("run")
                .execution_id("execution")
                .work_item_id("item")
                .work_item_name("work")
                .execution_kind("task_implementation")
                .execution_status("completed")
                .run_status("completed")
                .created_at_epoch_s(1)
                .model(model)
                .maybe_input_tokens(tokens)
                .build()
        }

        #[test]
        fn sol_reuses_recorded_call_and_family_metrics() {
            let mut measured = run("gpt-6.1-sol", Some(100));
            measured.rounds = Some(2);
            measured.compactions = Some(1);
            measured.peak_context_tokens = Some(80);
            let family = boss_engine_storage_values::FamilyOutcomeRecord::builder()
                .family_root("family")
                .first_driver("codex")
                .opened_at_epoch_s(10)
                .merged_at_epoch_s(70)
                .merged(true)
                .ci_fix_loops(2)
                .revisions(3)
                .review_batches(1)
                .findings(0)
                .followups(0)
                .runs(vec![measured.clone()])
                .build();
            let report = build_sol_report(&[SolPrRecord::builder()
                .arm("sol")
                .merged(true)
                .revisions(3)
                .findings(0)
                .family(family)
                .runs(vec![measured])
                .build()]);
            assert!(report.excluded_not_applicable_reason.is_some());
            let sol = &report.arms[0];
            assert_eq!(sol.by_driver.len(), 1);
            assert_eq!(sol.by_driver[0].driver, "codex");
            assert_eq!(sol.by_driver[0].outcomes.families, 1);
            let outcomes = sol.outcomes.as_ref().unwrap();
            assert_eq!(outcomes.revisions_per_family, Some(3.0));
            assert_eq!(outcomes.ci_fix_loops_per_family, Some(2.0));
            assert_eq!(outcomes.median_time_to_merge_secs, Some(60.0));
            assert_eq!(sol.calls.rounds_per_run, Some(2.0));
            assert_eq!(sol.calls.tokens_per_round, Some(50.0));
            assert_eq!(sol.calls.max_peak_context, Some(80));
            assert_eq!(sol.calls.runs_compacted, 1);
            let legacy = build_sol_report(&[SolPrRecord::builder()
                .arm("sol")
                .merged(false)
                .revisions(0)
                .findings(0)
                .runs(vec![])
                .build()]);
            assert!(legacy.arms[0].outcomes.is_none());
            assert!(legacy.arms[0].calls.rounds_per_run.is_none());
        }

        #[test]
        fn sol_driver_split_measures_tokens_from_pr_runs_not_family_runs() {
            let mut measured = run("gpt-6.1-sol", Some(100));
            measured.execution_kind = "revision_implementation".into();
            measured.pipeline_stage = Some("review_finding_revision".into());
            let mut supervisor = run("gpt-6.1-sol", Some(50));
            supervisor.execution_kind = "pr_review".into();
            supervisor.pipeline_stage = Some("review_supervisor".into());
            let family = boss_engine_storage_values::FamilyOutcomeRecord::builder()
                .family_root("family")
                .first_driver("codex")
                .merged(true)
                .revisions(0)
                .ci_fix_loops(0)
                .review_batches(0)
                .findings(0)
                .followups(0)
                .runs(vec![])
                .build();
            let report = build_sol_report(&[SolPrRecord::builder()
                .arm("sol")
                .merged(true)
                .revisions(0)
                .findings(0)
                .family(family)
                .runs(vec![measured, supervisor])
                .build()]);
            let sol = &report.arms[0];
            let driver = &sol.by_driver[0].outcomes;
            assert_eq!(driver.tokens_per_merged_family, Some(150.0));
            assert_eq!(driver.merged_families_tokens_unmeasured, 0);
            let outcomes = sol.outcomes.as_ref().unwrap();
            assert_eq!(outcomes.tokens_per_merged_family, Some(150.0));
            assert_eq!(outcomes.merged_families_tokens_unmeasured, 0);
            for metrics in [outcomes, driver] {
                let stages: Vec<_> = metrics
                    .stage_tokens
                    .iter()
                    .map(|row| (row.stage.as_str(), row.total_tokens))
                    .collect();
                assert_eq!(
                    stages,
                    vec![("review_finding_revision", 100), ("review_supervisor", 50)]
                );
            }
        }

        #[test]
        fn compares_arms_and_keeps_astra_retries_in_sol_cost() {
            let prs = vec![
                SolPrRecord::builder()
                    .arm("sol")
                    .merged(true)
                    .revisions(2)
                    .findings(3)
                    .first_ci(false)
                    .runs(vec![run("gpt-6.1-sol", Some(100)), run("gpt-6-astra", Some(300))])
                    .build(),
                SolPrRecord::builder()
                    .arm("sol")
                    .merged(false)
                    .revisions(1)
                    .findings(1)
                    .runs(vec![run("gpt-6.1-sol", Some(900))])
                    .build(),
                SolPrRecord::builder()
                    .arm("astra")
                    .merged(true)
                    .revisions(0)
                    .findings(0)
                    .first_ci(true)
                    .runs(vec![run("gpt-6-astra", Some(200))])
                    .build(),
            ];
            let report = build_sol_report(&prs);
            let sol = &report.arms[0];
            assert_eq!(sol.prs, 2);
            assert_eq!(sol.merge_rate, Some(0.5));
            assert_eq!(sol.ci_observed_prs, 1);
            assert_eq!(sol.first_attempt_ci_pass_rate, Some(0.0));
            assert_eq!(sol.findings_per_pr, Some(2.0));
            assert_eq!(sol.revisions_per_merged_pr, Some(2.0));
            assert_eq!(sol.tokens_per_merged_pr, Some(400.0));
            assert_eq!(report.arms[1].merge_rate, Some(1.0));
            assert_eq!(report.arms[1].tokens_per_merged_pr, Some(200.0));
            assert_eq!(report.arms[1].first_attempt_ci_pass_rate, Some(1.0));
        }

        #[test]
        fn missing_tokens_and_empty_denominators_remain_unknown() {
            let empty = build_sol_report(&[]);
            assert_eq!(empty.arms[0].merge_rate, None);
            assert_eq!(empty.arms[0].tokens_per_merged_pr, None);
            assert_eq!(empty.arms[0].first_attempt_ci_pass_rate, None);
            let report = build_sol_report(&[SolPrRecord::builder()
                .arm("sol")
                .merged(true)
                .revisions(0)
                .findings(0)
                .runs(vec![run("gpt-6.1-sol", None)])
                .build()]);
            assert_eq!(report.arms[0].tokens_per_merged_pr, None);
            assert_eq!(report.arms[0].merged_prs_tokens_unmeasured, 1);
            assert_eq!(report.arms[0].merged_pr_cost.runs_unmeasured, 1);
        }

        #[test]
        fn one_unmeasured_family_does_not_hide_measured_ones() {
            let family = |tokens| {
                SolPrRecord::builder()
                    .arm("sol")
                    .merged(true)
                    .revisions(0)
                    .findings(0)
                    .runs(vec![run("gpt-6.1-sol", tokens)])
                    .build()
            };
            let report = build_sol_report(&[family(Some(100)), family(Some(300)), family(None)]);
            assert_eq!(report.arms[0].tokens_per_merged_pr, Some(200.0));
            assert_eq!(report.arms[0].merged_prs_tokens_unmeasured, 1);
        }
    }
}

/// [`build_window_cost_report`] echoes this back so a window spanning it
/// can be flagged rather than silently under-reported.
pub use boss_usage_report::TOKEN_CAPTURE_START_EPOCH_S;

/// 2026-06-30T07:40:32Z (PR #1667) — when `tasks.completed_at` went live.
/// Tasks that were already terminal when the column was added were backfilled
/// with `created_at`, so `tokens_per_completed_task` is only meaningful from
/// this instant forward.
pub const COMPLETED_AT_MIGRATION_EPOCH_S: i64 = 1_782_805_232;

pub use boss_engine_storage_values::{CostRunRecord, CostRunRecordBuilder};

const NO_VALUE_LABEL: &str = "(none)";
/// Name shown for a run whose execution has no task (answer agent,
/// automation triage). Such a run is still ranked and counted.
const NO_TASK_NAME: &str = "(no task)";

/// A coordinator hour with a recorded event but no model calls, token
/// classes, or capture gap is not a token-measurement unit.
fn is_event_only_coordinator_record(record: &CostRunRecord) -> bool {
    boss_protocol::is_coordinator_usage_kind(&record.execution_kind)
        && record.rounds.is_none()
        && !run_tokens(record).is_measured()
        && record.usage_unavailable.is_none()
        && (record.compactions.is_some() || record.inbound_turns.is_some())
}

fn wire_credits(record: &CostRunRecord) -> Option<RunProviderCredits> {
    record.provider_credits.as_ref().map(|credits| RunProviderCredits {
        unit: credits.unit.as_str().to_owned(),
        main: credits.main,
        auxiliary: credits.auxiliary,
        delegated: credits.delegated,
        basis: credits.basis.map(|basis| basis.as_str().to_owned()),
    })
}

fn is_credit_billed(record: &CostRunRecord) -> bool {
    is_credit_billed_run(
        record_driver_slug(record),
        run_tokens(record),
        record.provider_credits.is_some(),
    )
}

/// Whether the run ended before an agent launched, so it has no usage to be
/// missing.
pub(crate) fn is_never_launched(record: &CostRunRecord) -> bool {
    never_launched(
        LaunchEvidence::builder()
            .execution_kind(&record.execution_kind)
            .execution_status(&record.execution_status)
            .maybe_execution_model(record.execution_model.as_deref())
            .maybe_run_model(record.model.as_deref())
            .has_usage(run_tokens(record).is_measured() || record.provider_credits.is_some())
            .created_at_epoch_s(record.created_at_epoch_s)
            .capture_start_epoch_s(TOKEN_CAPTURE_START_EPOCH_S)
            .build(),
    )
}

/// Folds one record into `fold`. `gaps` collects the distinct unpriced model
/// strings seen across the whole report (not just this bucket) so the caller
/// can surface them once at the report level. Pricing is attempted only for a
/// measured run (plus credit-billed runs, which report their named unpriced
/// cause without becoming pricing gaps).
fn fold_record(
    fold: &mut RunFold,
    record: &CostRunRecord,
    want_usd: bool,
    kiro_usd_per_credit: f64,
    gaps: &mut BTreeSet<String>,
) {
    if is_event_only_coordinator_record(record) {
        return;
    }
    let tokens = run_tokens(record);
    let credit_billed = is_credit_billed(record);
    let usd = record_usd(record, want_usd, kiro_usd_per_credit);
    note_pricing_gap(record, usd, gaps);
    let credits = wire_credits(record);
    fold.add(&RunSample {
        tokens,
        agent_active_ms: record.agent_active_ms,
        usage_unavailable: effective_usage_unavailable(record.usage_unavailable.as_deref(), credit_billed),
        usd,
        convention: input_convention(record_driver_slug(record)),
        credit_billed,
        provider_credits: credits.as_ref(),
    });
}

fn record_model(record: &CostRunRecord) -> Option<&str> {
    effective_run_model(record.model.as_deref(), record.execution_model.as_deref())
}

fn record_priceable_model(record: &CostRunRecord) -> Option<&str> {
    priceable_run_model(record.model.as_deref(), record.execution_model.as_deref())
}

fn record_usd(record: &CostRunRecord, want_usd: bool, kiro_usd_per_credit: f64) -> UsdOutcome {
    if !want_usd {
        return UsdOutcome::NotRequested;
    }
    if is_credit_billed(record) {
        // Kiro has no per-token price: value its stored credits at the
        // configured per-credit rate as a labelled derived view. A run with no
        // recorded credit amount (or an invalid rate) stays unpriced, never $0.
        let derivation = wire_credits(record)
            .filter(|credits| credits.unit == boss_usage_report::PROVIDER_CREDIT_UNIT_KIRO)
            .and_then(|credits| credit_usd_derivation(&credits, kiro_usd_per_credit));
        return match derivation {
            Some(credit_derived) => UsdOutcome::Estimate {
                usd: credit_derived.usd,
                unsplit_cache_write: false,
                notes: PricingNotes::default(),
                credit_derived: Some(CreditUsd {
                    credits: credit_derived.credits,
                    usd_per_credit: credit_derived.usd_per_credit,
                    usd: credit_derived.usd,
                }),
            },
            None => UsdOutcome::Unpriceable(cause::CREDIT_BILLED_UNPRICED),
        };
    }
    if !run_tokens(record).is_measured() {
        return UsdOutcome::Unpriceable(cause::UNMEASURED);
    }
    let usd = price_run_tokens(
        record_driver_slug(record),
        run_tokens(record),
        record_priceable_model(record),
        record.cache_creation_5m_tokens,
        record.cache_creation_1h_tokens,
        record.peak_context_tokens.or(record.first_call_context_tokens),
        Some(&cost_pricing::RateTableUsdEstimator),
    );
    refine_model_cause(usd, record.model.as_deref(), record.execution_model.as_deref())
}

/// Price one run with a configured Kiro per-credit dollar rate. Unmeasured
/// runs come back [`UsdOutcome::Unpriceable`] with cause `unmeasured`; a run
/// with no single priceable model carries the cause that says why. Callers
/// must never treat either as zero.
pub(crate) fn price_cost_run_with_kiro_rate(record: &CostRunRecord, kiro_usd_per_credit: f64) -> UsdOutcome {
    record_usd(record, true, kiro_usd_per_credit)
}

fn note_pricing_gap(record: &CostRunRecord, usd: UsdOutcome, gaps: &mut BTreeSet<String>) {
    if let UsdOutcome::Unpriceable(why) = usd
        && !is_driver_unpriced_cause(why)
        && why != cause::UNMEASURED
    {
        gaps.insert(pricing_gap_label(why, record_priceable_model(record)));
    }
}

fn usd_row_fields(usd: UsdOutcome) -> (Option<f64>, bool) {
    match usd {
        UsdOutcome::Estimate {
            usd,
            unsplit_cache_write,
            ..
        } => (Some(usd), unsplit_cache_write),
        _ => (None, false),
    }
}

/// The record's token classes on the net convention (Codex's gross `input` has
/// its cache reads removed), so every sum counts each token once.
fn run_tokens(record: &CostRunRecord) -> RunTokens {
    normalise_run_tokens(
        record_driver_slug(record),
        RunTokens {
            input: record.input_tokens,
            output: record.output_tokens,
            cache_creation: record.cache_creation_tokens,
            cache_read: record.cache_read_tokens,
        },
    )
}

fn record_tool_class(record: &CostRunRecord) -> Option<ToolClassBreakdown> {
    let tool_calls = record.tool_calls_json.as_deref().and_then(RunToolCalls::decode_json);
    tool_class_breakdown(run_tokens(record), record.rounds, tool_calls.as_ref())
}

fn record_driver_slug(record: &CostRunRecord) -> Option<&str> {
    record.driver.as_deref().filter(|slug| !slug.is_empty())
}

fn record_caveats(record: &CostRunRecord, usd: UsdOutcome) -> Vec<UsageCaveat> {
    run_caveats(
        CaveatInput::builder()
            .maybe_driver(record_driver_slug(record))
            .execution_kind(record.execution_kind.as_str())
            .maybe_run_model(record.model.as_deref())
            .maybe_execution_model(record.execution_model.as_deref())
            .tokens(run_tokens(record))
            .maybe_usage_unavailable(record.usage_unavailable.as_deref())
            .usd(usd)
            .created_at_epoch_s(record.created_at_epoch_s)
            .capture_start_epoch_s(TOKEN_CAPTURE_START_EPOCH_S)
            .maybe_provider_credit_unit(record.provider_credits.as_ref().map(|credits| credits.unit.as_str()))
            .build(),
    )
}

/// Indices of measured token records that occupy the top `limit` ranking rows,
/// in ranking order, used by [`build_top_cost_report`]. Credit-billed runs are
/// ranked separately in [`top_credit_indices`].
fn top_measured_indices(records: &[CostRunRecord], limit: u32) -> Vec<usize> {
    let mut idxs: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| !is_credit_billed(record) && run_tokens(record).is_measured())
        .map(|(i, _)| i)
        .collect();
    idxs.sort_by(|&a, &b| {
        run_tokens(&records[b])
            .known_total()
            .cmp(&run_tokens(&records[a]).known_total())
            .then_with(|| records[a].run_id.cmp(&records[b].run_id))
    });
    idxs.truncate(limit as usize);
    idxs
}

/// Indices of credit-billed runs ordered by headline (`main`) credits
/// descending, with auxiliary/delegated-only runs after them and deterministic
/// tie-breaking by `run_id`.
fn top_credit_indices(records: &[CostRunRecord], limit: u32) -> Vec<usize> {
    let sort_key = |record: &CostRunRecord| {
        let Some(credits) = record.provider_credits.as_ref() else {
            return (0u8, 0.0_f64, 0.0_f64);
        };
        if let Some(main) = credits.main {
            (
                2u8,
                main,
                credits.auxiliary.unwrap_or(0.0) + credits.delegated.unwrap_or(0.0),
            )
        } else if credits.auxiliary.is_some() || credits.delegated.is_some() {
            (1u8, credits.auxiliary.unwrap_or(0.0), credits.delegated.unwrap_or(0.0))
        } else {
            (0u8, 0.0, 0.0)
        }
    };
    let mut idxs: Vec<usize> = records
        .iter()
        .enumerate()
        .filter(|(_, record)| !is_event_only_coordinator_record(record) && is_credit_billed(record))
        .map(|(i, _)| i)
        .collect();
    idxs.sort_by(|&a, &b| {
        let ka = sort_key(&records[a]);
        let kb = sort_key(&records[b]);
        kb.0.cmp(&ka.0)
            .then_with(|| kb.1.total_cmp(&ka.1))
            .then_with(|| kb.2.total_cmp(&ka.2))
            .then_with(|| records[a].run_id.cmp(&records[b].run_id))
    });
    idxs.truncate(limit as usize);
    idxs
}

fn label_or_none(value: Option<&str>) -> String {
    value.map(str::to_owned).unwrap_or_else(|| NO_VALUE_LABEL.to_owned())
}

/// Report-facing launch effort. A driver with no effort knob is `none`;
/// historical rows with no recorded value are `unknown`, never inferred from
/// the work item's size label.
fn effort_value_label(record: &CostRunRecord) -> String {
    reported_effort_value(record.effort_value.as_deref(), record.effort_source.as_deref())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn effort_source_label(record: &CostRunRecord) -> String {
    record.effort_source.clone().unwrap_or_else(|| "unknown".to_owned())
}

mod quota_history;
pub use quota_history::build_quota_history;
mod quota_series;
pub use quota_series::build_quota_usage_buckets;

fn finish_buckets(map: BTreeMap<String, RunFold>) -> Vec<CostBucket> {
    let mut buckets: Vec<CostBucket> = map
        .into_iter()
        .map(|(label, acc)| CostBucket {
            label,
            measurement: acc.finish(),
        })
        .collect();
    // Highest-spend bucket first — the decision-relevant ordering for a
    // "where did the budget go" report. Ties break alphabetically for
    // deterministic output.
    buckets.sort_by(|a, b| {
        b.measurement
            .total_tokens
            .cmp(&a.measurement.total_tokens)
            .then_with(|| a.label.cmp(&b.label))
    });
    buckets
}

/// Build the `boss cost task <id>` report: overall totals plus a
/// per-execution breakdown, in the order executions were first seen in
/// `records` (oldest first, matching how executions are normally listed).
pub fn build_task_cost_report(
    work_item_id: &str,
    short_id: Option<i64>,
    name: &str,
    records: &[CostRunRecord],
    want_usd: bool,
    generated_at_epoch_s: i64,
) -> TaskCostReport {
    build_task_cost_report_with_kiro_rate(
        work_item_id,
        short_id,
        name,
        records,
        want_usd,
        generated_at_epoch_s,
        cost_pricing::KIRO_USD_PER_CREDIT,
    )
}

/// [`build_task_cost_report`] with a configured Kiro per-credit USD rate.
pub fn build_task_cost_report_with_kiro_rate(
    work_item_id: &str,
    short_id: Option<i64>,
    name: &str,
    records: &[CostRunRecord],
    want_usd: bool,
    generated_at_epoch_s: i64,
    kiro_usd_per_credit: f64,
) -> TaskCostReport {
    struct ExecutionAcc {
        kind: String,
        status: String,
        models: BTreeSet<String>,
        acc: RunFold,
    }

    let mut overall = RunFold::default();
    let mut gaps: BTreeSet<String> = BTreeSet::new();
    let mut exec_order: Vec<String> = Vec::new();
    let mut exec_map: HashMap<String, ExecutionAcc> = HashMap::new();

    for record in records {
        fold_record(&mut overall, record, want_usd, kiro_usd_per_credit, &mut gaps);
        let entry = exec_map.entry(record.execution_id.clone()).or_insert_with(|| {
            exec_order.push(record.execution_id.clone());
            ExecutionAcc {
                kind: record.execution_kind.clone(),
                status: record.execution_status.clone(),
                models: BTreeSet::new(),
                acc: RunFold::default(),
            }
        });
        fold_record(&mut entry.acc, record, want_usd, kiro_usd_per_credit, &mut gaps);
        if let Some(model) = record_model(record) {
            entry.models.insert(model.to_owned());
        }
    }

    let by_execution = exec_order
        .into_iter()
        .map(|execution_id| {
            let entry = exec_map.remove(&execution_id).expect("execution present after fold");
            ExecutionCostRow {
                execution_id,
                kind: entry.kind,
                models: entry.models.into_iter().collect(),
                status: entry.status,
                measurement: entry.acc.finish(),
            }
        })
        .collect();

    let overall = overall.finish();
    let first_run_created_at_epoch_s = records.iter().map(|record| record.created_at_epoch_s).min();
    let last_run_created_at_epoch_s = records.iter().map(|record| record.created_at_epoch_s).max();

    TaskCostReport::builder()
        .work_item_id(work_item_id)
        .maybe_short_id(short_id)
        .by_execution(by_execution)
        .generated_at_epoch_s(generated_at_epoch_s)
        .name(name)
        .overall(overall)
        .pricing_gaps(gaps.into_iter().collect())
        .maybe_first_run_created_at_epoch_s(first_run_created_at_epoch_s)
        .maybe_last_run_created_at_epoch_s(last_run_created_at_epoch_s)
        .build()
}

/// Build the `boss cost window` report: totals over `[since_epoch_s,
/// until_epoch_s)`, broken down by execution kind, model, reasoning mode,
/// and effort level. `records` must already be filtered to the window —
/// this function does not look at timestamps beyond echoing the bounds
/// back and comparing `since_epoch_s` to [`TOKEN_CAPTURE_START_EPOCH_S`].
pub fn build_window_cost_report(
    since_epoch_s: i64,
    until_epoch_s: i64,
    records: &[CostRunRecord],
    want_usd: bool,
    generated_at_epoch_s: i64,
) -> WindowCostReport {
    build_window_cost_report_with_kiro_rate(
        since_epoch_s,
        until_epoch_s,
        records,
        want_usd,
        generated_at_epoch_s,
        cost_pricing::KIRO_USD_PER_CREDIT,
    )
}

/// [`build_window_cost_report`] with a configured Kiro per-credit USD rate.
pub fn build_window_cost_report_with_kiro_rate(
    since_epoch_s: i64,
    until_epoch_s: i64,
    records: &[CostRunRecord],
    want_usd: bool,
    generated_at_epoch_s: i64,
    kiro_usd_per_credit: f64,
) -> WindowCostReport {
    let mut overall = RunFold::default();
    let mut gaps: BTreeSet<String> = BTreeSet::new();
    let mut by_kind: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_pr_outcome: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_driver: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_model: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_reasoning: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_effort_level: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_effort_value: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_effort_source: BTreeMap<String, RunFold> = BTreeMap::new();
    let mut by_tool_class = ToolClassBreakdown::default();
    let mut driver_coverage = DriverCoverageFold::default();

    for record in records {
        if is_event_only_coordinator_record(record) {
            continue;
        }
        driver_coverage.add(
            &DriverRun::builder()
                .maybe_driver(record_driver_slug(record))
                .maybe_model(record_model(record))
                .tokens(run_tokens(record))
                .credit_billed(is_credit_billed(record))
                .never_launched(is_never_launched(record))
                .usd(price_cost_run_with_kiro_rate(record, kiro_usd_per_credit))
                .build(),
        );
        if let Some(breakdown) = record_tool_class(record) {
            by_tool_class.add(&breakdown);
        }
        fold_record(&mut overall, record, want_usd, kiro_usd_per_credit, &mut gaps);
        fold_record(
            by_driver.entry(label_or_none(record.driver.as_deref())).or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
        fold_record(
            by_pr_outcome
                .entry(record.pr_outcome.as_deref().unwrap_or("unknown").to_owned())
                .or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
        fold_record(
            by_kind.entry(record.execution_kind.clone()).or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
        fold_record(
            by_model.entry(label_or_none(record_model(record))).or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
        fold_record(
            by_reasoning
                .entry(label_or_none(record.reasoning.as_deref()))
                .or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
        fold_record(
            by_effort_level
                .entry(label_or_none(record.effort_level.as_deref()))
                .or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
        fold_record(
            by_effort_value.entry(effort_value_label(record)).or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
        fold_record(
            by_effort_source.entry(effort_source_label(record)).or_default(),
            record,
            want_usd,
            kiro_usd_per_credit,
            &mut gaps,
        );
    }

    WindowCostReport::builder()
        .by_pr_outcome(finish_buckets(by_pr_outcome))
        .by_driver(finish_buckets(by_driver))
        .by_effort_level(finish_buckets(by_effort_level))
        .by_effort_source(finish_buckets(by_effort_source))
        .by_effort_value(finish_buckets(by_effort_value))
        .by_kind(finish_buckets(by_kind))
        .by_model(finish_buckets(by_model))
        .by_reasoning(finish_buckets(by_reasoning))
        .by_tool_class(by_tool_class)
        .capture_start_epoch_s(TOKEN_CAPTURE_START_EPOCH_S)
        .driver_coverage(driver_coverage.finish())
        .generated_at_epoch_s(generated_at_epoch_s)
        .overall(overall.finish())
        .pricing_gaps(gaps.into_iter().collect())
        .since_epoch_s(since_epoch_s)
        .spans_capture_boundary(since_epoch_s < TOKEN_CAPTURE_START_EPOCH_S)
        .until_epoch_s(until_epoch_s)
        .build()
}

/// Build the `boss cost top` report: the `limit` highest-`total_tokens`
/// runs in `records`, descending. A record with no recorded token
/// category cannot be ranked and is excluded from `rows` — counted in
/// `excluded_unmeasured_count` instead of being sorted in as a zero.
/// Known tokens on a partially measured run still rank; missing
/// categories make `tokens_partial` true and keep USD absent.
pub fn build_top_cost_report(
    since_epoch_s: i64,
    until_epoch_s: i64,
    limit: u32,
    records: &[CostRunRecord],
    want_usd: bool,
    generated_at_epoch_s: i64,
) -> TopCostReport {
    build_top_cost_report_with_kiro_rate(
        since_epoch_s,
        until_epoch_s,
        limit,
        records,
        want_usd,
        generated_at_epoch_s,
        cost_pricing::KIRO_USD_PER_CREDIT,
    )
}

/// [`build_top_cost_report`] with a configured Kiro per-credit USD rate.
pub fn build_top_cost_report_with_kiro_rate(
    since_epoch_s: i64,
    until_epoch_s: i64,
    limit: u32,
    records: &[CostRunRecord],
    want_usd: bool,
    generated_at_epoch_s: i64,
    kiro_usd_per_credit: f64,
) -> TopCostReport {
    let mut gaps: BTreeSet<String> = BTreeSet::new();
    let mut driver_coverage = DriverCoverageFold::default();
    let mut excluded_unmeasured_count = 0u32;
    let mut excluded_credit_billed_count = 0u32;
    let mut credit_fold = CreditFold::default();
    let mut unmeasured_coordinator: BTreeMap<&str, CostUnmeasuredCoordinatorRow> = BTreeMap::new();
    let mut excluded_by_kind: BTreeMap<&str, u32> = BTreeMap::new();
    let measured_sessions: BTreeSet<&str> = records
        .iter()
        .filter(|record| !is_credit_billed(record) && run_tokens(record).is_measured())
        .map(|record| record.execution_id.as_str())
        .collect();
    let mut measured_count = 0u32;

    for record in records {
        if is_event_only_coordinator_record(record) {
            continue;
        }
        driver_coverage.add(
            &DriverRun::builder()
                .maybe_driver(record_driver_slug(record))
                .maybe_model(record_model(record))
                .tokens(run_tokens(record))
                .credit_billed(is_credit_billed(record))
                .never_launched(is_never_launched(record))
                .usd(price_cost_run_with_kiro_rate(record, kiro_usd_per_credit))
                .build(),
        );
        if is_credit_billed(record) {
            excluded_credit_billed_count += 1;
            if let Some(credits) = wire_credits(record) {
                credit_fold.add(&credits);
            }
            continue;
        }
        if run_tokens(record).is_measured() {
            measured_count += 1;
            note_pricing_gap(record, record_usd(record, want_usd, kiro_usd_per_credit), &mut gaps);
            continue;
        }
        excluded_unmeasured_count += 1;
        if boss_protocol::is_coordinator_usage_kind(&record.execution_kind)
            && !measured_sessions.contains(record.execution_id.as_str())
        {
            // An unreadable coordinator is unknown, not absent: list its
            // session (unranked) with the reason capture gave.
            unmeasured_coordinator
                .entry(record.execution_id.as_str())
                .or_insert_with(|| {
                    CostUnmeasuredCoordinatorRow::builder()
                        .execution_id(record.execution_id.clone())
                        .label(boss_protocol::coordinator_session_label_for(
                            &record.execution_kind,
                            &record.execution_id,
                        ))
                        .status(record.run_status.clone())
                        .maybe_reason(record.usage_unavailable.clone())
                        .build()
                });
        }
        *excluded_by_kind.entry(record.execution_kind.as_str()).or_default() += 1;
    }

    let ranking = top_measured_indices(records, limit);
    let truncated = measured_count > limit;
    let credit_ranking = top_credit_indices(records, limit);
    let credit_rows_truncated = excluded_credit_billed_count > limit;
    let credit_rows: Vec<CostCreditTopRow> = credit_ranking
        .into_iter()
        .map(|index| {
            let record = &records[index];
            let usd = record_usd(record, want_usd, kiro_usd_per_credit);
            let unpriceable_cause = match usd {
                UsdOutcome::Unpriceable(cause) => Some(cause.to_owned()),
                _ => None,
            };
            let credit_derived_usd = match usd {
                UsdOutcome::Estimate { credit_derived, .. } => credit_derived.map(|derived| {
                    derived.to_derivation(
                        record
                            .provider_credits
                            .as_ref()
                            .map(|credits| credits.unit.as_str())
                            .unwrap_or_default(),
                    )
                }),
                _ => None,
            };
            CostCreditTopRow::builder()
                .execution_id(record.execution_id.clone())
                .run_id(record.run_id.clone())
                .work_item_id(record.work_item_id.clone())
                .maybe_short_id(record.work_item_short_id)
                .kind(record.execution_kind.clone())
                .name(record.work_item_name.as_deref().unwrap_or(NO_TASK_NAME))
                .status(record.run_status.clone())
                .maybe_driver(record.driver.clone())
                .maybe_model(record.model.clone())
                .maybe_effort_level(record.effort_level.clone())
                .maybe_effort_value(reported_effort_value(
                    record.effort_value.as_deref(),
                    record.effort_source.as_deref(),
                ))
                .maybe_effort_source(record.effort_source.clone())
                .maybe_started_at_epoch_s(record.started_at_epoch_s)
                .maybe_provider_credits(wire_credits(record))
                .maybe_unpriceable_cause(unpriceable_cause)
                .maybe_credit_derived_usd(credit_derived_usd)
                .caveats(record_caveats(record, usd))
                .build()
        })
        .collect();
    let mut rows: Vec<CostTopRow> = Vec::with_capacity(ranking.len());
    for &index in &ranking {
        let record = &records[index];
        let tokens = run_tokens(record);
        let total_tokens = tokens.known_total();

        let usd = record_usd(record, want_usd, kiro_usd_per_credit);
        let (estimated_usd, unsplit_cache_write) = usd_row_fields(usd);

        rows.push(
            CostTopRow::builder()
                .execution_id(record.execution_id.clone())
                .run_id(record.run_id.clone())
                .work_item_id(record.work_item_id.clone())
                .maybe_short_id(record.work_item_short_id)
                .maybe_cache_creation_tokens(record.cache_creation_tokens)
                .maybe_cache_read_tokens(tokens.cache_read)
                .maybe_input_tokens(tokens.input)
                .kind(record.execution_kind.clone())
                .name(record.work_item_name.as_deref().unwrap_or(NO_TASK_NAME))
                .maybe_output_tokens(record.output_tokens)
                .status(record.run_status.clone())
                .total_tokens(total_tokens)
                .tokens_partial(
                    [tokens.input, tokens.output, tokens.cache_creation, tokens.cache_read]
                        .iter()
                        .any(Option::is_none),
                )
                .maybe_effort_level(record.effort_level.clone())
                .maybe_effort_value(reported_effort_value(
                    record.effort_value.as_deref(),
                    record.effort_source.as_deref(),
                ))
                .maybe_effort_source(record.effort_source.clone())
                .maybe_driver(record.driver.clone())
                .caveats(record_caveats(record, usd))
                .input_convention(input_convention(record_driver_slug(record)))
                .maybe_estimated_usd(estimated_usd)
                .unsplit_cache_write(unsplit_cache_write)
                .maybe_model(record_model(record).map(str::to_owned))
                .maybe_reasoning(record.reasoning.clone())
                .maybe_started_at_epoch_s(record.started_at_epoch_s)
                .build(),
        );
    }

    TopCostReport::builder()
        .rows(rows)
        .excluded_unmeasured_count(excluded_unmeasured_count)
        .excluded_credit_billed_count(excluded_credit_billed_count)
        .credit_rows(credit_rows)
        .credit_rows_truncated(credit_rows_truncated)
        .credit_totals(credit_fold.finish())
        .unmeasured_coordinator(unmeasured_coordinator.into_values().collect())
        .excluded_unmeasured_by_kind(
            excluded_by_kind
                .into_iter()
                .map(|(kind, count)| boss_protocol::UnmeasuredKindCount {
                    kind: kind.to_owned(),
                    count,
                })
                .collect(),
        )
        .generated_at_epoch_s(generated_at_epoch_s)
        .limit(limit)
        .pricing_gaps(gaps.into_iter().collect())
        .driver_coverage(driver_coverage.finish())
        .since_epoch_s(since_epoch_s)
        .truncated(truncated)
        .until_epoch_s(until_epoch_s)
        .build()
}

/// Echoed filters and window for [`build_runs_list_report`].
#[derive(Debug, Clone, Default, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct RunsListQuery {
    pub driver_filter: Option<String>,
    pub kind_filter: Option<String>,
    pub limit: Option<u32>,
    pub since_epoch_s: Option<i64>,
    pub status_filter: Option<String>,
    pub until_epoch_s: Option<i64>,
    pub work_item_filter: Option<String>,
}

/// Build the `boss runs list` report from pre-filtered `records` (preserving
/// their query order). Every run is included regardless of token state:
/// unmeasured runs have `tokens_measured = false` and `None` token fields,
/// while recorded zero-token runs have `tokens_measured = true` and
/// `total_tokens = Some(0)`.
pub fn build_runs_list_report(
    records: &[CostRunRecord],
    query: &RunsListQuery,
    truncated: bool,
    generated_at_epoch_s: i64,
) -> RunsListReport {
    let rows = records
        .iter()
        .map(|record| {
            let tokens = run_tokens(record);
            let coverage = tokens.coverage();
            let measured = coverage != RunCoverage::Unmeasured;
            let partial = coverage == RunCoverage::Partial;
            RunHistoryRow::builder()
                .execution_id(record.execution_id.clone())
                .run_id(record.run_id.clone())
                .work_item_id(record.work_item_id.clone())
                .maybe_short_id(record.work_item_short_id)
                .created_at_epoch_s(record.created_at_epoch_s)
                .execution_status(record.execution_status.clone())
                .kind(record.execution_kind.clone())
                .name(
                    record
                        .work_item_name
                        .clone()
                        .unwrap_or_else(|| record.work_item_id.clone()),
                )
                .status(record.run_status.clone())
                .tokens_measured(measured)
                .tokens_partial(partial)
                .maybe_cache_creation_tokens(record.cache_creation_tokens)
                .maybe_cache_read_tokens(tokens.cache_read)
                .maybe_driver(record.driver.clone())
                .maybe_effort_level(record.effort_level.clone())
                .maybe_finished_at_epoch_s(record.finished_at_epoch_s)
                .maybe_input_tokens(tokens.input)
                .input_convention(input_convention(record_driver_slug(record)))
                .maybe_model(record.model.clone())
                .maybe_output_tokens(record.output_tokens)
                .maybe_reasoning(record.reasoning.clone())
                .maybe_started_at_epoch_s(record.started_at_epoch_s)
                .maybe_total_tokens(measured.then(|| tokens.known_total()))
                .maybe_usage_unavailable(record.usage_unavailable.clone())
                .build()
        })
        .collect();

    RunsListReport::builder()
        .rows(rows)
        .generated_at_epoch_s(generated_at_epoch_s)
        .truncated(truncated)
        .maybe_driver_filter(query.driver_filter.clone())
        .maybe_kind_filter(query.kind_filter.clone())
        .maybe_limit(query.limit)
        .maybe_since_epoch_s(query.since_epoch_s)
        .maybe_status_filter(query.status_filter.clone())
        .maybe_until_epoch_s(query.until_epoch_s)
        .maybe_work_item_filter(query.work_item_filter.clone())
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_GROK, InputConvention};

    fn record(run_id: &str, execution_id: &str) -> CostRunRecord {
        CostRunRecord::builder()
            .run_id(run_id)
            .execution_id(execution_id)
            .work_item_id("task_1")
            .work_item_name("Fix cursor flicker")
            .execution_kind("chore_implementation")
            .execution_status("completed")
            .run_status("completed")
            .created_at_epoch_s(1_800_000_000)
            .build()
    }

    fn measured(mut r: CostRunRecord, input: i64, output: i64, cache_creation: i64, cache_read: i64) -> CostRunRecord {
        r.input_tokens = Some(input);
        r.output_tokens = Some(output);
        r.cache_creation_tokens = Some(cache_creation);
        r.cache_read_tokens = Some(cache_read);
        r
    }

    #[test]
    fn window_tool_class_tokens_add_up_to_the_window_total() {
        use boss_protocol::{RoundTokens, ToolCallClass, ToolClassTokens};

        let polled = RoundTokens {
            rounds: 2,
            input: 40,
            output: 10,
            cache_creation: 0,
            cache_read: 900,
        };
        // Codex stores gross input, so 1,000 input holds the 900 cached reads.
        let mut codex = measured(record("run_1", "exec_1"), 1_000, 50, 0, 900);
        codex.driver = Some("codex".into());
        codex.tool_calls_json = Some(
            RunToolCalls {
                round_tokens: Some(ToolClassTokens {
                    by_class: BTreeMap::from([(ToolCallClass::CiWatch, polled)]),
                    ..Default::default()
                }),
                ..Default::default()
            }
            .encode_json(),
        );
        let mut grok = measured(record("run_2", "exec_2"), 7, 3, 0, 0);
        grok.driver = Some(DRIVER_SLUG_GROK.into());
        let records = [codex, grok, record("run_3", "exec_3")];

        let report = build_window_cost_report(0, i64::MAX, &records, false, 0);
        let breakdown = &report.by_tool_class;
        assert_eq!(breakdown.by_class, BTreeMap::from([(ToolCallClass::CiWatch, polled)]));
        assert_eq!(breakdown.unattributed.total(), 100 + 10);
        assert_eq!((breakdown.runs_attributed, breakdown.runs_unattributed), (1, 1));
        assert_eq!(breakdown.total_tokens(), report.overall.total_tokens);
    }

    #[test]
    fn unmeasured_runs_are_excluded_from_sums_not_zeroed() {
        let records = vec![
            measured(record("run_1", "exec_1"), 100, 50, 0, 0),
            record("run_2", "exec_1"), // NULL tokens — unmeasured
        ];
        let report = build_task_cost_report("task_1", Some(42), "Fix cursor flicker", &records, false, 1_800_000_100);
        assert_eq!(report.overall.runs_total, 2);
        assert_eq!(report.overall.runs_measured, 1);
        assert_eq!(report.overall.runs_unmeasured, 1);
        assert_eq!(report.overall.runs_zero, 0);
        // Sum comes only from the measured run — the unmeasured run's
        // absence must not silently read as an extra zero.
        assert_eq!(report.overall.total_tokens, 150);
        assert_eq!(report.overall.input_tokens, Some(100));
        assert_eq!(report.overall.output_tokens, Some(50));
        assert_eq!(report.overall.cache_creation_tokens, Some(0));
        assert_eq!(report.overall.cache_read_tokens, Some(0));
        assert!(!report.overall.tokens_partial);
    }

    #[test]
    fn complete_run_plus_unmeasured_run_keeps_known_categories() {
        let records = vec![
            measured(record("run_1", "exec_1"), 100, 50, 10, 5),
            record("run_2", "exec_1"),
        ];
        let report = build_task_cost_report("task_1", None, "t", &records, false, 0);
        assert_eq!(report.overall.runs_measured, 1);
        assert_eq!(report.overall.runs_unmeasured, 1);
        assert_eq!(report.overall.input_tokens, Some(100));
        assert_eq!(report.overall.output_tokens, Some(50));
        assert_eq!(report.overall.cache_creation_tokens, Some(10));
        assert_eq!(report.overall.cache_read_tokens, Some(5));
        assert!(!report.overall.tokens_partial);
        assert_eq!(report.overall.total_tokens, 165);
    }

    #[test]
    fn all_unmeasured_bucket_reports_unknown_categories_not_zero() {
        let records = vec![record("run_1", "exec_1")];
        let report = build_task_cost_report("task_1", None, "t", &records, false, 0);
        assert_eq!(report.overall.runs_measured, 0);
        assert_eq!(report.overall.runs_unmeasured, 1);
        assert_eq!(report.overall.input_tokens, None);
        assert_eq!(report.overall.output_tokens, None);
        assert_eq!(report.overall.cache_creation_tokens, None);
        assert_eq!(report.overall.cache_read_tokens, None);
        assert!(!report.overall.tokens_partial);
        assert_eq!(report.overall.total_tokens, 0);
    }

    fn output_and_cache_read_only(mut r: CostRunRecord, output: i64, cache_read: i64) -> CostRunRecord {
        r.output_tokens = Some(output);
        r.cache_read_tokens = Some(cache_read);
        r
    }

    #[test]
    fn partial_native_run_accumulates_known_categories_independently() {
        let records = vec![output_and_cache_read_only(record("run_1", "exec_1"), 50, 20)];
        let report = build_task_cost_report("task_1", None, "t", &records, false, 0);
        assert_eq!(report.overall.runs_measured, 1);
        assert_eq!(report.overall.runs_unmeasured, 0);
        assert_eq!(report.overall.input_tokens, None);
        assert_eq!(report.overall.output_tokens, Some(50));
        assert_eq!(report.overall.cache_creation_tokens, None);
        assert_eq!(report.overall.cache_read_tokens, Some(20));
        assert!(report.overall.tokens_partial);
        assert_eq!(report.overall.total_tokens, 70);
        let usd = build_task_cost_report("task_1", None, "t", &records, true, 0);
        assert!(usd.overall.estimated_usd.is_none());
        assert!(usd.overall.estimated_usd_partial);
    }

    #[test]
    fn partial_native_run_mixed_with_complete_run_keeps_known_as_partial_sums() {
        let records = vec![
            measured(record("run_full", "exec_1"), 100, 40, 10, 5),
            output_and_cache_read_only(record("run_partial", "exec_1"), 50, 20),
        ];
        let report = build_task_cost_report("task_1", None, "t", &records, false, 0);
        assert_eq!(report.overall.runs_measured, 2);
        assert_eq!(report.overall.runs_unmeasured, 0);
        assert_eq!(report.overall.input_tokens, None);
        assert_eq!(report.overall.output_tokens, Some(90));
        assert_eq!(report.overall.cache_creation_tokens, None);
        assert_eq!(report.overall.cache_read_tokens, Some(25));
        assert!(report.overall.tokens_partial);
        assert_eq!(report.overall.total_tokens, 225);
    }

    #[test]
    fn top_report_ranks_partial_runs_by_known_tokens() {
        let records = vec![
            output_and_cache_read_only(record("run_partial", "exec_1"), 50, 20),
            measured(record("run_full", "exec_1"), 10, 0, 0, 0),
            record("run_unmeasured", "exec_1"),
        ];
        let report = build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.rows[0].run_id, "run_partial");
        assert_eq!(report.rows[0].total_tokens, 70);
        assert!(report.rows[0].tokens_partial);
        assert_eq!(report.rows[0].input_tokens, None);
        assert_eq!(report.rows[0].output_tokens, Some(50));
        assert_eq!(report.rows[1].run_id, "run_full");
        assert!(!report.rows[1].tokens_partial);
        assert_eq!(report.excluded_unmeasured_count, 1);
    }

    #[test]
    fn a_recorded_zero_is_distinct_from_unmeasured() {
        let records = vec![measured(record("run_1", "exec_1"), 0, 0, 0, 0)];
        let report = build_task_cost_report("task_1", None, "t", &records, false, 0);
        assert_eq!(report.overall.runs_measured, 1);
        assert_eq!(report.overall.runs_unmeasured, 0);
        assert_eq!(report.overall.runs_zero, 1);
        assert_eq!(report.overall.total_tokens, 0);
    }

    #[test]
    fn task_report_groups_runs_by_execution_in_first_seen_order() {
        let records = vec![
            measured(record("run_1", "exec_a"), 10, 0, 0, 0),
            measured(record("run_2", "exec_b"), 20, 0, 0, 0),
            measured(record("run_3", "exec_a"), 5, 0, 0, 0),
        ];
        let report = build_task_cost_report("task_1", None, "t", &records, false, 0);
        assert_eq!(report.by_execution.len(), 2);
        assert_eq!(report.by_execution[0].execution_id, "exec_a");
        assert_eq!(report.by_execution[0].measurement.total_tokens, 15);
        assert_eq!(report.by_execution[1].execution_id, "exec_b");
        assert_eq!(report.by_execution[1].measurement.total_tokens, 20);
    }

    #[test]
    fn window_report_flags_spanning_the_capture_boundary() {
        let records: Vec<CostRunRecord> = vec![];
        let before = build_window_cost_report(
            TOKEN_CAPTURE_START_EPOCH_S - 1,
            TOKEN_CAPTURE_START_EPOCH_S + 100,
            &records,
            false,
            0,
        );
        assert!(before.spans_capture_boundary);
        let after = build_window_cost_report(
            TOKEN_CAPTURE_START_EPOCH_S + 1,
            TOKEN_CAPTURE_START_EPOCH_S + 100,
            &records,
            false,
            0,
        );
        assert!(!after.spans_capture_boundary);
    }

    #[test]
    fn window_report_buckets_synthetic_model_on_its_own_without_dropping_it() {
        let mut r = measured(record("run_1", "exec_1"), 10, 5, 0, 0);
        r.model = Some("<synthetic>".to_owned());
        let report = build_window_cost_report(0, i64::MAX, &[r], false, 0);
        assert_eq!(report.by_model.len(), 1);
        assert_eq!(report.by_model[0].label, "<synthetic>");
        assert_eq!(report.by_model[0].measurement.total_tokens, 15);
    }

    #[test]
    fn window_report_buckets_spend_by_pr_outcome() {
        let run = |id: &str, outcome: Option<&str>, tokens| {
            let mut r = measured(record(id, id), tokens, 0, 0, 0);
            r.pr_outcome = outcome.map(str::to_owned);
            r
        };
        let records = [
            run("a", Some("merged"), 100),
            run("b", Some("closed_unmerged"), 30),
            run("c", Some("merged"), 5),
            run("d", None, 1),
        ];
        let report = build_window_cost_report(0, i64::MAX, &records, false, 0);
        let buckets: Vec<_> = report
            .by_pr_outcome
            .iter()
            .map(|b| (b.label.as_str(), b.measurement.total_tokens))
            .collect();
        assert_eq!(buckets, [("merged", 105), ("closed_unmerged", 30), ("unknown", 1)]);
    }

    #[test]
    fn window_report_buckets_sort_by_total_tokens_descending() {
        let mut small = measured(record("run_1", "exec_1"), 10, 0, 0, 0);
        small.model = Some("haiku".to_owned());
        let mut big = measured(record("run_2", "exec_2"), 1000, 0, 0, 0);
        big.model = Some("opus".to_owned());
        let report = build_window_cost_report(0, i64::MAX, &[small, big], false, 0);
        assert_eq!(report.by_model[0].label, "opus");
        assert_eq!(report.by_model[1].label, "haiku");
    }

    #[test]
    fn top_report_excludes_unmeasured_runs_from_ranking() {
        let records = vec![
            measured(record("run_1", "exec_1"), 10, 0, 0, 0),
            record("run_2", "exec_1"),
        ];
        let report = build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.excluded_unmeasured_count, 1);
    }

    #[test]
    fn window_and_top_expose_driver_effort_and_distinguish_none_from_unknown() {
        let mut high = measured(record("run_high", "exec_high"), 10, 0, 0, 0);
        high.effort_value = Some("high".to_owned());
        high.effort_source = Some("effort_level".to_owned());
        let mut no_knob = measured(record("run_none", "exec_none"), 20, 0, 0, 0);
        no_knob.effort_source = Some("no_effort_knob".to_owned());
        let unknown = measured(record("run_unknown", "exec_unknown"), 30, 0, 0, 0);

        let window = build_window_cost_report(0, i64::MAX, &[high.clone(), no_knob.clone(), unknown.clone()], false, 0);
        let buckets = |buckets: &[CostBucket]| {
            buckets
                .iter()
                .map(|bucket| (bucket.label.clone(), bucket.measurement.runs_total))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(
            buckets(&window.by_effort_value),
            BTreeMap::from([
                ("high".to_owned(), 1),
                ("none".to_owned(), 1),
                ("unknown".to_owned(), 1),
            ])
        );
        assert_eq!(
            buckets(&window.by_effort_source),
            BTreeMap::from([
                ("effort_level".to_owned(), 1),
                ("no_effort_knob".to_owned(), 1),
                ("unknown".to_owned(), 1),
            ])
        );

        let top = build_top_cost_report(0, i64::MAX, 10, &[high, no_knob, unknown], false, 0);
        let row = |run_id: &str| top.rows.iter().find(|row| row.run_id == run_id).unwrap();
        assert_eq!(row("run_high").effort_value.as_deref(), Some("high"));
        assert_eq!(row("run_high").effort_source.as_deref(), Some("effort_level"));
        assert_eq!(row("run_none").effort_value.as_deref(), Some("none"));
        assert_eq!(row("run_none").effort_source.as_deref(), Some("no_effort_knob"));
        assert_eq!(row("run_unknown").effort_value, None);
        let json = serde_json::to_value(row("run_none")).unwrap();
        assert_eq!(json["effort_value"], "none");
        assert_eq!(json["effort_source"], "no_effort_knob");
        let json = serde_json::to_value(row("run_unknown")).unwrap();
        assert!(json.get("effort_value").is_some_and(serde_json::Value::is_null));
        assert!(json.get("effort_source").is_some_and(serde_json::Value::is_null));
    }

    #[test]
    fn top_report_ranks_descending_and_truncates_with_flag() {
        let records = vec![
            measured(record("run_1", "exec_1"), 10, 0, 0, 0),
            measured(record("run_2", "exec_1"), 1000, 0, 0, 0),
            measured(record("run_3", "exec_1"), 500, 0, 0, 0),
        ];
        let report = build_top_cost_report(0, i64::MAX, 2, &records, false, 0);
        assert_eq!(report.rows.len(), 2);
        assert_eq!(report.rows[0].run_id, "run_2");
        assert_eq!(report.rows[1].run_id, "run_3");
        assert!(report.truncated);
    }

    fn with_claude_driver(mut r: CostRunRecord) -> CostRunRecord {
        r.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        r
    }

    #[test]
    fn usd_estimate_is_partial_when_a_model_is_unpriced() {
        let mut priced = with_claude_driver(measured(record("run_1", "exec_1"), 1_000_000, 0, 0, 0));
        priced.model = Some("claude-sonnet-5-5".to_owned());
        let mut unpriced = with_claude_driver(measured(record("run_2", "exec_1"), 1_000_000, 0, 0, 0));
        unpriced.model = Some("gpt-5-codex".to_owned());
        let report = build_task_cost_report("task_1", None, "t", &[priced, unpriced], true, 0);
        assert!(report.overall.estimated_usd_partial);
        assert!(report.overall.estimated_usd.is_some());
        // Only the priced run's cost is counted — the unpriced run's
        // tokens are excluded from the dollar figure, not assumed free.
        assert!((report.overall.estimated_usd.unwrap() - 2.0).abs() < 1e-9);
        assert_eq!(report.pricing_gaps, vec!["gpt-5-codex".to_owned()]);
    }

    #[test]
    fn usd_estimate_prices_5m_and_1h_cache_writes_separately_when_split_is_present() {
        let mut split = with_claude_driver(measured(record("run_1", "exec_1"), 0, 0, 1_000_000, 0));
        split.model = Some("claude-fable-5-2".to_owned());
        split.cache_creation_5m_tokens = Some(400_000);
        split.cache_creation_1h_tokens = Some(600_000);
        let report = build_task_cost_report("task_1", None, "t", &[split], true, 0);
        // 0.4M * $10 + 0.6M * $16 = $4.00 + $9.60 = $13.60
        assert!((report.overall.estimated_usd.unwrap() - 13.60).abs() < 1e-9);
        assert_eq!(report.overall.unsplit_cache_write_runs, 0);
    }

    #[test]
    fn usd_reports_propagate_unsplit_cache_write_indicator_for_task_window_and_top() {
        let mut split = with_claude_driver(measured(record("run_split", "exec_split"), 0, 0, 1_000_000, 0));
        split.model = Some("claude-fable-5-2".to_owned());
        split.cache_creation_5m_tokens = Some(400_000);
        split.cache_creation_1h_tokens = Some(600_000);

        let mut unsplit = with_claude_driver(measured(record("run_unsplit", "exec_unsplit"), 0, 0, 1_000_000, 0));
        unsplit.model = Some("claude-fable-5-2".to_owned());

        let mut zero_write = with_claude_driver(measured(record("run_zero", "exec_zero"), 1_000_000, 0, 0, 0));
        zero_write.model = Some("claude-fable-5-2".to_owned());

        let mut haiku_1h = with_claude_driver(measured(record("run_haiku", "exec_haiku"), 0, 0, 1_000_000, 0));
        haiku_1h.model = Some("claude-haiku-5-5-20261001".to_owned());
        haiku_1h.cache_creation_5m_tokens = Some(400_000);
        haiku_1h.cache_creation_1h_tokens = Some(600_000);

        let all = vec![split.clone(), unsplit.clone(), zero_write.clone(), haiku_1h.clone()];

        let task = build_task_cost_report("task_1", None, "t", &all, true, 0);
        assert_eq!(task.overall.unsplit_cache_write_runs, 1);
        assert!(task.pricing_gaps.is_empty());
        assert_eq!(task.by_execution[0].measurement.unsplit_cache_write_runs, 0);
        assert_eq!(task.by_execution[1].measurement.unsplit_cache_write_runs, 1);
        assert_eq!(task.by_execution[2].measurement.unsplit_cache_write_runs, 0);
        assert_eq!(task.by_execution[3].measurement.unsplit_cache_write_runs, 0);

        let window = build_window_cost_report(0, i64::MAX, &all, true, 0);
        assert_eq!(window.overall.unsplit_cache_write_runs, 1);
        let fable_bucket = window.by_model.iter().find(|b| b.label == "claude-fable-5-2").unwrap();
        assert_eq!(fable_bucket.measurement.unsplit_cache_write_runs, 1);
        let haiku_bucket = window
            .by_model
            .iter()
            .find(|b| b.label == "claude-haiku-5-5-20261001")
            .unwrap();
        assert_eq!(haiku_bucket.measurement.unsplit_cache_write_runs, 0);

        let top = build_top_cost_report(0, i64::MAX, 10, &all, true, 0);
        assert!(top.pricing_gaps.is_empty());
        let by_id = |id: &str| top.rows.iter().find(|r| r.run_id == id).unwrap();
        assert!(!by_id("run_split").unsplit_cache_write);
        assert!(by_id("run_unsplit").unsplit_cache_write);
        assert!(!by_id("run_zero").unsplit_cache_write);
        assert!(!by_id("run_haiku").unsplit_cache_write);
        assert!((by_id("run_haiku").estimated_usd.unwrap() - 0.17).abs() < 1e-9);

        // When USD is not requested, no unsplit indicator is set.
        let top_no_usd = build_top_cost_report(0, i64::MAX, 10, &all, false, 0);
        assert!(top_no_usd.rows.iter().all(|r| !r.unsplit_cache_write));
        let task_no_usd = build_task_cost_report("task_1", None, "t", &all, false, 0);
        assert_eq!(task_no_usd.overall.unsplit_cache_write_runs, 0);
    }

    #[test]
    fn usd_estimate_absent_when_not_requested() {
        let records = vec![measured(record("run_1", "exec_1"), 10, 0, 0, 0)];
        let report = build_task_cost_report("task_1", None, "t", &records, false, 0);
        assert!(report.overall.estimated_usd.is_none());
        assert!(!report.overall.estimated_usd_partial);
        assert!(report.pricing_gaps.is_empty());
    }

    #[test]
    fn usd_estimate_is_absent_when_no_runs_have_a_price() {
        let mut unpriced = measured(record("run_1", "exec_1"), 1_000_000, 0, 0, 0);
        unpriced.model = Some("gpt-5-codex".to_owned());
        let report = build_task_cost_report("task_1", None, "t", &[unpriced], true, 0);
        assert!(report.overall.estimated_usd.is_none());
        assert!(report.overall.estimated_usd_partial);
        assert_eq!(report.pricing_gaps, vec!["gpt-5-codex".to_owned()]);
    }

    #[test]
    fn grok_and_agy_drivers_have_labelled_api_equivalent_estimates() {
        for (driver, model) in [
            (DRIVER_SLUG_GROK, "claude-sonnet-5-5"),
            (DRIVER_SLUG_AGY, "gemini-helium-high"),
            (DRIVER_SLUG_AGY, "gemini-4-hydrogen-low"),
            (DRIVER_SLUG_AGY, "gemini-4-neon-xhigh"),
            (DRIVER_SLUG_AGY, "gemini-4-carbon-high"),
            (DRIVER_SLUG_AGY_3P, "claude-sonnet-5-5-medium"),
            (DRIVER_SLUG_AGY_3P, "claude-opus-5-5-high"),
        ] {
            let mut r = measured(record("run_1", "exec_1"), 1_000_000, 0, 0, 0);
            r.cache_creation_tokens = None;
            r.driver = Some(driver.to_owned());
            r.model = Some(model.to_owned());
            let report = build_task_cost_report("task_1", None, "t", &[r], true, 0);
            assert!(report.overall.estimated_usd.is_some());
            assert_eq!(report.overall.cache_creation_tokens, None);
            assert!(report.overall.subscription_estimated_usd.is_some());
            assert!(
                report
                    .overall
                    .pricing_notes
                    .iter()
                    .any(|s| s == "API-equivalent estimate (subscription driver)")
            );
            assert!(
                report
                    .overall
                    .pricing_notes
                    .iter()
                    .any(|s| s.contains("cache writes were not reported")),
                "{model}: {:?}",
                report.overall.pricing_notes
            );
            assert!(
                !report.overall.estimated_usd_partial,
                "priced subscription runs are not a pricing gap"
            );
            assert!(report.pricing_gaps.is_empty());
        }
    }

    fn coord_unknown_again() -> CostRunRecord {
        let mut record = record("coord_run_9", "coord_sess_only");
        record.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        record.usage_unavailable = Some("Coordinator transcript not found".to_owned());
        record
    }

    #[test]
    fn window_and_top_reports_include_coordinator_category_and_keep_unreadable_unknown() {
        let worker = measured(record("run_worker", "exec_worker"), 100, 50, 0, 0);
        let mut coord_measured = measured(record("coord_run_1", "coord_sess_a"), 1_000, 200, 300, 500);
        coord_measured.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        coord_measured.work_item_id = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        coord_measured.work_item_name = Some("Coordinator session sess-a".to_owned());
        coord_measured.driver = Some("claude".to_owned());
        coord_measured.model = Some("claude-opus-4-6".to_owned());

        let mut coord_unknown = record("coord_run_2", "coord_sess_b");
        coord_unknown.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        coord_unknown.work_item_id = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        coord_unknown.work_item_name = Some("Coordinator session sess-b".to_owned());
        coord_unknown.driver = Some("claude".to_owned());
        coord_unknown.usage_unavailable = Some("Coordinator transcript unreadable".to_owned());

        let window = build_window_cost_report(0, i64::MAX, &[worker.clone(), coord_measured.clone()], false, 0);
        assert_eq!(window.overall.total_tokens, 150 + 2_000);
        let coord_bucket = window
            .by_kind
            .iter()
            .find(|b| b.label == boss_protocol::COORDINATOR_USAGE_KIND)
            .expect("coordinator kind must appear in window report");
        assert_eq!(coord_bucket.measurement.total_tokens, 2_000);

        let unknown_window = build_window_cost_report(0, i64::MAX, &[coord_unknown.clone()], false, 0);
        assert_eq!(unknown_window.overall.runs_measured, 0);
        assert_eq!(unknown_window.overall.runs_unmeasured, 1);
        assert_eq!(unknown_window.overall.input_tokens, None);
        assert_eq!(unknown_window.by_kind[0].label, boss_protocol::COORDINATOR_USAGE_KIND);
        assert_eq!(unknown_window.by_kind[0].measurement.runs_measured, 0);

        let mut mixed_unknown = coord_unknown.clone();
        mixed_unknown.execution_id = coord_measured.execution_id.clone();
        for records in [
            vec![mixed_unknown.clone(), coord_measured.clone()],
            vec![coord_measured.clone(), mixed_unknown],
        ] {
            let mixed = build_top_cost_report(0, i64::MAX, 0, &records, false, 0);
            assert!(
                mixed.unmeasured_coordinator.is_empty(),
                "measurement is checked before ranking truncates rows"
            );
        }

        let top = build_top_cost_report(0, i64::MAX, 10, &[worker, coord_measured, coord_unknown], false, 0);
        assert_eq!(top.rows.len(), 2);
        assert_eq!(top.rows[0].kind, boss_protocol::COORDINATOR_USAGE_KIND);
        assert_eq!(top.rows[0].total_tokens, 2_000);
        assert_eq!(top.excluded_unmeasured_count, 1);
        assert_eq!(top.unmeasured_coordinator.len(), 1);
        assert_eq!(top.unmeasured_coordinator[0].execution_id, "coord_sess_b");
        assert_eq!(top.unmeasured_coordinator[0].label, "Coordinator session b");
        assert_eq!(
            top.unmeasured_coordinator[0].reason.as_deref(),
            Some("Coordinator transcript unreadable")
        );

        // A window holding only an unreadable coordinator still names it.
        let only_unknown = build_top_cost_report(0, i64::MAX, 10, &[coord_unknown_again()], false, 0);
        assert!(only_unknown.rows.is_empty());
        assert_eq!(only_unknown.unmeasured_coordinator.len(), 1);
    }

    #[test]
    fn event_only_coordinator_slices_do_not_count_as_unmeasured() {
        let worker = measured(record("run_worker", "exec_worker"), 100, 50, 0, 0);
        let mut coord_measured = measured(record("coord_run_1", "coord_sess_a"), 1_000, 200, 300, 500);
        coord_measured.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        coord_measured.work_item_id = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        coord_measured.driver = Some("claude".to_owned());

        let mut event_only = record("coord_event", "coord_sess_a");
        event_only.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        event_only.work_item_id = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        event_only.driver = Some("claude".to_owned());
        event_only.inbound_turns = Some(1);

        let window = build_window_cost_report(
            0,
            i64::MAX,
            &[worker.clone(), coord_measured.clone(), event_only.clone()],
            false,
            0,
        );
        assert_eq!(window.overall.runs_unmeasured, 0);
        assert_eq!(window.overall.runs_measured, 2);
        assert_eq!(window.overall.total_tokens, 150 + 2_000);
        let coord_bucket = window
            .by_kind
            .iter()
            .find(|b| b.label == boss_protocol::COORDINATOR_USAGE_KIND)
            .expect("coordinator kind must appear");
        assert_eq!(coord_bucket.measurement.runs_unmeasured, 0);
        assert_eq!(coord_bucket.measurement.total_tokens, 2_000);

        let top = build_top_cost_report(0, i64::MAX, 10, &[worker, coord_measured, event_only], false, 0);
        assert_eq!(top.excluded_unmeasured_count, 0);
        assert!(top.unmeasured_coordinator.is_empty());
        assert_eq!(top.rows.len(), 2);
    }

    #[test]
    fn duration_only_coordinator_slices_stay_unmeasured() {
        let mut duration = record("coord_duration", "coord_sess_a");
        duration.execution_kind = boss_protocol::COORDINATOR_USAGE_KIND.to_owned();
        duration.agent_active_ms = Some(1_000);
        let mut event = duration.clone();
        event.run_id = "coord_event".into();
        event.compactions = Some(1);
        let mut round = event.clone();
        round.run_id = "coord_round".into();
        round.execution_id = "coord_sess_b".into();
        round.rounds = Some(1);

        let records = [duration, event, round];
        let window = build_window_cost_report(0, i64::MAX, &records, false, 0);
        assert_eq!(window.overall.runs_total, 2);
        assert_eq!(window.overall.runs_unmeasured, 2);
        let top = build_top_cost_report(0, i64::MAX, 10, &records, false, 0);
        assert_eq!(top.excluded_unmeasured_count, 2);
        assert_eq!(top.unmeasured_coordinator.len(), 2);
        assert!(top.rows.is_empty());
    }

    fn caveat_codes(row: &CostTopRow) -> Vec<&str> {
        row.caveats.iter().map(|c| c.code.as_str()).collect()
    }

    #[test]
    fn top_rows_carry_classifier_caveats_and_input_convention() {
        let mut claude = measured(record("run_claude", "exec_claude"), 10, 0, 0, 0);
        claude.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        let mut codex = measured(record("run_codex", "exec_codex"), 100, 0, 0, 0);
        codex.driver = Some("codex".to_owned());
        let mut synthetic = measured(record("run_synth", "exec_synth"), 5, 0, 0, 0);
        synthetic.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        synthetic.model = Some(SYNTHETIC_MODEL.to_owned());
        let mut unresolved = measured(record("run_unknown", "exec_unknown"), 1, 0, 0, 0);
        unresolved.driver = None;

        let top = build_top_cost_report(0, i64::MAX, 10, &[claude, codex, synthetic, unresolved], false, 0);
        let by_id = |id: &str| top.rows.iter().find(|r| r.run_id == id).unwrap();

        assert_eq!(by_id("run_claude").input_convention, InputConvention::Net);
        assert_eq!(caveat_codes(by_id("run_claude")), ["subagents_excluded"]);

        assert_eq!(by_id("run_codex").input_convention, InputConvention::Net);
        assert!(
            caveat_codes(by_id("run_codex")).is_empty(),
            "Codex's gross input is normalised, so it carries no input caveat"
        );

        assert!(caveat_codes(by_id("run_synth")).contains(&"synthetic_model"));
        assert!(caveat_codes(by_id("run_synth")).contains(&"subagents_excluded"));

        assert_eq!(by_id("run_unknown").input_convention, InputConvention::Unknown);
        assert_eq!(caveat_codes(by_id("run_unknown")), ["driver_not_recorded"]);

        let mut partial = measured(record("run_partial", "exec_partial"), 10, 2, 0, 0);
        partial.cache_creation_tokens = None;
        partial.cache_read_tokens = None;
        partial.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        partial.usage_unavailable = Some("provider omitted cache classes".to_owned());
        let top = build_top_cost_report(0, i64::MAX, 10, &[partial], false, 0);
        let row = &top.rows[0];
        assert!(caveat_codes(row).contains(&"tokens_partial"));
        assert!(caveat_codes(row).contains(&"usage_unavailable"));
        assert_eq!(
            row.caveats
                .iter()
                .find(|c| c.code == "tokens_partial")
                .and_then(|c| c.detail.as_deref()),
            Some("not reported: cache_creation, cache_read")
        );
        assert_eq!(
            row.caveats
                .iter()
                .find(|c| c.code == "usage_unavailable")
                .and_then(|c| c.detail.as_deref()),
            Some("provider omitted cache classes")
        );
    }

    #[test]
    fn top_rows_carry_the_launch_model_caveats_from_the_execution_model() {
        let mut inferred = measured(record("run_inferred", "exec_inferred"), 10, 0, 0, 0);
        inferred.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        inferred.model = None;
        inferred.execution_model = Some("opus".to_owned());
        let mut synthetic = measured(record("run_synth", "exec_synth"), 5, 0, 0, 0);
        synthetic.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        synthetic.model = Some(SYNTHETIC_MODEL.to_owned());
        synthetic.execution_model = Some("sonnet".to_owned());

        let top = build_top_cost_report(0, i64::MAX, 10, &[inferred, synthetic], false, 0);
        let by_id = |id: &str| top.rows.iter().find(|r| r.run_id == id).unwrap();
        let detail = |id: &str, code: &str| {
            by_id(id)
                .caveats
                .iter()
                .find(|c| c.code == code)
                .and_then(|c| c.detail.clone())
        };
        assert_eq!(
            detail("run_inferred", "model_from_launch_tuple").as_deref(),
            Some("opus")
        );
        assert_eq!(detail("run_synth", "synthetic_model").as_deref(), Some("sonnet"));
    }

    #[test]
    fn top_rows_with_partial_tokens_of_a_priced_model_have_no_unpriced_model_caveat() {
        let mut partial = measured(record("run_partial", "exec_partial"), 10, 2, 0, 0);
        partial.cache_creation_tokens = None;
        partial.cache_read_tokens = None;
        partial.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        partial.model = Some("claude-sonnet-5-5".to_owned());
        let mut unknown = measured(record("run_unknown_model", "exec_unknown_model"), 5, 0, 0, 0);
        unknown.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        unknown.model = Some("not-a-priced-model".to_owned());

        let top = build_top_cost_report(0, i64::MAX, 10, &[partial, unknown], true, 0);
        let by_id = |id: &str| top.rows.iter().find(|r| r.run_id == id).unwrap();
        assert!(!caveat_codes(by_id("run_partial")).contains(&"unpriced_model"));
        assert!(caveat_codes(by_id("run_unknown_model")).contains(&"unpriced_model"));
    }

    #[test]
    fn top_row_usd_and_caveats_share_one_unpriceable_cause() {
        let mut unresolved = measured(record("run_unresolved", "exec_unresolved"), 1_000_000, 0, 0, 0);
        unresolved.driver = None;
        unresolved.model = Some("claude-sonnet-5-5".to_owned());
        let mut priced = with_claude_driver(measured(record("run_priced", "exec_priced"), 1_000_000, 0, 0, 0));
        priced.model = Some("claude-sonnet-5-5".to_owned());

        let top = build_top_cost_report(0, i64::MAX, 10, &[unresolved, priced], true, 0);
        let by_id = |id: &str| top.rows.iter().find(|r| r.run_id == id).unwrap();

        let unresolved_row = by_id("run_unresolved");
        assert_eq!(unresolved_row.estimated_usd, None);
        assert!(!unresolved_row.unsplit_cache_write);
        assert!(!caveat_codes(unresolved_row).contains(&"estimate_only"));
        assert!(!caveat_codes(unresolved_row).contains(&"unsplit_cache_write"));
        assert!(caveat_codes(unresolved_row).contains(&"driver_not_recorded"));

        let priced_row = by_id("run_priced");
        assert!(priced_row.estimated_usd.is_some());
        assert!(caveat_codes(priced_row).contains(&"estimate_only"));
        assert_eq!(top.pricing_gaps, vec!["claude-sonnet-5-5".to_owned()]);
    }

    #[test]
    fn task_report_echoes_the_run_span_and_marks_nothing_gross() {
        let mut early = measured(record("run_early", "exec_claude"), 10, 0, 0, 0);
        early.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        early.created_at_epoch_s = 1_000;
        let mut late = measured(record("run_late", "exec_codex"), 20, 0, 0, 0);
        late.driver = Some("codex".to_owned());
        late.created_at_epoch_s = 5_000;
        late.execution_id = "exec_codex".to_owned();

        let report = build_task_cost_report("task_1", None, "t", &[early, late], false, 0);
        assert!(!report.overall.contains_gross, "Codex input is normalised to net");
        assert_eq!(report.first_run_created_at_epoch_s, Some(1_000));
        assert_eq!(report.last_run_created_at_epoch_s, Some(5_000));
        let claude_exec = report
            .by_execution
            .iter()
            .find(|row| row.execution_id == "exec_claude")
            .unwrap();
        assert!(!claude_exec.measurement.contains_gross);
        let codex_exec = report
            .by_execution
            .iter()
            .find(|row| row.execution_id == "exec_codex")
            .unwrap();
        assert!(!codex_exec.measurement.contains_gross);
    }

    #[test]
    fn window_report_does_not_mark_a_folded_codex_run_gross() {
        let mut claude = measured(record("run_claude", "exec_claude"), 10, 0, 0, 0);
        claude.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());
        let mut codex = measured(record("run_codex", "exec_codex"), 20, 0, 0, 0);
        codex.driver = Some("codex".to_owned());
        let window = build_window_cost_report(0, i64::MAX, &[claude, codex], false, 0);
        assert!(!window.overall.contains_gross);
        let codex_bucket = window
            .by_driver
            .iter()
            .find(|bucket| bucket.label == "codex")
            .expect("codex driver bucket");
        assert!(!codex_bucket.measurement.contains_gross);
        let claude_bucket = window
            .by_driver
            .iter()
            .find(|bucket| bucket.label == DRIVER_SLUG_CLAUDE)
            .expect("claude driver bucket");
        assert!(!claude_bucket.measurement.contains_gross);
    }

    #[test]
    fn codex_cache_reads_are_counted_once_in_the_window_and_top_reports() {
        // Stored as the provider reports it: 100k input already includes the
        // 80k cache reads.
        let mut codex = measured(record("run_codex", "exec_codex"), 100_000, 5_000, 0, 80_000);
        codex.driver = Some("codex".to_owned());
        let mut claude = measured(record("run_claude", "exec_claude"), 100_000, 5_000, 0, 80_000);
        claude.driver = Some(DRIVER_SLUG_CLAUDE.to_owned());

        let window = build_window_cost_report(0, i64::MAX, &[codex.clone(), claude.clone()], false, 0);
        let bucket = |label: &str| {
            &window
                .by_driver
                .iter()
                .find(|bucket| bucket.label == label)
                .unwrap()
                .measurement
        };
        assert_eq!(bucket("codex").total_tokens, 105_000);
        assert_eq!(bucket("codex").input_tokens, Some(20_000));
        assert_eq!(bucket("codex").cache_read_tokens, Some(80_000));
        assert_eq!(bucket(DRIVER_SLUG_CLAUDE).total_tokens, 185_000);
        assert_eq!(window.overall.total_tokens, 105_000 + 185_000);

        let top = build_top_cost_report(0, i64::MAX, 10, &[codex, claude], false, 0);
        assert_eq!(top.rows[0].run_id, "run_claude", "ranked by the normalised total");
        let row = top.rows.iter().find(|r| r.run_id == "run_codex").unwrap();
        assert_eq!((row.total_tokens, row.input_tokens), (105_000, Some(20_000)));
    }

    #[test]
    fn top_measured_indices_take_the_highest_token_runs_up_to_limit() {
        let records = vec![
            measured(record("run_small", "exec_1"), 10, 0, 0, 0),
            record("run_unmeasured", "exec_1"),
            measured(record("run_big", "exec_1"), 1_000, 0, 0, 0),
            measured(record("run_mid", "exec_1"), 500, 0, 0, 0),
        ];
        let idxs = top_measured_indices(&records, 2);
        assert_eq!(
            idxs.iter().map(|&i| records[i].run_id.as_str()).collect::<Vec<_>>(),
            ["run_big", "run_mid"]
        );
        let top = build_top_cost_report(0, i64::MAX, 2, &records, false, 0);
        assert_eq!(
            top.rows.iter().map(|row| row.run_id.as_str()).collect::<Vec<_>>(),
            idxs.iter().map(|&i| records[i].run_id.as_str()).collect::<Vec<_>>()
        );
        assert!(top.truncated);
    }

    #[test]
    fn unmeasured_bg_coordinator_slice_uses_background_label_and_excludes_event_only_slices() {
        let mut unusable = record("run_bg_unusable", "bg_coordinator:sess-bg-12345678");
        unusable.execution_kind = boss_protocol::BG_COORDINATOR_USAGE_KIND.to_owned();
        unusable.work_item_id.clear();
        unusable.work_item_name = None;
        unusable.usage_unavailable = Some("Coordinator transcript not found".to_owned());

        let mut event_only = record("run_bg_event_only", "bg_coordinator:sess-bg-12345678");
        event_only.execution_kind = boss_protocol::BG_COORDINATOR_USAGE_KIND.to_owned();
        event_only.work_item_id.clear();
        event_only.work_item_name = None;
        event_only.rounds = None;
        event_only.compactions = Some(0);
        event_only.inbound_turns = Some(1);

        let top = build_top_cost_report(0, i64::MAX, 10, &[unusable.clone(), event_only.clone()], false, 0);
        assert!(top.rows.is_empty(), "unmeasured and event-only slices are not ranked");
        assert_eq!(top.excluded_unmeasured_count, 1);
        assert_eq!(top.unmeasured_coordinator.len(), 1);
        assert!(
            top.unmeasured_coordinator[0]
                .label
                .starts_with("Background coordinator session "),
            "got label: {}",
            top.unmeasured_coordinator[0].label
        );
        assert_eq!(
            top.unmeasured_coordinator[0].reason.as_deref(),
            Some("Coordinator transcript not found")
        );

        let window = build_window_cost_report(0, i64::MAX, &[unusable, event_only], false, 0);
        assert_eq!(window.overall.runs_measured, 0);
        assert_eq!(window.overall.runs_unmeasured, 1);
        assert_eq!(window.overall.runs_total, 1);
    }

    #[test]
    fn kiro_credits_appear_in_dollar_totals_at_the_configured_rate_and_stay_out_of_tokens() {
        use boss_engine_storage_values::provider_credits::{
            ProviderCreditBasis, ProviderCreditUnit, RunProviderCredits as StoredCredits,
        };
        use boss_protocol::{DRIVER_SLUG_KIRO, PROVIDER_CREDIT_UNIT_KIRO};

        let mut claude = with_claude_driver(measured(record("run_claude", "exec_claude"), 1_000_000, 0, 0, 0));
        claude.model = Some("claude-sonnet-5-5".to_owned());

        let mut kiro_full = record("run_kiro_full", "exec_kiro_1");
        kiro_full.driver = Some(DRIVER_SLUG_KIRO.to_owned());
        kiro_full.model = Some("claude-sonnet-5-5".to_owned());
        kiro_full.provider_credits = Some(StoredCredits {
            unit: ProviderCreditUnit::KiroCredit,
            main: Some(0.0891193294527363),
            auxiliary: Some(0.0058450264013267),
            delegated: Some(0.0),
            basis: Some(ProviderCreditBasis::SessionCumulative),
        });

        let mut kiro_aux_only = record("run_kiro_aux", "exec_kiro_2");
        kiro_aux_only.driver = Some(DRIVER_SLUG_KIRO.to_owned());
        kiro_aux_only.model = Some("claude-sonnet-5-5".to_owned());
        kiro_aux_only.provider_credits = Some(StoredCredits {
            unit: ProviderCreditUnit::KiroCredit,
            main: None,
            auxiliary: Some(0.01),
            delegated: None,
            basis: None,
        });

        let records = vec![claude.clone(), kiro_full, kiro_aux_only];
        let kiro_credits = 0.0891193294527363 + 0.0058450264013267 + 0.01;
        let default_rate = boss_cost_pricing::KIRO_USD_PER_CREDIT;
        let derived_usd = kiro_credits * default_rate;

        let window = build_window_cost_report(0, i64::MAX, &records, true, 0);
        assert_eq!(window.overall.runs_total, 3);
        assert_eq!(window.overall.runs_measured, 1);
        assert_eq!(window.overall.runs_unmeasured, 0);
        assert_eq!(window.overall.runs_zero, 0);
        assert_eq!(window.overall.runs_excluded_credit_billed, 2);
        // Token totals are unchanged by Kiro runs: only the Claude tokens count.
        assert_eq!(window.overall.total_tokens, 1_000_000);
        assert_eq!(window.overall.input_tokens, Some(1_000_000));
        // Dollar total includes both Claude token pricing and Kiro credits x rate.
        assert!((window.overall.estimated_usd.unwrap() - (2.0 + derived_usd)).abs() < 1e-9);
        assert!(!window.overall.estimated_usd_partial);
        assert!(window.pricing_gaps.is_empty());
        assert!(window.overall.unpriced_causes.is_empty());
        assert_eq!(window.overall.credit_derived_usd.len(), 1);
        let derived = &window.overall.credit_derived_usd[0];
        assert_eq!(derived.unit, PROVIDER_CREDIT_UNIT_KIRO);
        assert!((derived.credits - kiro_credits).abs() < 1e-12);
        assert!((derived.usd_per_credit - default_rate).abs() < 1e-12);
        assert!((derived.usd - derived_usd).abs() < 1e-12);
        assert!(
            derived.label().contains("credits at $0.04/credit"),
            "{}",
            derived.label()
        );

        // Overriding the configured rate changes the derived dollars without
        // touching stored credits or token totals.
        let overridden = build_window_cost_report_with_kiro_rate(0, i64::MAX, &records, true, 0, 0.10);
        let overridden_usd = kiro_credits * 0.10;
        assert!((overridden.overall.estimated_usd.unwrap() - (2.0 + overridden_usd)).abs() < 1e-9);
        assert_eq!(overridden.overall.total_tokens, 1_000_000);
        assert!((overridden.overall.credit_derived_usd[0].usd - overridden_usd).abs() < 1e-12);
        assert!((overridden.overall.credit_derived_usd[0].credits - kiro_credits).abs() < 1e-12);

        assert_eq!(window.overall.provider_credits.len(), 1);
        let totals = &window.overall.provider_credits[0];
        assert_eq!(totals.unit, PROVIDER_CREDIT_UNIT_KIRO);
        assert_eq!(totals.runs_with_credits, 2);
        assert_eq!(totals.runs_with_main, 1);
        assert!(totals.main_partial());
        assert!((totals.main.unwrap() - 0.0891193294527363).abs() < 1e-12);
        assert_eq!(totals.runs_with_auxiliary, 2);
        assert!((totals.auxiliary.unwrap() - 0.0158450264013267).abs() < 1e-12);
        assert_eq!(totals.runs_with_delegated, 1);
        assert!(totals.delegated_partial());
        assert_eq!(totals.delegated, Some(0.0));

        // Top report leaves Kiro out of token ranking and gives credit rows a
        // labelled derived dollar figure instead of an unpriced cause.
        let top = build_top_cost_report(0, i64::MAX, 10, &records, true, 0);
        assert_eq!(top.rows.len(), 1);
        assert_eq!(top.rows[0].run_id, "run_claude");
        assert_eq!(top.excluded_unmeasured_count, 0);
        assert_eq!(top.excluded_credit_billed_count, 2);
        assert_eq!(top.credit_rows.len(), 2);
        assert_eq!(top.credit_rows[0].run_id, "run_kiro_full");
        assert_eq!(top.credit_rows[1].run_id, "run_kiro_aux");
        assert!(top.credit_rows[0].unpriceable_cause.is_none());
        let row_derived = top.credit_rows[0].credit_derived_usd.as_ref().unwrap();
        assert!((row_derived.credits - (0.0891193294527363 + 0.0058450264013267)).abs() < 1e-12);
        assert!((row_derived.usd - row_derived.credits * default_rate).abs() < 1e-12);
        assert!(top.pricing_gaps.is_empty());
    }

    #[test]
    fn kiro_run_without_recorded_credits_stays_unpriced() {
        use boss_protocol::DRIVER_SLUG_KIRO;

        let mut kiro = record("run_kiro_unknown", "exec_kiro");
        kiro.driver = Some(DRIVER_SLUG_KIRO.to_owned());
        kiro.model = Some("claude-sonnet-5-5".to_owned());
        let window = build_window_cost_report(0, i64::MAX, &[kiro], true, 0);
        assert!(window.overall.estimated_usd.is_none());
        assert_eq!(window.overall.total_tokens, 0);
        assert_eq!(
            window.overall.unpriced_causes,
            vec![boss_protocol::UnpricedCauseCount {
                cause: cause::CREDIT_BILLED_UNPRICED.to_owned(),
                runs: 1,
            }]
        );
        assert!(window.overall.credit_derived_usd.is_empty());
    }

    #[test]
    fn top_report_carries_recorded_driver() {
        let mut r = measured(record("run_1", "exec_1"), 100, 50, 0, 0);
        r.driver = Some("agy".to_owned());
        r.model = Some("<synthetic>".to_owned());
        let report = build_top_cost_report(0, i64::MAX, 10, &[r], false, 0);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].driver.as_deref(), Some("agy"));
        assert_eq!(report.rows[0].model.as_deref(), Some("<synthetic>"));
    }

    #[test]
    fn top_report_populates_driver_coverage_with_unpriced_models() {
        let mut priced = measured(record("run_priced", "exec_1"), 300, 0, 0, 0);
        priced.driver = Some("claude".to_owned());
        priced.model = Some("claude-sonnet-4-6".to_owned());
        let mut unpriced = measured(record("run_unpriced", "exec_2"), 100, 0, 0, 0);
        unpriced.driver = Some("claude".to_owned());
        unpriced.model = Some("claude-unknown-9".to_owned());

        let report = build_top_cost_report(0, i64::MAX, 10, &[priced, unpriced], true, 0);
        let claude = report
            .driver_coverage
            .iter()
            .find(|c| c.driver == "claude")
            .expect("claude driver coverage");
        assert_eq!(claude.runs_measured, 2);
        assert_eq!(claude.runs_priced, 1);
        assert_eq!(claude.runs_unpriced, 1);
        assert_eq!(claude.unpriced_models.len(), 1);
        assert_eq!(claude.unpriced_models[0].model.as_deref(), Some("claude-unknown-9"));
        assert_eq!(claude.unpriced_models[0].tokens, 100);
        assert!((claude.unpriced_models[0].token_share.unwrap() - 0.25).abs() < 1e-6);
    }

    #[test]
    fn runs_list_report_includes_unmeasured_and_zero_token_runs() {
        let mut unmeasured = record("run_unmeasured", "exec_1");
        unmeasured.driver = Some("agy".to_owned());
        unmeasured.run_status = "failed".to_owned();
        unmeasured.started_at_epoch_s = Some(100);
        unmeasured.finished_at_epoch_s = Some(102);

        let mut zero = measured(record("run_zero", "exec_2"), 0, 0, 0, 0);
        zero.driver = Some("codex".to_owned());

        let mut partial = output_and_cache_read_only(record("run_partial", "exec_3"), 50, 20);
        partial.driver = Some("claude".to_owned());

        let mut codex = measured(record("run_codex", "exec_4"), 100, 10, 0, 60);
        codex.driver = Some("codex".to_owned());

        let report = build_runs_list_report(
            &[unmeasured, zero, partial, codex],
            &RunsListQuery::builder().since_epoch_s(50).until_epoch_s(200).build(),
            false,
            200,
        );
        assert_eq!(report.rows.len(), 4);

        assert!(!report.rows[0].tokens_measured);
        assert!(!report.rows[0].tokens_partial);
        assert_eq!(report.rows[0].total_tokens, None);
        assert_eq!(report.rows[0].input_tokens, None);
        assert_eq!(report.rows[0].driver.as_deref(), Some("agy"));
        assert_eq!(report.rows[0].status, "failed");
        assert_eq!(report.rows[0].started_at_epoch_s, Some(100));
        assert_eq!(report.rows[0].finished_at_epoch_s, Some(102));

        assert!(report.rows[1].tokens_measured);
        assert!(!report.rows[1].tokens_partial);
        assert_eq!(report.rows[1].total_tokens, Some(0));
        assert_eq!(report.rows[1].input_tokens, Some(0));

        assert!(report.rows[2].tokens_measured);
        assert!(report.rows[2].tokens_partial);
        assert_eq!(report.rows[2].total_tokens, Some(70));
        let codex = &report.rows[3];
        assert!(codex.tokens_measured);
        assert!(!codex.tokens_partial);
        assert_eq!(codex.input_tokens, Some(40));
        assert_eq!(codex.cache_read_tokens, Some(60));
        assert_eq!(codex.total_tokens, Some(110));
        assert_eq!(codex.input_convention, boss_protocol::InputConvention::Net);
        assert_eq!(
            codex.total_tokens,
            Some(
                codex.input_tokens.unwrap()
                    + codex.output_tokens.unwrap()
                    + codex.cache_creation_tokens.unwrap()
                    + codex.cache_read_tokens.unwrap()
            )
        );
    }

    use boss_engine_storage_values::{QuotaRunCounterSnapshot, QuotaSampleRow};
    use boss_protocol::DriverQuotaEntry;

    fn quota_reading(sample_id: i64, driver: &str, at: i64, percent: f64, window: DriverQuotaWindow) -> QuotaSampleRow {
        QuotaSampleRow {
            sample_id,
            entry: DriverQuotaEntry {
                driver: driver.to_owned(),
                observed_at_epoch_s: at,
                outcome: DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading {
                    windows: Vec::new(),
                    display_only_reason: None,
                    credits: None,
                    used_percent: percent,
                    window,
                    resets_at_epoch_s: None,
                    resets_at_text: None,
                    source: "test".to_owned(),
                }),
            },
        }
    }

    fn quota_failure(sample_id: i64, driver: &str, at: i64) -> QuotaSampleRow {
        QuotaSampleRow {
            sample_id,
            entry: DriverQuotaEntry {
                driver: driver.to_owned(),
                observed_at_epoch_s: at,
                outcome: DriverQuotaOutcome::Unavailable {
                    kind: boss_protocol::DriverQuotaFailureKind::Timeout,
                    reason: "timeout".to_owned(),
                },
            },
        }
    }

    fn quota_run(run_id: &str, created_at: i64, input: i64, output: i64) -> QuotaRunCounterSnapshot {
        QuotaRunCounterSnapshot::builder()
            .run_id(run_id)
            .created_at_epoch_s(created_at)
            .input_tokens(input)
            .output_tokens(output)
            .cache_creation_tokens(0)
            .cache_read_tokens(0)
            .build()
    }

    #[test]
    fn quota_history_pairs_consecutive_readings_and_filters_tokens_by_driver() {
        let samples = vec![
            quota_reading(1, "claude", 100, 3.0, DriverQuotaWindow::Weekly),
            quota_reading(2, "codex", 100, 10.0, DriverQuotaWindow::Weekly),
            quota_reading(3, "claude", 200, 4.5, DriverQuotaWindow::Weekly),
            quota_reading(4, "codex", 200, 11.0, DriverQuotaWindow::Weekly),
        ];
        let mut claude_run = quota_run("run_c", 150, 100, 50);
        claude_run.model = Some("opus".to_owned());
        claude_run.finished = true;
        let mut codex_run = quota_run("run_x", 150, 20, 10);
        codex_run.finished = true;
        let captures = BTreeMap::from([(1, vec![]), (2, vec![]), (3, vec![claude_run]), (4, vec![codex_run])]);
        let history = build_quota_history(&samples, &captures);
        assert_eq!(history.samples.len(), 4);
        assert_eq!(history.intervals.len(), 2);
        let claude = history
            .intervals
            .iter()
            .find(|i| i.driver == "claude")
            .expect("claude interval");
        assert_eq!(claude.start_used_percent, 3.0);
        assert_eq!(claude.end_used_percent, 4.5);
        assert_eq!(claude.tokens.total_tokens, 150);
        assert_eq!(claude.by_model[0].label, "opus");
        let codex = history
            .intervals
            .iter()
            .find(|i| i.driver == "codex")
            .expect("codex interval");
        assert_eq!(codex.tokens.total_tokens, 30);
    }

    #[test]
    fn quota_history_pairs_across_a_failure_of_the_same_window() {
        let samples = vec![
            quota_reading(1, "claude", 100, 3.0, DriverQuotaWindow::Weekly),
            quota_failure(2, "claude", 150),
            quota_reading(3, "claude", 200, 5.0, DriverQuotaWindow::Weekly),
        ];
        let history = build_quota_history(&samples, &BTreeMap::new());
        assert_eq!(history.samples.len(), 3);
        assert_eq!(history.intervals.len(), 1);
        assert_eq!(history.intervals[0].start_epoch_s, 100);
        assert_eq!(history.intervals[0].end_epoch_s, 200);
        assert_eq!(history.intervals[0].end_used_percent, 5.0);
    }

    #[test]
    fn quota_history_does_not_pair_across_a_window_change() {
        let samples = vec![
            quota_reading(1, "claude", 100, 3.0, DriverQuotaWindow::Weekly),
            quota_reading(2, "claude", 200, 40.0, DriverQuotaWindow::Other { minutes: 300 }),
            quota_reading(3, "claude", 300, 41.0, DriverQuotaWindow::Other { minutes: 300 }),
        ];
        let history = build_quota_history(&samples, &BTreeMap::new());
        assert_eq!(history.intervals.len(), 1);
        assert_eq!(history.intervals[0].window, DriverQuotaWindow::Other { minutes: 300 });
        assert_eq!(history.intervals[0].start_epoch_s, 200);
        assert_eq!(history.intervals[0].end_epoch_s, 300);
    }

    #[test]
    fn quota_history_uses_boundary_deltas_for_old_spanning_runs_and_is_immutable() {
        let samples: Vec<_> = [(1, 100), (2, 200), (3, 300)]
            .into_iter()
            .map(|(id, at)| quota_reading(id, "claude", at, 3.0, DriverQuotaWindow::Weekly))
            .collect();
        let mut run = quota_run("old", 50, 10, 5);
        let mut captures = BTreeMap::new();
        for (id, input) in [(1, 10), (2, 30), (3, 60)] {
            run.input_tokens = Some(input);
            captures.insert(id, vec![run.clone()]);
        }
        let before = build_quota_history(&samples, &captures);
        assert_eq!(before.intervals[0].tokens.total_tokens, 20);
        assert_eq!(before.intervals[1].tokens.total_tokens, 30);
        assert!(!before.intervals[0].tokens_unknown);
        run.input_tokens = Some(1000);
        captures.insert(4, vec![run]);
        let mut later_samples = samples.clone();
        later_samples.push(quota_reading(4, "claude", 400, 4.0, DriverQuotaWindow::Weekly));
        let later = build_quota_history(&later_samples, &captures);
        assert_eq!(before.intervals, later.intervals[..2]);
        captures.remove(&1);
        assert!(build_quota_history(&samples, &captures).intervals[0].tokens_unknown);
    }

    #[test]
    fn quota_history_marks_provider_reset_for_epoch_text_and_unknown_drop() {
        // Known epoch reset crossed before end.
        let mut start = quota_reading(1, "claude", 100, 92.0, DriverQuotaWindow::Weekly);
        if let DriverQuotaOutcome::Reading(reading) = &mut start.entry.outcome {
            reading.resets_at_epoch_s = Some(150);
        }
        let end = quota_reading(2, "claude", 200, 3.0, DriverQuotaWindow::Weekly);
        let history = build_quota_history(&[start, end], &BTreeMap::new());
        assert!(history.intervals[0].crossed_reset);

        // Text-only resets_at changing across a reset (even if percent climbed back).
        let mut text_start = quota_reading(10, "claude", 100, 15.0, DriverQuotaWindow::Weekly);
        if let DriverQuotaOutcome::Reading(reading) = &mut text_start.entry.outcome {
            reading.resets_at_text = Some("Aug 25 at 7pm (America/Chicago)".to_owned());
        }
        let mut text_end = quota_reading(11, "claude", 200, 20.0, DriverQuotaWindow::Weekly);
        if let DriverQuotaOutcome::Reading(reading) = &mut text_end.entry.outcome {
            reading.resets_at_text = Some("Sep 1 at 7pm (America/Chicago)".to_owned());
        }
        let text_history = build_quota_history(&[text_start, text_end], &BTreeMap::new());
        assert!(text_history.intervals[0].crossed_reset);

        // Neither reset instant known and used_percent drops (92% -> 3%).
        let drop_start = quota_reading(20, "grok", 100, 92.0, DriverQuotaWindow::Weekly);
        let drop_end = quota_reading(21, "grok", 200, 3.0, DriverQuotaWindow::Weekly);
        let drop_history = build_quota_history(&[drop_start, drop_end], &BTreeMap::new());
        assert!(drop_history.intervals[0].crossed_reset);
    }

    #[test]
    fn quota_history_skips_finished_pre_interval_runs_with_missing_classes_but_counts_unfinished() {
        let samples = [
            quota_reading(1, "grok", 100, 3.0, DriverQuotaWindow::Weekly),
            quota_reading(2, "grok", 200, 4.0, DriverQuotaWindow::Weekly),
        ];
        // Finished pre-interval run missing cache_creation_tokens (typical Grok/Agy)
        // and a finished pre-interval unmeasured run: neither spent tokens in [100, 200].
        let finished_partial = QuotaRunCounterSnapshot::builder()
            .run_id("finished_grok")
            .created_at_epoch_s(50)
            .input_tokens(100)
            .output_tokens(40)
            .cache_read_tokens(20)
            .finished(true)
            .build();
        let finished_unmeasured = QuotaRunCounterSnapshot::builder()
            .run_id("finished_failed")
            .created_at_epoch_s(60)
            .usage_unavailable(true)
            .finished(true)
            .build();
        // Unfinished run with missing counters could have spent tokens in [100, 200].
        let unfinished = QuotaRunCounterSnapshot::builder()
            .run_id("live_unmeasured")
            .created_at_epoch_s(70)
            .finished(false)
            .build();
        let captures = BTreeMap::from([
            (
                1,
                vec![
                    finished_partial.clone(),
                    finished_unmeasured.clone(),
                    unfinished.clone(),
                ],
            ),
            (2, vec![finished_partial, finished_unmeasured, unfinished]),
        ]);
        let history = build_quota_history(&samples, &captures);
        assert_eq!(history.intervals[0].tokens.runs_total, 1);
        assert_eq!(history.intervals[0].tokens.runs_unmeasured, 1);
        assert_eq!(history.intervals[0].tokens.runs_measured, 0);
        assert!(!history.intervals[0].tokens.tokens_partial);
        assert_eq!(history.intervals[0].tokens.input_tokens, None);
    }

    #[test]
    fn quota_history_keeps_prior_interval_capture_when_same_second_sample_lands() {
        let prior_samples = vec![
            quota_reading(1, "claude", 100, 10.0, DriverQuotaWindow::Weekly),
            quota_reading(2, "claude", 200, 15.0, DriverQuotaWindow::Weekly),
        ];
        let mut captures = BTreeMap::from([
            (1, vec![quota_run("run_a", 50, 100, 0)]),
            (2, vec![quota_run("run_a", 50, 250, 0)]),
        ]);
        let before = build_quota_history(&prior_samples, &captures);
        assert_eq!(before.intervals.len(), 1);
        assert_eq!(before.intervals[0].end_used_percent, 15.0);
        assert_eq!(before.intervals[0].tokens.total_tokens, 150);

        // A second sample lands in the same epoch second (t=200) with a higher
        // percentage and higher counter, followed by a later sample at t=300.
        let mut with_same_second = prior_samples;
        with_same_second.push(quota_reading(3, "claude", 200, 18.0, DriverQuotaWindow::Weekly));
        with_same_second.push(quota_reading(4, "claude", 300, 25.0, DriverQuotaWindow::Weekly));
        captures.insert(3, vec![quota_run("run_a", 50, 400, 0)]);
        captures.insert(4, vec![quota_run("run_a", 50, 600, 0)]);

        let after = build_quota_history(&with_same_second, &captures);
        assert_eq!(after.samples.len(), 4);
        assert_eq!(after.intervals.len(), 2);
        // The prior interval [100, 200] keeps its exact original capture and percentage.
        assert_eq!(after.intervals[0], before.intervals[0]);
        // The next interval [200, 300] pairs from sample 2 (15%, 250) to sample 4 (25%, 600).
        assert_eq!(after.intervals[1].start_used_percent, 15.0);
        assert_eq!(after.intervals[1].end_used_percent, 25.0);
        assert_eq!(after.intervals[1].tokens.total_tokens, 350);
    }

    #[test]
    fn quota_history_two_window_claude_reading_yields_two_interval_series() {
        let make_claude = |sample_id: i64, at: i64, session_pct: f64, weekly_pct: f64| QuotaSampleRow {
            sample_id,
            entry: DriverQuotaEntry {
                driver: "claude".to_owned(),
                observed_at_epoch_s: at,
                outcome: DriverQuotaOutcome::Reading(boss_protocol::DriverQuotaReading::from_windows(
                    vec![
                        boss_protocol::DriverQuotaLimit::builder()
                            .id("session")
                            .label("Current session")
                            .applies_to_dispatch(true)
                            .used_percent(session_pct)
                            .window(DriverQuotaWindow::Other { minutes: 300 })
                            .resets_at_epoch_s(1_000)
                            .source("claude -p /usage")
                            .build(),
                        boss_protocol::DriverQuotaLimit::builder()
                            .id("weekly:all")
                            .label("Current week (all models)")
                            .applies_to_dispatch(true)
                            .used_percent(weekly_pct)
                            .window(DriverQuotaWindow::Weekly)
                            .resets_at_epoch_s(10_000)
                            .source("claude -p /usage")
                            .build(),
                    ],
                    1,
                )),
            },
        };
        let samples = vec![make_claude(1, 100, 12.0, 3.0), make_claude(2, 200, 27.0, 4.0)];
        let mut run = quota_run("run_c", 120, 400, 100);
        run.finished = true;
        let captures = BTreeMap::from([(1, vec![]), (2, vec![run])]);
        let history = build_quota_history(&samples, &captures);
        assert_eq!(history.intervals.len(), 2);

        let session = history
            .intervals
            .iter()
            .find(|i| i.limit_id.as_deref() == Some("session"))
            .expect("session interval");
        assert_eq!(session.limit_label.as_deref(), Some("Current session"));
        assert_eq!(session.window, DriverQuotaWindow::Other { minutes: 300 });
        assert_eq!(session.start_used_percent, 12.0);
        assert_eq!(session.end_used_percent, 27.0);
        assert_eq!(session.tokens.total_tokens, 500);

        let weekly = history
            .intervals
            .iter()
            .find(|i| i.limit_id.as_deref() == Some("weekly:all"))
            .expect("weekly interval");
        assert_eq!(weekly.limit_label.as_deref(), Some("Current week (all models)"));
        assert_eq!(weekly.window, DriverQuotaWindow::Weekly);
        assert_eq!(weekly.start_used_percent, 3.0);
        assert_eq!(weekly.end_used_percent, 4.0);
        assert_eq!(weekly.tokens.total_tokens, 500);
    }
}
