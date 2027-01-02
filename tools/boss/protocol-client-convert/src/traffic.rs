//! Driver traffic, pacing, and Bedrock concurrency conversions shared by
//! `bossctl` and the engine's operator handlers.

use boss_protocol::{
    BedrockBudgetState, BedrockConcurrencyLimit, BedrockMaxWorkersSetting, BedrockMonthlyBudgetStatus,
    DriverEffectiveRouting, DriverModelGroupPacing, DriverPacingOverride, DriverPacingRateSource, DriverPacingStatus,
    DriverTokenUsage, DriverTrafficLevel, DriverTrafficLevels, DriverTrafficLevelsStatus, DriverTrafficSplit,
    KiroConcurrencyLimit, OpenRouterBudgetState, OpenRouterMaxWorkersSetting, OpenRouterWeeklyBudgetStatus,
};
use boss_protocol_client_operator::v1 as proto;

use crate::{ConvertError, u32_to_u8, u64_to_usize};

proto_enum!(
    traffic_level_to_proto,
    traffic_level_from_proto,
    DriverTrafficLevel,
    DriverTrafficLevel,
    [Off, ALittle, Normal, ALot]
);

proto_enum!(
    bedrock_budget_state_to_proto,
    bedrock_budget_state_from_proto,
    BedrockBudgetState,
    BedrockBudgetState,
    [Ok, NearLimit, LimitReached, Unavailable]
);

proto_enum!(
    openrouter_budget_state_to_proto,
    openrouter_budget_state_from_proto,
    OpenRouterBudgetState,
    OpenRouterBudgetState,
    [Ok, NearLimit, LimitReached, Unavailable]
);

proto_enum!(
    pacing_rate_source_to_proto,
    pacing_rate_source_from_proto,
    DriverPacingRateSource,
    DriverPacingRateSource,
    [NoShortWindow, Prior, Measured]
);

/// Domain pacing override as a proto mode enum.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DriverPacingOverrideMode {
    Auto,
    Disabled,
    Cap,
}

fn pacing_override_mode_to_proto(value: DriverPacingOverrideMode) -> proto::DriverPacingOverrideMode {
    match value {
        DriverPacingOverrideMode::Auto => proto::DriverPacingOverrideMode::Auto,
        DriverPacingOverrideMode::Disabled => proto::DriverPacingOverrideMode::Disabled,
        DriverPacingOverrideMode::Cap => proto::DriverPacingOverrideMode::Cap,
    }
}

fn pacing_override_mode_from_proto(value: i32) -> Result<DriverPacingOverrideMode, ConvertError> {
    match proto::DriverPacingOverrideMode::try_from(value) {
        Ok(proto::DriverPacingOverrideMode::Auto) => Ok(DriverPacingOverrideMode::Auto),
        Ok(proto::DriverPacingOverrideMode::Disabled) => Ok(DriverPacingOverrideMode::Disabled),
        Ok(proto::DriverPacingOverrideMode::Cap) => Ok(DriverPacingOverrideMode::Cap),
        Ok(proto::DriverPacingOverrideMode::Unspecified) | Err(_) => Err(ConvertError::UnknownEnum {
            name: "DriverPacingOverrideMode",
            value,
        }),
    }
}

pub fn driver_traffic_split_to_proto(split: DriverTrafficSplit) -> proto::DriverTrafficSplit {
    proto::DriverTrafficSplit {
        claude: u32::from(split.claude),
        codex: u32::from(split.codex),
        grok: u32::from(split.grok),
        agy: u32::from(split.agy),
        agy_3p: u32::from(split.agy_3p),
        kiro: u32::from(split.kiro),
        bedrock: u32::from(split.bedrock),
        openrouter: u32::from(split.openrouter),
    }
}

pub fn driver_traffic_split_from_proto(split: proto::DriverTrafficSplit) -> Result<DriverTrafficSplit, ConvertError> {
    Ok(DriverTrafficSplit {
        claude: u32_to_u8("split.claude", split.claude)?,
        codex: u32_to_u8("split.codex", split.codex)?,
        grok: u32_to_u8("split.grok", split.grok)?,
        agy: u32_to_u8("split.agy", split.agy)?,
        agy_3p: u32_to_u8("split.agy_3p", split.agy_3p)?,
        kiro: u32_to_u8("split.kiro", split.kiro)?,
        bedrock: u32_to_u8("split.bedrock", split.bedrock)?,
        openrouter: u32_to_u8("split.openrouter", split.openrouter)?,
    })
}

