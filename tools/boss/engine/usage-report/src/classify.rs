//! Per-run classification: measurement state, input convention, spend class,
//! caveats, dimension values and the USD outcome.
//!
//! Everything here is a pure function of one [`UsageRunRecord`] (and its
//! task), so each rule has a one-case unit test and the tree builder never has
//! to re-derive one.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use boss_protocol::{
    ActiveSleepOverlap, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE,
    DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK, DRIVER_SLUG_KIRO, DRIVER_SLUG_OPENROUTER, DriverSource, EFFORT_SOURCE_NO_KNOB,
    ExecutionKind, InputConvention, MIXED_MODEL_SENTINEL, REPORTED_EFFORT_NONE, RunActiveTiming, RunCoverage,
    RunToolCalls, SpendClass, TokenClasses, UsageCaveat, UsageDimension, coordinator_usage_kind_label,
    is_coordinator_usage_kind,
};

use crate::end_reason::{EndReason, EndReasonInput, classify_end_reason};
pub(crate) use crate::fold::UsdOutcome;
use crate::fold::{RunCalls, RunSample, RunTokens};
use crate::measurement::{
    CLASS_CACHE_CREATION, ClassState, class_state, is_model_cause, pricing_gap_label, refine_model_cause,
};
use crate::record::{UsageRunRecord, UsageTaskRecord};

/// Caveat codes, closed for this engine build. A client labels the ones it
/// knows and shows an unknown code verbatim, so adding a code is a one-line
/// change for the client rather than a layout change.
pub mod caveat {
    /// The run was created before per-run token capture existed. Its token
    /// columns are NULL by construction, not by data loss.
    pub const PRE_CAPTURE: &str = "pre_capture";
    /// The execution recorded no driver, so its input convention is unknown.
    pub const DRIVER_NOT_RECORDED: &str = "driver_not_recorded";
    /// Claude subagent transcripts are not tailed, so a Claude run's figure
    /// omits their tokens.
    pub const SUBAGENTS_EXCLUDED: &str = "subagents_excluded";
    /// The run's model is the literal `<synthetic>` marker some rows carry.
    pub const SYNTHETIC_MODEL: &str = "synthetic_model";
    pub const MODEL_MIXED: &str = "model_mixed";
    /// No model was observed; the execution's launched alias stands in.
    pub const MODEL_FROM_LAUNCH_TUPLE: &str = "model_from_launch_tuple";
    /// The provider reported usage for some token classes but not others.
    /// The known classes are a floor.
    pub const TOKENS_PARTIAL: &str = "tokens_partial";
    /// `work_runs.usage_unavailable` is set; the detail is its reason verbatim.
    pub const USAGE_UNAVAILABLE: &str = "usage_unavailable";
    /// The run's model has no complete price in the rate table.
    pub const UNPRICED_MODEL: &str = "unpriced_model";
    /// Attached to every run that carries a USD figure: it is an estimate
    /// against a sourced rate table, not billing truth.
    pub const ESTIMATE_ONLY: &str = "estimate_only";
    /// Non-zero cache-write tokens were priced at the short-retention `cache_write`
    /// rate rather than distinct 5m/1h rates — either because the run recorded
    /// no 5m/1h split, or because the model entry has no separate 1h rate.
    pub const UNSPLIT_CACHE_WRITE: &str = "unsplit_cache_write";
    /// An implementation execution whose active interval overlapped another
    /// live implementation execution on the same work item. Detail lists the
    /// overlapping execution id(s).
    pub const OVERLAPPING_EXECUTION: &str = "overlapping_execution";
    /// A credit-billed run (for example Kiro): billed in provider credits
    /// rather than exact token classes, so token classes stay unknown (NULL)
    /// and the run is left out of token totals and comparisons.
    pub const CREDIT_BILLED: &str = "credit_billed";
    /// At least one measured turn in this run had confirmed host-sleep overlap.
    /// Provider-reported `agent_active_ms` stays unchanged.
    pub const ACTIVE_SLEEP_OVERLAP: &str = "active_sleep_overlap";
    /// Sleep overlap for one or more measured turns in this run is unknown
    /// (absent turn bounds, partial sleep bracket, uncovered/pre-coverage
    /// ledger, or clock discontinuity).
    pub const ACTIVE_SLEEP_UNKNOWN: &str = "active_sleep_unknown";
    /// One or more turns in this run were open/untimed or delegated subagent
    /// transcripts were unreadable; recorded active time is a lower bound.
    pub const ACTIVE_TURNS_INCOMPLETE: &str = "active_turns_incomplete";
}

/// Why a run has no USD estimate. Closed for this engine build.
pub mod cause {
    /// No token class was reported, so there is nothing to price.
    pub const UNMEASURED: &str = "unmeasured";
    /// A credit-billed driver (Kiro): billed in provider credits with no
    /// recorded USD valuation rate, so API list prices never apply even where a
    /// model name matches the rate table.
    pub const CREDIT_BILLED_UNPRICED: &str = "credit_billed_unpriced";
    /// No driver recorded, so the input convention is unknown.
    pub const DRIVER_UNKNOWN: &str = "driver_unknown";
    /// Gross `input` already contains the cache reads, so the flat pricing
    /// formula would charge them twice.
    pub const CAPTURE_UNNORMALISED: &str = "capture_unnormalised";
    /// A required token class is unknown, so a complete price cannot be made.
    /// Grok, Antigravity, and Codex never report cache writes; that class
    /// alone does not trip this cause for those drivers.
    pub const TOKENS_INCOMPLETE: &str = "tokens_incomplete";
    /// The recorded model has no complete price in the table.
    pub const UNKNOWN_MODEL: &str = "unknown_model";
    /// The run used several models, so no single rate applies to its tokens.
    pub const MODEL_MIXED: &str = "model_mixed";
    /// Neither the transcript nor the launch record names a model.
    pub const MODEL_NOT_RECORDED: &str = "model_not_recorded";
    /// Only a family alias (`opus`) was recorded. The price depends on which
    /// version it meant at the time, which is never guessed.
    pub const MODEL_VERSION_NOT_RECORDED: &str = "model_version_not_recorded";
}

pub use boss_protocol::DEFAULT_NO_TOKEN_USAGE_REASON;

/// Whether `driver` is billed in provider credits rather than provider tokens.
pub fn is_credit_billed_driver(driver: Option<&str>) -> bool {
    driver == Some(DRIVER_SLUG_KIRO)
}

/// Whether a run is credit-billed (driver is Kiro, or credits were recorded
/// without provider token classes).
pub fn is_credit_billed_run(driver: Option<&str>, tokens: RunTokens, has_provider_credits: bool) -> bool {
    is_credit_billed_driver(driver) || (has_provider_credits && !tokens.is_measured())
}

/// Whether a USD unpriceable cause is a deliberate driver-billing exclusion
/// rather than a missing rate-table entry or incomplete token capture.
pub fn is_driver_unpriced_cause(cause: &str) -> bool {
    cause == cause::CREDIT_BILLED_UNPRICED
}

/// Strips the default token-absence sentinel on credit-billed runs while
/// preserving real capture errors (e.g. unreadable transcripts).
pub fn effective_usage_unavailable(usage_unavailable: Option<&str>, credit_billed: bool) -> Option<&str> {
    usage_unavailable.filter(|reason| !(credit_billed && *reason == DEFAULT_NO_TOKEN_USAGE_REASON))
}

/// Value used for "no value" in every dimension, so filters can name it.
pub const NONE_VALUE: &str = "(none)";

pub(crate) const SYNTHETIC_MODEL: &str = "<synthetic>";

/// CLI harness identifiers, matching `DriverDescriptor::harness` in the
/// driver registry. Multiple routable slugs can share one harness.
pub const HARNESS_CLAUDE: &str = "claude";
pub const HARNESS_CODEX: &str = "codex";
pub const HARNESS_GROK: &str = "grok";
pub const HARNESS_AGY: &str = "agy";
pub const HARNESS_KIRO: &str = "kiro";
pub const HARNESS_OPENCODE: &str = "opencode";

