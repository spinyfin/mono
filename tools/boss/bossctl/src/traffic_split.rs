//! Inspect or set the driver traffic split through the same engine RPC used by Settings.

use anyhow::{Context, Result, bail};
use boss_protocol::{
    BedrockBudgetState, BedrockConcurrencyLimit, BedrockMonthlyBudgetStatus, DRIVER_LABEL_AGY_3P, DRIVER_QUOTA_ORDER,
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    DRIVER_SLUG_KIRO, DRIVER_SLUG_OPENROUTER, DriverEffectiveRouting, DriverPacingOverride, DriverPacingStatus,
    DriverTrafficLevel, DriverTrafficLevelsStatus, DriverTrafficSplit, FrontendEvent, OpenRouterWeeklyBudgetStatus,
    rpc,
};
use boss_protocol_client_convert::{
    driver_pacing_override_to_proto, driver_traffic_response_from_proto, driver_traffic_split_to_proto,
    traffic_level_to_proto,
};
use boss_protocol_client_operator::v1 as proto;
use boss_protocol_client_operator::v1::settings_service_client::SettingsServiceClient;

use crate::api_client::{ApiClient, PermissionHint, request as api_request};

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct TrafficSplitArgs {
    pub(crate) set: Option<String>,
    pub(crate) grok: Option<u8>,
    pub(crate) claude: Option<u8>,
    pub(crate) codex: Option<u8>,
    pub(crate) agy: Option<u8>,
    pub(crate) agy_3p: Option<u8>,
    pub(crate) kiro: Option<u8>,
    pub(crate) bedrock: Option<u8>,
    pub(crate) openrouter: Option<u8>,
    /// One-driver level, e.g. `grok=a_lot`. Exact percentage flags keep working
    /// and return to a custom split.
    pub(crate) level: Option<String>,
}

impl TrafficSplitArgs {
    /// Returns `Some(split)` when any setter flag was supplied, or `None` for
    /// a read-only query. Validates client-side so an invalid total never hits
    /// the engine socket.
    fn into_target_split(self) -> Result<Option<DriverTrafficSplit>> {
        if let Some(spec) = self.set {
            let split = parse_set_spec(&spec)?;
            split.validate()?;
            return Ok(Some(split));
        }
        if self.grok.is_none()
            && self.claude.is_none()
            && self.codex.is_none()
            && self.agy.is_none()
            && self.agy_3p.is_none()
            && self.kiro.is_none()
            && self.bedrock.is_none()
            && self.openrouter.is_none()
        {
            return Ok(None);
        }
        let mut split = DriverTrafficSplit::with_agy_3p(
            self.grok.unwrap_or(0),
            self.claude.unwrap_or(0),
            self.codex.unwrap_or(0),
            self.agy.unwrap_or(0),
            self.agy_3p.unwrap_or(0),
        );
        split.kiro = self.kiro.unwrap_or(0);
        split.bedrock = self.bedrock.unwrap_or(0);
        split.openrouter = self.openrouter.unwrap_or(0);
        split.validate()?;
        Ok(Some(split))
    }
}

fn parse_set_spec(spec: &str) -> Result<DriverTrafficSplit> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        bail!(
            "--set requires comma-separated driver=percentage pairs (e.g. grok=10,claude=60,codex=30,agy=0,agy-3p=0)"
        );
    }
    let mut grok: Option<u8> = None;
    let mut claude: Option<u8> = None;
    let mut codex: Option<u8> = None;
    let mut agy: Option<u8> = None;
    let mut agy_3p: Option<u8> = None;
    let mut kiro: Option<u8> = None;
    let mut bedrock: Option<u8> = None;
    let mut openrouter: Option<u8> = None;
    for entry in trimmed.split(',') {
        let Some((raw_driver, raw_pct)) = entry.split_once('=') else {
            bail!("invalid driver share '{entry}'; expected driver=percentage");
        };
        let driver = raw_driver.trim();
        let pct: u8 = raw_pct
            .trim()
            .parse()
            .with_context(|| format!("invalid percentage for '{driver}': '{raw_pct}'"))?;
        let slot = match driver {
            DRIVER_SLUG_GROK => &mut grok,
            DRIVER_SLUG_CLAUDE => &mut claude,
            DRIVER_SLUG_CODEX => &mut codex,
            DRIVER_SLUG_AGY => &mut agy,
            DRIVER_SLUG_AGY_3P => &mut agy_3p,
            DRIVER_SLUG_KIRO => &mut kiro,
            DRIVER_SLUG_BEDROCK => &mut bedrock,
            DRIVER_SLUG_OPENROUTER => &mut openrouter,
            _ => bail!(
                "unknown driver '{driver}'; expected one of grok, claude, codex, agy, agy-3p, kiro, bedrock, openrouter"
            ),
        };
        if slot.is_some() {
            bail!("duplicate driver '{driver}' in --set");
        }
        *slot = Some(pct);
    }
    let mut split = DriverTrafficSplit::with_agy_3p(
        grok.unwrap_or(0),
        claude.unwrap_or(0),
        codex.unwrap_or(0),
        agy.unwrap_or(0),
        agy_3p.unwrap_or(0),
    );
    split.kiro = kiro.unwrap_or(0);
    split.bedrock = bedrock.unwrap_or(0);
    split.openrouter = openrouter.unwrap_or(0);
    Ok(split)
}

#[derive(Debug)]
pub(crate) struct TrafficSplitView {
    split: DriverTrafficSplit,
    pub(crate) routing: DriverEffectiveRouting,
    levels: DriverTrafficLevelsStatus,
}

async fn read(socket_path: &Option<String>) -> Result<TrafficSplitView> {
    request(socket_path, rpc::GetDriverTrafficSplit).await
}

fn view_from_reply(reply: rpc::replies::DriverTrafficSplitResult) -> Result<TrafficSplitView> {
    let rpc::replies::DriverTrafficSplitResult { split, routing, levels } = reply;
    split
        .validate()
        .context("engine returned an invalid driver traffic split")?;
    if let Some(effective) = routing.effective.as_ref() {
        effective
            .validate()
            .context("engine returned an invalid effective driver traffic split")?;
    }
    Ok(TrafficSplitView { split, routing, levels })
}

fn traffic_split_error(event: FrontendEvent) -> anyhow::Error {
    match event {
        FrontendEvent::WorkerTierDenied { denial } => {
            anyhow::anyhow!("driver traffic split request refused: {}", denial.message)
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            anyhow::anyhow!("driver traffic split request failed: {message}")
        }
        other => anyhow::anyhow!("engine returned unexpected response: {other:?}"),
    }
}

pub(crate) async fn request<R>(socket_path: &Option<String>, request: R) -> Result<TrafficSplitView>
where
    R: rpc::RpcRequest<Reply = rpc::replies::DriverTrafficSplitResult>,
{
    let mut client = super::connect(socket_path).await?;
    let reply = match client.call(request).await {
        Ok(reply) => reply,
        Err(boss_client::RpcCallError::Transport(error)) => {
            return Err(error).context("sending driver traffic split request");
        }
        Err(boss_client::RpcCallError::Reply(event)) => return Err(traffic_split_error(*event)),
    };
    view_from_reply(reply)
}

fn exclusions(view: &TrafficSplitView) -> Vec<String> {
    if view.routing.exclusions.is_empty() {
        view.split.zero_share_exclusions()
    } else {
        view.routing.exclusions.clone()
    }
}

fn bedrock_concurrency_lines(cap: &BedrockConcurrencyLimit) -> Vec<String> {
    let mut lines = vec![format!("Bedrock concurrency: {}", cap.summary())];
    if cap.max_limit != cap.limit {
        lines.push(format!("Bedrock configured maximum: {}", cap.max_limit));
    }
    if !cap.adaptive_enabled {
        lines.push("Bedrock adaptive concurrency: off (limit fixed)".to_owned());
    }
    if let Some(progress) = &cap.progress_line {
        lines.push(progress.clone());
    }
    if let Some(signal) = &cap.last_signal {
        let at = cap
            .last_signal_epoch_s
            .map(|epoch| format!(" at {}", boss_engine_utils::iso8601::format_epoch_iso8601(epoch)))
            .unwrap_or_default();
        lines.push(format!("Last Bedrock throttle signal: {signal}{at}"));
    }
    lines
}