pub fn driver_traffic_levels_to_proto(levels: DriverTrafficLevels) -> proto::DriverTrafficLevels {
    proto::DriverTrafficLevels {
        claude: traffic_level_to_proto(levels.claude) as i32,
        codex: traffic_level_to_proto(levels.codex) as i32,
        grok: traffic_level_to_proto(levels.grok) as i32,
        agy: traffic_level_to_proto(levels.agy) as i32,
        agy_3p: traffic_level_to_proto(levels.agy_3p) as i32,
        kiro: traffic_level_to_proto(levels.kiro) as i32,
        bedrock: traffic_level_to_proto(levels.bedrock) as i32,
        openrouter: traffic_level_to_proto(levels.openrouter) as i32,
    }
}

pub fn driver_traffic_levels_from_proto(
    levels: proto::DriverTrafficLevels,
) -> Result<DriverTrafficLevels, ConvertError> {
    Ok(DriverTrafficLevels {
        claude: traffic_level_from_proto(levels.claude)?,
        codex: traffic_level_from_proto(levels.codex)?,
        grok: traffic_level_from_proto(levels.grok)?,
        agy: traffic_level_from_proto(levels.agy)?,
        agy_3p: traffic_level_from_proto(levels.agy_3p)?,
        kiro: traffic_level_from_proto(levels.kiro)?,
        bedrock: traffic_level_from_proto(levels.bedrock)?,
        openrouter: traffic_level_from_proto(levels.openrouter)?,
    })
}

pub fn driver_traffic_levels_status_to_proto(status: &DriverTrafficLevelsStatus) -> proto::DriverTrafficLevelsStatus {
    proto::DriverTrafficLevelsStatus {
        custom: status.custom,
        last_on: status.last_on.clone(),
        levels: status.levels.map(driver_traffic_levels_to_proto),
        preview: status.preview,
    }
}

pub fn driver_traffic_levels_status_from_proto(
    status: proto::DriverTrafficLevelsStatus,
) -> Result<DriverTrafficLevelsStatus, ConvertError> {
    Ok(DriverTrafficLevelsStatus {
        custom: status.custom,
        last_on: status.last_on,
        levels: status.levels.map(driver_traffic_levels_from_proto).transpose()?,
        preview: status.preview,
    })
}

pub fn kiro_concurrency_to_proto(limit: &KiroConcurrencyLimit) -> proto::KiroConcurrencyLimit {
    proto::KiroConcurrencyLimit {
        limit: limit.limit,
        occupancy: limit.occupancy,
        last_signal_epoch_s: limit.last_signal_epoch_s,
        next_increase_epoch_s: limit.next_increase_epoch_s,
        last_signal: limit.last_signal.clone(),
    }
}

pub fn kiro_concurrency_from_proto(limit: proto::KiroConcurrencyLimit) -> KiroConcurrencyLimit {
    KiroConcurrencyLimit {
        limit: limit.limit,
        occupancy: limit.occupancy,
        last_signal_epoch_s: limit.last_signal_epoch_s,
        next_increase_epoch_s: limit.next_increase_epoch_s,
        last_signal: limit.last_signal,
    }
}

pub fn bedrock_concurrency_to_proto(limit: &BedrockConcurrencyLimit) -> proto::BedrockConcurrencyLimit {
    proto::BedrockConcurrencyLimit {
        limit: limit.limit,
        max_limit: limit.max_limit,
        occupancy: limit.occupancy,
        adaptive_enabled: limit.adaptive_enabled,
        probe_active_secs: limit.probe_active_secs,
        probe_admitted_requests: limit.probe_admitted_requests,
        probe_throttled_attempts: limit.probe_throttled_attempts,
        step_up_min_active_secs: limit.step_up_min_active_secs,
        step_up_min_admitted_requests: limit.step_up_min_admitted_requests,
        step_up_max_throttled_bps: limit.step_up_max_throttled_bps,
        next_limit: limit.next_limit,
        progress_line: limit.progress_line.clone(),
        last_signal_epoch_s: limit.last_signal_epoch_s,
        last_signal: limit.last_signal.clone(),
    }
}

