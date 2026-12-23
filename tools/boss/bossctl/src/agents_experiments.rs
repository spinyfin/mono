//! `bossctl agents` rendering of the token-experiment arms the engine recorded
//! for a run, and the `agents prompt` verb that reads back a launch prompt.
//!
//! Everything shown here was recorded when the run launched and is read back
//! as stored: this module never draws an arm and never interprets feature
//! flags.

use super::*;
use boss_protocol::{
    ExecutionExperiments, ExperimentApplication, ExperimentFamily, FamilyEnrolmentStatus, LaunchPromptState,
    LaunchPromptSummary,
};
use std::collections::BTreeMap;

/// Whether a run recording `arm` was meant to run the treatment. An `unsplit`
/// family runs it without being in either comparison arm.
fn is_treated(arm: &str) -> bool {
    matches!(arm, "treatment" | "unsplit")
}

/// A treated arm whose treatment did not reach the launch.
fn not_applied(arm: &str) -> &str {
    if arm == "treatment" { "treatment drawn" } else { arm }
}

/// A one-letter code for the `agents list` column: `T` treatment, `C`
/// control, `S` stopped, `N` not applicable to the driver, `E` not eligible
/// (the family cannot run the treatment), `U` unsplit (treated while the split
/// was off, so in neither arm). A treatment that was not applied to the launch
/// is `T!` or `U!`.
fn arm_code(arm: &str, application: Option<&ExperimentApplication>) -> String {
    let code = match arm {
        "treatment" => "T",
        "control" => "C",
        "stopped" => "S",
        "not_applicable" => "N",
        "not_eligible" => "E",
        "unsplit" => "U",
        other => return other.to_owned(),
    };
    if is_treated(arm) && application.is_some_and(|a| !a.applied) {
        format!("{code}!")
    } else {
        code.to_owned()
    }
}

fn application_for<'a>(experiments: &'a ExecutionExperiments, key: &str) -> Option<&'a ExperimentApplication> {
    experiments
        .launch
        .as_ref()
        .and_then(|launch| launch.applications.get(key))
}

/// The compact `agents list` column, e.g. `exp=terse_worker_output:T,delta_rereview:C`.
/// `exp=not_recorded` means no arm set was stored for the run; `exp=none`
/// means one was stored and it was empty.
pub(super) fn short_label(experiments: &ExecutionExperiments) -> String {
    let Some(arms) = &experiments.arms else {
        return "exp=not_recorded".to_owned();
    };
    if arms.is_empty() {
        return "exp=none".to_owned();
    }
    let parts: Vec<String> = arms
        .iter()
        .map(|(key, arm)| format!("{key}:{}", arm_code(arm, application_for(experiments, key))))
        .collect();
    format!("exp={}", parts.join(","))
}

/// A recorded not-applied reason in plain words. Unknown reasons are shown
/// as recorded, with underscores read as spaces.
///
/// Mirrors the engine's emitted `TreatmentApplication::NotApplied` reason
/// codes in `tools/boss/engine/execution-runner/src/runner/`
/// (`worker_spawn/application.rs`, `worker_spawn.rs`,
/// `worker_spawn/codex_review_sol.rs`, `prompt.rs`, `prompt/tool_use.rs`,
/// `pane_spawn.rs`) and `tools/boss/engine/effort/src/lib.rs`, and the
/// matching Swift table in `tools/boss/app-macos/Sources/WorkerExperiments.swift`.
pub(super) fn reason_text(reason: &str) -> String {
    match reason {
        "review_role" => "only applies to a specific review role; this run is not one".to_owned(),
        "supervisor_role" => "does not apply to the review supervisor role".to_owned(),
        "review_phase" => "does not apply to this review phase".to_owned(),
        "review_round" => "only applies to subsequent review rounds".to_owned(),
        "review_profile" => "does not apply to this review profile".to_owned(),
        "worker_kind" => "this worker kind does not take it".to_owned(),
        "repository" => "this repository does not take it".to_owned(),
        "driver" => "this driver does not take it".to_owned(),
        "driver_not_applicable" => "experiment does not apply to this driver".to_owned(),
        "not_no_evidence_ci_fix" => "only applies to no-evidence CI-fix revisions".to_owned(),
        "not_evidence_ci_fix" => "only applies to Standard CI-fix revisions".to_owned(),
        "not_standard_reasoning" => "only applies to Standard-reasoning work items".to_owned(),
        "queue_ci_verification" => "does not apply to merge-queue CI verification".to_owned(),
        "failure_detail_unavailable" => "CI failure detail was unavailable".to_owned(),
        "not_review_finding_revision" => "only applies to pre-merge review-finding revisions".to_owned(),
        "missing_review_verdict" => "no pre-merge review verdict was recorded for this revision".to_owned(),
        "missing_reviewed_sha" => "review verdict had no reviewed commit SHA".to_owned(),
        "missing_review_findings" => "no review findings were extracted for this revision".to_owned(),
        "untrusted_review_evidence" => "stored review verdict evidence failed validation".to_owned(),
        "not_treated" => "not in the treatment arm".to_owned(),
        "ci_fix" => "does not apply to CI-fix revisions".to_owned(),
        "model_precedence" => "overridden by a higher-precedence model pin or pool tier".to_owned(),
        "effort_unchanged" => "routed model and effort already match the default".to_owned(),
        "effort_at_floor" => "effort is already at or below the small floor".to_owned(),
        "effort_at_low_floor" => "effort is already at the lowest Codex reasoning level".to_owned(),
        "effort_unset" => "work item has no effort level to step down".to_owned(),
        "not_evaluated" => "not evaluated during spawn resolution".to_owned(),
        "not_a_launch_phase_treatment" => "not decided at launch".to_owned(),
        "no_launch_treatment" => "no launch-time change for this experiment".to_owned(),
        "launch_experiments_unconfigured" => "launch experiments are not configured on this launcher".to_owned(),
        "remote_launch_options_unsupported" => "remote launcher cannot apply it".to_owned(),
        "retired_adopted_unconditionally" => "experiment retired; adopted for every run".to_owned(),
        "retired_dropped" => "experiment retired; dropped".to_owned(),
        "retired_restarted" => "experiment retired; restarted under a new key".to_owned(),
        other => other.replace('_', " "),
    }
}