fn openrouter_budget_lines(budget: &OpenRouterWeeklyBudgetStatus) -> Vec<String> {
    let mut lines = vec![format!("OpenRouter weekly budget: {}", budget.summary())];
    if let Some(reason) = &budget.reason {
        lines.push(format!("  {reason}"));
    }
    lines.push(format!(
        "  Week resets at: {}",
        boss_engine_utils::iso8601::format_epoch_iso8601(budget.resets_at_epoch_s)
    ));
    if let Some(estimated) = budget.estimated_microusd {
        lines.push(format!(
            "  Estimated portion: {} (OpenRouter-reported usage; the 5.5% card fee is excluded).",
            OpenRouterWeeklyBudgetStatus::format_microusd(estimated)
        ));
    }
    if let Some(reserved) = budget.reserved_microusd.filter(|reserved| *reserved > 0) {
        lines.push(format!(
            "  Reserved portion: {} for finished run(s) with no reported data.",
            OpenRouterWeeklyBudgetStatus::format_microusd(reserved)
        ));
    }
    lines.push(
        "  Zero blocks all new OpenRouter launches; there is no unlimited value. Runs already in progress finish and can overshoot the limit."
            .to_owned(),
    );
    lines
}

fn openrouter_budget_json(budget: &OpenRouterWeeklyBudgetStatus) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(budget)?;
    value["spent_usd"] = match budget.spent_usd() {
        Some(usd) => serde_json::json!(usd),
        None => serde_json::Value::Null,
    };
    value["estimated_usd"] = match budget.estimated_usd() {
        Some(usd) => serde_json::json!(usd),
        None => serde_json::Value::Null,
    };
    value["estimate_label"] = serde_json::Value::String(
        "OpenRouter-reported usage; missing costs priced at the dearest approved endpoint; excludes the 5.5% card fee"
            .to_owned(),
    );
    Ok(value)
}

pub(crate) async fn run_openrouter_budget(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<()> {
    let (view, audited) = match set {
        Some(limit_usd) => {
            let view = match try_set_openrouter_budget_api(socket_path, limit_usd).await? {
                Some(view) => view,
                None => request(socket_path, rpc::SetOpenRouterWeeklyBudget { limit_usd }).await?,
            };
            (view, true)
        }
        None => {
            let view = match try_get_api(socket_path).await? {
                Some(view) => view,
                None => read(socket_path).await?,
            };
            (view, false)
        }
    };
    let Some(budget) = &view.routing.openrouter_budget else {
        bail!("engine did not report openrouter_budget status");
    };
    let output = render_openrouter_budget(budget, json, audited)?;
    println!("{output}");
    Ok(())
}

fn render_openrouter_budget(budget: &OpenRouterWeeklyBudgetStatus, json: bool, audited: bool) -> Result<String> {
    if json {
        let mut value = openrouter_budget_json(budget)?;
        if audited {
            value["audited"] = serde_json::Value::Bool(true);
        }
        Ok(serde_json::to_string(&value)?)
    } else {
        let mut lines = openrouter_budget_lines(budget);
        if audited {
            lines.push("recorded in engine audit log".to_owned());
        }
        Ok(lines.join("\n"))
    }
}

fn bedrock_budget_lines(budget: &BedrockMonthlyBudgetStatus) -> Vec<String> {
    let mut lines = vec![format!("Bedrock monthly budget: {}", budget.summary())];
    if let Some(reason) = &budget.reason {
        lines.push(format!("  {reason}"));
    }
    if budget.state == BedrockBudgetState::LimitReached && budget.limit_usd != Some(0) {
        lines.push(format!(
            "  Resets at: {}",
            boss_engine_utils::iso8601::format_epoch_iso8601(budget.resets_at_epoch_s)
        ));
    }
    if budget.legacy_attributed_runs > 0 {
        lines.push(format!(
            "  Note: {} run(s) used work_runs timestamp fallback (pre-upgrade attribution).",
            budget.legacy_attributed_runs
        ));
    }
    lines.push(
        "  Zero blocks all new Bedrock launches; there is no unlimited value. Runs already in progress finish and can overshoot the limit."
            .to_owned(),
    );
    lines
}

fn bedrock_budget_json(budget: &BedrockMonthlyBudgetStatus) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(budget)?;
    value["spent_usd"] = match budget.spent_usd() {
        Some(usd) => serde_json::json!(usd),
        None => serde_json::Value::Null,
    };
    value["estimate_label"] = serde_json::Value::String("estimate at list price, not the AWS bill".to_owned());
    Ok(value)
}

pub(crate) async fn run_bedrock_budget(socket_path: &Option<String>, json: bool, set: Option<u32>) -> Result<()> {
    let (view, audited) = match set {
        Some(limit_usd) => {
            let view = match try_set_bedrock_budget_api(socket_path, limit_usd).await? {
                Some(view) => view,
                None => request(socket_path, rpc::SetBedrockMonthlyBudget { limit_usd }).await?,
            };
            (view, true)
        }
        None => {
            let view = match try_get_api(socket_path).await? {
                Some(view) => view,
                None => read(socket_path).await?,
            };
            (view, false)
        }
    };
    let Some(budget) = &view.routing.bedrock_budget else {
        bail!("engine did not report bedrock_budget status");
    };
    let output = render_bedrock_budget(budget, json, audited)?;
    println!("{output}");
    Ok(())
}

fn render_bedrock_budget(budget: &BedrockMonthlyBudgetStatus, json: bool, audited: bool) -> Result<String> {
    if json {
        let mut value = bedrock_budget_json(budget)?;
        if audited {
            value["audited"] = serde_json::Value::Bool(true);
        }
        Ok(serde_json::to_string(&value)?)
    } else {
        let mut lines = bedrock_budget_lines(budget);
        if audited {
            lines.push("recorded in engine audit log".to_owned());
        }
        Ok(lines.join("\n"))
    }
}