pub fn bedrock_concurrency_from_proto(limit: proto::BedrockConcurrencyLimit) -> BedrockConcurrencyLimit {
    BedrockConcurrencyLimit {
        limit: limit.limit,
        max_limit: limit.max_limit,
        occupancy: limit.occupancy,
        adaptive_enabled: limit.adaptive_enabled,
        probe_active_secs: limit.probe_active_secs,
        probe_admitted_requests: limit.probe_admitted_requests,
        probe_throttled_attempts: limit.probe_throttled_attempts,
        step_up_min_active_secs: limit.step_up_min_active_secs,
        step_up_min_admitted_requests: limit.step_up_min_admitted_requests,
        step_up_max_throttled_bps: limit.step_up_max_throttled_bps,
        next_limit: limit.next_limit,
        progress_line: limit.progress_line,
        last_signal_epoch_s: limit.last_signal_epoch_s,
        last_signal: limit.last_signal,
    }
}

pub fn bedrock_max_workers_to_proto(setting: BedrockMaxWorkersSetting) -> proto::BedrockMaxWorkersSetting {
    proto::BedrockMaxWorkersSetting {
        max_workers: setting.max_workers,
        upper_bound: setting.upper_bound,
        cap_enabled: setting.cap_enabled,
    }
}

pub fn bedrock_max_workers_from_proto(setting: proto::BedrockMaxWorkersSetting) -> BedrockMaxWorkersSetting {
    BedrockMaxWorkersSetting {
        max_workers: setting.max_workers,
        upper_bound: setting.upper_bound,
        cap_enabled: setting.cap_enabled,
    }
}

pub fn openrouter_max_workers_to_proto(setting: OpenRouterMaxWorkersSetting) -> proto::OpenRouterMaxWorkersSetting {
    proto::OpenRouterMaxWorkersSetting {
        max_workers: setting.max_workers,
        upper_bound: setting.upper_bound,
    }
}

pub fn openrouter_max_workers_from_proto(setting: proto::OpenRouterMaxWorkersSetting) -> OpenRouterMaxWorkersSetting {
    OpenRouterMaxWorkersSetting {
        max_workers: setting.max_workers,
        upper_bound: setting.upper_bound,
    }
}

fn driver_token_usage_to_proto(usage: DriverTokenUsage) -> proto::DriverTokenUsage {
    proto::DriverTokenUsage {
        total_tokens: usage.total_tokens,
        cached_tokens: usage.cached_tokens,
        runs_without_tokens: usage.runs_without_tokens,
    }
}

fn driver_token_usage_from_proto(usage: proto::DriverTokenUsage) -> DriverTokenUsage {
    DriverTokenUsage {
        total_tokens: usage.total_tokens,
        cached_tokens: usage.cached_tokens,
        runs_without_tokens: usage.runs_without_tokens,
    }
}

pub fn bedrock_budget_to_proto(budget: &BedrockMonthlyBudgetStatus) -> proto::BedrockMonthlyBudgetStatus {
    proto::BedrockMonthlyBudgetStatus {
        month_key: budget.month_key.clone(),
        limit_usd: budget.limit_usd,
        spent_microusd: budget.spent_microusd,
        spend_incomplete: budget.spend_incomplete,
        token_usage: budget.token_usage.map(driver_token_usage_to_proto),
        state: bedrock_budget_state_to_proto(budget.state) as i32,
        held: budget.held,
        reason: budget.reason.clone(),
        resets_at_epoch_s: budget.resets_at_epoch_s,
        unmeasured_runs: budget.unmeasured_runs,
        unpriced_models: budget.unpriced_models.clone(),
        legacy_attributed_runs: budget.legacy_attributed_runs,
    }
}