/// A recorded delivery channel in plain words. Unknown channels are shown as
/// recorded, with underscores read as spaces.
fn channel_text(channel: &str) -> String {
    match channel {
        "prompt" => "in prompt body".to_owned(),
        "instructions" => "driver instruction channel".to_owned(),
        "launch_option" => "driver launch option".to_owned(),
        "prompt_and_launch_option" => "prompt body and driver launch option".to_owned(),
        "model" => "model/effort routing".to_owned(),
        other => other.replace('_', " "),
    }
}

fn family_text(status: FamilyEnrolmentStatus, counted_arm: Option<&str>) -> String {
    match (status, counted_arm) {
        (FamilyEnrolmentStatus::Enrolled, Some(arm)) => format!("counts as {arm} in `boss cost experiment`"),
        (FamilyEnrolmentStatus::Enrolled, None) => {
            "enrolled, not in `boss cost experiment` yet (no PR family row)".to_owned()
        }
        (FamilyEnrolmentStatus::Mixed, _) => {
            "mixed arms across launches, excluded from `boss cost experiment`".to_owned()
        }
        (FamilyEnrolmentStatus::Stopped, _) => "experiment stopped, excluded from `boss cost experiment`".to_owned(),
        (FamilyEnrolmentStatus::NotEnrolled, _) => "not enrolled".to_owned(),
        (FamilyEnrolmentStatus::NotApplicable, _) => "not applicable to the family's driver".to_owned(),
        (FamilyEnrolmentStatus::NotRecorded, _) => "launch arms not recorded for the family".to_owned(),
    }
}

fn run_arm_text(experiments: &ExecutionExperiments, key: &str, arm: &str) -> String {
    if !is_treated(arm) {
        return arm.replace('_', " ");
    }
    match (&experiments.launch, application_for(experiments, key)) {
        (_, Some(application)) if application.applied => format!("{arm}, applied to this run's launch"),
        (_, Some(application)) => format!(
            "{}, not applied: {}",
            not_applied(arm),
            reason_text(application.reason.as_deref().unwrap_or("no reason recorded"))
        ),
        (Some(_), None) => format!("{arm}, application not recorded for this launch"),
        (None, None) => format!("{arm}, no launch record to say whether it was applied"),
    }
}

/// The `agents status` lines for a run's recorded experiments and its PR
/// family's cost-report attribution. Always at least one line, so an absent
/// record is stated rather than silently omitted.
pub(super) fn status_lines(experiments: &ExecutionExperiments) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(arms) = &experiments.arms else {
        lines.push("  experiments:   not recorded (no experiment arm set was stored for this run)".to_owned());
        if let Some(family) = &experiments.family {
            family_lines(&mut lines, family, &BTreeMap::new());
        }
        return lines;
    };
    if arms.is_empty() {
        lines.push("  experiments:   none (an arm set was recorded and it is empty)".to_owned());
    } else {
        lines.push(format!("  experiments:   {} recorded", arms.len()));
        for (key, arm) in arms {
            let family = experiments
                .family
                .as_ref()
                .and_then(|family| family.experiments.get(key))
                .map(|entry| format!("; family: {}", family_text(entry.status, entry.counted_arm.as_deref())))
                .unwrap_or_default();
            lines.push(format!("    {key}: {}{family}", run_arm_text(experiments, key, arm)));
        }
    }
    if let Some(family) = &experiments.family {
        family_lines(&mut lines, family, arms);
    }
    lines
}