/// `audited` is true only for the write path: the engine appends the audit
/// record for the change before replying, so the CLI can say so.
fn render_with_audit(view: &TrafficSplitView, json: bool, audited: bool) -> Result<String> {
    let exclusions = exclusions(view);
    if json {
        let mut result = serde_json::to_value(view.split)?;
        result["exclusions"] = serde_json::to_value(&exclusions)?;
        if let Some(effective) = view.routing.effective {
            result["effective"] = serde_json::to_value(effective)?;
        }
        if view.routing.all_unavailable {
            result["all_unavailable"] = serde_json::Value::Bool(true);
        }
        if let Some(cap) = &view.routing.kiro_concurrency {
            result["kiro_concurrency"] = serde_json::to_value(cap)?;
        }
        if let Some(cap) = &view.routing.bedrock_concurrency {
            result["bedrock_concurrency"] = serde_json::to_value(cap)?;
            result["bedrock_concurrency"]["overflowing"] = serde_json::Value::Bool(cap.at_limit());
        }
        if let Some(budget) = &view.routing.bedrock_budget {
            result["bedrock_budget"] = bedrock_budget_json(budget)?;
        }
        if let Some(budget) = &view.routing.openrouter_budget {
            result["openrouter_budget"] = openrouter_budget_json(budget)?;
        }
        if let Some(setting) = &view.routing.openrouter_max_workers {
            result["openrouter_max_workers"] = serde_json::to_value(setting)?;
        }
        if !view.routing.pacing.is_empty() {
            result["pacing"] = serde_json::to_value(&view.routing.pacing)?;
        }
        if let Some(levels) = view.levels.levels {
            result["levels"] = serde_json::to_value(levels)?;
        }
        if view.levels.custom {
            result["custom"] = serde_json::Value::Bool(true);
        }
        if let Some(last_on) = &view.levels.last_on {
            result["last_on"] = serde_json::Value::String(last_on.clone());
        }
        if audited {
            result["audited"] = serde_json::Value::Bool(true);
        }
        Ok(serde_json::to_string(&result)?)
    } else {
        let mut lines = vec![
            "Configured driver traffic split (0% is off for allocated work; work-kind/model restrictions and quota exhaustion may narrow further):"
                .to_owned(),
        ];
        if view.levels.custom {
            lines
                .push("Custom percentages (closest levels shown; the next level click switches to levels).".to_owned());
        }
        for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            let share = view.split.share_for(driver).unwrap();
            let level = view
                .levels
                .levels
                .and_then(|levels| levels.get(driver))
                .map(|level| format!(" {level}"))
                .unwrap_or_default();
            lines.push(format!("{driver}:{level} {share}%"));
            if driver == DRIVER_SLUG_AGY_3P {
                lines.last_mut().unwrap().push_str(&format!(" — {DRIVER_LABEL_AGY_3P}"));
            }
            if driver == DRIVER_SLUG_OPENROUTER {
                lines
                    .last_mut()
                    .unwrap()
                    .push_str(" — of small coding tasks and revisions only");
            }
        }
        if view.routing.all_unavailable {
            lines.push(
                "Effective routing: none — every funded driver is exhausted or holding its short-window budget; new work waits until capacity opens."
                    .to_owned(),
            );
        } else if let Some(effective) = view.routing.effective {
            lines.push(
                "Effective routing (after quota holds and concurrency pacing; work-kind capabilities and explicit pins can restrict further):"
                    .to_owned(),
            );
            for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
                lines.push(format!("  {driver}: {}%", effective.share_for(driver).unwrap()));
                if driver == DRIVER_SLUG_AGY_3P {
                    lines.last_mut().unwrap().push_str(&format!(" — {DRIVER_LABEL_AGY_3P}"));
                }
            }
        }
        let paced_lines: Vec<String> = view
            .routing
            .pacing
            .iter()
            .filter(|p| p.cap.is_some() || p.override_mode != DriverPacingOverride::Auto)
            .map(format_pacing_headline)
            .collect();
        if !paced_lines.is_empty() {
            lines.push("Short-window concurrency pacing:".to_owned());
            for line in paced_lines {
                lines.push(format!("  {line}"));
            }
        }
        lines.extend(exclusions);
        if let Some(cap) = &view.routing.kiro_concurrency {
            lines.push(format!(
                "Kiro concurrency: limited to {} (occupancy {})",
                cap.limit, cap.occupancy
            ));
            lines.push(format!(
                "Last rate-limit signal: {} at {}",
                cap.last_signal,
                boss_engine_utils::iso8601::format_epoch_iso8601(cap.last_signal_epoch_s)
            ));
            lines.push(format!(
                "Next increase: {}",
                boss_engine_utils::iso8601::format_epoch_iso8601(cap.next_increase_epoch_s)
            ));
        }
        if let Some(cap) = &view.routing.bedrock_concurrency {
            lines.extend(bedrock_concurrency_lines(cap));
        }
        if let Some(budget) = &view.routing.bedrock_budget {
            lines.extend(bedrock_budget_lines(budget));
        }
        if let Some(setting) = &view.routing.openrouter_max_workers {
            lines.push(crate::openrouter_concurrency::maximum_line(setting));
        }
        if let Some(budget) = &view.routing.openrouter_budget {
            lines.extend(openrouter_budget_lines(budget));
        }
        if audited {
            lines.push("recorded in engine audit log".to_owned());
        }
        Ok(lines.join("\n"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, clap::Args)]
pub(crate) struct PacingArgs {
    /// Show calculation reasons, all model groups, and run-history rates.
    #[arg(long)]
    pub(crate) details: bool,
    /// Optional driver slug (`agy`, `agy-3p`, `claude`, `codex`, `grok`, `kiro`) to inspect or override.
    pub(crate) driver: Option<String>,
    /// Override the concurrent worker cap for `<DRIVER>` (`>= 1`).
    #[arg(long, value_name = "MAX_WORKERS", requires = "driver", conflicts_with_all = ["disable", "auto"])]
    pub(crate) cap: Option<usize>,
    /// Disable short-window concurrency pacing for `<DRIVER>`.
    #[arg(long, requires = "driver", conflicts_with_all = ["cap", "auto"])]
    pub(crate) disable: bool,
    /// Restore automatic short-window concurrency pacing for `<DRIVER>`.
    #[arg(long, requires = "driver", conflicts_with_all = ["cap", "disable"])]
    pub(crate) auto: bool,
}

impl PacingArgs {
    pub(crate) fn validate_and_split(self) -> Result<(Option<String>, Option<DriverPacingOverride>)> {
        let driver = match self.driver {
            Some(raw) => {
                let slug = raw.trim().to_owned();
                if !DRIVER_QUOTA_ORDER.contains(&slug.as_str()) {
                    bail!(
                        "unknown driver '{slug}'; expected one of {}",
                        DRIVER_QUOTA_ORDER.join(", ")
                    );
                }
                Some(slug)
            }
            None => None,
        };
        let override_mode = if let Some(max_workers) = self.cap {
            if max_workers == 0 {
                bail!("--cap must be at least 1 worker (set share to 0% in traffic-split to stop routing to a driver)");
            }
            Some(DriverPacingOverride::Cap { max_workers })
        } else if self.disable {
            Some(DriverPacingOverride::Disabled)
        } else if self.auto {
            Some(DriverPacingOverride::Auto)
        } else {
            None
        };
        if override_mode.is_some() && driver.is_none() {
            bail!("--cap, --disable, and --auto require a <DRIVER> slug");
        }
        Ok((driver, override_mode))
    }
}

fn format_pacing_headline(status: &DriverPacingStatus) -> String {
    let workers = status.cap.map_or_else(
        || "No cap".to_owned(),
        |cap| format!("{} of {cap} workers", status.active_workers),
    );
    let state = match status.cap {
        Some(0) => {
            let resume = status
                .groups
                .iter()
                .filter(|g| g.cap == 0)
                .filter_map(|g| g.resume_at_epoch_s)
                .max();
            resume.map_or_else(
                || "Paused".to_owned(),
                |epoch| {
                    format!(
                        "Paused until {}",
                        boss_engine_utils::format_local::format_local_epoch(epoch)
                    )
                },
            )
        }
        Some(_) => "Paced".to_owned(),
        None => "OK".to_owned(),
    };
    let mode = match status.override_mode {
        DriverPacingOverride::Auto => "Auto",
        DriverPacingOverride::Cap { .. } => "Override",
        DriverPacingOverride::Disabled => "Cap off",
    };
    format!("{}: {state} · {workers} · {mode}", status.driver)
}

fn render_pacing(view: &TrafficSplitView, filter_driver: Option<&str>, json: bool, details: bool) -> Result<String> {
    let statuses: Vec<&DriverPacingStatus> = view
        .routing
        .pacing
        .iter()
        .filter(|s| filter_driver.is_none_or(|d| s.driver == d))
        .collect();
    if json {
        let body = serde_json::json!({
            "pacing": statuses,
            "configured_split": view.split,
            "effective_split": view.routing.effective,
        });
        return Ok(serde_json::to_string(&body)?);
    }
    if statuses.is_empty() {
        return Ok("No driver pacing state reported by engine.".to_owned());
    }
    let mut lines =
        vec!["Driver pacing (use --details for calculations and run history, --json for all data):".to_owned()];
    for status in statuses {
        lines.push(format_pacing_headline(status));
        if !details {
            continue;
        }
        let configured_share = view.split.share_for(&status.driver).unwrap_or(0);
        let effective_share = view
            .routing
            .effective
            .and_then(|e| e.share_for(&status.driver))
            .unwrap_or(0);
        lines.push(format!("  Share {configured_share}% -> effective {effective_share}%"));
        lines.push(format!("  {} active workers; {}", status.active_workers, status.reason));
        if status.measured_runs > 0 {
            let tok = status
                .tokens_per_worker_hour
                .map_or_else(|| "n/a".to_owned(), |v| format!("{v} tok/worker-h"));
            let req = status
                .requests_per_worker_hour_tenths
                .map_or_else(|| "n/a".to_owned(), |v| format!("{:.1} req/worker-h", v as f64 / 10.0));
            lines.push(format!("  run history ({} runs): {tok}, {req}", status.measured_runs));
        }
        for group in &status.groups {
            let group_name = group.model_group.as_deref().unwrap_or(&group.label);
            lines.push(format!(
                "  group {group_name}: cap {} ({} active, {:.1}% left, {:.2}%/worker-h) — {}",
                group.cap,
                group.active_workers,
                group.remaining_bps as f64 / 100.0,
                group.burn_bps_per_worker_hour as f64 / 100.0,
                group.reason
            ));
        }
    }
    Ok(lines.join("\n"))
}