pub fn bedrock_budget_from_proto(
    budget: proto::BedrockMonthlyBudgetStatus,
) -> Result<BedrockMonthlyBudgetStatus, ConvertError> {
    Ok(BedrockMonthlyBudgetStatus {
        month_key: budget.month_key,
        limit_usd: budget.limit_usd,
        spent_microusd: budget.spent_microusd,
        spend_incomplete: budget.spend_incomplete,
        token_usage: budget.token_usage.map(driver_token_usage_from_proto),
        state: bedrock_budget_state_from_proto(budget.state)?,
        held: budget.held,
        reason: budget.reason,
        resets_at_epoch_s: budget.resets_at_epoch_s,
        unmeasured_runs: budget.unmeasured_runs,
        unpriced_models: budget.unpriced_models,
        legacy_attributed_runs: budget.legacy_attributed_runs,
    })
}

pub fn openrouter_budget_to_proto(budget: &OpenRouterWeeklyBudgetStatus) -> proto::OpenRouterWeeklyBudgetStatus {
    proto::OpenRouterWeeklyBudgetStatus {
        week_key: budget.week_key.clone(),
        limit_usd: budget.limit_usd,
        spent_microusd: budget.spent_microusd,
        reported_microusd: budget.reported_microusd,
        estimated_microusd: budget.estimated_microusd,
        reserved_microusd: budget.reserved_microusd,
        spend_incomplete: budget.spend_incomplete,
        token_usage: budget.token_usage.map(driver_token_usage_to_proto),
        state: openrouter_budget_state_to_proto(budget.state) as i32,
        held: budget.held,
        reason: budget.reason.clone(),
        resets_at_epoch_s: budget.resets_at_epoch_s,
        uncosted_runs: budget.uncosted_runs,
        unmeasured_runs: budget.unmeasured_runs,
    }
}

pub fn openrouter_budget_from_proto(
    budget: proto::OpenRouterWeeklyBudgetStatus,
) -> Result<OpenRouterWeeklyBudgetStatus, ConvertError> {
    Ok(OpenRouterWeeklyBudgetStatus {
        week_key: budget.week_key,
        limit_usd: budget.limit_usd,
        spent_microusd: budget.spent_microusd,
        reported_microusd: budget.reported_microusd,
        estimated_microusd: budget.estimated_microusd,
        reserved_microusd: budget.reserved_microusd,
        spend_incomplete: budget.spend_incomplete,
        token_usage: budget.token_usage.map(driver_token_usage_from_proto),
        state: openrouter_budget_state_from_proto(budget.state)?,
        held: budget.held,
        reason: budget.reason,
        resets_at_epoch_s: budget.resets_at_epoch_s,
        uncosted_runs: budget.uncosted_runs,
        unmeasured_runs: budget.unmeasured_runs,
    })
}

pub fn driver_pacing_override_to_proto(value: DriverPacingOverride) -> proto::DriverPacingOverride {
    match value {
        DriverPacingOverride::Auto => proto::DriverPacingOverride {
            mode: pacing_override_mode_to_proto(DriverPacingOverrideMode::Auto) as i32,
            cap_max_workers: None,
        },
        DriverPacingOverride::Disabled => proto::DriverPacingOverride {
            mode: pacing_override_mode_to_proto(DriverPacingOverrideMode::Disabled) as i32,
            cap_max_workers: None,
        },
        DriverPacingOverride::Cap { max_workers } => proto::DriverPacingOverride {
            mode: pacing_override_mode_to_proto(DriverPacingOverrideMode::Cap) as i32,
            cap_max_workers: Some(max_workers as u64),
        },
    }
}

pub fn driver_pacing_override_from_proto(
    value: proto::DriverPacingOverride,
) -> Result<DriverPacingOverride, ConvertError> {
    match pacing_override_mode_from_proto(value.mode)? {
        DriverPacingOverrideMode::Auto => Ok(DriverPacingOverride::Auto),
        DriverPacingOverrideMode::Disabled => Ok(DriverPacingOverride::Disabled),
        DriverPacingOverrideMode::Cap => Ok(DriverPacingOverride::Cap {
            max_workers: u64_to_usize(
                "override_mode.cap_max_workers",
                value
                    .cap_max_workers
                    .ok_or(ConvertError::MissingField("override_mode.cap_max_workers"))?,
            )?,
        }),
    }
}