/// Family-level lines: the cost-report eligibility, the arm the family's
/// first launched execution drew, and keys only other launches recorded.
fn family_lines(lines: &mut Vec<String>, family: &ExperimentFamily, run_arms: &BTreeMap<String, String>) {
    let eligibility = if family.report_eligible {
        "in the cost report"
    } else {
        "not in the cost report (no PR yet, or deleted)"
    };
    lines.push(format!("  pr family:     {} ({eligibility})", family.root_id));
    match (&family.first_execution_id, &family.first_launch_arms) {
        (Some(id), Some(arms)) if !arms.is_empty() => {
            let drawn: Vec<String> = arms.iter().map(|(k, v)| format!("{k}={v}")).collect();
            lines.push(format!("    first launch {id} drew: {}", drawn.join(", ")));
        }
        (Some(id), Some(_)) => lines.push(format!("    first launch {id} drew no experiments")),
        (Some(id), None) => lines.push(format!("    first launch {id} has no arm set recorded")),
        (None, _) => lines.push("    no launched execution recorded for the family".to_owned()),
    }
    for (key, entry) in &family.experiments {
        if !run_arms.contains_key(key) {
            lines.push(format!(
                "    {key}: not drawn by this run; family: {}",
                family_text(entry.status, entry.counted_arm.as_deref())
            ));
        }
    }
    if family.unlisted_status != FamilyEnrolmentStatus::NotEnrolled {
        lines.push(format!(
            "    other experiments: family: {}",
            family_text(family.unlisted_status, None)
        ));
    }
}

/// `agents prompt` output: a header naming the launch and its recorded
/// experiment outcomes, launch options and driver instruction-channel payload
/// (when present), then the prompt body exactly as persisted.
pub(super) fn prompt_text(
    execution_id: &str,
    requested_launch: Option<i64>,
    state: LaunchPromptState,
    launch: Option<&LaunchPromptSummary>,
    prompt: Option<&str>,
    json: bool,
) -> String {
    let mut out = String::new();
    if json {
        outln!(
            out,
            "{}",
            serde_json::json!({
                "execution_id": execution_id,
                "state": state,
                "launch": launch,
                "prompt": prompt,
            })
        );
        return out;
    }
    match launch {
        None => {
            if let Some(launch_id) = requested_launch {
                outln!(out, "execution {execution_id}: has no recorded launch {launch_id}");
            } else {
                outln!(
                    out,
                    "execution {execution_id}: no launch prompt was recorded (it launched before prompts were recorded, or never reached launch)"
                );
            }
            return out;
        }
        Some(launch) => {
            outln!(
                out,
                "execution {execution_id} launch {} ({} / {} / {}, {} bytes, recorded {})",
                launch.launch_id,
                launch.driver,
                launch.model,
                launch.transport,
                launch.prompt_bytes,
                launch.created_at
            );
            match &launch.arms {
                None => outln!(out, "experiments: not recorded for this launch"),
                Some(arms) if arms.is_empty() => outln!(out, "experiments: none"),
                Some(arms) => {
                    outln!(out, "experiments:");
                    for (key, arm) in arms {
                        let detail = match (arm.as_str(), launch.applications.get(key)) {
                            (arm, Some(a)) if is_treated(arm) && a.applied => {
                                if let Some(channel) = a.channel.as_deref() {
                                    format!("{arm}, applied ({})", channel_text(channel))
                                } else {
                                    format!("{arm}, applied")
                                }
                            }
                            (arm, Some(a)) if is_treated(arm) => format!(
                                "{}, not applied: {}",
                                not_applied(arm),
                                reason_text(a.reason.as_deref().unwrap_or("no reason recorded"))
                            ),
                            (arm, None) if is_treated(arm) => format!("{arm}, application not recorded"),
                            (other, _) => other.replace('_', " "),
                        };
                        outln!(out, "  {key}: {detail}");
                    }
                }
            }
            if let Some(directives) = launch.experiment_directives.as_deref().filter(|d| !d.is_empty()) {
                outln!(out, "experiment directives:");
                for directive in directives {
                    let version = directive
                        .version
                        .as_deref()
                        .map(|v| format!(" ({v})"))
                        .unwrap_or_default();
                    outln!(
                        out,
                        "  {}{version}: channel {}",
                        directive.experiment,
                        directive.channel
                    );
                }
            }
            if let Some(options) = launch.launch_options.as_ref().filter(|options| !options.is_empty()) {
                outln!(out, "launch options:");
                if options.lean_environment {
                    outln!(out, "  lean_environment: true");
                }
                if let Some(timeout_ms) = options.codex_background_terminal_timeout_ms {
                    outln!(out, "  codex_background_terminal_timeout_ms: {timeout_ms}");
                }
                if options.skip_prepush_checkleft_gate {
                    outln!(out, "  skip_prepush_checkleft_gate: true");
                }
            }
            if let Some(payloads) = launch.instruction_payloads.as_deref().filter(|p| !p.is_empty()) {
                for entry in payloads {
                    outln!(out, "Launch instructions (driver channel: {}):", entry.channel);
                    out.push_str(&entry.payload);
                    if !entry.payload.ends_with('\n') {
                        out.push('\n');
                    }
                }
            } else if let Some(instructions) = launch.instruction_payload.as_deref().filter(|text| !text.is_empty()) {
                outln!(out, "Launch instructions (driver channel: unknown):");
                out.push_str(instructions);
                if !instructions.ends_with('\n') {
                    out.push('\n');
                }
            } else {
                let inlined_in_prompt = launch
                    .experiment_directives
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|d| d.channel == "prompt")
                    || launch
                        .applications
                        .values()
                        .any(|a| a.applied && a.channel.as_deref() == Some("prompt"));
                if inlined_in_prompt {
                    outln!(out, "Launch instructions: none (directives inlined in prompt body)");
                } else if launch.instruction_payloads.is_some() {
                    outln!(out, "Launch instructions: none");
                } else {
                    outln!(out, "Launch instructions: none recorded");
                }
            }
        }
    }
    match (state, prompt) {
        (LaunchPromptState::Recorded, Some(text)) => {
            outln!(out, "---");
            out.push_str(text);
            if !text.ends_with('\n') {
                out.push('\n');
            }
        }
        (LaunchPromptState::Pruned, _) => outln!(out, "(prompt body removed by retention; the outcomes above remain)"),
        _ => outln!(out, "(no prompt body recorded)"),
    }
    out
}

