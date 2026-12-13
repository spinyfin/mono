//! `bossctl pause`/`resume`/`state` and the per-system `dispatch
//! pause`/`automation pause` verbs they wrap — dispatch-pause and
//! automation-pause state, including the operator-supplied reason a pause
//! must carry (see [`boss_protocol::PauseReason`] at the engine layer).

use anyhow::{Result, anyhow, bail};
use boss_client::RpcCallError;
use boss_protocol::{
    CoordinatorConfigStatus, CoordinatorsConfigSnapshot, DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND, DispatchFocusState,
    DispatchPauseScope, EngineHealthIssue, EngineHealthReport, FailureStreakPhase, GITHUB_API_TRAFFIC_FLAG_NAME,
    SpawnFailureStreak, rpc,
};
use boss_protocol_client_convert::{
    DispatchSnapshot, automation_state_from_proto, dispatch_snapshot_from_proto, dispatch_state_from_proto,
    engine_condition_from_proto,
};
use boss_protocol_client_operator::v1 as proto;

use super::api_client::{ApiClient, PermissionHint, operator_rpc_error, request, take_operator_outcome};
use super::{PauseArg, PauseSystem, connect, typed_rpc_reply};

#[derive(clap::Subcommand, Debug)]
pub(super) enum GithubAction {
    /// Pause all engine-originated GitHub API and `gh` CLI calls (`github_api_traffic = off`).
    Pause,
    /// Resume engine-originated GitHub API and `gh` CLI calls (`github_api_traffic = on`).
    Resume,
    /// Show whether engine-originated GitHub API traffic is currently paused or running.
    State,
}

const GET_DISPATCH_STATE_PATH: &str = "/boss.client.v1.SettingsService/GetDispatchState";
const SET_DISPATCH_PAUSED_PATH: &str = "/boss.client.v1.SettingsService/SetDispatchPaused";
const SET_AUTOMATION_PAUSED_PATH: &str = "/boss.client.v1.SettingsService/SetAutomationPaused";
const GET_CONDITIONS_PATH: &str = "/boss.client.v1.SettingsService/GetConditions";

const ALL_SPAWNS_UNCONFIRMED: &str = "engine did not confirm an operator all_spawns pause; \
     update the running engine and retry --all-spawns, then verify with dispatch state";

/// Require an operator-supplied `--reason` before `bossctl pause`
/// actually pauses anything. `Command::Pause::reason` stays
/// `Option<String>` in the clap struct (so `bossctl pause state`, which
/// only prints status, doesn't need one), but every path that pauses a
/// system genuinely requires a reason — this is where that requirement
/// is enforced, with a clear non-zero-exit error naming the missing
/// flag rather than a fabricated stand-in. `dispatch pause` and
/// `automation pause` enforce the same requirement declaratively via
/// clap instead, since their `--reason` is unconditionally required.
pub(super) fn require_pause_reason(reason: Option<String>) -> Result<String> {
    reason.ok_or_else(|| anyhow::anyhow!("--reason is required to pause (why are these systems being paused?)"))
}

/// The scope `--all-spawns` selects: all spawns when set, otherwise the
/// default (new work held, reviews exempt).
pub(super) fn dispatch_pause_scope(all_spawns: bool) -> DispatchPauseScope {
    if all_spawns {
        DispatchPauseScope::AllSpawns
    } else {
        DispatchPauseScope::NewWork
    }
}

/// Current dispatch-pause state as returned by
/// [`FrontendRequest::SetDispatchPaused`] / [`FrontendRequest::GetDispatchState`].
pub(super) struct DispatchPauseState {
    pub(super) paused: bool,
    pub(super) paused_since_epoch_s: Option<u64>,
    pub(super) reason: Option<String>,
    /// What the pause holds; `None` while running.
    pub(super) scope: Option<DispatchPauseScope>,
    /// Who paused (`"operator"` / `"breaker"`); `None` while running.
    pub(super) origin: Option<String>,
}

impl DispatchPauseState {
    /// Build from the engine's typed reply. An engine that predates the scope
    /// and origin fields only had the two historical pauses, which
    /// `reviews_exempt` tells apart: an exempting pause was the operator's
    /// default, a reviews-holding one the breaker's.
    pub(super) fn from_reply(reply: rpc::replies::DispatchStateResult) -> Self {
        let rpc::replies::DispatchStateResult {
            paused,
            paused_since_epoch_s,
            reviews_exempt,
            reason,
            scope,
            origin,
        } = reply;
        let (scope, origin) = if paused {
            (
                Some(scope.unwrap_or(if reviews_exempt {
                    DispatchPauseScope::NewWork
                } else {
                    DispatchPauseScope::AllSpawns
                })),
                Some(origin.unwrap_or_else(|| if reviews_exempt { "operator" } else { "breaker" }.to_owned())),
            )
        } else {
            (None, None)
        };
        DispatchPauseState {
            paused,
            paused_since_epoch_s,
            reason,
            scope,
            origin,
        }
    }

    /// The scope to report (the new-work default if none, which only a
    /// running state has and nothing prints a scope for).
    pub(super) fn resolved_scope(&self) -> DispatchPauseScope {
        self.scope.unwrap_or_default()
    }

    pub(super) fn resolved_origin(&self) -> &str {
        self.origin.as_deref().unwrap_or("operator")
    }

    /// Whether the pause exempts PR reviews; `false` while running (an
    /// absent pause exempts nothing because it holds nothing).
    pub(super) fn reviews_exempt(&self) -> bool {
        self.paused && !self.resolved_scope().holds_reviews()
    }

    /// The JSON every `bossctl` dispatch-pause surface prints, so the scope
    /// is reported identically by `dispatch pause`, `dispatch state`,
    /// `pause` and `state`. `scope` and `origin` are `null` while running.
    pub(super) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "paused": self.paused,
            "paused_since_epoch_s": self.paused_since_epoch_s,
            "reviews_exempt": self.reviews_exempt(),
            "scope": self.scope.map(DispatchPauseScope::as_str),
            "origin": self.origin,
            "reason": self.reason,
        })
    }
}

/// Current automation-pause state as returned by
/// [`FrontendRequest::SetAutomationPaused`] / [`FrontendRequest::GetAutomationState`].
pub(super) struct AutomationPauseState {
    pub(super) paused: bool,
    pub(super) paused_since_epoch_s: Option<u64>,
    pub(super) reason: Option<String>,
}