const GET_PATH: &str = "/boss.client.v1.SettingsService/GetDriverTraffic";
const SET_LEVEL_PATH: &str = "/boss.client.v1.SettingsService/SetDriverTrafficLevel";
const SET_SPLIT_PATH: &str = "/boss.client.v1.SettingsService/SetDriverTrafficSplit";
const SET_PACING_PATH: &str = "/boss.client.v1.SettingsService/SetDriverPacingOverride";
const SET_OPENROUTER_BUDGET_PATH: &str = "/boss.client.v1.SettingsService/SetOpenRouterWeeklyBudget";
const SET_BEDROCK_BUDGET_PATH: &str = "/boss.client.v1.SettingsService/SetBedrockMonthlyBudget";

fn view_from_proto(response: proto::DriverTrafficResponse) -> Result<TrafficSplitView> {
    let (split, routing, levels) = driver_traffic_response_from_proto(response)?;
    view_from_reply(rpc::replies::DriverTrafficSplitResult { split, routing, levels })
}

async fn try_get_api(socket_path: &Option<String>) -> Result<Option<TrafficSplitView>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let response = api
        .try_operator_call(GET_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .get_driver_traffic(api_request(proto::GetDriverTrafficRequest {}))
                    .await
            }
        })
        .await?;
    response.map(|reply| view_from_proto(reply.into_inner())).transpose()
}

async fn try_set_level_api(
    socket_path: &Option<String>,
    driver: &str,
    level: DriverTrafficLevel,
) -> Result<Option<TrafficSplitView>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let body = proto::SetDriverTrafficLevelRequest {
        driver: driver.to_owned(),
        level: traffic_level_to_proto(level) as i32,
    };
    let response = api
        .try_operator_call(SET_LEVEL_PATH, || {
            let mut client = client.clone();
            let body = body.clone();
            async move { client.set_driver_traffic_level(api_request(body)).await }
        })
        .await?;
    response.map(|reply| view_from_proto(reply.into_inner())).transpose()
}

async fn try_set_split_api(
    socket_path: &Option<String>,
    split: DriverTrafficSplit,
) -> Result<Option<TrafficSplitView>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let body = proto::SetDriverTrafficSplitRequest {
        split: Some(driver_traffic_split_to_proto(split)),
    };
    let response = api
        .try_operator_call(SET_SPLIT_PATH, || {
            let mut client = client.clone();
            async move { client.set_driver_traffic_split(api_request(body)).await }
        })
        .await?;
    response.map(|reply| view_from_proto(reply.into_inner())).transpose()
}

async fn try_set_pacing_api(
    socket_path: &Option<String>,
    driver: String,
    override_mode: DriverPacingOverride,
) -> Result<Option<TrafficSplitView>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let body = proto::SetDriverPacingOverrideRequest {
        driver,
        override_mode: Some(driver_pacing_override_to_proto(override_mode)),
    };
    let response = api
        .try_operator_call(SET_PACING_PATH, || {
            let mut client = client.clone();
            let body = body.clone();
            async move { client.set_driver_pacing_override(api_request(body)).await }
        })
        .await?;
    response.map(|reply| view_from_proto(reply.into_inner())).transpose()
}

async fn try_set_openrouter_budget_api(
    socket_path: &Option<String>,
    limit_usd: u32,
) -> Result<Option<TrafficSplitView>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let response = api
        .try_operator_call(SET_OPENROUTER_BUDGET_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .set_open_router_weekly_budget(api_request(proto::SetOpenRouterWeeklyBudgetRequest { limit_usd }))
                    .await
            }
        })
        .await?;
    response.map(|reply| view_from_proto(reply.into_inner())).transpose()
}

async fn try_set_bedrock_budget_api(socket_path: &Option<String>, limit_usd: u32) -> Result<Option<TrafficSplitView>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = SettingsServiceClient::new(api.channel());
    let response = api
        .try_operator_call(SET_BEDROCK_BUDGET_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .set_bedrock_monthly_budget(api_request(proto::SetBedrockMonthlyBudgetRequest { limit_usd }))
                    .await
            }
        })
        .await?;
    response.map(|reply| view_from_proto(reply.into_inner())).transpose()
}

pub(crate) async fn run_pacing(socket_path: &Option<String>, json: bool, args: PacingArgs) -> Result<()> {
    let details = args.details;
    let (driver_filter, override_mode) = args.clone().validate_and_split()?;
    let view = match override_mode {
        Some(mode) => {
            let driver = driver_filter.clone().expect("validated driver for override");
            match try_set_pacing_api(socket_path, driver, mode).await? {
                Some(view) => view,
                None => {
                    return run_pacing_legacy(socket_path, json, args).await;
                }
            }
        }
        None => match try_get_api(socket_path).await? {
            Some(view) => view,
            None => return run_pacing_legacy(socket_path, json, args).await,
        },
    };
    println!("{}", render_pacing(&view, driver_filter.as_deref(), json, details)?);
    Ok(())
}

async fn run_pacing_legacy(socket_path: &Option<String>, json: bool, args: PacingArgs) -> Result<()> {
    let details = args.details;
    let (driver_filter, override_mode) = args.validate_and_split()?;
    let view = match override_mode {
        Some(mode) => {
            let driver = driver_filter.clone().expect("validated driver for override");
            request(
                socket_path,
                rpc::SetDriverPacingOverride {
                    driver,
                    override_mode: mode,
                },
            )
            .await?
        }
        None => read(socket_path).await?,
    };
    println!("{}", render_pacing(&view, driver_filter.as_deref(), json, details)?);
    Ok(())
}

fn parse_level_spec(spec: &str) -> Result<(String, DriverTrafficLevel)> {
    let Some((raw_driver, raw_level)) = spec.split_once('=') else {
        bail!("--level requires driver=level (e.g. grok=a_lot)");
    };
    let driver = raw_driver.trim();
    if DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER
        .iter()
        .all(|known| *known != driver)
    {
        bail!("unknown driver '{driver}'; expected one of grok, claude, codex, agy, agy-3p, kiro, bedrock, openrouter");
    }
    let level: DriverTrafficLevel = raw_level.trim().parse()?;
    Ok((driver.to_owned(), level))
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, args: TrafficSplitArgs) -> Result<()> {
    if let Some(spec) = args.level.clone() {
        if args.clone().into_target_split()?.is_some() {
            bail!("--level cannot be combined with exact percentage flags");
        }
        let (driver, level) = parse_level_spec(&spec)?;
        let view = match try_set_level_api(socket_path, &driver, level).await? {
            Some(view) => view,
            None => return run_legacy(socket_path, json, args).await,
        };
        println!("{}", render_with_audit(&view, json, true)?);
        return Ok(());
    }
    match args.clone().into_target_split()? {
        Some(target) => {
            let view = match try_set_split_api(socket_path, target).await? {
                Some(view) => view,
                None => return run_legacy(socket_path, json, args).await,
            };
            println!("{}", render_with_audit(&view, json, true)?);
        }
        None => {
            let view = match try_get_api(socket_path).await? {
                Some(view) => view,
                None => return run_legacy(socket_path, json, args).await,
            };
            println!("{}", render_with_audit(&view, json, false)?);
        }
    }
    Ok(())
}