/// Map a worker reference to the execution whose launch prompt to read.
async fn resolve_execution_id(client: &mut BossClient, agent: &str, states: &[LiveWorkerState]) -> Result<String> {
    if looks_like_execution_id(agent) {
        return Ok(agent.to_owned());
    }
    match resolve_agent_ref(agent, states) {
        Ok(state) => Ok(state.execution_id.clone().unwrap_or_else(|| state.run_id.clone())),
        Err(err) => {
            if agent.starts_with("run_") {
                let response = client
                    .send_request(&FrontendRequest::GetRun { id: agent.to_owned() })
                    .await
                    .context("sending GetRun")?;
                return match response {
                    FrontendEvent::RunResult { run } => Ok(run.execution_id),
                    FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
                        bail!("engine rejected run lookup: {message}")
                    }
                    other => bail!("engine returned unexpected response: {other:?}"),
                };
            }
            let hosted = fetch_hosted_pane_statuses(client).await?;
            if let Some(pane) = resolve_hosted_pane_ref(agent, &hosted)? {
                return Ok(pane.run_id.clone());
            }
            if work_item_fallback_eligible(agent)
                && let Some(state) = resolve_tnnn_to_live_worker(client, agent, states).await?
            {
                return Ok(state.execution_id.clone().unwrap_or_else(|| state.run_id.clone()));
            }
            Err(err)
        }
    }
}

/// `bossctl agents prompt <run> [--launch N]`: the prompt a run was handed,
/// as persisted at launch, with the launch's recorded experiment outcomes.
pub(crate) async fn agents_prompt(
    socket_path: &Option<String>,
    json: bool,
    agent: String,
    requested_launch: Option<i64>,
) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let states = fetch_live_states(&mut client).await?;
    let execution_id = resolve_execution_id(&mut client, &agent, &states).await?;
    let response = client
        .send_request(&FrontendRequest::GetExecutionLaunchPrompt {
            execution_id,
            launch_id: requested_launch,
        })
        .await
        .context("sending GetExecutionLaunchPrompt")?;
    match response {
        FrontendEvent::ExecutionLaunchPrompt {
            execution_id,
            state,
            launch,
            prompt,
        } => {
            print!(
                "{}",
                prompt_text(
                    &execution_id,
                    requested_launch,
                    state,
                    launch.as_ref(),
                    prompt.as_deref(),
                    json
                )
            );
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected prompt read: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}