/// Composed dispatch snapshot from the typed API. `None` means
/// `client_operator_api` is off and the caller should use the older socket.
pub(super) async fn try_dispatch_snapshot(socket_path: &Option<String>) -> Result<Option<DispatchSnapshot>> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = api.settings_client();
    take_operator_outcome(
        GET_DISPATCH_STATE_PATH,
        api.call_outcome_with_status(GET_DISPATCH_STATE_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .get_dispatch_state(request(proto::GetDispatchStateRequest {}))
                    .await
                    .map(|reply| reply.into_inner())
            }
        })
        .await,
        |status| operator_rpc_error("GetDispatchState", &api, GET_DISPATCH_STATE_PATH, status),
    )?
    .map(|response| {
        dispatch_snapshot_from_proto(response).map_err(|error| anyhow!("engine rejected GetDispatchState: {error}"))
    })
    .transpose()
}

fn focus_from_snapshot(snapshot: &DispatchSnapshot) -> Result<DispatchFocusState, String> {
    match (&snapshot.focus, &snapshot.focus_error) {
        (Some(focus), None) => Ok(focus.clone()),
        (_, Some(error)) => Err(error.clone()),
        (None, None) => Err("focus unavailable".into()),
    }
}

fn coordinators_from_snapshot(snapshot: &DispatchSnapshot) -> Result<Option<CoordinatorsConfigSnapshot>, String> {
    match (&snapshot.coordinators, &snapshot.coordinators_error) {
        (_, Some(error)) => Err(error.clone()),
        (coordinators, None) => Ok(coordinators.clone()),
    }
}

fn automation_from_snapshot(snapshot: &DispatchSnapshot) -> AutomationPauseState {
    AutomationPauseState {
        paused: snapshot.automation.paused,
        paused_since_epoch_s: snapshot.automation.paused_since_epoch_s,
        reason: snapshot.automation.reason.clone(),
    }
}

/// `reason` is `Some` to pause (with that reason) and `None` to resume —
/// mirrors the required-only-when-pausing contract on the wire request.
/// `scope` is sent only when pausing; resuming has no scope.
async fn set_dispatch_paused_raw(
    socket_path: &Option<String>,
    reason: Option<String>,
    scope: DispatchPauseScope,
) -> Result<DispatchPauseState> {
    let paused = reason.is_some();
    let require_all_spawns = paused && scope == DispatchPauseScope::AllSpawns;
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = api.settings_client();
    let body = proto::SetDispatchPausedRequest {
        paused,
        reason: reason.clone(),
        scope: require_all_spawns.then_some(proto::DispatchPauseScope::AllSpawns as i32),
    };
    match take_operator_outcome(
        SET_DISPATCH_PAUSED_PATH,
        api.call_outcome_with_status(SET_DISPATCH_PAUSED_PATH, || {
            let mut client = client.clone();
            let body = body.clone();
            async move {
                client
                    .set_dispatch_paused(request(body))
                    .await
                    .map(|reply| reply.into_inner())
            }
        })
        .await,
        |status| {
            if require_all_spawns && !matches!(status.code(), tonic::Code::Unavailable | tonic::Code::DeadlineExceeded)
            {
                anyhow!("{ALL_SPAWNS_UNCONFIRMED}")
            } else {
                operator_rpc_error("SetDispatchPaused", &api, SET_DISPATCH_PAUSED_PATH, status)
            }
        },
    )? {
        Some(response) => {
            let reply = dispatch_state_from_proto(response)
                .map_err(|error| anyhow!("engine rejected SetDispatchPaused: {error}"))?;
            validate_dispatch_pause_reply(reply, require_all_spawns)
        }
        None => {
            let mut client = connect(socket_path).await?;
            set_dispatch_paused_from_call(
                client
                    .call(rpc::SetDispatchPaused {
                        paused,
                        reason,
                        scope: require_all_spawns.then_some(scope),
                    })
                    .await,
                require_all_spawns,
            )
        }
    }
}

/// Map a SetDispatchPaused wire result. An all-spawns pause that the engine
/// does not confirm — Error, WorkError, a worker-tier denial, or any other
/// non-DispatchStateResult reply — keeps the previous recovery advice.
/// Transport errors and non-all-spawns replies stay on the typed-RPC path.
pub(super) fn set_dispatch_paused_from_call(
    result: Result<rpc::replies::DispatchStateResult, RpcCallError>,
    require_all_spawns: bool,
) -> Result<DispatchPauseState> {
    let response = match result {
        Err(RpcCallError::Reply(_)) if require_all_spawns => bail!("{ALL_SPAWNS_UNCONFIRMED}"),
        other => typed_rpc_reply(other, "sending SetDispatchPaused", "SetDispatchPaused")?,
    };
    validate_dispatch_pause_reply(response, require_all_spawns)
}

pub(super) fn validate_dispatch_pause_reply(
    response: rpc::replies::DispatchStateResult,
    require_all_spawns: bool,
) -> Result<DispatchPauseState> {
    if require_all_spawns
        && !(response.paused
            && response.scope == Some(DispatchPauseScope::AllSpawns)
            && response.origin.as_deref() == Some("operator"))
    {
        bail!("{ALL_SPAWNS_UNCONFIRMED}");
    }
    Ok(DispatchPauseState::from_reply(response))
}

async fn get_dispatch_state_raw(socket_path: &Option<String>) -> Result<DispatchPauseState> {
    let mut client = connect(socket_path).await?;
    let reply = typed_rpc_reply(
        client.call(rpc::GetDispatchState).await,
        "sending GetDispatchState",
        "GetDispatchState",
    )?;
    Ok(DispatchPauseState::from_reply(reply))
}

/// `reason` is `Some` to pause (with that reason) and `None` to resume.
async fn set_automation_paused_raw(
    socket_path: &Option<String>,
    reason: Option<String>,
) -> Result<AutomationPauseState> {
    let paused = reason.is_some();
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = api.settings_client();
    let body = proto::SetAutomationPausedRequest {
        paused,
        reason: reason.clone(),
    };
    match take_operator_outcome(
        SET_AUTOMATION_PAUSED_PATH,
        api.call_outcome_with_status(SET_AUTOMATION_PAUSED_PATH, || {
            let mut client = client.clone();
            let body = body.clone();
            async move {
                client
                    .set_automation_paused(request(body))
                    .await
                    .map(|reply| reply.into_inner())
            }
        })
        .await,
        |status| operator_rpc_error("SetAutomationPaused", &api, SET_AUTOMATION_PAUSED_PATH, status),
    )? {
        Some(response) => {
            let reply = automation_state_from_proto(response);
            Ok(AutomationPauseState {
                paused: reply.paused,
                paused_since_epoch_s: reply.paused_since_epoch_s,
                reason: reply.reason,
            })
        }
        None => {
            let mut client = connect(socket_path).await?;
            let rpc::replies::AutomationStateResult {
                paused,
                paused_since_epoch_s,
                reason,
            } = typed_rpc_reply(
                client.call(rpc::SetAutomationPaused { paused, reason }).await,
                "sending SetAutomationPaused",
                "SetAutomationPaused",
            )?;
            Ok(AutomationPauseState {
                paused,
                paused_since_epoch_s,
                reason,
            })
        }
    }
}