/// The CLI harness a driver slug runs on. Unknown slugs are their own
/// harness, which is the registry's default for a new driver.
pub fn harness_for_driver(driver: &str) -> &str {
    match driver {
        DRIVER_SLUG_CLAUDE => HARNESS_CLAUDE,
        DRIVER_SLUG_CODEX => HARNESS_CODEX,
        DRIVER_SLUG_GROK => HARNESS_GROK,
        DRIVER_SLUG_AGY | DRIVER_SLUG_AGY_3P => HARNESS_AGY,
        DRIVER_SLUG_KIRO => HARNESS_KIRO,
        DRIVER_SLUG_BEDROCK | DRIVER_SLUG_OPENROUTER => HARNESS_OPENCODE,
        other => other,
    }
}

/// Human-readable label for a [`harness_for_driver`] value.
pub fn harness_label(harness: &str) -> &str {
    match harness {
        HARNESS_CLAUDE => "Claude Code",
        HARNESS_CODEX => "Codex",
        HARNESS_GROK => "Grok",
        HARNESS_AGY => "Antigravity",
        HARNESS_KIRO => "Kiro",
        HARNESS_OPENCODE => "OpenCode",
        other => other,
    }
}

/// Model-vendor identifiers for the `model_vendor` usage dimension.
pub const MODEL_VENDOR_ANTHROPIC: &str = "anthropic";
pub const MODEL_VENDOR_OPENAI: &str = "openai";
pub const MODEL_VENDOR_GOOGLE: &str = "google";
pub const MODEL_VENDOR_XAI: &str = "xai";
pub const MODEL_VENDOR_DEEPSEEK: &str = "deepseek";
pub const MODEL_VENDOR_AMAZON: &str = "amazon";
pub const MODEL_VENDOR_MOONSHOT: &str = "moonshot";
pub const MODEL_VENDOR_ZHIPU: &str = "zhipu";
pub const MODEL_VENDOR_ALIBABA: &str = "alibaba";
pub const MODEL_VENDOR_META: &str = "meta";
pub const MODEL_VENDOR_MISTRAL: &str = "mistral";
pub const MODEL_VENDOR_OTHER: &str = "other";

fn has_family(lower: &str, family: &str) -> bool {
    lower == family || lower.strip_prefix(family).is_some_and(|rest| rest.starts_with('-'))
}

/// The vendor of an observed model id. Family aliases (`opus`, `sonnet`, …)
/// are classified too, because a launch record can carry the alias instead
/// of a versioned id. Unknown models are `other`, never guessed.
pub fn model_vendor(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    let claude_alias = ["opus", "sonnet", "haiku", "fable"]
        .into_iter()
        .any(|family| has_family(&lower, family));
    if lower.contains("claude") || claude_alias {
        return MODEL_VENDOR_ANTHROPIC;
    }
    let openai_o_series = lower
        .strip_prefix('o')
        .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()));
    if lower.contains("gpt") || lower.contains("codex") || openai_o_series {
        return MODEL_VENDOR_OPENAI;
    }
    if lower.contains("gemini") {
        return MODEL_VENDOR_GOOGLE;
    }
    if lower.contains("grok") {
        return MODEL_VENDOR_XAI;
    }
    if lower.contains("deepseek") {
        return MODEL_VENDOR_DEEPSEEK;
    }
    if lower.contains("amazon") || lower.contains("ergo") {
        return MODEL_VENDOR_AMAZON;
    }
    if lower.contains("kimi") || lower.contains("moonshot") {
        return MODEL_VENDOR_MOONSHOT;
    }
    if lower.contains("glm") || lower.contains("zhipu") {
        return MODEL_VENDOR_ZHIPU;
    }
    if lower.contains("qwen") {
        return MODEL_VENDOR_ALIBABA;
    }
    if lower.contains("llama") {
        return MODEL_VENDOR_META;
    }
    if lower.contains("mistral") || lower.contains("mixtral") {
        return MODEL_VENDOR_MISTRAL;
    }
    MODEL_VENDOR_OTHER
}

/// Human-readable label for a [`model_vendor`] value.
pub fn model_vendor_label(vendor: &str) -> &'static str {
    match vendor {
        MODEL_VENDOR_ANTHROPIC => "Anthropic",
        MODEL_VENDOR_OPENAI => "OpenAI",
        MODEL_VENDOR_GOOGLE => "Google",
        MODEL_VENDOR_XAI => "xAI",
        MODEL_VENDOR_DEEPSEEK => "DeepSeek",
        MODEL_VENDOR_AMAZON => "Amazon",
        MODEL_VENDOR_MOONSHOT => "Moonshot AI",
        MODEL_VENDOR_ZHIPU => "Zhipu AI",
        MODEL_VENDOR_ALIBABA => "Alibaba",
        MODEL_VENDOR_META => "Meta",
        MODEL_VENDOR_MISTRAL => "Mistral AI",
        _ => "Other",
    }
}

/// The token classes a USD estimate is made from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct PricedTokens {
    pub input: i64,
    pub output: i64,
    pub cache_creation: i64,
    pub cache_creation_5m: Option<i64>,
    pub cache_creation_1h: Option<i64>,
    pub cache_read: i64,
    /// Recorded peak prompt (or first prompt if peak is unavailable), never
    /// cumulative input. Selecting one tier for a run is an approximation.
    pub prompt_tokens: Option<i64>,
    /// `true` when `cache_creation` was not reported and was treated as zero
    /// for the pricing formula only. Stored token columns stay NULL.
    #[builder(default)]
    pub cache_creation_unreported: bool,
}

/// Disclosures carried unchanged through run caveats and aggregate reports.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PricingNotes {
    pub context: Option<&'static str>,
    pub proxy: Option<&'static str>,
    pub subscription: bool,
    pub unreported_cache_write: Option<&'static str>,
    pub metered: Option<&'static str>,
}

impl PricingNotes {
    pub fn iter(self) -> impl Iterator<Item = (&'static str, &'static str)> {
        [
            self.context.map(|s| ("context_price_tier", s)),
            self.proxy.map(|s| ("model_price_proxy", s)),
            self.subscription
                .then_some(("subscription_estimate", "API-equivalent estimate (subscription driver)")),
            self.unreported_cache_write.map(|s| ("unreported_cache_write", s)),
            self.metered.map(|s| ("metered_usage", s)),
        ]
        .into_iter()
        .flatten()
    }
}

/// One run's USD estimate plus whether non-zero cache-write tokens used the
/// short-retention fallback rate (Claude 5m / OpenAI 30m).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsdEstimateResult {
    pub usd: f64,
    pub unsplit_cache_write: bool,
    pub notes: PricingNotes,
}

/// Prices one run. Implemented by the engine over its rate table; kept behind
/// a trait so this crate does not depend on the (much larger) crate that owns
/// the table. Returns `None` when the model has no complete price.
pub trait UsdEstimator {
    fn estimate_usd(&self, model: &str, tokens: PricedTokens) -> Option<f64>;

    /// Detailed estimate carrying whether non-zero cache-write tokens fell
    /// back to the short-retention `cache_write` rate (Claude 5m / OpenAI 30m)
    /// because the run recorded no lifetime split or the model has no 1h rate.
    fn estimate_usd_detailed(&self, model: &str, tokens: PricedTokens) -> Option<UsdEstimateResult> {
        let usd = self.estimate_usd(model, tokens)?;
        let unsplit_cache_write =
            tokens.cache_creation > 0 && (tokens.cache_creation_5m.is_none() || tokens.cache_creation_1h.is_none());
        Some(UsdEstimateResult {
            usd,
            unsplit_cache_write,
            notes: PricingNotes::default(),
        })
    }
}

impl<F: Fn(&str, PricedTokens) -> Option<f64>> UsdEstimator for F {
    fn estimate_usd(&self, model: &str, tokens: PricedTokens) -> Option<f64> {
        self(model, tokens)
    }
}

/// One run with everything the builders derive from it.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct RunFacts<'a> {
    pub experiment_arms: Option<boss_feature_flags::ExperimentArmSet>,
    pub experiment_arm: String,
    pub pipeline_stage: &'static str,
    pub end_reason: EndReason,
    pub rec: &'a UsageRunRecord,
    pub coverage: RunCoverage,
    pub convention: InputConvention,
    pub spend_class: SpendClass,
    pub usd: UsdOutcome,
    #[builder(default)]
    pub caveats: Vec<UsageCaveat>,
    /// Distinct implementation execution ids on the same work item whose active
    /// interval overlapped this execution's active interval.
    #[builder(default)]
    pub overlapping_executions: Vec<String>,
    pub task: Option<&'a UsageTaskRecord>,
    pub driver: Option<&'a str>,
    pub tool_calls: Option<RunToolCalls>,
}