fn model_group_pacing_to_proto(group: &DriverModelGroupPacing) -> proto::DriverModelGroupPacing {
    proto::DriverModelGroupPacing {
        id: group.id.clone(),
        label: group.label.clone(),
        active_workers: group.active_workers as u64,
        burn_bps_per_worker_hour: group.burn_bps_per_worker_hour,
        cap: group.cap as u64,
        rate_source: pacing_rate_source_to_proto(group.rate_source) as i32,
        reason: group.reason.clone(),
        remaining_bps: group.remaining_bps,
        remaining_secs: group.remaining_secs,
        window_minutes: group.window_minutes,
        model_group: group.model_group.clone(),
        resets_at_epoch_s: group.resets_at_epoch_s,
        resume_at_epoch_s: group.resume_at_epoch_s,
    }
}

fn model_group_pacing_from_proto(group: proto::DriverModelGroupPacing) -> Result<DriverModelGroupPacing, ConvertError> {
    Ok(DriverModelGroupPacing {
        id: group.id,
        label: group.label,
        active_workers: u64_to_usize("groups.active_workers", group.active_workers)?,
        burn_bps_per_worker_hour: group.burn_bps_per_worker_hour,
        cap: u64_to_usize("groups.cap", group.cap)?,
        rate_source: pacing_rate_source_from_proto(group.rate_source)?,
        reason: group.reason,
        remaining_bps: group.remaining_bps,
        remaining_secs: group.remaining_secs,
        window_minutes: group.window_minutes,
        model_group: group.model_group,
        resets_at_epoch_s: group.resets_at_epoch_s,
        resume_at_epoch_s: group.resume_at_epoch_s,
    })
}

pub fn driver_pacing_status_to_proto(status: &DriverPacingStatus) -> proto::DriverPacingStatus {
    proto::DriverPacingStatus {
        driver: status.driver.clone(),
        active_workers: status.active_workers as u64,
        groups: status.groups.iter().map(model_group_pacing_to_proto).collect(),
        measured_runs: status.measured_runs as u64,
        override_mode: Some(driver_pacing_override_to_proto(status.override_mode)),
        rate_source: pacing_rate_source_to_proto(status.rate_source) as i32,
        reason: status.reason.clone(),
        burn_bps_per_worker_hour: status.burn_bps_per_worker_hour,
        cap: status.cap.map(|cap| cap as u64),
        remaining_bps: status.remaining_bps,
        remaining_secs: status.remaining_secs,
        requests_per_worker_hour_tenths: status.requests_per_worker_hour_tenths,
        resets_at_epoch_s: status.resets_at_epoch_s,
        resume_at_epoch_s: status.resume_at_epoch_s,
        tokens_per_worker_hour: status.tokens_per_worker_hour,
        window_minutes: status.window_minutes,
    }
}

pub fn driver_pacing_status_from_proto(status: proto::DriverPacingStatus) -> Result<DriverPacingStatus, ConvertError> {
    Ok(DriverPacingStatus {
        driver: status.driver,
        active_workers: u64_to_usize("pacing.active_workers", status.active_workers)?,
        groups: status
            .groups
            .into_iter()
            .map(model_group_pacing_from_proto)
            .collect::<Result<_, _>>()?,
        measured_runs: u64_to_usize("pacing.measured_runs", status.measured_runs)?,
        override_mode: driver_pacing_override_from_proto(
            status
                .override_mode
                .ok_or(ConvertError::MissingField("pacing.override_mode"))?,
        )?,
        rate_source: pacing_rate_source_from_proto(status.rate_source)?,
        reason: status.reason,
        burn_bps_per_worker_hour: status.burn_bps_per_worker_hour,
        cap: status.cap.map(|cap| u64_to_usize("pacing.cap", cap)).transpose()?,
        remaining_bps: status.remaining_bps,
        remaining_secs: status.remaining_secs,
        requests_per_worker_hour_tenths: status.requests_per_worker_hour_tenths,
        resets_at_epoch_s: status.resets_at_epoch_s,
        resume_at_epoch_s: status.resume_at_epoch_s,
        tokens_per_worker_hour: status.tokens_per_worker_hour,
        window_minutes: status.window_minutes,
    })
}