async fn get_automation_state_raw(socket_path: &Option<String>) -> Result<AutomationPauseState> {
    let mut client = connect(socket_path).await?;
    let rpc::replies::AutomationStateResult {
        paused,
        paused_since_epoch_s,
        reason,
    } = typed_rpc_reply(
        client.call(rpc::GetAutomationState).await,
        "sending GetAutomationState",
        "GetAutomationState",
    )?;
    Ok(AutomationPauseState {
        paused,
        paused_since_epoch_s,
        reason,
    })
}

/// The scope block `dispatch state` prints under a live pause: who paused,
/// what the pause holds, and every route that can still reach a worker spawn
/// while it holds.
///
/// Kept as one function returning the whole block so the scope claim and its
/// exceptions can never be edited apart. The engine-side counterpart is
/// `ExecutionCoordinator::dispatch_hold_for`, which is the single authority
/// these lines describe — if a bypass is added there it belongs here too.
pub(super) fn dispatch_scope_lines(origin: &str, scope: DispatchPauseScope) -> Vec<String> {
    let mut lines = Vec::new();
    match (origin, scope) {
        (_, DispatchPauseScope::NewWork) => {
            lines.push("  origin: operator".to_owned());
            lines.push(format!("  scope: {} — new work is held", scope.as_str()));
            lines.push("  reviews: exempt — PR-review and review-guide executions keep dispatching (a".to_owned());
            lines.push("           review is the lifecycle of a change already in flight, not new work)".to_owned());
        }
        ("breaker", DispatchPauseScope::AllSpawns) => {
            lines.push("  origin: breaker (spawn-capability circuit breaker)".to_owned());
            lines.push(format!("  scope: {} — every pool is held", scope.as_str()));
            lines.push("  reviews: held — every pool is held, PR reviews included; the breaker tripped".to_owned());
            lines.push("           on the worker-spawn path itself, which reviews depend on too".to_owned());
            lines.push("  bypass: one recovery canary may be admitted periodically to test whether the".to_owned());
            lines.push("          spawn path recovered — never a PR review, one at a time, on a backoff.".to_owned());
            lines.push("          Look for `breaker_recovery_probe_admitted` in `bossctl dispatch tail`.".to_owned());
        }
        (_, DispatchPauseScope::AllSpawns) => {
            lines.push("  origin: operator".to_owned());
            lines.push(format!(
                "  scope: {} — every spawn is held except explicit agents launch overrides",
                scope.as_str()
            ));
            lines.push("  reviews: held — every pool is held, PR reviews and review guides included;".to_owned());
            lines.push("           the operator chose this scope because the spawn path itself is suspect".to_owned());
            lines.push("  recovery: no canary is admitted and nothing auto-resumes — an operator pause is".to_owned());
            lines.push("            manual-resume-only (`bossctl dispatch resume`).".to_owned());
            lines.push("  bypass: `bossctl work start --force` is refused under this scope.".to_owned());
        }
    }
    lines.push("  bypass: `bossctl agents launch <id>` force-dispatches one execution through".to_owned());
    lines.push("          the pause — an explicit operator override, by design.".to_owned());
    if scope == DispatchPauseScope::NewWork {
        lines.push("  bypass: work items at priority `critical` (human-set only) keep dispatching".to_owned());
        lines.push("          through an operator pause, and past the interactive concurrency cap.".to_owned());
    }
    lines
}

/// One-line summary printed by `dispatch pause`/`dispatch resume` and
/// reused by the unified `bossctl pause`/`bossctl resume`.
pub(super) fn format_dispatch_set_line(state: &DispatchPauseState) -> String {
    if state.paused {
        let since_str = state
            .paused_since_epoch_s
            .map(|s| format!(" (since epoch {s})"))
            .unwrap_or_default();
        let exempt_str = match (state.resolved_origin(), state.resolved_scope()) {
            (_, DispatchPauseScope::NewWork) => " — PR reviews are exempt and keep dispatching",
            ("breaker", DispatchPauseScope::AllSpawns) => " — PR reviews are held too (spawn-capability breaker)",
            (_, DispatchPauseScope::AllSpawns) => {
                " — scope all_spawns: every spawn is held except explicit `bossctl agents launch` overrides, PR reviews and review guides included"
            }
        };
        // `bossctl agents launch` overrides any pause by design; see
        // `dispatch_state` below for the long-form scope report.
        let reason_str = state
            .reason
            .as_deref()
            .map(|r| format!(" — reason: {r}"))
            .unwrap_or_default();
        format!("dispatch paused{since_str}{exempt_str}{reason_str}")
    } else {
        "dispatch resumed".to_string()
    }
}

/// One-line summary printed by `automation pause`/`automation resume` and
/// reused by the unified `bossctl pause`/`bossctl resume`.
pub(super) fn format_automation_set_line(state: &AutomationPauseState) -> String {
    if state.paused {
        let since_str = state
            .paused_since_epoch_s
            .map(|s| format!(" (since epoch {s})"))
            .unwrap_or_default();
        let reason_str = state
            .reason
            .as_deref()
            .map(|r| format!(" — reason: {r}"))
            .unwrap_or_default();
        format!(
            "automation paused{since_str}{reason_str} — new triage passes and automation-pool spawns \
             are held; already-running automation workers finish normally"
        )
    } else {
        "automation resumed".to_string()
    }
}

pub(super) async fn dispatch_set_paused(
    socket_path: &Option<String>,
    json: bool,
    reason: Option<String>,
    scope: DispatchPauseScope,
) -> Result<()> {
    let state = set_dispatch_paused_raw(socket_path, reason, scope).await?;
    if json {
        println!("{}", state.to_json());
    } else {
        println!("{}", format_dispatch_set_line(&state));
    }
    Ok(())
}