impl RunFacts<'_> {
    pub(crate) fn select_experiment(mut self, experiment: Option<&str>) -> Self {
        if let Some(key) = experiment {
            self.experiment_arm = crate::dimensions::arm_value(self.experiment_arms.as_ref(), key).to_owned();
        }
        self
    }

    /// Whether this run is billed in provider credits (for example Kiro) rather
    /// than provider tokens.
    pub(crate) fn is_credit_billed(&self) -> bool {
        is_credit_billed_run(self.driver, run_tokens(self.rec), self.rec.provider_credits.is_some())
    }

    /// This run as the shared accumulator sees it.
    pub(crate) fn sample(&self) -> RunSample<'_> {
        let credit_billed = self.is_credit_billed();
        RunSample {
            tokens: run_tokens(self.rec),
            agent_active_ms: self.rec.agent_active_ms,
            usage_unavailable: effective_usage_unavailable(self.rec.usage_unavailable.as_deref(), credit_billed),
            usd: self.usd,
            convention: self.convention,
            credit_billed,
            provider_credits: self.rec.provider_credits.as_ref(),
        }
    }

    /// Whether this run is a token-measurement unit. Event-only coordinator
    /// slices carry compaction or inbound counts and no tokens; they still
    /// fold into the coordinator context summary and are listed as run rows,
    /// but they are not unmeasured runs.
    pub(crate) fn contributes_token_coverage(&self) -> bool {
        !is_event_only_coordinator_slice(self.rec)
    }

    /// This run as the call-statistics accumulator sees it.
    pub(crate) fn calls(&self) -> RunCalls {
        let tokens = run_tokens(self.rec);
        let known_tokens = match self.convention {
            InputConvention::Net | InputConvention::Gross => tokens.is_measured().then(|| tokens.known_total()),
            InputConvention::Unknown => None,
        };
        // A coordinator slice is an hour of one session, not a run: its peak
        // and compactions are reduced per session and day by
        // `coordinator_context`, and must not enter the per-run medians and
        // compacted-run counts that describe worker runs.
        let coordinator = is_coordinator_usage_kind(&self.rec.execution_kind);
        RunCalls {
            rounds: self.rec.rounds,
            known_tokens,
            first_call_context: self.rec.first_call_context_tokens,
            peak_context: self.rec.peak_context_tokens.filter(|_| !coordinator),
            compactions: self.rec.compactions.filter(|_| !coordinator),
        }
    }
}

/// What classification needs from the request.
pub(crate) struct ClassifyContext<'a> {
    pub capture_start_epoch_s: i64,
    pub pricer: Option<&'a dyn UsdEstimator>,
}

/// Classifies the fields needed for filtering, dimension counts and grouping.
/// Pricing and caveat generation are deferred to [`finalize_kept`] so runs
/// dropped by filters or the run cap do not pay for them.
pub(crate) fn classify<'a>(rec: &'a UsageRunRecord, task: Option<&'a UsageTaskRecord>) -> RunFacts<'a> {
    let driver = rec.driver.slug();
    let coverage = run_coverage(rec);
    let convention = input_convention(driver);
    let arms = rec
        .experiment_arms
        .as_deref()
        .and_then(|s| boss_feature_flags::ExperimentArmSet::decode(s).ok());
    let tool_calls = rec.tool_calls_json.as_deref().and_then(RunToolCalls::decode_json);
    let end_reason = classify_end_reason(EndReasonInput {
        execution_status: &rec.execution_status,
        run_done_outcome: rec.execution_run_done_outcome.as_deref(),
        error_text: rec.execution_error_text.as_deref(),
        abandon_reason: rec.execution_abandon_reason.as_deref(),
        execution_started: rec.execution_started_at_epoch_s.is_some(),
        launch_failed: rec.execution_launch_failed,
    });
    RunFacts::builder()
        .experiment_arm(arms.as_ref().map_or_else(|| "not_recorded".to_owned(), |a| a.encode()))
        .maybe_experiment_arms(arms)
        .pipeline_stage(crate::dimensions::pipeline_stage(
            &rec.execution_kind,
            rec.review_member_role.as_deref(),
            task,
        ))
        .end_reason(end_reason)
        .rec(rec)
        .coverage(coverage)
        .convention(convention)
        .spend_class(spend_class(&rec.execution_kind))
        .usd(UsdOutcome::NotRequested)
        .maybe_task(task)
        .maybe_driver(driver)
        .maybe_tool_calls(tool_calls)
        .build()
}