async fn run_legacy(socket_path: &Option<String>, json: bool, args: TrafficSplitArgs) -> Result<()> {
    if let Some(spec) = args.level.clone() {
        if args.into_target_split()?.is_some() {
            bail!("--level cannot be combined with exact percentage flags");
        }
        let (driver, level) = parse_level_spec(&spec)?;
        let view = request(socket_path, rpc::SetDriverTrafficLevel { driver, level }).await?;
        println!("{}", render_with_audit(&view, json, true)?);
        return Ok(());
    }
    let (view, audited) = match args.into_target_split()? {
        Some(target) => (
            request(socket_path, rpc::SetDriverTrafficSplit { split: target }).await?,
            true,
        ),
        None => (read(socket_path).await?, false),
    };
    println!("{}", render_with_audit(&view, json, audited)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::FrontendRequest;
    use clap::Parser;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn configured_view(split: DriverTrafficSplit) -> TrafficSplitView {
        TrafficSplitView {
            split,
            routing: DriverEffectiveRouting::default(),
            levels: DriverTrafficLevelsStatus::default(),
        }
    }

    fn render(view: &TrafficSplitView, json: bool) -> Result<String> {
        render_with_audit(view, json, false)
    }

    #[test]
    fn flags_and_set_preserve_all_seven_explicit_shares() {
        let cli = crate::Cli::try_parse_from([
            "bossctl",
            "dispatch",
            "traffic-split",
            "--grok",
            "10",
            "--claude",
            "20",
            "--codex",
            "30",
            "--agy",
            "15",
            "--agy-3p",
            "15",
            "--kiro",
            "5",
            "--bedrock",
            "5",
        ])
        .unwrap();
        let crate::Command::Dispatch {
            action:
                crate::DispatchAction::TrafficSplit {
                    set,
                    grok,
                    claude,
                    codex,
                    agy,
                    agy_3p,
                    kiro,
                    bedrock,
                    openrouter,
                    level: _,
                },
        } = cli.command
        else {
            panic!("unexpected command")
        };
        let split = TrafficSplitArgs::builder()
            .maybe_set(set)
            .maybe_grok(grok)
            .maybe_claude(claude)
            .maybe_codex(codex)
            .maybe_agy(agy)
            .maybe_agy_3p(agy_3p)
            .maybe_kiro(kiro)
            .maybe_bedrock(bedrock)
            .maybe_openrouter(openrouter)
            .build()
            .into_target_split()
            .unwrap()
            .unwrap();
        assert_eq!(
            split,
            DriverTrafficSplit {
                kiro: 5,
                bedrock: 5,
                ..DriverTrafficSplit::with_agy_3p(10, 20, 30, 15, 15)
            }
        );
        assert_eq!(
            parse_set_spec("grok=10,claude=20,codex=30,agy=15,agy-3p=15,kiro=5,bedrock=5").unwrap(),
            split
        );
        assert!(parse_set_spec("kiro=50,kiro=50").is_err());
        assert!(parse_set_spec("bedrock=50,bedrock=50").is_err());
        assert!(
            TrafficSplitArgs::builder()
                .bedrock(101)
                .build()
                .into_target_split()
                .is_err()
        );
        assert_eq!(
            TrafficSplitArgs::builder()
                .bedrock(100)
                .build()
                .into_target_split()
                .unwrap()
                .unwrap()
                .bedrock,
            100
        );
        assert!(
            crate::Cli::try_parse_from([
                "bossctl",
                "dispatch",
                "traffic-split",
                "--set",
                "claude=100",
                "--bedrock",
                "0"
            ])
            .is_err()
        );
        assert!(
            crate::Cli::try_parse_from([
                "bossctl",
                "dispatch",
                "traffic-split",
                "--set",
                "claude=100",
                "--kiro",
                "0"
            ])
            .is_err()
        );
        assert!(render(&configured_view(split), false).unwrap().contains("bedrock: 5%"));
    }

    #[test]
    fn openrouter_share_can_be_set_and_is_always_shown() {
        let split = DriverTrafficSplit {
            openrouter: 5,
            ..DriverTrafficSplit::new(0, 95, 0, 0)
        };
        assert_eq!(parse_set_spec("claude=95,openrouter=5").unwrap(), split);
        assert_eq!(
            TrafficSplitArgs::builder()
                .claude(95)
                .openrouter(5)
                .build()
                .into_target_split()
                .unwrap(),
            Some(split)
        );
        assert!(
            crate::Cli::try_parse_from([
                "bossctl",
                "dispatch",
                "traffic-split",
                "--set",
                "claude=100",
                "--openrouter",
                "0"
            ])
            .is_err()
        );
        // Omitting the driver sets it to 0, and the output says so.
        let omitted = configured_view(parse_set_spec("claude=100").unwrap());
        assert!(
            render(&omitted, false)
                .unwrap()
                .contains("openrouter: 0% — of small coding tasks and revisions only")
        );
        let json: serde_json::Value = serde_json::from_str(&render(&omitted, true).unwrap()).unwrap();
        assert_eq!(json["openrouter"], 0);
    }

    #[test]
    fn zero_share_exclusions_are_visible() {
        assert!(crate::Cli::try_parse_from(["bossctl", "dispatch", "traffic-split", "--disable", "agy"]).is_err());
        assert!(crate::Cli::try_parse_from(["bossctl", "dispatch", "traffic-split", "--enable", "agy"]).is_err());
        let split = DriverTrafficSplit::new(54, 16, 30, 0);
        let text = render(&configured_view(split), false).unwrap();
        assert!(text.contains("agy: 0%"));
        assert!(text.contains("agy-3p: 0% — Antigravity (Claude)"));
        assert!(text.contains("agy excluded: 0% share"));
        assert!(text.contains("agy-3p excluded: 0% share"));
        assert!(text.contains("Configured driver traffic split"));
        let json: serde_json::Value = serde_json::from_str(&render(&configured_view(split), true).unwrap()).unwrap();
        assert_eq!(json["agy"], 0);
        assert_eq!(json["exclusions"][0], "agy excluded: 0% share");
        assert!(json.get("launch_enabled").is_none());
        assert!(json.get("effective_split").is_none());
        assert!(json.get("effective").is_none());
    }

    #[test]
    fn write_output_acknowledges_the_audit_record_and_denials_render_cleanly() {
        let view = configured_view(DriverTrafficSplit::new(0, 50, 0, 50));
        let text = render_with_audit(&view, false, true).unwrap();
        assert!(text.contains("recorded in engine audit log"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render_with_audit(&view, true, true).unwrap()).unwrap();
        assert_eq!(json["audited"], true);
        let read_json: serde_json::Value =
            serde_json::from_str(&render_with_audit(&view, true, false).unwrap()).unwrap();
        assert!(read_json.get("audited").is_none());

        let denial = boss_protocol::WorkerTierDenial::human_only("SetDriverTrafficSplit");
        let err = traffic_split_error(FrontendEvent::WorkerTierDenied { denial });
        let message = err.to_string();
        assert!(message.contains("refused"), "{message}");
        assert!(!message.contains("unexpected response"), "{message}");
    }

    #[test]
    fn render_shows_configured_and_effective_shares_separately() {
        let view = TrafficSplitView {
            split: DriverTrafficSplit::new(0, 50, 0, 50),
            routing: DriverEffectiveRouting {
                effective: Some(DriverTrafficSplit::new(0, 100, 0, 0)),
                exclusions: vec!["agy excluded: quota exhausted until 2026-01-01T00:00:00Z".into()],
                all_unavailable: false,
                kiro_concurrency: None,
                bedrock_concurrency: None,
                bedrock_max_workers: None,
                openrouter_max_workers: None,
                bedrock_budget: None,
                openrouter_budget: None,
                pacing: Vec::new(),
            },
            levels: DriverTrafficLevelsStatus::default(),
        };
        let text = render(&view, false).unwrap();
        assert!(text.contains("agy: 50%"));
        assert!(text.contains("  claude: 100%"));
        assert!(text.contains("agy excluded: quota exhausted until"));
        assert!(!text.contains("Effective routing: none"));
        let json: serde_json::Value = serde_json::from_str(&render(&view, true).unwrap()).unwrap();
        assert_eq!(json["agy"], 50);
        assert_eq!(json["effective"]["claude"], 100);
        assert_eq!(json["effective"]["agy"], 0);
        assert!(json.get("all_unavailable").is_none());
    }

    #[test]
    fn render_names_the_all_drivers_unavailable_case_without_editing_configured() {
        let view = TrafficSplitView {
            split: DriverTrafficSplit::new(25, 25, 25, 25),
            routing: DriverEffectiveRouting {
                effective: None,
                exclusions: vec!["claude excluded: quota exhausted until 2026-01-01T00:00:00Z".into()],
                all_unavailable: true,
                kiro_concurrency: None,
                bedrock_concurrency: None,
                bedrock_max_workers: None,
                openrouter_max_workers: None,
                bedrock_budget: None,
                openrouter_budget: None,
                pacing: Vec::new(),
            },
            levels: DriverTrafficLevelsStatus::default(),
        };
        let text = render(&view, false).unwrap();
        assert!(text.contains("claude: 25%"));
        assert!(text.contains("Effective routing: none"));
        assert!(!text.contains("  claude:"));
        let json: serde_json::Value = serde_json::from_str(&render(&view, true).unwrap()).unwrap();
        assert_eq!(json["claude"], 25);
        assert!(json.get("effective").is_none());
        assert_eq!(json["all_unavailable"], true);
    }

    #[test]
    fn render_shows_the_kiro_concurrency_cap_without_rewriting_shares() {
        let view = TrafficSplitView {
            split: DriverTrafficSplit {
                kiro: 20,
                claude: 80,
                ..DriverTrafficSplit::new(0, 0, 0, 0)
            },
            routing: DriverEffectiveRouting {
                effective: Some(DriverTrafficSplit {
                    kiro: 20,
                    claude: 80,
                    ..DriverTrafficSplit::new(0, 0, 0, 0)
                }),
                exclusions: Vec::new(),
                all_unavailable: false,
                kiro_concurrency: Some(boss_protocol::KiroConcurrencyLimit {
                    limit: 7,
                    occupancy: 7,
                    last_signal_epoch_s: 1_000,
                    next_increase_epoch_s: 1_600,
                    last_signal: "CREDIT_CONSUMPTION_RATE_EXCEEDED".into(),
                }),
                bedrock_concurrency: None,
                bedrock_max_workers: None,
                openrouter_max_workers: None,
                bedrock_budget: None,
                openrouter_budget: None,
                pacing: Vec::new(),
            },
            levels: DriverTrafficLevelsStatus::default(),
        };
        let text = render(&view, false).unwrap();
        assert!(text.contains("kiro: 20%"), "{text}");
        assert!(text.contains("Kiro concurrency: limited to 7 (occupancy 7)"), "{text}");
        assert!(
            text.contains("Last rate-limit signal: CREDIT_CONSUMPTION_RATE_EXCEEDED"),
            "{text}"
        );
        assert!(text.contains("Next increase:"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render(&view, true).unwrap()).unwrap();
        assert_eq!(json["kiro"], 20);
        assert_eq!(json["kiro_concurrency"]["limit"], 7);
        assert_eq!(json["kiro_concurrency"]["occupancy"], 7);
    }

    #[test]
    fn render_shows_the_bedrock_concurrency_cap_and_overflow_state() {
        let mut view = configured_view(DriverTrafficSplit::new(0, 100, 0, 0));
        let mut cap = BedrockConcurrencyLimit::builder()
            .limit(1)
            .max_limit(1)
            .occupancy(0)
            .adaptive_enabled(true)
            .build();
        view.routing.bedrock_concurrency = Some(cap.clone());
        let text = render(&view, false).unwrap();
        assert!(text.contains("Bedrock concurrency: 0 / 1 active"), "{text}");
        assert!(!text.contains("overflow routed"), "{text}");
        assert!(!text.contains("Bedrock configured maximum"), "{text}");
        assert!(!text.contains("Last Bedrock throttle signal"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render(&view, true).unwrap()).unwrap();
        assert_eq!(json["bedrock_concurrency"]["overflowing"], false);

        cap.max_limit = 2;
        cap.progress_line = Some("Next increase, to 2: 1 more request.".into());
        view.routing.bedrock_concurrency = Some(cap.clone());
        let text = render(&view, false).unwrap();
        assert!(text.contains("Next increase, to 2: 1 more request."), "{text}");

        cap.max_limit = 3;
        cap.occupancy = 2;
        cap.adaptive_enabled = false;
        cap.last_signal_epoch_s = Some(1_000);
        cap.last_signal = Some("HTTP 429".into());
        view.routing.bedrock_concurrency = Some(cap);
        let text = render(&view, false).unwrap();
        assert!(
            text.contains("Bedrock concurrency: 2 / 1 active — overflow routed to eligible drivers"),
            "{text}"
        );
        assert!(text.contains("Bedrock configured maximum: 3"), "{text}");
        assert!(text.contains("Bedrock adaptive concurrency: off"), "{text}");
        assert!(
            text.contains("Last Bedrock throttle signal: HTTP 429 at 1970-01-01T00:16:40Z"),
            "{text}"
        );
        let json: serde_json::Value = serde_json::from_str(&render(&view, true).unwrap()).unwrap();
        assert_eq!(json["bedrock_concurrency"]["limit"], 1);
        assert_eq!(json["bedrock_concurrency"]["max_limit"], 3);
        assert_eq!(json["bedrock_concurrency"]["occupancy"], 2);
        assert_eq!(json["bedrock_concurrency"]["overflowing"], true);
    }

    #[test]
    fn command_and_output_include_every_share_including_zero() {
        let cli = crate::Cli::try_parse_from(["bossctl", "--json", "dispatch", "traffic-split"]).unwrap();
        assert!(matches!(
            cli.command,
            crate::Command::Dispatch {
                action: crate::DispatchAction::TrafficSplit {
                    set: None,
                    grok: None,
                    claude: None,
                    codex: None,
                    agy: None,
                    agy_3p: None,
                    kiro: None,
                    bedrock: None,
                    openrouter: None,
                    level: None,
                }
            }
        ));
        let split = DriverTrafficSplit::new(0, 30, 70, 0);
        let rendered = render(&configured_view(split), false).unwrap();
        for (driver, share) in [("grok", 0), ("claude", 30), ("codex", 70), ("agy", 0), ("agy-3p", 0)] {
            assert!(rendered.contains(&format!("{driver}: {share}%")));
        }
        assert_eq!(
            serde_json::from_str::<DriverTrafficSplit>(&render(&configured_view(split), true).unwrap()).unwrap(),
            split
        );
    }

    #[test]
    fn parser_accepts_set_and_per_driver_flags_and_rejects_bad_inputs() {
        let cli = crate::Cli::try_parse_from([
            "bossctl",
            "dispatch",
            "traffic-split",
            "--set",
            "grok=10,claude=60,codex=30,agy=0",
        ])
        .unwrap();
        let crate::Command::Dispatch {
            action:
                crate::DispatchAction::TrafficSplit {
                    set,
                    grok,
                    claude,
                    codex,
                    agy,
                    agy_3p,
                    kiro,
                    bedrock,
                    openrouter,
                    level: _,
                },
        } = cli.command
        else {
            panic!("unexpected command");
        };
        assert_eq!(
            TrafficSplitArgs::builder()
                .maybe_set(set)
                .maybe_grok(grok)
                .maybe_claude(claude)
                .maybe_codex(codex)
                .maybe_agy(agy)
                .maybe_agy_3p(agy_3p)
                .maybe_kiro(kiro)
                .maybe_bedrock(bedrock)
                .maybe_openrouter(openrouter)
                .build()
                .into_target_split()
                .unwrap(),
            Some(DriverTrafficSplit::new(10, 60, 30, 0))
        );

        let cli = crate::Cli::try_parse_from([
            "bossctl",
            "dispatch",
            "traffic-split",
            "--claude",
            "30",
            "--codex",
            "70",
        ])
        .unwrap();
        let crate::Command::Dispatch {
            action:
                crate::DispatchAction::TrafficSplit {
                    set,
                    grok,
                    claude,
                    codex,
                    agy,
                    agy_3p,
                    kiro,
                    bedrock,
                    openrouter,
                    level: _,
                },
        } = cli.command
        else {
            panic!("unexpected command");
        };
        assert_eq!(
            TrafficSplitArgs::builder()
                .maybe_set(set)
                .maybe_grok(grok)
                .maybe_claude(claude)
                .maybe_codex(codex)
                .maybe_agy(agy)
                .maybe_agy_3p(agy_3p)
                .maybe_kiro(kiro)
                .maybe_bedrock(bedrock)
                .maybe_openrouter(openrouter)
                .build()
                .into_target_split()
                .unwrap(),
            Some(DriverTrafficSplit::new(0, 30, 70, 0))
        );

        let cli = crate::Cli::try_parse_from(["bossctl", "dispatch", "traffic-split", "--agy-3p", "100"]).unwrap();
        let crate::Command::Dispatch {
            action:
                crate::DispatchAction::TrafficSplit {
                    set,
                    grok,
                    claude,
                    codex,
                    agy,
                    agy_3p,
                    kiro,
                    bedrock,
                    openrouter,
                    level: _,
                },
        } = cli.command
        else {
            panic!("unexpected command");
        };
        assert_eq!(
            TrafficSplitArgs::builder()
                .maybe_set(set)
                .maybe_grok(grok)
                .maybe_claude(claude)
                .maybe_codex(codex)
                .maybe_agy(agy)
                .maybe_agy_3p(agy_3p)
                .maybe_kiro(kiro)
                .maybe_bedrock(bedrock)
                .maybe_openrouter(openrouter)
                .build()
                .into_target_split()
                .unwrap(),
            Some(DriverTrafficSplit::with_agy_3p(0, 0, 0, 0, 100))
        );
        assert_eq!(
            TrafficSplitArgs::builder()
                .set("grok=10,claude=20,codex=30,agy=35,agy-3p=5")
                .build()
                .into_target_split()
                .unwrap(),
            Some(DriverTrafficSplit::with_agy_3p(10, 20, 30, 35, 5))
        );

        // Mixing --set and per-driver flags is rejected by clap.
        assert!(
            crate::Cli::try_parse_from([
                "bossctl",
                "dispatch",
                "traffic-split",
                "--set",
                "claude=100",
                "--grok",
                "0",
            ])
            .is_err()
        );

        // Invalid --set specs and non-100 totals are rejected client-side.
        for bad in [
            "",
            "claude",
            "unknown=100",
            "claude=50,claude=50",
            "claude=abc",
            "grok=50,claude=40",
        ] {
            let err = TrafficSplitArgs::builder()
                .set(bad)
                .build()
                .into_target_split()
                .unwrap_err();
            assert!(!err.to_string().is_empty(), "{bad}");
        }
        let err = TrafficSplitArgs::builder()
            .grok(50)
            .claude(50)
            .codex(50)
            .agy(0)
            .agy_3p(0)
            .build()
            .into_target_split()
            .unwrap_err();
        assert!(err.to_string().contains("got 150"), "{err}");
    }

    #[test]
    fn parser_accepts_one_driver_level_and_rejects_mixing_with_percentages() {
        let cli =
            crate::Cli::try_parse_from(["bossctl", "dispatch", "traffic-split", "--level", "grok=a_lot"]).unwrap();
        let crate::Command::Dispatch {
            action: crate::DispatchAction::TrafficSplit { level, grok, .. },
        } = cli.command
        else {
            panic!("unexpected command");
        };
        assert_eq!(level.as_deref(), Some("grok=a_lot"));
        assert!(grok.is_none());
        let (driver, parsed) = parse_level_spec("grok=a-little").unwrap();
        assert_eq!(driver, "grok");
        assert_eq!(parsed, DriverTrafficLevel::ALittle);
        assert!(parse_level_spec("gemini=normal").is_err());
        assert!(
            crate::Cli::try_parse_from([
                "bossctl",
                "dispatch",
                "traffic-split",
                "--level",
                "grok=a_lot",
                "--grok",
                "10",
            ])
            .is_err()
        );
    }

    #[test]
    fn render_shows_levels_beside_percentages_and_marks_custom() {
        let levels = boss_protocol::DriverTrafficLevels {
            grok: DriverTrafficLevel::ALot,
            agy: DriverTrafficLevel::Normal,
            agy_3p: DriverTrafficLevel::Normal,
            codex: DriverTrafficLevel::ALittle,
            bedrock: DriverTrafficLevel::ALittle,
            openrouter: DriverTrafficLevel::Off,
            claude: DriverTrafficLevel::Off,
            kiro: DriverTrafficLevel::Off,
        };
        let view = TrafficSplitView {
            split: levels.to_split().unwrap(),
            routing: DriverEffectiveRouting::default(),
            levels: DriverTrafficLevelsStatus {
                custom: true,
                last_on: None,
                levels: Some(levels),
                preview: false,
            },
        };
        let text = render(&view, false).unwrap();
        assert!(text.contains("Custom percentages"), "{text}");
        assert!(text.contains("grok: A lot 60%"), "{text}");
        assert!(text.contains("agy: Normal 15%"), "{text}");
        let json: serde_json::Value = serde_json::from_str(&render(&view, true).unwrap()).unwrap();
        assert_eq!(json["grok"], 60);
        assert_eq!(json["custom"], true);
        assert_eq!(json["levels"]["grok"], "a_lot");
    }

    #[tokio::test]
    async fn sets_split_over_socket_and_rejects_invalid_total_before_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("set-split.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let line = BufReader::new(reader).lines().next_line().await.unwrap().unwrap();
            let request: boss_protocol::FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
            let FrontendRequest::SetDriverTrafficSplit { split } = request.payload else {
                panic!("expected SetDriverTrafficSplit, got {:?}", request.payload);
            };
            assert_eq!(split, DriverTrafficSplit::new(10, 60, 30, 0));
            let event = boss_protocol::FrontendEventEnvelope::response(
                request.request_id,
                FrontendEvent::DriverTrafficSplitResult {
                    split,
                    routing: DriverEffectiveRouting::default(),
                    levels: DriverTrafficLevelsStatus::default(),
                },
            );
            let mut bytes = serde_json::to_vec(&event).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).await.unwrap();
        });

        let sock_str = Some(socket.to_string_lossy().into_owned());
        run_legacy(
            &sock_str,
            true,
            TrafficSplitArgs::builder()
                .set("grok=10,claude=60,codex=30,agy=0")
                .build(),
        )
        .await
        .unwrap();
        server.await.unwrap();

        // An invalid total must fail client-side without touching any socket.
        let missing_socket = Some(dir.path().join("never-connected.sock").to_string_lossy().into_owned());
        let err = run(
            &missing_socket,
            false,
            TrafficSplitArgs::builder()
                .set("grok=10,claude=20,codex=30,agy=0")
                .build(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("sum to exactly 100"), "{err}");
    }

    #[tokio::test]
    async fn reads_engine_response_and_surfaces_errors() {
        for response in [
            FrontendEvent::DriverTrafficSplitResult {
                split: DriverTrafficSplit::new(0, 30, 70, 0),
                routing: DriverEffectiveRouting::default(),
                levels: DriverTrafficLevelsStatus::default(),
            },
            FrontendEvent::WorkError {
                message: "persisted split is invalid".to_owned(),
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("split.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let expected = response.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (reader, mut writer) = stream.into_split();
                    let Some(line) = BufReader::new(reader).lines().next_line().await.unwrap() else {
                        continue;
                    };
                    let request: boss_protocol::FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
                    assert!(matches!(request.payload, FrontendRequest::GetDriverTrafficSplit));
                    let event = boss_protocol::FrontendEventEnvelope::response(request.request_id, response);
                    let mut bytes = serde_json::to_vec(&event).unwrap();
                    bytes.push(b'\n');
                    writer.write_all(&bytes).await.unwrap();
                    break;
                }
            });
            let result = read(&Some(socket.to_string_lossy().into_owned())).await;
            server.await.unwrap();
            match expected {
                FrontendEvent::DriverTrafficSplitResult { split, .. } => {
                    assert_eq!(result.unwrap().split, split)
                }
                FrontendEvent::WorkError { message } => assert!(result.unwrap_err().to_string().contains(&message)),
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn pacing_subcommand_renders_caps_and_sends_overrides() {
        assert!(crate::Cli::try_parse_from(["bossctl", "dispatch", "pacing", "--cap", "4"]).is_err());
        assert!(
            crate::Cli::try_parse_from(["bossctl", "dispatch", "pacing", "claude", "--cap", "4", "--disable"]).is_err()
        );

        let status = DriverPacingStatus::builder()
            .driver("claude")
            .cap(2)
            .active_workers(1)
            .reason("62.0% of Current session left over 3h00m (8.15%/worker-h prior -> cap 2)")
            .measured_runs(15)
            .tokens_per_worker_hour(325_201)
            .requests_per_worker_hour_tenths(133)
            .build();
        let view = TrafficSplitView {
            split: DriverTrafficSplit::new(0, 60, 40, 0),
            routing: DriverEffectiveRouting {
                effective: Some(DriverTrafficSplit::new(0, 60, 40, 0)),
                exclusions: Vec::new(),
                all_unavailable: false,
                kiro_concurrency: None,
                bedrock_concurrency: None,
                bedrock_max_workers: None,
                openrouter_max_workers: None,
                bedrock_budget: None,
                openrouter_budget: None,
                pacing: vec![status.clone()],
            },
            levels: DriverTrafficLevelsStatus::default(),
        };
        let text = render_pacing(&view, None, false, true).unwrap();
        assert!(text.contains("claude: Paced · 1 of 2 workers · Auto"));
        let compact = render_pacing(&view, None, false, false).unwrap();
        assert!(!compact.contains("worker-h"));
        assert!(!compact.contains(&status.reason));
        assert!(compact.contains("--details"));
        assert!(text.contains("325201 tok/worker-h"));
        assert!(text.contains("13.3 req/worker-h"));
        let json: serde_json::Value = serde_json::from_str(&render_pacing(&view, None, true, false).unwrap()).unwrap();
        assert_eq!(json["pacing"][0]["cap"], 2);

        // Zero cap fails client-side before touching any socket.
        let missing = Some("/tmp/bossctl-never-opened-pacing.sock".to_owned());
        let err = run_pacing(
            &missing,
            false,
            PacingArgs {
                details: false,
                driver: Some("claude".to_owned()),
                cap: Some(0),
                disable: false,
                auto: false,
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("at least 1 worker"), "{err}");

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pacing.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let line = BufReader::new(reader).lines().next_line().await.unwrap().unwrap();
            let request: boss_protocol::FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
            let FrontendRequest::SetDriverPacingOverride { driver, override_mode } = request.payload else {
                panic!("expected SetDriverPacingOverride, got {:?}", request.payload);
            };
            assert_eq!(driver, "claude");
            assert_eq!(override_mode, DriverPacingOverride::Cap { max_workers: 4 });
            let event = boss_protocol::FrontendEventEnvelope::response(
                request.request_id,
                FrontendEvent::DriverTrafficSplitResult {
                    split: DriverTrafficSplit::new(0, 60, 40, 0),
                    routing: DriverEffectiveRouting {
                        effective: Some(DriverTrafficSplit::new(0, 60, 40, 0)),
                        exclusions: Vec::new(),
                        all_unavailable: false,
                        kiro_concurrency: None,
                        bedrock_concurrency: None,
                        bedrock_max_workers: None,
                        openrouter_max_workers: None,
                        bedrock_budget: None,
                        openrouter_budget: None,
                        pacing: vec![
                            DriverPacingStatus::builder()
                                .driver("claude")
                                .cap(4)
                                .active_workers(1)
                                .override_mode(DriverPacingOverride::Cap { max_workers: 4 })
                                .reason("Operator override caps concurrency at 4 workers")
                                .build(),
                        ],
                    },
                    levels: DriverTrafficLevelsStatus::default(),
                },
            );
            let mut bytes = serde_json::to_vec(&event).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).await.unwrap();
        });
        run_pacing_legacy(
            &Some(socket.to_string_lossy().into_owned()),
            false,
            PacingArgs {
                details: false,
                driver: Some("claude".to_owned()),
                cap: Some(4),
                disable: false,
                auto: false,
            },
        )
        .await
        .unwrap();
        server.await.unwrap();
    }

    #[test]
    fn pacing_driver_help_lists_every_quota_slug() {
        let err = PacingArgs {
            details: false,
            driver: Some("not-a-driver".to_owned()),
            cap: None,
            disable: false,
            auto: false,
        }
        .validate_and_split()
        .unwrap_err()
        .to_string();
        for slug in DRIVER_QUOTA_ORDER {
            assert!(err.contains(slug), "{err}");
        }
        let (driver, mode) = PacingArgs {
            details: false,
            driver: Some("agy-3p".to_owned()),
            cap: Some(2),
            disable: false,
            auto: false,
        }
        .validate_and_split()
        .unwrap();
        assert_eq!(driver.as_deref(), Some("agy-3p"));
        assert_eq!(mode, Some(DriverPacingOverride::Cap { max_workers: 2 }));
        let (kiro, _) = PacingArgs {
            details: false,
            driver: Some("kiro".to_owned()),
            cap: None,
            disable: true,
            auto: false,
        }
        .validate_and_split()
        .unwrap();
        assert_eq!(kiro.as_deref(), Some("kiro"));
    }

    #[test]
    fn render_openrouter_budget_labels_reported_usage_and_estimated_part() {
        let budget = OpenRouterWeeklyBudgetStatus::builder()
            .week_key("2026-12-28")
            .limit_usd(10)
            .spent_microusd(9_500_000)
            .reported_microusd(9_000_000)
            .estimated_microusd(500_000)
            .reserved_microusd(0)
            .state(boss_protocol::OpenRouterBudgetState::NearLimit)
            .held(false)
            .reason("OpenRouter spend is at 95% of the weekly dollar limit.")
            .resets_at_epoch_s(1_798_761_600)
            .build();
        let text = render_openrouter_budget(&budget, false, true).unwrap();
        assert!(text.contains("OpenRouter-reported usage"), "{text}");
        assert!(text.contains("estimated"), "{text}");
        assert!(text.contains("5.5% card fee"), "{text}");
        assert!(text.contains("Week resets at:"), "{text}");
        assert!(text.contains("recorded in engine audit log"), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&render_openrouter_budget(&budget, true, false).unwrap()).unwrap();
        assert_eq!(json["limit_usd"], 10);
        assert_eq!(json["spent_usd"], 9.5);
        assert_eq!(json["estimated_usd"], 0.5);
        assert_eq!(json["state"], "near_limit");
        assert!(json["estimate_label"].as_str().unwrap().contains("5.5%"));
    }

    #[test]
    fn render_bedrock_budget_labels_list_price_estimate_and_held_state() {
        let budget = BedrockMonthlyBudgetStatus::builder()
            .month_key("2026-12")
            .limit_usd(200)
            .spent_microusd(204_500_000)
            .state(BedrockBudgetState::LimitReached)
            .held(true)
            .reason("Bedrock monthly dollar limit reached ($204.50 / $200.00 estimate at list price, not the AWS bill); resets 2027-01-01 00:00 +00:00.")
            .resets_at_epoch_s(1_798_761_600)
            .build();
        let text = render_bedrock_budget(&budget, false, true).unwrap();
        assert!(text.contains("$204.50 / $200.00 in 2026-12"), "{text}");
        assert!(text.contains("estimate at list price, not the AWS bill"), "{text}");
        assert!(text.contains("held (limit reached)"), "{text}");
        assert!(text.contains("Zero blocks all new Bedrock launches"), "{text}");
        assert!(text.contains("recorded in engine audit log"), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&render_bedrock_budget(&budget, true, false).unwrap()).unwrap();
        assert_eq!(json["limit_usd"], 200);
        assert_eq!(json["spent_usd"], 204.5);
        assert_eq!(json["held"], true);
        assert_eq!(json["state"], "limit_reached");
        assert_eq!(json["estimate_label"], "estimate at list price, not the AWS bill");
    }
}