pub fn driver_effective_routing_to_proto(routing: &DriverEffectiveRouting) -> proto::DriverEffectiveRouting {
    proto::DriverEffectiveRouting {
        effective: routing.effective.map(driver_traffic_split_to_proto),
        exclusions: routing.exclusions.clone(),
        all_unavailable: routing.all_unavailable,
        kiro_concurrency: routing.kiro_concurrency.as_ref().map(kiro_concurrency_to_proto),
        bedrock_concurrency: routing.bedrock_concurrency.as_ref().map(bedrock_concurrency_to_proto),
        bedrock_max_workers: routing.bedrock_max_workers.map(bedrock_max_workers_to_proto),
        bedrock_budget: routing.bedrock_budget.as_ref().map(bedrock_budget_to_proto),
        openrouter_budget: routing.openrouter_budget.as_ref().map(openrouter_budget_to_proto),
        openrouter_max_workers: routing.openrouter_max_workers.map(openrouter_max_workers_to_proto),
        pacing: routing.pacing.iter().map(driver_pacing_status_to_proto).collect(),
    }
}

pub fn driver_effective_routing_from_proto(
    routing: proto::DriverEffectiveRouting,
) -> Result<DriverEffectiveRouting, ConvertError> {
    Ok(DriverEffectiveRouting {
        effective: routing.effective.map(driver_traffic_split_from_proto).transpose()?,
        exclusions: routing.exclusions,
        all_unavailable: routing.all_unavailable,
        kiro_concurrency: routing.kiro_concurrency.map(kiro_concurrency_from_proto),
        bedrock_concurrency: routing.bedrock_concurrency.map(bedrock_concurrency_from_proto),
        bedrock_max_workers: routing.bedrock_max_workers.map(bedrock_max_workers_from_proto),
        bedrock_budget: routing.bedrock_budget.map(bedrock_budget_from_proto).transpose()?,
        openrouter_budget: routing
            .openrouter_budget
            .map(openrouter_budget_from_proto)
            .transpose()?,
        openrouter_max_workers: routing.openrouter_max_workers.map(openrouter_max_workers_from_proto),
        pacing: routing
            .pacing
            .into_iter()
            .map(driver_pacing_status_from_proto)
            .collect::<Result<_, _>>()?,
    })
}

pub fn driver_traffic_response_to_proto(
    split: DriverTrafficSplit,
    routing: &DriverEffectiveRouting,
    levels: &DriverTrafficLevelsStatus,
) -> proto::DriverTrafficResponse {
    proto::DriverTrafficResponse {
        split: Some(driver_traffic_split_to_proto(split)),
        routing: Some(driver_effective_routing_to_proto(routing)),
        levels: Some(driver_traffic_levels_status_to_proto(levels)),
    }
}