/// Detect implementation executions whose active interval `[started_at, finished_at)`
/// overlaps another live implementation execution on the same `work_item_id`,
/// and annotate every run of each overlapping execution.
///
/// Never-started executions (`execution_started_at_epoch_s == None`) and
/// non-implementation execution kinds (reviews, guides, design, overhead) are
/// excluded. Only live statuses with no finish time are open-ended (`+∞`). Back-to-back sequential executions where one finishes at the
/// exact second another starts do not overlap (`start_a < end_b && start_b < end_a`).
pub(crate) fn mark_overlapping_executions(runs: &mut [RunFacts<'_>]) {
    #[derive(Clone, Copy)]
    struct Interval {
        start: i64,
        end: Option<i64>,
    }

    let mut by_work_item: HashMap<&str, BTreeMap<&str, Interval>> = HashMap::new();
    for facts in runs.iter() {
        if facts.spend_class != SpendClass::Implementation {
            continue;
        }
        let item = by_work_item.entry(facts.rec.work_item_id.as_str()).or_default();
        for peer in &facts.rec.execution_peers {
            if peer
                .finished_at_epoch_s
                .is_none_or(|end| end >= peer.started_at_epoch_s)
            {
                item.insert(
                    peer.execution_id.as_str(),
                    Interval {
                        start: peer.started_at_epoch_s,
                        end: peer.finished_at_epoch_s,
                    },
                );
            }
        }
        let Some(start) = facts.rec.execution_started_at_epoch_s else {
            continue;
        };
        let end = facts.rec.execution_finished_at_epoch_s;
        if end.is_none() && !matches!(facts.rec.execution_status.as_str(), "running" | "waiting_human") {
            continue;
        }
        if end.is_some_and(|finish| finish < start) {
            continue;
        }
        by_work_item
            .entry(facts.rec.work_item_id.as_str())
            .or_default()
            .entry(facts.rec.execution_id.as_str())
            .or_insert(Interval { start, end });
    }

    let mut overlaps: HashMap<String, BTreeSet<String>> = HashMap::new();
    for executions in by_work_item.values() {
        if executions.len() < 2 {
            continue;
        }
        let entries: Vec<(&str, Interval)> = executions.iter().map(|(&id, &iv)| (id, iv)).collect();
        for i in 0..entries.len() {
            let (id_a, a) = entries[i];
            for &(id_b, b) in &entries[(i + 1)..] {
                let a_before_b_end = b.end.is_none_or(|end_b| a.start < end_b);
                let b_before_a_end = a.end.is_none_or(|end_a| b.start < end_a);
                if a_before_b_end && b_before_a_end {
                    overlaps.entry(id_a.to_owned()).or_default().insert(id_b.to_owned());
                    overlaps.entry(id_b.to_owned()).or_default().insert(id_a.to_owned());
                }
            }
        }
    }

    if overlaps.is_empty() {
        return;
    }
    for facts in runs.iter_mut() {
        if let Some(peers) = overlaps.get(facts.rec.execution_id.as_str()) {
            facts.overlapping_executions = peers.iter().cloned().collect();
        }
    }
}

/// Populates pricing and caveats on a run that survived filtering and the cap.
pub(crate) fn finalize_kept(facts: &mut RunFacts<'_>, ctx: &ClassifyContext<'_>) {
    price_if_requested(facts, ctx);
    facts.caveats = caveats(facts, ctx);
}

/// Prices a run when the caller requested USD. The series path uses this
/// without attaching per-run caveat detail strings.
pub(crate) fn price_if_requested(facts: &mut RunFacts<'_>, ctx: &ClassifyContext<'_>) {
    facts.usd = price_run(facts.rec, facts.driver, ctx.pricer);
}

/// The execution kind's spend class. The match is exhaustive over
/// [`ExecutionKind`], so a new kind fails to compile here until someone
/// decides which class it belongs to.
pub fn spend_class(kind: &str) -> SpendClass {
    if is_coordinator_usage_kind(kind) || crate::dimensions::is_utility_call_kind(kind) {
        return SpendClass::Overhead;
    }
    let Ok(kind) = kind.parse::<ExecutionKind>() else {
        return SpendClass::Unclassified;
    };
    match kind {
        ExecutionKind::TaskImplementation
        | ExecutionKind::ChoreImplementation
        | ExecutionKind::RevisionImplementation
        | ExecutionKind::InvestigationImplementation
        | ExecutionKind::CiRemediation
        | ExecutionKind::ConflictResolution => SpendClass::Implementation,
        ExecutionKind::ProjectDesign | ExecutionKind::ProductDesign => SpendClass::Design,
        ExecutionKind::PrReview
        | ExecutionKind::PrReviewGuide
        | ExecutionKind::AutomationTriage
        | ExecutionKind::AnswerAgent
        | ExecutionKind::Progression => SpendClass::Overhead,
    }
}

/// How a driver's token classes read once [`normalise_run_tokens`] has been
/// applied: whether `input` excludes cache reads (`Net`). Every driver the
/// engine runs reports (or is normalised to) net, so a sum of the four classes
/// counts each token once. No driver maps to `Gross`; the variant remains on the
/// wire enum so older peers can decode it. See `tools/boss/docs/run-token-usage.md`.
pub fn input_convention(driver: Option<&str>) -> InputConvention {
    match driver {
        Some(
            DRIVER_SLUG_CLAUDE
            | DRIVER_SLUG_GROK
            | DRIVER_SLUG_AGY
            | DRIVER_SLUG_AGY_3P
            | DRIVER_SLUG_CODEX
            | DRIVER_SLUG_BEDROCK
            | DRIVER_SLUG_OPENROUTER,
        ) => InputConvention::Net,
        _ => InputConvention::Unknown,
    }
}

/// Whether the driver's stored `input_tokens` already includes its cache
/// reads. Codex's provider input is gross. Bedrock preserves that storage
/// convention across both its legacy Codex and opencode harnesses; the latter
/// adds cache reads at persistence and this function removes them for reports.
/// OpenRouter shares the opencode harness and is stored the same way.
fn stores_gross_input(driver: Option<&str>) -> bool {
    matches!(
        driver,
        Some(DRIVER_SLUG_CODEX | DRIVER_SLUG_BEDROCK | DRIVER_SLUG_OPENROUTER)
    )
}

/// The run's stored token classes on the net convention, so summing the four
/// classes counts every token once.
///
/// Codex stores the provider's gross `input_tokens`, which contains the cached
/// reads also stored in `cache_read_tokens`; subtracting them leaves the fresh
/// input. Done here, at read time, rather than at ingest so historical rows are
/// corrected without a data migration and the verbatim provider figures stay in
/// the database. When either figure is unreported the other is left as is: the
/// run's coverage already marks it partial. Every cost and usage figure derives
/// its tokens through this function.
pub fn normalise_run_tokens(driver: Option<&str>, tokens: RunTokens) -> RunTokens {
    if !stores_gross_input(driver) {
        return tokens;
    }
    match (tokens.input, tokens.cache_read) {
        (Some(input), Some(cached)) => RunTokens {
            input: Some((input - cached).max(0)),
            ..tokens
        },
        _ => tokens,
    }
}

pub(crate) fn run_tokens(rec: &UsageRunRecord) -> RunTokens {
    normalise_run_tokens(
        rec.driver.slug(),
        RunTokens {
            input: rec.input_tokens,
            output: rec.output_tokens,
            cache_creation: rec.cache_creation_tokens,
            cache_read: rec.cache_read_tokens,
        },
    )
}

/// Measurement state, matching `CostMeasurement`'s own counting: a run is
/// measured when any class is present, zero when all four are exactly zero,
/// and partial when it is measured but a class is NULL.
pub fn run_coverage(rec: &UsageRunRecord) -> RunCoverage {
    run_tokens(rec).coverage()
}

/// A coordinator hour that recorded only events (a compaction or an inbound
/// turn) and no model call. Capture writes every token class NULL, rounds
/// NULL and `usage_unavailable` NULL; the slice exists so the event is not
/// dropped. It is not a token-measurement unit.
pub(crate) fn is_event_only_coordinator_slice(rec: &UsageRunRecord) -> bool {
    is_coordinator_usage_kind(&rec.execution_kind)
        && rec.rounds.is_none()
        && rec.input_tokens.is_none()
        && rec.output_tokens.is_none()
        && rec.cache_creation_tokens.is_none()
        && rec.cache_read_tokens.is_none()
        && rec.usage_unavailable.is_none()
        && (rec.compactions.is_some() || rec.inbound_turns.is_some())
}

/// The run's token classes, `None` when unmeasured.
pub(crate) fn token_classes(rec: &UsageRunRecord, coverage: RunCoverage) -> Option<TokenClasses> {
    let tokens = run_tokens(rec);
    (coverage != RunCoverage::Unmeasured).then_some(TokenClasses {
        input: tokens.input,
        output: tokens.output,
        cache_creation: tokens.cache_creation,
        cache_creation_5m: rec.cache_creation_5m_tokens,
        cache_creation_1h: rec.cache_creation_1h_tokens,
        cache_read: tokens.cache_read,
    })
}

/// The sum of the classes the run reported, `None` when it reported none.
/// Never coalesces an unreported class to zero: a partial run's figure is a
/// floor and the run's coverage says so.
pub(crate) fn known_total(rec: &UsageRunRecord, coverage: RunCoverage) -> Option<i64> {
    (coverage != RunCoverage::Unmeasured).then(|| run_tokens(rec).known_total())
}

/// Tokens and model a rate lookup can use, or the first cause that blocks
/// pricing. Success means the estimator can be called: every class the driver
/// provides is present. A cache-write class the driver does not provide is
/// left out of the formula and disclosed, never stored as zero.
pub(crate) fn priceable_tokens<'a>(
    driver: Option<&str>,
    tokens: RunTokens,
    run_model: Option<&'a str>,
    cache_creation_5m: Option<i64>,
    cache_creation_1h: Option<i64>,
) -> Result<(PricedTokens, &'a str), &'static str> {
    // Order matters: the first rule that applies is the reported cause.
    // Check credit-billed drivers before token coverage: Kiro leaves token
    // classes NULL by design and must never be priced with API rates even when
    // its model name matches a priced Claude/OpenAI model.
    if is_credit_billed_driver(driver) {
        return Err(cause::CREDIT_BILLED_UNPRICED);
    }
    if tokens.coverage() == RunCoverage::Unmeasured {
        return Err(cause::UNMEASURED);
    }
    match input_convention(driver) {
        InputConvention::Unknown => return Err(cause::DRIVER_UNKNOWN),
        InputConvention::Gross => return Err(cause::CAPTURE_UNNORMALISED),
        InputConvention::Net => {}
    }
    let cache_creation_unreported =
        class_state(driver, CLASS_CACHE_CREATION, tokens.cache_creation) == ClassState::NotProvided;
    if tokens
        .classes()
        .iter()
        .any(|(class, value)| class_state(driver, class, *value) == ClassState::Missing)
    {
        return Err(cause::TOKENS_INCOMPLETE);
    }
    let Some(model) = run_model else {
        return Err(cause::UNKNOWN_MODEL);
    };
    let (Some(input), Some(output), Some(cache_read)) = (tokens.input, tokens.output, tokens.cache_read) else {
        unreachable!("required token classes were checked complete above");
    };
    Ok((
        PricedTokens {
            input,
            output,
            cache_creation: tokens.cache_creation.unwrap_or(0),
            cache_creation_5m,
            cache_creation_1h,
            cache_read,
            prompt_tokens: None,
            cache_creation_unreported,
        },
        model,
    ))
}

/// Price one run from the shared cause ordering, then a rate lookup. The
/// usage Breakdown and `boss cost` both call this so a row's USD figure and
/// its caveats cannot disagree about whether the run is priceable.
pub fn price_run_tokens(
    driver: Option<&str>,
    tokens: RunTokens,
    run_model: Option<&str>,
    cache_creation_5m: Option<i64>,
    cache_creation_1h: Option<i64>,
    prompt_tokens: Option<i64>,
    pricer: Option<&dyn UsdEstimator>,
) -> UsdOutcome {
    let Some(pricer) = pricer else {
        return UsdOutcome::NotRequested;
    };
    let (mut priced, model) = match priceable_tokens(driver, tokens, run_model, cache_creation_5m, cache_creation_1h) {
        Err(why) => return UsdOutcome::Unpriceable(why),
        Ok(value) => value,
    };
    priced.prompt_tokens = prompt_tokens;
    match pricer.estimate_usd_detailed(model, priced) {
        Some(est) => {
            let mut notes = est.notes;
            notes.subscription = matches!(driver, Some(DRIVER_SLUG_GROK | DRIVER_SLUG_AGY | DRIVER_SLUG_AGY_3P));
            if driver == Some(DRIVER_SLUG_BEDROCK) {
                notes.metered =
                    Some("Amazon Bedrock metered token estimate; Ergo cache writes use 30-minute retention");
            }
            if priced.cache_creation_unreported && notes.unreported_cache_write.is_none() {
                notes.unreported_cache_write = Some("cache writes were not reported by the provider");
            }
            UsdOutcome::Estimate {
                usd: est.usd,
                unsplit_cache_write: est.unsplit_cache_write,
                notes,
            }
        }
        None => UsdOutcome::Unpriceable(cause::UNKNOWN_MODEL),
    }
}

/// Effective model attributed to a run for grouping and pricing: prefers the
/// observed transcript model unless it is empty or `<synthetic>`, falling back
/// to the execution's launch model when known, and preserving `<synthetic>`
/// only when no launch model was recorded.
pub fn effective_run_model<'a>(run_model: Option<&'a str>, execution_model: Option<&'a str>) -> Option<&'a str> {
    run_model
        .filter(|m| !m.is_empty() && *m != SYNTHETIC_MODEL)
        .or_else(|| execution_model.filter(|m| !m.is_empty() && *m != SYNTHETIC_MODEL))
        .or_else(|| run_model.filter(|m| !m.is_empty()))
}

/// Model used for rate-table pricing: replaces `<synthetic>` and a missing
/// observed model with the execution's launch model when known, while a
/// mixed-model run (persisted as [`MIXED_MODEL_SENTINEL`]) stays unpriced so
/// it is never priced at one model's rate.
pub fn priceable_run_model<'a>(run_model: Option<&'a str>, execution_model: Option<&'a str>) -> Option<&'a str> {
    let launch = || execution_model.filter(|em| !em.is_empty() && *em != SYNTHETIC_MODEL);
    match run_model.filter(|m| !m.is_empty()) {
        Some(MIXED_MODEL_SENTINEL) => None,
        Some(m) if m == SYNTHETIC_MODEL => launch().or(Some(m)),
        Some(m) => Some(m),
        None => launch(),
    }
}

pub(crate) fn price_run(rec: &UsageRunRecord, driver: Option<&str>, pricer: Option<&dyn UsdEstimator>) -> UsdOutcome {
    let tokens = run_tokens(rec);
    if pricer.is_some() && is_credit_billed_run(driver, tokens, rec.provider_credits.is_some()) {
        return UsdOutcome::Unpriceable(cause::CREDIT_BILLED_UNPRICED);
    }
    let usd = price_run_tokens(
        driver,
        tokens,
        priceable_run_model(rec.run_model.as_deref(), rec.execution_model.as_deref()),
        rec.cache_creation_5m_tokens,
        rec.cache_creation_1h_tokens,
        rec.peak_context_tokens.or(rec.first_call_context_tokens),
        pricer,
    );
    refine_model_cause(usd, rec.run_model.as_deref(), rec.execution_model.as_deref())
}

/// Fields the per-run caveat predicates read. Shared by the usage Breakdown
/// and `boss cost top` so the same run cannot disagree about its caveats.
#[derive(Clone, Copy, bon::Builder)]
pub struct CaveatInput<'a> {
    pub driver: Option<&'a str>,
    pub execution_kind: &'a str,
    pub run_model: Option<&'a str>,
    pub execution_model: Option<&'a str>,
    pub tokens: RunTokens,
    pub usage_unavailable: Option<&'a str>,
    pub usd: UsdOutcome,
    pub created_at_epoch_s: i64,
    pub capture_start_epoch_s: i64,
    /// Implementation peers whose active interval overlapped this run's.
    /// Empty when the caller has no peer set (cost records do not).
    pub overlapping_executions: Option<&'a [String]>,
    /// Canonical provider credit unit recorded on this run (e.g. `kiro_credit`),
    /// when any credit portion was recorded.
    pub provider_credit_unit: Option<&'a str>,
    /// Projected turn-boundary completeness and host-sleep overlap evidence.
    pub active_timing: Option<&'a RunActiveTiming>,
}