/// Focus mode alongside the pause state. A failure to read it (an engine
/// that predates focus mode) must not hide the pause state, so it is
/// reported in place instead of failing the command.
async fn focus_report(socket_path: &Option<String>) -> Result<boss_protocol::DispatchFocusState, String> {
    super::focus::get_focus(socket_path)
        .await
        .map_err(|err| format!("{err:#}"))
}

fn print_focus_report(focus: &Result<boss_protocol::DispatchFocusState, String>) {
    match focus {
        Ok(focus) => {
            for line in super::focus::focus_lines(focus) {
                println!("{line}");
            }
        }
        Err(err) => println!("focus: unavailable ({err})"),
    }
}

fn focus_report_json(focus: &Result<boss_protocol::DispatchFocusState, String>) -> serde_json::Value {
    match focus {
        Ok(focus) => super::focus::focus_json(focus),
        Err(err) => serde_json::json!({ "error": err }),
    }
}

pub(super) async fn dispatch_state(socket_path: &Option<String>, json: bool) -> Result<()> {
    let (state, focus) = if let Some(snapshot) = try_dispatch_snapshot(socket_path).await? {
        (
            DispatchPauseState::from_reply(snapshot.dispatch.clone()),
            focus_from_snapshot(&snapshot),
        )
    } else {
        (
            get_dispatch_state_raw(socket_path).await?,
            focus_report(socket_path).await,
        )
    };
    if json {
        let mut value = state.to_json();
        value["focus"] = focus_report_json(&focus);
        println!("{value}");
        return Ok(());
    }
    if state.paused {
        let since_str = state
            .paused_since_epoch_s
            .map(|s| format!("  paused_since: epoch {s}"))
            .unwrap_or_default();
        println!("state: paused");
        if !since_str.is_empty() {
            println!("{since_str}");
        }
        if let Some(reason) = &state.reason {
            println!("  reason: {reason}");
        }
        // The scope and the bypasses are printed together and unconditionally.
        // Announcing one scope while behaving as another is the failure this
        // output exists to prevent (mono#2303: a breaker pause reported
        // `reviews: held` while the breaker's own recovery canary was
        // spending PR-review rows), so every route through a pause is named
        // here — including the ones that are deliberate.
        for line in dispatch_scope_lines(state.resolved_origin(), state.resolved_scope()) {
            println!("{line}");
        }
    } else {
        println!("state: running");
    }
    print_focus_report(&focus);
    Ok(())
}

pub(super) async fn automation_set_paused(
    socket_path: &Option<String>,
    json: bool,
    reason: Option<String>,
) -> Result<()> {
    let state = set_automation_paused_raw(socket_path, reason).await?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "paused": state.paused,
                "paused_since_epoch_s": state.paused_since_epoch_s,
                "reason": state.reason,
            })
        );
    } else {
        println!("{}", format_automation_set_line(&state));
    }
    Ok(())
}

pub(super) async fn automation_state(socket_path: &Option<String>, json: bool) -> Result<()> {
    let state = if let Some(snapshot) = try_dispatch_snapshot(socket_path).await? {
        automation_from_snapshot(&snapshot)
    } else {
        get_automation_state_raw(socket_path).await?
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "paused": state.paused,
                "paused_since_epoch_s": state.paused_since_epoch_s,
                "reason": state.reason,
            })
        );
    } else if state.paused {
        let since_str = state
            .paused_since_epoch_s
            .map(|s| format!("  paused_since: epoch {s}"))
            .unwrap_or_default();
        println!("state: paused");
        if !since_str.is_empty() {
            println!("{since_str}");
        }
        if let Some(reason) = &state.reason {
            println!("  reason: {reason}");
        }
    } else {
        println!("state: running");
    }
    Ok(())
}

/// Resolve `bossctl pause`'s positional [`PauseArg`]s to the
/// [`PauseSystem`]s to act on — empty input means "every system"
/// ([`PauseSystem::all`]). Callers must handle [`PauseArg::State`]
/// (the `bossctl state` alias) before reaching here; it maps to no
/// system.
pub(super) fn pause_arg_targets(systems: &[PauseArg]) -> Vec<PauseSystem> {
    if systems.is_empty() {
        PauseSystem::all()
    } else {
        systems.iter().filter_map(|s| s.as_system()).collect()
    }
}

/// Pause or resume every system in `targets`, calling the same
/// per-system RPCs `dispatch pause`/`automation pause` use, then print
/// one line (or one JSON object) per system touched. Backs both
/// `bossctl pause`/`bossctl resume` and their `[SYSTEMS]`-restricted
/// forms.
///
/// `reason` is `Some` to pause (with that single reason applied
/// identically to every system this call touches — one reason per
/// invocation, not per system; see `Command::Pause`) and `None` to
/// resume.
pub(super) async fn set_paused_for_systems(
    socket_path: &Option<String>,
    json: bool,
    targets: &[PauseSystem],
    reason: Option<String>,
    scope: DispatchPauseScope,
) -> Result<()> {
    let mut dispatch_result = None;
    let mut automation_result = None;
    for system in targets {
        match system {
            PauseSystem::Dispatch => {
                dispatch_result = Some(set_dispatch_paused_raw(socket_path, reason.clone(), scope).await?)
            }
            PauseSystem::Automation => {
                automation_result = Some(set_automation_paused_raw(socket_path, reason.clone()).await?)
            }
        }
    }

    if json {
        let mut systems = serde_json::Map::new();
        if let Some(d) = &dispatch_result {
            systems.insert("dispatch".to_string(), d.to_json());
        }
        if let Some(a) = &automation_result {
            systems.insert(
                "automation".to_string(),
                serde_json::json!({
                    "paused": a.paused,
                    "paused_since_epoch_s": a.paused_since_epoch_s,
                    "reason": a.reason,
                }),
            );
        }
        println!("{}", serde_json::Value::Object(systems));
    } else {
        if let Some(d) = &dispatch_result {
            println!("{}", format_dispatch_set_line(d));
        }
        if let Some(a) = &automation_result {
            println!("{}", format_automation_set_line(a));
        }
    }
    Ok(())
}

/// One-line status used by the unified `bossctl state` / `bossctl pause
/// state` view — deliberately more compact than the detailed multi-line
/// `dispatch state` / `automation state` output, since this view shows
/// every system at once.
pub(super) fn format_state_summary(paused: bool, paused_since_epoch_s: Option<u64>) -> String {
    if paused {
        match paused_since_epoch_s {
            Some(s) => format!("paused (since epoch {s})"),
            None => "paused".to_string(),
        }
    } else {
        "running".to_string()
    }
}