pub fn driver_traffic_response_from_proto(
    response: proto::DriverTrafficResponse,
) -> Result<(DriverTrafficSplit, DriverEffectiveRouting, DriverTrafficLevelsStatus), ConvertError> {
    Ok((
        driver_traffic_split_from_proto(response.split.ok_or(ConvertError::MissingField("split"))?)?,
        driver_effective_routing_from_proto(response.routing.ok_or(ConvertError::MissingField("routing"))?)?,
        driver_traffic_levels_status_from_proto(response.levels.ok_or(ConvertError::MissingField("levels"))?)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_enum_round_trips;

    fn sample_split() -> DriverTrafficSplit {
        DriverTrafficSplit {
            grok: 60,
            agy: 15,
            agy_3p: 15,
            codex: 5,
            bedrock: 5,
            claude: 0,
            kiro: 0,
            openrouter: 0,
        }
    }

    fn sample_levels() -> DriverTrafficLevels {
        DriverTrafficLevels {
            grok: DriverTrafficLevel::ALot,
            agy: DriverTrafficLevel::Normal,
            agy_3p: DriverTrafficLevel::Normal,
            codex: DriverTrafficLevel::ALittle,
            bedrock: DriverTrafficLevel::ALittle,
            claude: DriverTrafficLevel::Off,
            kiro: DriverTrafficLevel::Off,
            openrouter: DriverTrafficLevel::Off,
        }
    }

    fn sample_routing() -> DriverEffectiveRouting {
        DriverEffectiveRouting {
            effective: Some(sample_split()),
            exclusions: vec!["claude is 0%".into()],
            all_unavailable: false,
            kiro_concurrency: Some(KiroConcurrencyLimit {
                limit: 2,
                occupancy: 1,
                last_signal_epoch_s: 10,
                next_increase_epoch_s: 20,
                last_signal: "slow".into(),
            }),
            bedrock_concurrency: Some(
                BedrockConcurrencyLimit::builder()
                    .limit(1)
                    .max_limit(4)
                    .occupancy(2)
                    .adaptive_enabled(true)
                    .probe_active_secs(30)
                    .probe_admitted_requests(8)
                    .probe_throttled_attempts(1)
                    .step_up_min_active_secs(1800)
                    .step_up_min_admitted_requests(100)
                    .step_up_max_throttled_bps(1500)
                    .next_limit(2)
                    .progress_line("next")
                    .last_signal_epoch_s(11)
                    .last_signal("429")
                    .build(),
            ),
            bedrock_max_workers: Some(BedrockMaxWorkersSetting {
                max_workers: 4,
                upper_bound: 8,
                cap_enabled: true,
            }),
            bedrock_budget: Some(
                BedrockMonthlyBudgetStatus::builder()
                    .month_key("2026-12")
                    .limit_usd(200)
                    .spent_microusd(1_000_000)
                    .spend_incomplete(true)
                    .token_usage(DriverTokenUsage {
                        total_tokens: 1_200,
                        cached_tokens: 300,
                        runs_without_tokens: 1,
                    })
                    .state(BedrockBudgetState::NearLimit)
                    .held(false)
                    .reason("near")
                    .resets_at_epoch_s(99)
                    .unmeasured_runs(2)
                    .unpriced_models(vec!["model".into()])
                    .legacy_attributed_runs(1)
                    .build(),
            ),
            openrouter_budget: Some(
                OpenRouterWeeklyBudgetStatus::builder()
                    .week_key("2026-W52")
                    .limit_usd(10)
                    .spent_microusd(2_000_000)
                    .reported_microusd(1_500_000)
                    .estimated_microusd(500_000)
                    .reserved_microusd(100_000)
                    .spend_incomplete(false)
                    .token_usage(DriverTokenUsage {
                        total_tokens: 2_400,
                        cached_tokens: 600,
                        runs_without_tokens: 0,
                    })
                    .state(OpenRouterBudgetState::Ok)
                    .held(false)
                    .reason("ok")
                    .resets_at_epoch_s(100)
                    .uncosted_runs(1)
                    .unmeasured_runs(3)
                    .build(),
            ),
            openrouter_max_workers: Some(OpenRouterMaxWorkersSetting {
                max_workers: 3,
                upper_bound: 8,
            }),
            pacing: vec![
                DriverPacingStatus::builder()
                    .driver("grok")
                    .active_workers(2)
                    .groups(vec![
                        DriverModelGroupPacing::builder()
                            .id("g1")
                            .label("Grok")
                            .active_workers(1)
                            .burn_bps_per_worker_hour(250)
                            .cap(4)
                            .rate_source(DriverPacingRateSource::Measured)
                            .reason("measured")
                            .remaining_bps(8000)
                            .remaining_secs(60)
                            .window_minutes(5)
                            .model_group("grok")
                            .resets_at_epoch_s(12)
                            .resume_at_epoch_s(13)
                            .build(),
                    ])
                    .measured_runs(7)
                    .override_mode(DriverPacingOverride::Cap { max_workers: 3 })
                    .rate_source(DriverPacingRateSource::Prior)
                    .reason("cap")
                    .burn_bps_per_worker_hour(100)
                    .cap(3)
                    .remaining_bps(50)
                    .remaining_secs(9)
                    .requests_per_worker_hour_tenths(12)
                    .resets_at_epoch_s(14)
                    .resume_at_epoch_s(15)
                    .tokens_per_worker_hour(1000)
                    .window_minutes(5)
                    .build(),
            ],
        }
    }

    #[test]
    fn driver_traffic_split_and_levels_round_trip() {
        let split = sample_split();
        assert_eq!(
            driver_traffic_split_from_proto(driver_traffic_split_to_proto(split)).unwrap(),
            split
        );
        let levels = sample_levels();
        assert_eq!(
            driver_traffic_levels_from_proto(driver_traffic_levels_to_proto(levels)).unwrap(),
            levels
        );
        let status = DriverTrafficLevelsStatus {
            custom: true,
            last_on: Some("grok".into()),
            levels: Some(levels),
            preview: true,
        };
        assert_eq!(
            driver_traffic_levels_status_from_proto(driver_traffic_levels_status_to_proto(&status)).unwrap(),
            status
        );
    }

    #[test]
    fn driver_pacing_override_round_trips_every_variant() {
        for original in [
            DriverPacingOverride::Auto,
            DriverPacingOverride::Disabled,
            DriverPacingOverride::Cap { max_workers: 1 },
            DriverPacingOverride::Cap { max_workers: 64 },
        ] {
            assert_eq!(
                driver_pacing_override_from_proto(driver_pacing_override_to_proto(original)).unwrap(),
                original
            );
        }
        assert!(matches!(
            driver_pacing_override_from_proto(proto::DriverPacingOverride {
                mode: 0,
                cap_max_workers: None,
            }),
            Err(ConvertError::UnknownEnum {
                name: "DriverPacingOverrideMode",
                value: 0
            })
        ));
        assert_eq!(
            driver_pacing_override_from_proto(proto::DriverPacingOverride {
                mode: proto::DriverPacingOverrideMode::Cap as i32,
                cap_max_workers: None,
            }),
            Err(ConvertError::MissingField("override_mode.cap_max_workers"))
        );
    }

    #[test]
    fn driver_effective_routing_round_trips_nested_types() {
        let routing = sample_routing();
        assert_eq!(
            driver_effective_routing_from_proto(driver_effective_routing_to_proto(&routing)).unwrap(),
            routing
        );
        let empty = DriverEffectiveRouting::default();
        assert_eq!(
            driver_effective_routing_from_proto(driver_effective_routing_to_proto(&empty)).unwrap(),
            empty
        );
    }

    #[test]
    fn driver_traffic_response_round_trips_and_rejects_missing_nested() {
        let split = sample_split();
        let routing = sample_routing();
        let levels = DriverTrafficLevelsStatus {
            custom: false,
            last_on: None,
            levels: Some(sample_levels()),
            preview: false,
        };
        let encoded = driver_traffic_response_to_proto(split, &routing, &levels);
        let (decoded_split, decoded_routing, decoded_levels) =
            driver_traffic_response_from_proto(encoded.clone()).unwrap();
        assert_eq!(decoded_split, split);
        assert_eq!(decoded_routing, routing);
        assert_eq!(decoded_levels, levels);

        let mut missing = encoded;
        missing.split = None;
        assert_eq!(
            driver_traffic_response_from_proto(missing),
            Err(ConvertError::MissingField("split"))
        );
    }

    #[test]
    fn traffic_enums_round_trip_every_variant_and_reject_unknown() {
        assert_enum_round_trips::<DriverTrafficLevel, proto::DriverTrafficLevel>(
            traffic_level_from_proto,
            traffic_level_to_proto,
        );
        assert_enum_round_trips::<BedrockBudgetState, proto::BedrockBudgetState>(
            bedrock_budget_state_from_proto,
            bedrock_budget_state_to_proto,
        );
        assert_enum_round_trips::<OpenRouterBudgetState, proto::OpenRouterBudgetState>(
            openrouter_budget_state_from_proto,
            openrouter_budget_state_to_proto,
        );
        assert_enum_round_trips::<DriverPacingRateSource, proto::DriverPacingRateSource>(
            pacing_rate_source_from_proto,
            pacing_rate_source_to_proto,
        );
        assert!(matches!(
            traffic_level_from_proto(0),
            Err(ConvertError::UnknownEnum {
                name: "DriverTrafficLevel",
                value: 0
            })
        ));
    }

    #[test]
    fn split_share_out_of_range_is_rejected() {
        let mut proto = driver_traffic_split_to_proto(sample_split());
        proto.claude = 300;
        assert!(matches!(
            driver_traffic_split_from_proto(proto),
            Err(ConvertError::OutOfRange {
                field: "split.claude",
                value: 300
            })
        ));
    }
}