/// Single source of truth for per-run caveat predicates. Detail strings are
/// computed lazily so callers that only need caveat codes (such as
/// `build_usage_series_report`) avoid per-run allocations without duplicating
/// any predicate.
pub(crate) fn visit_run_caveats(
    input: CaveatInput<'_>,
    mut visit: impl FnMut(&'static str, &dyn Fn() -> Option<String>),
) {
    let measured = input.tokens.is_measured();
    let overlapping = input.overlapping_executions.unwrap_or(&[]);

    if input.created_at_epoch_s < input.capture_start_epoch_s {
        visit(caveat::PRE_CAPTURE, &|| None);
    }
    if input.driver.is_none() {
        visit(caveat::DRIVER_NOT_RECORDED, &|| None);
    }
    if measured
        && input.driver == Some(DRIVER_SLUG_CLAUDE)
        && !is_coordinator_usage_kind(input.execution_kind)
        && !crate::dimensions::is_utility_call_kind(input.execution_kind)
    {
        visit(caveat::SUBAGENTS_EXCLUDED, &|| None);
    }
    if input.run_model == Some(SYNTHETIC_MODEL) {
        visit(caveat::SYNTHETIC_MODEL, &|| input.execution_model.map(str::to_owned));
    }
    if input.run_model == Some(MIXED_MODEL_SENTINEL) {
        visit(caveat::MODEL_MIXED, &|| None);
    }
    if input.run_model.is_none() && input.execution_model.is_some() {
        visit(caveat::MODEL_FROM_LAUNCH_TUPLE, &|| {
            input.execution_model.map(str::to_owned)
        });
    }
    if input.tokens.coverage() == RunCoverage::Partial {
        visit(caveat::TOKENS_PARTIAL, &|| {
            let in_state = |wanted: ClassState| -> Vec<&str> {
                input
                    .tokens
                    .classes()
                    .into_iter()
                    .filter(|(class, value)| class_state(input.driver, class, *value) == wanted)
                    .map(|(class, _)| class)
                    .collect()
            };
            let (missing, not_provided) = (in_state(ClassState::Missing), in_state(ClassState::NotProvided));
            let mut parts = Vec::new();
            if !missing.is_empty() {
                parts.push(format!("not reported: {}", missing.join(", ")));
            }
            if !not_provided.is_empty() {
                parts.push(format!("not provided by driver: {}", not_provided.join(", ")));
            }
            Some(parts.join("; "))
        });
    }
    let credit_billed = is_credit_billed_run(input.driver, input.tokens, input.provider_credit_unit.is_some());
    if credit_billed {
        let unit = input.provider_credit_unit;
        visit(caveat::CREDIT_BILLED, &|| unit.map(str::to_owned));
    }
    if let Some(reason) = effective_usage_unavailable(input.usage_unavailable, credit_billed) {
        visit(caveat::USAGE_UNAVAILABLE, &|| Some(reason.to_owned()));
    }
    if !overlapping.is_empty() {
        visit(caveat::OVERLAPPING_EXECUTION, &|| Some(overlapping.join(", ")));
    }
    if let Some(timing) = input.active_timing {
        if timing.turns_incomplete > 0 || timing.subagents_incomplete {
            visit(caveat::ACTIVE_TURNS_INCOMPLETE, &|| {
                let mut parts = Vec::new();
                if timing.turns_incomplete > 0 {
                    parts.push(format!("{} incomplete/untimed turn(s)", timing.turns_incomplete));
                }
                if timing.subagents_incomplete {
                    parts.push("subagent transcripts unreadable".to_owned());
                }
                Some(format!("{}; active time is a lower bound", parts.join(", ")))
            });
        }
        match timing.sleep_overlap {
            ActiveSleepOverlap::Confirmed => {
                visit(caveat::ACTIVE_SLEEP_OVERLAP, &|| {
                    Some(format!(
                        "{} of {} measured turn(s) overlapped host sleep (provider total unchanged)",
                        timing.turns_sleep_overlap_confirmed, timing.turns_measured
                    ))
                });
            }
            ActiveSleepOverlap::Unknown if timing.turns_measured > 0 => {
                visit(caveat::ACTIVE_SLEEP_UNKNOWN, &|| {
                    let reasons: Vec<&str> = timing.unknown_reasons.iter().map(|r| r.as_str()).collect();
                    if reasons.is_empty() {
                        Some(format!(
                            "sleep overlap unknown for {} of {} measured turn(s)",
                            timing.turns_sleep_overlap_unknown, timing.turns_measured
                        ))
                    } else {
                        Some(format!(
                            "sleep overlap unknown for {} of {} measured turn(s): {}",
                            timing.turns_sleep_overlap_unknown,
                            timing.turns_measured,
                            reasons.join(", ")
                        ))
                    }
                });
            }
            ActiveSleepOverlap::Clean | ActiveSleepOverlap::Unknown => {}
        }
    }
    match input.usd {
        UsdOutcome::Estimate {
            unsplit_cache_write,
            notes,
            ..
        } => {
            visit(caveat::ESTIMATE_ONLY, &|| None);
            for (code, detail) in notes.iter() {
                visit(code, &|| Some(detail.to_owned()));
            }
            if unsplit_cache_write {
                visit(caveat::UNSPLIT_CACHE_WRITE, &|| None);
            }
        }
        UsdOutcome::Unpriceable(why) if is_model_cause(why) => {
            visit(caveat::UNPRICED_MODEL, &|| {
                Some(pricing_gap_label(
                    why,
                    priceable_run_model(input.run_model, input.execution_model),
                ))
            });
        }
        UsdOutcome::Unpriceable(_) | UsdOutcome::NotRequested => {}
    }
}

/// Allocate caveat codes and details for one run from the shared predicates.
pub fn run_caveats(input: CaveatInput<'_>) -> Vec<UsageCaveat> {
    let mut out = Vec::new();
    visit_run_caveats(input, |code, detail| {
        out.push(UsageCaveat {
            code: code.to_owned(),
            detail: detail(),
        });
    });
    out
}

fn visit_caveats(
    facts: &RunFacts<'_>,
    ctx: &ClassifyContext<'_>,
    visit: impl FnMut(&'static str, &dyn Fn() -> Option<String>),
) {
    let rec = facts.rec;
    visit_run_caveats(
        CaveatInput::builder()
            .maybe_driver(facts.driver)
            .execution_kind(rec.execution_kind.as_str())
            .maybe_run_model(rec.run_model.as_deref())
            .maybe_execution_model(rec.execution_model.as_deref())
            .tokens(run_tokens(rec))
            .maybe_usage_unavailable(rec.usage_unavailable.as_deref())
            .usd(facts.usd)
            .created_at_epoch_s(rec.run_created_at_epoch_s)
            .capture_start_epoch_s(ctx.capture_start_epoch_s)
            .overlapping_executions(facts.overlapping_executions.as_slice())
            .maybe_provider_credit_unit(rec.provider_credits.as_ref().map(|credits| credits.unit.as_str()))
            .maybe_active_timing(rec.active_timing.as_ref())
            .build(),
        visit,
    );
}

fn caveats(facts: &RunFacts<'_>, ctx: &ClassifyContext<'_>) -> Vec<UsageCaveat> {
    let mut out = Vec::new();
    visit_caveats(facts, ctx, |code, detail| {
        out.push(UsageCaveat {
            code: code.to_owned(),
            detail: detail(),
        });
    });
    out
}

/// The label a run's USD gap is reported under.
pub(crate) fn gap_label(rec: &UsageRunRecord, why: &str) -> String {
    pricing_gap_label(
        why,
        priceable_run_model(rec.run_model.as_deref(), rec.execution_model.as_deref()),
    )
}

/// Fields a dimension reads. Built from a run, from an execution (latest-run
/// model/host, aggregated coverage) or from a completed task (representative
/// run), so group keys and labels cannot drift across those grains.
#[derive(Clone, Copy, bon::Builder)]
pub(crate) struct DimensionSource<'a> {
    pub cost_attribution: Option<&'a boss_protocol::CostAttribution>,
    pub experiment_arm: Option<&'a str>,
    pub pipeline_stage: Option<&'a str>,
    pub end_reason: Option<EndReason>,
    pub task: Option<&'a UsageTaskRecord>,
    pub execution_kind: Option<&'a str>,
    pub execution_status: Option<&'a str>,
    pub execution_effort: Option<&'a str>,
    pub execution_effort_value: Option<&'a str>,
    pub execution_effort_source: Option<&'a str>,
    pub execution_model: Option<&'a str>,
    pub driver: Option<&'a str>,
    pub driver_source: DriverSource,
    pub run_model: Option<&'a str>,
    pub coverage: Option<RunCoverage>,
    pub host_id: Option<&'a str>,
    pub spend_class: Option<SpendClass>,
}

impl<'a> DimensionSource<'a> {
    pub(crate) fn from_run(facts: &'a RunFacts<'a>) -> Self {
        Self {
            cost_attribution: Some(&facts.rec.cost_attribution),
            experiment_arm: Some(&facts.experiment_arm),
            pipeline_stage: Some(facts.pipeline_stage),
            end_reason: Some(facts.end_reason),
            task: facts.task,
            execution_kind: Some(facts.rec.execution_kind.as_str()),
            execution_status: Some(facts.rec.execution_status.as_str()),
            execution_effort: facts.rec.execution_effort.as_deref(),
            execution_effort_value: facts.rec.execution_effort_value.as_deref(),
            execution_effort_source: facts.rec.execution_effort_source.as_deref(),
            execution_model: facts.rec.execution_model.as_deref(),
            driver: facts.driver,
            driver_source: facts.rec.driver.source(),
            run_model: facts.rec.run_model.as_deref(),
            coverage: Some(facts.coverage),
            host_id: Some(facts.rec.run_host_id.as_str()),
            spend_class: Some(facts.spend_class),
        }
    }
}

/// A run's value for a dimension: the machine value filters match on, and the
/// label a client shows. Both are borrowed so scanning the window for filter
/// counts and grouping allocates nothing per run.
pub(crate) fn dimension_value<'a>(facts: &'a RunFacts<'a>, dimension: UsageDimension) -> (&'a str, &'a str) {
    dimension_value_of(&DimensionSource::from_run(facts), dimension)
}