/// Engine health snapshot used by `bossctl state` — spawn alerts and quota
/// notices come from the same report the app's banner renders.
async fn get_engine_health_raw(socket_path: &Option<String>) -> Result<EngineHealthReport> {
    let mut client = connect(socket_path).await?;
    let report = typed_rpc_reply(
        client.call(rpc::GetEngineHealth).await,
        "sending GetEngineHealth",
        "GetEngineHealth",
    )?
    .report;
    Ok(report)
}

/// Desired vs. running coordinator configuration fetched from
/// `GetEnginePoolConfig`. Like [`focus_report`], a failure or an older engine
/// that omits `coordinators` is reported in place instead of hiding the rest
/// of `bossctl state`.
async fn get_coordinators_config_raw(socket_path: &Option<String>) -> Result<Option<CoordinatorsConfigSnapshot>> {
    let mut client = connect(socket_path).await?;
    let reply = typed_rpc_reply(
        client.call(rpc::GetEnginePoolConfig).await,
        "sending GetEnginePoolConfig",
        "GetEnginePoolConfig",
    )?;
    Ok(reply.coordinators)
}

async fn coordinators_report(socket_path: &Option<String>) -> Result<Option<CoordinatorsConfigSnapshot>, String> {
    get_coordinators_config_raw(socket_path)
        .await
        .map_err(|err| format!("{err:#}"))
}

pub(super) fn coordinators_report_json(
    coordinators: &Result<Option<CoordinatorsConfigSnapshot>, String>,
) -> serde_json::Value {
    match coordinators {
        Ok(Some(snapshot)) => serde_json::to_value(snapshot).expect("CoordinatorsConfigSnapshot serializes"),
        Ok(None) => serde_json::Value::Null,
        Err(err) => serde_json::json!({ "error": err }),
    }
}

fn format_coordinator_lane_line(label: &str, status: &CoordinatorConfigStatus, is_background: bool) -> String {
    let mut desired = format!("desired={} (effort={})", status.model, status.effort);
    if let (Some(var), Some(val)) = (&status.env_override_var, &status.env_override_value) {
        desired.push_str(&format!(" [override: {var}={val}, saved={}]", status.configured_model));
    }

    let running = if status.running {
        let model = status.running_model.as_deref().unwrap_or("unknown");
        let effort = status
            .running_effort
            .as_deref()
            .unwrap_or(if is_background { "unspecified" } else { "default" });
        let mut text = format!("running={model} (effort={effort})");
        if is_background {
            if status.busy && status.restart_pending {
                text.push_str(" [busy — will rotate when idle]");
            } else if status.restart_pending {
                text.push_str(" [rotation pending at idle]");
            } else if status.busy {
                text.push_str(" [busy]");
            }
        } else if status.restart_pending {
            text.push_str(" [restart pending — requires confirmation]");
        }
        text
    } else {
        "running=not running".to_owned()
    };

    if status.enabled {
        format!("  {label:<12} {desired} | {running}")
    } else {
        format!("  {label:<12} disabled | {desired} | {running}")
    }
}

/// Text lines for the coordinators section of `bossctl state`, showing desired
/// and running model/effort separately for both interactive and background
/// coordinators.
pub(super) fn format_coordinators_lines(
    coordinators: &Result<Option<CoordinatorsConfigSnapshot>, String>,
) -> Vec<String> {
    match coordinators {
        Ok(Some(snapshot)) => vec![
            "coordinators:".to_owned(),
            format_coordinator_lane_line("interactive:", &snapshot.interactive, false),
            format_coordinator_lane_line("background:", &snapshot.background, true),
        ],
        Ok(None) => vec!["coordinators: unavailable (engine predates coordinator config snapshot)".to_owned()],
        Err(err) => vec![format!("coordinators: unavailable ({err})")],
    }
}

fn quota_health_issues(report: &EngineHealthReport) -> Vec<EngineHealthIssue> {
    report
        .issues
        .iter()
        .filter(|issue| issue.kind == DRIVER_QUOTA_EXHAUSTED_ISSUE_KIND)
        .cloned()
        .collect()
}

/// Text lines for quota-exhaustion notices on `bossctl state`. One summary
/// line, then each engine-written title and body verbatim so CLI and Settings
/// cannot disagree.
pub(super) fn format_quota_health_issue_lines(issues: &[EngineHealthIssue]) -> Vec<String> {
    if issues.is_empty() {
        return vec!["quota notices: none".to_string()];
    }
    let mut lines = vec![format!("quota notices: {} active", issues.len())];
    for issue in issues {
        lines.push(format!("            {}", issue.title));
        lines.extend(issue.body.lines().map(|line| format!("              {line}")));
    }
    lines
}

/// Text lines for the spawn-alert section of `bossctl state`. One summary
/// line, then per alert: the combination with its live count and times, and
/// the latest error in full (every line of it, indented) — never truncated,
/// since the error text is the actionable part.
pub(super) fn format_spawn_failure_streak_lines(streaks: &[SpawnFailureStreak]) -> Vec<String> {
    if streaks.is_empty() {
        return vec!["spawn alerts: none".to_string()];
    }
    let mut lines = vec![format!("spawn alerts: {} active", streaks.len())];
    for streak in streaks {
        let summary = match streak.phase {
            FailureStreakPhase::PreStart => format!(
                "            {} {}: {} consecutive pre-start failures, none succeeded",
                streak.driver, streak.worker_kind, streak.consecutive_failures
            ),
            FailureStreakPhase::PostStart => {
                let across_items = streak
                    .distinct_work_items
                    .map(|items| format!(" across {items} work items"))
                    .unwrap_or_default();
                format!(
                    "            {} {}: {} consecutive post-start failures{across_items}, none succeeded",
                    streak.driver, streak.worker_kind, streak.consecutive_failures
                )
            }
        };
        lines.push(summary);
        lines.push(format!(
            "              first failure: epoch {}; latest: epoch {} ({})",
            streak.first_failure_epoch_s, streak.latest_failure_epoch_s, streak.latest_execution_id
        ));
        lines.push("              latest error:".to_string());
        lines.extend(
            streak
                .latest_error
                .lines()
                .map(|line| format!("                {line}")),
        );
    }
    lines
}