pub(crate) fn dimension_value_of<'a>(src: &DimensionSource<'a>, dimension: UsageDimension) -> (&'a str, &'a str) {
    let same = |value: &'a str| (value, value);
    let none = |label: &'static str| (NONE_VALUE, label);
    match dimension {
        UsageDimension::Product => match src.task {
            Some(task) => (
                task.product_id.as_str(),
                task.product_name.as_deref().unwrap_or(task.product_id.as_str()),
            ),
            None => none("(no task)"),
        },
        UsageDimension::Project => match src
            .task
            .and_then(|task| task.project_id.as_deref().map(|id| (id, task)))
        {
            Some((id, task)) => (id, task.project_name.as_deref().unwrap_or(id)),
            None => none("(no project)"),
        },
        UsageDimension::TaskKind => src
            .task
            .map_or_else(|| none("(no task)"), |task| same(task.kind.as_str())),
        UsageDimension::ExecutionKind => match src.execution_kind.filter(|kind| !kind.is_empty()) {
            Some(kind) if is_coordinator_usage_kind(kind) => (kind, coordinator_usage_kind_label(kind)),
            Some(kind) => same(kind),
            None => none("(none)"),
        },
        UsageDimension::SpendClass => src
            .spend_class
            .map_or_else(|| none("(none)"), |class| same(class.as_str())),
        UsageDimension::Driver => src.driver.map_or_else(|| none("not recorded"), same),
        UsageDimension::Harness => src.driver.map_or_else(
            || none("not recorded"),
            |driver| {
                let harness = harness_for_driver(driver);
                (harness, harness)
            },
        ),
        UsageDimension::Model => {
            effective_run_model(src.run_model, src.execution_model).map_or_else(|| none("(no model recorded)"), same)
        }
        UsageDimension::ModelVendor => match effective_run_model(src.run_model, src.execution_model) {
            Some(model) => {
                let vendor = model_vendor(model);
                (vendor, vendor)
            }
            None => none("(no model recorded)"),
        },
        UsageDimension::Effort => src
            .execution_effort
            .or(src.task.and_then(|task| task.effort_level.as_deref()))
            .map_or_else(|| none("(none)"), same),
        UsageDimension::EffortValue => match src.execution_effort_value {
            Some(value) => same(value),
            None if src.execution_effort_source == Some(EFFORT_SOURCE_NO_KNOB) => {
                (REPORTED_EFFORT_NONE, REPORTED_EFFORT_NONE)
            }
            None => none("unknown"),
        },
        UsageDimension::EffortSource => src.execution_effort_source.map_or_else(|| none("unknown"), same),
        UsageDimension::Reasoning => src
            .task
            .and_then(|task| task.reasoning.as_deref())
            .map_or_else(|| none("(none)"), same),
        UsageDimension::TaskStatus => src
            .task
            .map_or_else(|| none("(no task)"), |task| same(task.status.as_str())),
        UsageDimension::ExecutionStatus => src
            .execution_status
            .filter(|status| !status.is_empty())
            .map_or_else(|| none("(none)"), same),
        UsageDimension::EndReason => src
            .end_reason
            .map_or_else(|| none("(none)"), |reason| (reason.value, reason.label)),
        UsageDimension::Coverage => src
            .coverage
            .map_or_else(|| none("(no runs)"), |coverage| same(coverage.as_str())),
        UsageDimension::ExperimentArm => same(src.experiment_arm.unwrap_or("not_recorded")),
        UsageDimension::PipelineStage => same(src.pipeline_stage.unwrap_or("unclassified")),
        UsageDimension::PrOutcome => src
            .cost_attribution
            .and_then(|a| a.pr_outcome.as_deref())
            .map_or_else(|| none("unknown"), same),
        UsageDimension::ReviewRound => src
            .cost_attribution
            .and_then(|a| a.review_round)
            .map_or_else(|| none("unattributed"), |r| same(r.as_str())),
        UsageDimension::ReviewBatchOutcome => src
            .cost_attribution
            .and_then(|a| a.review_batch_outcome.as_deref())
            .map_or_else(|| none("unattributed"), same),
        UsageDimension::Host => src.host_id.map_or_else(|| none("(none)"), same),
        UsageDimension::Deleted => src.task.map_or_else(
            || none("(no task)"),
            |task| same(if task.deleted { "true" } else { "false" }),
        ),
        UsageDimension::CreatedVia => src.task.map_or_else(
            || none("(no task)"),
            |task| {
                same(boss_protocol::created_via_origin(
                    task.created_via.as_deref(),
                    &task.name,
                ))
            },
        ),
    }
}

/// Whether a dimension has a recorded (not placeholder) value. Driver uses
/// the launch-tuple source so `dimension_started` tracks when slugs were
/// written on the execution row, not later resolution.
pub(crate) fn has_recorded_dimension(src: &DimensionSource<'_>, dimension: UsageDimension) -> bool {
    match dimension {
        UsageDimension::ExperimentArm => src.experiment_arm.is_some_and(|arm| arm != "not_recorded"),
        UsageDimension::PipelineStage => src.pipeline_stage.is_some_and(|stage| stage != "unclassified"),
        UsageDimension::Driver => src.driver_source == DriverSource::LaunchTuple,
        UsageDimension::Harness => src.driver_source == DriverSource::LaunchTuple,
        UsageDimension::Model => src.run_model.is_some() || src.execution_model.is_some(),
        UsageDimension::ModelVendor => src.run_model.is_some() || src.execution_model.is_some(),
        UsageDimension::Effort => src.execution_effort.is_some(),
        UsageDimension::EffortValue => {
            src.execution_effort_value.is_some() || src.execution_effort_source == Some(EFFORT_SOURCE_NO_KNOB)
        }
        UsageDimension::EffortSource => src.execution_effort_source.is_some(),
        _ => dimension_value_of(src, dimension).0 != NONE_VALUE,
    }
}

/// Latest run by `created_at`, then `run_id`. Shared by execution grouping
/// and completed-task representative selection.
pub(crate) fn latest_run<'a, I>(runs: I) -> Option<&'a RunFacts<'a>>
where
    I: IntoIterator<Item = &'a RunFacts<'a>>,
{
    runs.into_iter().max_by(|a, b| {
        a.rec
            .run_created_at_epoch_s
            .cmp(&b.rec.run_created_at_epoch_s)
            .then_with(|| a.rec.run_id.cmp(&b.rec.run_id))
    })
}

/// Visit each caveat code for a run without allocating per-run detail strings
/// or a temporary `Vec`.
pub(crate) fn for_each_caveat_code(
    facts: &RunFacts<'_>,
    ctx: &ClassifyContext<'_>,
    mut visit: impl FnMut(&'static str),
) {
    visit_caveats(facts, ctx, |code, _| visit(code));
}

/// Measure a precise set of runs with the same normalization, coverage and
/// pricing rules as cost rows. Each caller is responsible for unique run ids.
pub fn measure_runs<'a>(
    runs: impl IntoIterator<Item = &'a UsageRunRecord>,
    pricer: Option<&dyn UsdEstimator>,
) -> boss_protocol::CostMeasurement {
    let mut total = crate::RunFold::default();
    for run in runs {
        let mut facts = classify(run, None);
        facts.usd = price_run(run, facts.driver, pricer);
        if facts.contributes_token_coverage() {
            total.add(&facts.sample());
        }
    }
    total.finish()
}