/// The `bossctl state --json` document: pause state, coordinators desired vs.
/// running config, plus both alert families, so a quota notice never hides a
/// spawn alert or the reverse.
pub(super) fn unified_state_json(
    dispatch: serde_json::Value,
    focus: serde_json::Value,
    automation: &AutomationPauseState,
    coordinators: serde_json::Value,
    spawn_failure_streaks: &[SpawnFailureStreak],
    quota_issues: &[EngineHealthIssue],
    throttling_storms: &[boss_protocol::EngineCondition],
) -> serde_json::Value {
    serde_json::json!({
        "dispatch": dispatch,
        "focus": focus,
        "automation": {
            "paused": automation.paused,
            "paused_since_epoch_s": automation.paused_since_epoch_s,
            "reason": automation.reason,
        },
        "coordinators": coordinators,
        "spawn_failure_streaks": spawn_failure_streaks,
        "quota_issues": quota_issues,
        "driver_throttling_storms": throttling_storms,
    })
}

/// Active `driver_throttling_storm` conditions, the only fleet condition
/// `bossctl state` shows: a sustained provider 429 storm explains otherwise
/// slow workers. All other conditions are listed by `bossctl conditions`.
pub(super) fn throttling_storm_conditions(
    conditions: Vec<boss_protocol::EngineCondition>,
) -> Vec<boss_protocol::EngineCondition> {
    conditions
        .into_iter()
        .filter(|cond| cond.kind == boss_protocol::ConditionKind::DriverThrottlingStorm)
        .collect()
}

pub(super) fn format_throttling_storm_lines(
    storms: &[boss_protocol::EngineCondition],
    now_epoch_s: i64,
) -> Vec<String> {
    if storms.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!("throttling storms: {} active", storms.len())];
    for storm in storms {
        let since = boss_engine_utils::iso8601::format_paused_since_phrase(storm.since_epoch_s, now_epoch_s);
        lines.push(format!(
            "            {} since {}",
            storm.scope,
            if since.is_empty() { "just now".to_owned() } else { since }
        ));
        lines.push(format!("              {}", storm.evidence));
        lines.push(format!("              {}", storm.recommended_handling));
    }
    lines
}

pub(super) async fn run_github(socket_path: &Option<String>, json: bool, action: GithubAction) -> Result<()> {
    let mut client = connect(socket_path).await?;
    match action {
        GithubAction::Pause => {
            let reply = typed_rpc_reply(
                client
                    .call(rpc::SetFeatureFlag {
                        name: GITHUB_API_TRAFFIC_FLAG_NAME.to_owned(),
                        enabled: false,
                        source: Some("bossctl".to_owned()),
                    })
                    .await,
                "sending SetFeatureFlag for github_api_traffic",
                "GitHub traffic pause",
            )?;
            print_github_set(json, reply.enabled, true);
        }
        GithubAction::Resume => {
            let reply = typed_rpc_reply(
                client
                    .call(rpc::UnsetFeatureFlag {
                        name: GITHUB_API_TRAFFIC_FLAG_NAME.to_owned(),
                        source: Some("bossctl".to_owned()),
                    })
                    .await,
                "sending UnsetFeatureFlag for github_api_traffic",
                "GitHub traffic resume",
            )?;
            print_github_set(json, reply.enabled, false);
        }
        GithubAction::State => {
            let reply = typed_rpc_reply(
                client.call(rpc::ListFeatureFlags).await,
                "sending ListFeatureFlags",
                "ListFeatureFlags",
            )?;
            let Some(flag) = reply.flags.into_iter().find(|f| f.name == GITHUB_API_TRAFFIC_FLAG_NAME) else {
                bail!("engine does not advertise feature flag `{GITHUB_API_TRAFFIC_FLAG_NAME}`");
            };
            let paused = !flag.enabled;
            if json {
                println!("{}", github_pause_json(paused, flag.enabled, Some(flag.overridden)));
            } else if paused {
                println!("state: paused (feature flag `{GITHUB_API_TRAFFIC_FLAG_NAME}` = off)");
            } else {
                println!("state: running (feature flag `{GITHUB_API_TRAFFIC_FLAG_NAME}` = on)");
            }
        }
    }
    Ok(())
}

fn print_github_set(json: bool, enabled: bool, overridden: bool) {
    let paused = !enabled;
    if json {
        println!("{}", github_pause_json(paused, enabled, Some(overridden)));
    } else {
        println!("{}", format_github_set_line(paused));
    }
}

pub(super) fn github_pause_json(paused: bool, enabled: bool, overridden: Option<bool>) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "paused": paused,
        "flag": GITHUB_API_TRAFFIC_FLAG_NAME,
        "enabled": enabled,
    });
    if let Some(overridden) = overridden {
        obj["overridden"] = serde_json::Value::Bool(overridden);
    }
    obj
}

pub(super) fn format_github_set_line(paused: bool) -> String {
    if paused {
        format!(
            "github traffic paused (feature flag `{GITHUB_API_TRAFFIC_FLAG_NAME}` = off) — all engine GitHub API calls are stopped"
        )
    } else {
        format!("github traffic resumed (feature flag `{GITHUB_API_TRAFFIC_FLAG_NAME}` = on)")
    }
}

pub(super) fn format_github_state_line(paused: bool) -> String {
    if paused {
        "github:     paused — all engine GitHub API calls stopped (`bossctl github resume` to restore)".to_owned()
    } else {
        "github:     running".to_owned()
    }
}