/// Collect caveat codes without allocating per-run detail strings.
#[cfg(test)]
pub(crate) fn count_caveat_codes(facts: &RunFacts<'_>, ctx: &ClassifyContext<'_>) -> Vec<&'static str> {
    let mut codes = Vec::new();
    for_each_caveat_code(facts, ctx, |code| codes.push(code));
    codes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::RecordedDriver;

    struct FixedPricer;

    impl UsdEstimator for FixedPricer {
        fn estimate_usd(&self, model: &str, _tokens: PricedTokens) -> Option<f64> {
            (model == "claude-sonnet-4").then_some(1.25)
        }
    }

    fn base_run(id: &str, created_at: i64) -> UsageRunRecord {
        UsageRunRecord::builder()
            .run_id(id)
            .run_status("completed")
            .run_created_at_epoch_s(created_at)
            .run_host_id("host-1")
            .execution_id("e1")
            .work_item_id("t1")
            .execution_kind("task_implementation")
            .execution_status("completed")
            .execution_created_at_epoch_s(created_at)
            .build()
    }

    #[test]
    fn priceable_tokens_unpacks_complete_tokens_and_rejects_unknown_drivers() {
        let tokens = RunTokens {
            input: Some(1),
            output: Some(2),
            cache_creation: Some(3),
            cache_read: Some(4),
        };
        assert_eq!(
            priceable_tokens(Some(DRIVER_SLUG_CLAUDE), tokens, Some("claude-sonnet-5"), None, None).err(),
            None
        );
        let (priced, model) = priceable_tokens(
            Some(DRIVER_SLUG_CLAUDE),
            tokens,
            Some("claude-sonnet-5"),
            Some(1),
            Some(2),
        )
        .unwrap();
        assert_eq!(model, "claude-sonnet-5");
        assert_eq!(priced.input, 1);
        assert_eq!(priced.output, 2);
        assert_eq!(priced.cache_creation, 3);
        assert_eq!(priced.cache_read, 4);
        assert_eq!(priced.cache_creation_5m, Some(1));
        assert_eq!(priced.cache_creation_1h, Some(2));
        assert_eq!(
            priceable_tokens(None, tokens, Some("claude-sonnet-5"), None, None),
            Err(cause::DRIVER_UNKNOWN)
        );
        assert!(
            priceable_tokens(
                Some(DRIVER_SLUG_AGY_3P),
                tokens,
                Some("claude-sonnet-5-5-medium"),
                None,
                None
            )
            .is_ok()
        );
        let native = RunTokens {
            input: Some(1),
            output: Some(2),
            cache_creation: None,
            cache_read: Some(4),
        };
        let (priced, _) = priceable_tokens(Some(DRIVER_SLUG_GROK), native, Some("grok-4.6-build"), None, None).unwrap();
        assert_eq!(priced.cache_creation, 0);
        assert!(priced.cache_creation_unreported);
        assert!(
            priceable_tokens(Some(DRIVER_SLUG_AGY), native, Some("gemini-4-neon"), None, None)
                .unwrap()
                .0
                .cache_creation_unreported
        );
        assert!(
            priceable_tokens(Some(DRIVER_SLUG_CODEX), native, Some("gpt-5.6-terra"), None, None)
                .unwrap()
                .0
                .cache_creation_unreported
        );
        assert_eq!(
            priceable_tokens(Some(DRIVER_SLUG_CLAUDE), native, Some("claude-sonnet-5-5"), None, None),
            Err(cause::TOKENS_INCOMPLETE)
        );
    }

    #[test]
    fn count_caveat_codes_matches_caveats_across_every_condition() {
        let capture_start = 1_000;
        let pricer = FixedPricer;
        let ctx = ClassifyContext {
            capture_start_epoch_s: capture_start,
            pricer: Some(&pricer),
        };

        // 1. Pre-capture + driver_not_recorded + model_from_launch_tuple + usage_unavailable
        let mut r_pre = base_run("r_pre", capture_start - 10);
        r_pre.driver = RecordedDriver::Unknown;
        r_pre.execution_model = Some("opus".to_owned());
        r_pre.usage_unavailable = Some("transcript missing".to_owned());

        // 2. Codex tokens_partial (its gross input is normalised, so no input caveat)
        let mut r_codex = base_run("r_codex", capture_start + 10);
        r_codex.driver = RecordedDriver::LaunchTuple(DRIVER_SLUG_CODEX.to_owned());
        r_codex.input_tokens = Some(100);
        r_codex.output_tokens = Some(20);

        // 3. Claude subagents_excluded + estimate_only + unsplit_cache_write (priced USD)
        let mut r_claude_priced = base_run("r_claude_priced", capture_start + 20);
        r_claude_priced.driver = RecordedDriver::LaunchTuple(DRIVER_SLUG_CLAUDE.to_owned());
        r_claude_priced.run_model = Some("claude-sonnet-4".to_owned());
        r_claude_priced.input_tokens = Some(100);
        r_claude_priced.output_tokens = Some(20);
        r_claude_priced.cache_creation_tokens = Some(50);
        r_claude_priced.cache_read_tokens = Some(0);

        // 4. Claude synthetic_model + unpriced_model (unknown model USD)
        let mut r_synthetic = base_run("r_synthetic", capture_start + 30);
        r_synthetic.driver = RecordedDriver::LaunchTuple(DRIVER_SLUG_CLAUDE.to_owned());
        r_synthetic.run_model = Some(SYNTHETIC_MODEL.to_owned());
        r_synthetic.execution_model = Some("sonnet".to_owned());
        r_synthetic.input_tokens = Some(100);
        r_synthetic.output_tokens = Some(20);
        r_synthetic.cache_creation_tokens = Some(0);
        r_synthetic.cache_read_tokens = Some(0);

        let runs = [r_pre, r_codex, r_claude_priced, r_synthetic];
        let mut seen_codes = std::collections::BTreeSet::new();
        for rec in &runs {
            let mut facts = classify(rec, None);
            if rec.run_id == "r_claude_priced" {
                facts.overlapping_executions = vec!["e2".to_owned()];
            }
            price_if_requested(&mut facts, &ctx);
            let from_caveats: Vec<String> = caveats(&facts, &ctx).into_iter().map(|c| c.code).collect();
            let from_codes: Vec<String> = count_caveat_codes(&facts, &ctx)
                .into_iter()
                .map(str::to_owned)
                .collect();
            assert_eq!(from_codes, from_caveats, "caveat code mismatch for {}", rec.run_id);
            seen_codes.extend(from_codes);
        }

        let expected_all: std::collections::BTreeSet<String> = [
            caveat::PRE_CAPTURE,
            caveat::DRIVER_NOT_RECORDED,
            caveat::SUBAGENTS_EXCLUDED,
            caveat::SYNTHETIC_MODEL,
            caveat::MODEL_FROM_LAUNCH_TUPLE,
            caveat::TOKENS_PARTIAL,
            caveat::USAGE_UNAVAILABLE,
            caveat::ESTIMATE_ONLY,
            caveat::UNSPLIT_CACHE_WRITE,
            caveat::UNPRICED_MODEL,
            caveat::OVERLAPPING_EXECUTION,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(seen_codes, expected_all, "parity test must cover every caveat code");
    }

    fn shared_input<'a>(
        rec: &'a UsageRunRecord,
        usd: UsdOutcome,
        capture_start: i64,
        peers: &'a [String],
    ) -> CaveatInput<'a> {
        CaveatInput::builder()
            .maybe_driver(rec.driver.slug())
            .execution_kind(rec.execution_kind.as_str())
            .maybe_run_model(rec.run_model.as_deref())
            .maybe_execution_model(rec.execution_model.as_deref())
            .tokens(run_tokens(rec))
            .maybe_usage_unavailable(rec.usage_unavailable.as_deref())
            .usd(usd)
            .created_at_epoch_s(rec.run_created_at_epoch_s)
            .capture_start_epoch_s(capture_start)
            .overlapping_executions(peers)
            .build()
    }

    #[test]
    fn shared_caveat_api_matches_visit_caveats_including_partial_and_unavailable() {
        let capture_start = 1_000;
        let ctx = ClassifyContext {
            capture_start_epoch_s: capture_start,
            pricer: None,
        };

        let mut partial = base_run("r_partial", capture_start + 10);
        partial.driver = RecordedDriver::LaunchTuple(DRIVER_SLUG_CLAUDE.to_owned());
        partial.input_tokens = Some(10);
        partial.output_tokens = Some(2);
        partial.usage_unavailable = Some("provider omitted cache classes".to_owned());

        let mut facts = classify(&partial, None);
        let from_facts = caveats(&facts, &ctx);
        let from_shared = run_caveats(shared_input(&partial, facts.usd, capture_start, &[]));
        assert_eq!(from_shared, from_facts);
        let codes: Vec<&str> = from_shared.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(
            codes,
            [
                caveat::SUBAGENTS_EXCLUDED,
                caveat::TOKENS_PARTIAL,
                caveat::USAGE_UNAVAILABLE
            ]
        );
        assert_eq!(
            from_shared
                .iter()
                .find(|c| c.code == caveat::TOKENS_PARTIAL)
                .and_then(|c| c.detail.as_deref()),
            Some("not reported: cache_creation, cache_read")
        );
        assert_eq!(
            from_shared
                .iter()
                .find(|c| c.code == caveat::USAGE_UNAVAILABLE)
                .and_then(|c| c.detail.as_deref()),
            Some("provider omitted cache classes")
        );

        let mut synthetic = base_run("r_synth", capture_start + 20);
        synthetic.driver = RecordedDriver::LaunchTuple(DRIVER_SLUG_CLAUDE.to_owned());
        synthetic.run_model = Some(SYNTHETIC_MODEL.to_owned());
        synthetic.execution_model = Some("opus".to_owned());
        synthetic.input_tokens = Some(1);
        synthetic.output_tokens = Some(1);
        synthetic.cache_creation_tokens = Some(0);
        synthetic.cache_read_tokens = Some(0);
        facts = classify(&synthetic, None);
        let from_facts = caveats(&facts, &ctx);
        let from_shared = run_caveats(shared_input(&synthetic, facts.usd, capture_start, &[]));
        assert_eq!(from_shared, from_facts);
        assert_eq!(
            from_shared
                .iter()
                .find(|c| c.code == caveat::SYNTHETIC_MODEL)
                .and_then(|c| c.detail.as_deref()),
            Some("opus")
        );
    }
}