/// Show pause status for every system in the registry in one view, plus
/// coordinator desired/running config and any active pre-start spawn-failure
/// streak alert. Backs both `bossctl state` and `bossctl pause state`.
pub(super) async fn unified_state(socket_path: &Option<String>, json: bool) -> Result<()> {
    let (dispatch, automation, spawn_failure_streaks, quota_issues, focus, coordinators, github_paused) =
        if let Some(snapshot) = try_dispatch_snapshot(socket_path).await? {
            let health = EngineHealthReport::builder()
                .anthropic_api_key_present(true)
                .dispatch_paused(snapshot.dispatch.paused)
                .automation_paused(snapshot.automation.paused)
                .issues(snapshot.issues.clone())
                .spawn_failure_streaks(snapshot.spawn_failure_streaks.clone())
                .build();
            (
                DispatchPauseState::from_reply(snapshot.dispatch.clone()),
                automation_from_snapshot(&snapshot),
                snapshot.spawn_failure_streaks.clone(),
                quota_health_issues(&health),
                focus_from_snapshot(&snapshot),
                coordinators_from_snapshot(&snapshot),
                health.is_github_traffic_paused(),
            )
        } else {
            let dispatch = get_dispatch_state_raw(socket_path).await?;
            let automation = get_automation_state_raw(socket_path).await?;
            let health = get_engine_health_raw(socket_path).await?;
            (
                dispatch,
                automation,
                health.spawn_failure_streaks.clone(),
                quota_health_issues(&health),
                focus_report(socket_path).await,
                coordinators_report(socket_path).await,
                health.is_github_traffic_paused(),
            )
        };
    // Best effort: an older engine or a failed lookup must not break `state`.
    let throttling_storms = match fetch_conditions(socket_path).await {
        Ok((_, conditions)) => throttling_storm_conditions(conditions),
        Err(_) => Vec::new(),
    };

    if json {
        let mut value = unified_state_json(
            dispatch.to_json(),
            focus_report_json(&focus),
            &automation,
            coordinators_report_json(&coordinators),
            &spawn_failure_streaks,
            &quota_issues,
            &throttling_storms,
        );
        value["github"] = github_pause_json(github_paused, !github_paused, None);
        println!("{value}");
    } else {
        println!(
            "dispatch:   {}",
            format_state_summary(dispatch.paused, dispatch.paused_since_epoch_s)
        );
        if dispatch.paused {
            if let Some(reason) = &dispatch.reason {
                println!("            reason: {reason}");
            }
            let scope = dispatch.resolved_scope();
            let reviews = match (dispatch.resolved_origin(), scope) {
                (_, DispatchPauseScope::NewWork) => {
                    "reviews: exempt — PR-review executions keep dispatching".to_owned()
                }
                ("breaker", DispatchPauseScope::AllSpawns) => {
                    "reviews: held — spawn-capability breaker pause".to_owned()
                }
                (_, DispatchPauseScope::AllSpawns) => "reviews: held — operator all-spawns pause".to_owned(),
            };
            println!("            scope: {}", scope.as_str());
            println!("            {reviews}");
        }
        print_focus_report(&focus);
        println!(
            "automation: {}",
            format_state_summary(automation.paused, automation.paused_since_epoch_s)
        );
        if automation.paused
            && let Some(reason) = &automation.reason
        {
            println!("            reason: {reason}");
        }
        println!("{}", format_github_state_line(github_paused));
        for line in format_coordinators_lines(&coordinators) {
            println!("{line}");
        }
        for line in format_spawn_failure_streak_lines(&spawn_failure_streaks) {
            println!("{line}");
        }
        for line in format_quota_health_issue_lines(&quota_issues) {
            println!("{line}");
        }
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        for line in format_throttling_storm_lines(&throttling_storms, now) {
            println!("{line}");
        }
    }
    Ok(())
}

async fn fetch_conditions(socket_path: &Option<String>) -> Result<(bool, Vec<boss_protocol::EngineCondition>)> {
    let api = ApiClient::connect(socket_path, PermissionHint::CoordinatorAllowed).await?;
    let client = api.settings_client();
    match take_operator_outcome(
        GET_CONDITIONS_PATH,
        api.call_outcome_with_status(GET_CONDITIONS_PATH, || {
            let mut client = client.clone();
            async move {
                client
                    .get_conditions(request(proto::GetConditionsRequest {}))
                    .await
                    .map(|reply| reply.into_inner())
            }
        })
        .await,
        |status| operator_rpc_error("GetConditions", &api, GET_CONDITIONS_PATH, status),
    )? {
        Some(response) => {
            let conditions = response
                .conditions
                .into_iter()
                .map(engine_condition_from_proto)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| anyhow!("engine rejected GetConditions: {error}"))?;
            Ok((response.enabled, conditions))
        }
        None => {
            let mut client = connect(socket_path).await?;
            let reply = typed_rpc_reply(
                client.call(rpc::GetConditions).await,
                "sending GetConditions",
                "GetConditions",
            )?;
            Ok((reply.enabled, reply.conditions))
        }
    }
}

/// Fetch and render live engine conditions (`bossctl conditions [--json]`).
pub(super) async fn run_conditions(socket_path: &Option<String>, json: bool) -> Result<()> {
    let (enabled, conditions) = fetch_conditions(socket_path).await?;
    if json {
        println!("{}", conditions_json(enabled, &conditions));
    } else {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        for line in format_conditions_lines(&conditions, now) {
            println!("{line}");
        }
    }
    Ok(())
}

pub(super) fn conditions_json(enabled: bool, conditions: &[boss_protocol::EngineCondition]) -> serde_json::Value {
    serde_json::json!({
        "enabled": enabled,
        "conditions": conditions,
    })
}

pub(super) fn format_conditions_lines(conditions: &[boss_protocol::EngineCondition], now_epoch_s: i64) -> Vec<String> {
    if conditions.is_empty() {
        return vec!["conditions: none active".to_owned()];
    }
    let phrase = |epoch_s: i64| {
        let p = boss_engine_utils::iso8601::format_paused_since_phrase(epoch_s, now_epoch_s);
        if p.is_empty() { "just now".to_owned() } else { p }
    };
    let mut lines = vec![format!("conditions: {} active", conditions.len())];
    for cond in conditions {
        lines.push(format!(
            "  [{}] scope={}  since={} ({})  last_seen={} ({})",
            cond.kind,
            cond.scope,
            phrase(cond.since_epoch_s),
            cond.since_epoch_s,
            phrase(cond.last_seen_epoch_s),
            cond.last_seen_epoch_s,
        ));
        lines.push(format!("    evidence: {}", cond.evidence));
        lines.push(format!("    recommended_handling: {}", cond.recommended_handling));
    }
    lines
}

#[cfg(test)]
mod conditions_tests {
    use super::*;
    use boss_protocol::{ConditionKind, ConditionScope, EngineCondition};

    #[test]
    fn kiro_rate_and_post_start_evidence_reaches_text_and_json() {
        let conditions = [
            (
                ConditionKind::DriverRateLimited,
                "Kiro credit/request rate limit; retry in 5 minutes",
            ),
            (
                ConditionKind::DriverRunFailureStreak,
                "kiro standard workers are failing after start: 5 consecutive failures across 5 work items",
            ),
        ]
        .map(|(kind, evidence)| {
            EngineCondition::builder()
                .kind(kind)
                .scope(ConditionScope::Driver("kiro".into()))
                .since_epoch_s(100)
                .last_seen_epoch_s(120)
                .evidence(evidence)
                .recommended_handling("Inspect recovery diagnostics")
                .build()
        });
        let text = format_conditions_lines(&conditions, 130).join("\n");
        let json = conditions_json(true, &conditions);
        for (index, condition) in conditions.iter().enumerate() {
            assert!(text.contains(condition.kind.as_str()));
            assert!(text.contains(&condition.evidence));
            assert_eq!(json["conditions"][index]["evidence"], condition.evidence);
            assert_eq!(json["conditions"][index]["scope"]["target"], "kiro");
        }
    }

    #[test]
    fn conditions_cli_renders_empty_and_active_in_text_and_json() {
        assert_eq!(format_conditions_lines(&[], 1_000), vec!["conditions: none active"]);

        let cond = EngineCondition::builder()
            .kind(ConditionKind::CiInfrastructureFailure)
            .scope(ConditionScope::Host("rascal".into()))
            .since_epoch_s(1_000)
            .last_seen_epoch_s(1_120)
            .evidence("disk full (disk_full) across 2 open PR(s); latest log: No space left on device")
            .recommended_handling("Retry or wait for the Buildkite job retry — do not escalate.")
            .build();
        let text = format_conditions_lines(std::slice::from_ref(&cond), 1_180);
        assert_eq!(text[0], "conditions: 1 active");
        assert!(text[1].contains("[ci_infrastructure_failure] scope=host:rascal"));
        assert!(text[2].contains("No space left on device"));
        assert!(text[3].contains("recommended_handling: Retry or wait"));

        let json = conditions_json(true, &[cond]);
        assert_eq!(json["enabled"], true);
        assert_eq!(json["conditions"][0]["kind"], "ci_infrastructure_failure");
        assert_eq!(json["conditions"][0]["scope"]["kind"], "host");
        assert_eq!(json["conditions"][0]["scope"]["target"], "rascal");
        assert_eq!(json["conditions"][0]["since_epoch_s"], 1_000);
        assert_eq!(json["conditions"][0]["last_seen_epoch_s"], 1_120);

        let stalled = EngineCondition::builder()
            .kind(ConditionKind::CiStalled)
            .scope(ConditionScope::Queue("ci".into()))
            .since_epoch_s(1_000)
            .last_seen_epoch_s(2_800)
            .evidence("3 open PR(s) waiting on required CI checks with no check or job state change since 1970-01-01T00:16:40Z (spinyfin/mono#1, spinyfin/mono#2, spinyfin/mono#3)")
            .recommended_handling("Inspect CI provider/runner status; condition clears automatically when any check moves.")
            .build();
        let stalled_text = format_conditions_lines(std::slice::from_ref(&stalled), 2_860);
        assert_eq!(stalled_text[0], "conditions: 1 active");
        assert!(stalled_text[1].contains("[ci_stalled] scope=queue:ci"));
        assert!(stalled_text[2].contains("3 open PR(s) waiting"));

        let stalled_json = conditions_json(true, &[stalled]);
        assert_eq!(stalled_json["enabled"], true);
        assert_eq!(stalled_json["conditions"][0]["kind"], "ci_stalled");
        assert_eq!(stalled_json["conditions"][0]["scope"]["kind"], "queue");
        assert_eq!(stalled_json["conditions"][0]["scope"]["target"], "ci");
        assert_eq!(stalled_json["conditions"][0]["since_epoch_s"], 1_000);
        assert_eq!(stalled_json["conditions"][0]["last_seen_epoch_s"], 2_800);
    }
    #[test]
    fn throttling_storm_reaches_conditions_and_state_text_and_json() {
        let storm = EngineCondition::builder()
            .kind(ConditionKind::DriverThrottlingStorm)
            .scope(ConditionScope::Driver("bedrock".into()))
            .since_epoch_s(1_000)
            .last_seen_epoch_s(1_090)
            .evidence("a request hit 6 consecutive HTTP 429s; 1 Bedrock run(s) live")
            .recommended_handling("Let retries run; Boss has not changed concurrency.")
            .build();
        let unrelated = EngineCondition::builder()
            .kind(ConditionKind::CiStalled)
            .scope(ConditionScope::Queue("ci".into()))
            .since_epoch_s(1_000)
            .last_seen_epoch_s(1_090)
            .evidence("ci")
            .recommended_handling("ci")
            .build();

        let conditions_text = format_conditions_lines(std::slice::from_ref(&storm), 1_100);
        assert!(
            conditions_text[1].contains("[driver_throttling_storm] scope=driver:bedrock"),
            "{conditions_text:?}"
        );

        let storms = throttling_storm_conditions(vec![unrelated, storm]);
        assert_eq!(storms.len(), 1);
        let state_text = format_throttling_storm_lines(&storms, 1_100).join("\n");
        assert!(state_text.contains("throttling storms: 1 active"), "{state_text}");
        assert!(state_text.contains("6 consecutive HTTP 429s"), "{state_text}");
        assert!(format_throttling_storm_lines(&[], 1_100).is_empty());

        let automation = AutomationPauseState {
            paused: false,
            paused_since_epoch_s: None,
            reason: None,
        };
        let json = unified_state_json(
            serde_json::json!({}),
            serde_json::json!({}),
            &automation,
            serde_json::Value::Null,
            &[],
            &[],
            &storms,
        );
        assert_eq!(json["driver_throttling_storms"][0]["kind"], "driver_throttling_storm");
        assert_eq!(json["driver_throttling_storms"][0]["scope"]["target"], "bedrock");
    }

    #[test]
    fn github_pause_cli_and_conditions_format_paused_and_running_states() {
        assert_eq!(format_github_state_line(false), "github:     running");
        assert!(format_github_state_line(true).contains("paused"));
        assert!(format_github_set_line(true).contains("github traffic paused"));
        assert!(format_github_set_line(false).contains("github traffic resumed"));

        let paused_json = github_pause_json(true, false, Some(true));
        assert_eq!(paused_json["paused"], true);
        assert_eq!(paused_json["flag"], "github_api_traffic");
        assert_eq!(paused_json["enabled"], false);
        assert_eq!(paused_json["overridden"], true);

        let gh_cond = EngineCondition::builder()
            .kind(ConditionKind::GithubTrafficPaused)
            .scope(ConditionScope::Queue("github".into()))
            .since_epoch_s(2_000)
            .last_seen_epoch_s(2_030)
            .evidence("Feature flag `github_api_traffic` is disabled")
            .recommended_handling("Do not retry GitHub-dependent engine actions while paused.")
            .build();
        let text = format_conditions_lines(true, std::slice::from_ref(&gh_cond), 2_060);
        assert!(text[1].contains("[github_traffic_paused] scope=queue:github"));
    }
}
