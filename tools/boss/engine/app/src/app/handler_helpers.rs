//! Handler helper functions shared across `FrontendRequest` handler submodules.
//!
//! Split out of `app.rs`; all small utility functions used by multiple
//! handler modules live here. Pure structural move — no behavioural change.

use super::*;

use boss_engine_utils::iso8601::{format_epoch_iso8601, format_paused_since_phrase};
use boss_protocol::DispatchPauseScope;

use boss_execution_contracts::DispatchPauseOrigin;
use sha2::{Digest, Sha256};

/// Build the per-product effort-audit report. Handles the product
/// lookup, window filter, and chore-corpus / event-log fan-in so
/// the RPC handler stays a thin error-translation layer.
pub(super) fn build_effort_audit_report(
    work_db: &WorkDb,
    product_id: &str,
    window_days: Option<u32>,
) -> Result<boss_protocol::EffortAuditReport> {
    let product = work_db
        .get_product(product_id)?
        .ok_or_else(|| anyhow::anyhow!("unknown product: {product_id}"))?;
    let since_epoch_secs = window_days.map(|days| {
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let span = (days as i64).saturating_mul(86_400);
        now - span
    });
    let events = work_db.list_effort_escalations_for_product(&product.id, since_epoch_secs)?;
    let chores = work_db.list_chores_for_audit(&product.id)?;
    let generated_at = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
    Ok(audit_effort::build_report(
        &product.id,
        &product.slug,
        window_days,
        &chores,
        &events,
        generated_at,
    ))
}

/// Metadata key used to persist the live-status disabled-slot list.
/// Stored as a comma-separated list of u8 slot ids — the set is at
/// most 8 entries, so we don't bother with JSON.
const META_LIVE_STATUS_DISABLED_SLOTS: &str = "live_status_disabled_slots";

pub(crate) use boss_execution_contracts::{
    METADATA_KEY_DISPATCH_PAUSE_ORIGIN, METADATA_KEY_DISPATCH_PAUSE_REASON, METADATA_KEY_DISPATCH_PAUSE_SCOPE,
    METADATA_KEY_DISPATCH_PAUSED, METADATA_KEY_DISPATCH_PAUSED_SINCE,
};

/// Fallback reason used only when restoring a persisted pause at boot whose
/// `METADATA_KEY_DISPATCH_PAUSE_REASON` (or the automation equivalent) is
/// absent — i.e. a pause that was set before this field existed. Never
/// reachable from a live pause call: [`pause_dispatch`](
/// boss_engine_dispatch::coordinator::ExecutionCoordinator::pause_dispatch) and
/// `pause_automation` both require a real [`boss_protocol::PauseReason`],
/// so this exists solely to give restart-time restoration something
/// non-empty to carry forward instead of panicking on missing history.
pub(super) const LEGACY_PAUSE_REASON_FALLBACK: &str = "reason not recorded (pause predates reason tracking)";

/// Fallback reason substituted for a persisted pause reason that matches
/// [`RETIRED_FABRICATED_PAUSE_REASON_SHA256`] — i.e. a reason that was
/// never actually authored by an operator, just synthesized client-side
/// by a since-removed `bossctl` default. Distinct from
/// [`LEGACY_PAUSE_REASON_FALLBACK`] (which covers a pause from before the
/// reason field existed at all) so the two "no real reason" cases stay
/// separately diagnosable if it ever matters.
pub(super) const FABRICATED_PAUSE_REASON_FALLBACK: &str =
    "reason not recorded (was synthesized by a since-removed bossctl default, not authored by an operator)";

/// SHA-256 of the placeholder reason `bossctl dispatch pause` / `bossctl
/// automation pause` / `bossctl pause` used to fabricate client-side
/// before `--reason` became required. Compared as a digest rather than
/// the literal retired phrase so that phrase does not reappear anywhere
/// in the source tree. A persisted reason matching this digest was never
/// actually authored by an operator; restoring it renders as
/// [`FABRICATED_PAUSE_REASON_FALLBACK`] instead of echoing fabricated
/// text back as though a human had typed it.
const RETIRED_FABRICATED_PAUSE_REASON_SHA256: &str = "5831d61684650c2cf085321be0e0640cb1495be5567a3d167047a2f102c3d2c9";

/// `true` when `reason` (already trimmed by the caller) is byte-for-byte
/// the retired client-side default described at
/// [`RETIRED_FABRICATED_PAUSE_REASON_SHA256`].
fn is_retired_fabricated_pause_reason(reason: &str) -> bool {
    let digest = Sha256::digest(reason.as_bytes());
    format!("{digest:x}") == RETIRED_FABRICATED_PAUSE_REASON_SHA256
}

/// Metadata key for the interactive-pool concurrency cap (`bossctl dispatch
/// concurrency --set N`). Stores the decimal `usize` limit; absent or
/// unparseable defaults to
/// [`boss_engine_dispatch::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS`]. Persisted on
/// every `SetDispatchConcurrency` call so the cap survives an engine restart
/// — see `handle_set_dispatch_concurrency` in `app/engine_meta.rs`.
pub(super) const METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT: &str = "dispatch_concurrency_limit";

/// Metadata key for the global automation-pause flag — independent of
/// [`METADATA_KEY_DISPATCH_PAUSED`]. `"1"` = paused, `"0"` or absent =
/// running. Persisted at every toggle so the pause survives an engine
/// restart.
pub(super) const METADATA_KEY_AUTOMATION_PAUSED: &str = "automation_paused";
/// Metadata key storing the epoch-seconds timestamp at which automation was
/// last paused. Zero (or absent) means not paused.
pub(super) const METADATA_KEY_AUTOMATION_PAUSED_SINCE: &str = "automation_paused_since_epoch_s";
/// Metadata key storing why automation is currently paused. Same
/// present-iff-paused contract as [`METADATA_KEY_DISPATCH_PAUSE_REASON`] —
/// see [`boss_engine_dispatch::coordinator::ExecutionCoordinator::pause_automation`] /
/// `resume_automation`.
pub(super) const METADATA_KEY_AUTOMATION_PAUSE_REASON: &str = "automation_paused_reason";

/// Persist the disabled-slot snapshot to the metadata KV. Called
/// from the toggle handler. Errors bubble up so the caller can log
/// them — persistence failure is non-fatal (the in-memory set still
/// honours the toggle until restart).
pub(super) fn persist_live_status_disabled_slots(work_db: &WorkDb, slot_ids: &[u8]) -> Result<()> {
    let joined = slot_ids.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",");
    work_db.set_metadata(META_LIVE_STATUS_DISABLED_SLOTS, &joined)?;
    Ok(())
}

/// Build the user-visible engine health snapshot returned by
/// [`FrontendRequest::GetEngineHealth`]. The macOS app polls this on
/// session start so the banner / settings warning lands before the
/// user notices that summarization isn't producing output.
///
/// Currently checks one thing — `ANTHROPIC_API_KEY` presence — but
/// the shape is the list-of-issues form the chore brief asked for so
/// subsequent missing-config surfaces (engine socket, cube binary,
/// etc.) can be added without bumping the wire format.
#[cfg(test)]
pub(super) fn build_engine_health_report(server_state: &Arc<ServerState>) -> boss_protocol::EngineHealthReport {
    let post_start = server_state.work_db.active_post_start_failure_streaks().unwrap();
    build_engine_health_report_with_post_start(server_state, &post_start)
}

pub(super) fn build_engine_health_report_with_post_start(
    server_state: &Arc<ServerState>,
    post_start: &[boss_protocol::SpawnFailureStreak],
) -> boss_protocol::EngineHealthReport {
    use boss_protocol::{EngineHealthIssue, EngineHealthReport};

    let anthropic_api_key_present = server_state.anthropic_api_key.is_some();
    let dispatch_paused = server_state.execution_coordinator.is_dispatch_paused();
    let mut issues: Vec<EngineHealthIssue> = Vec::new();

    // Driver failure streaks: a (driver, worker kind) combination whose spawns
    // keep failing before start, or whose post-start runs keep ending in
    // failure across work items, with no success in between. Listed first
    // because the banner's headline is the first issue, and "a whole class of
    // worker is failing" is actively losing work while it sits unread. The
    // engine renders the text; the app shows it verbatim. See
    // [`boss_engine_runtime::pre_start_streak`].
    let mut spawn_failure_streaks = server_state.execution_coordinator.pre_start_streaks().active_alerts();
    spawn_failure_streaks.extend_from_slice(post_start);
    spawn_failure_streaks.sort_by(|a, b| {
        (a.driver.as_str(), a.worker_kind.as_str(), a.phase).cmp(&(b.driver.as_str(), b.worker_kind.as_str(), b.phase))
    });
    let streak_now = boss_engine_utils::epoch_time::now_epoch_secs();
    issues.extend(
        spawn_failure_streaks
            .iter()
            .map(|alert| boss_engine_runtime::pre_start_streak::health_issue_for(alert, streak_now)),
    );

    // Progression waiting out the cooldown after a failed agent launch. Without
    // this entry that wait looks exactly like progression having stopped.
    if let Some(backoff) = server_state.progression_launch_backoff.borrow().as_ref() {
        issues.push(boss_engine_runtime::progression_sweep::launch_backoff_health_issue(
            backoff, streak_now,
        ));
    }

    // Network and infrastructure failures the progression sweep verified and
    // is holding stuck items behind: one entry per degraded host and one per
    // unreachable endpoint, however many items each holds. The sweep's
    // network gate raises and clears them in the database, so they are read
    // there and survive an engine restart.
    match server_state.work_db.progression_network_signals() {
        Ok(signals) => issues.extend(signals.iter().map(|signal| {
            boss_engine_runtime::progression_network_gate::network_signal_health_issue(signal, streak_now)
        })),
        Err(error) => tracing::warn!(?error, "engine health: could not read the progression network signals"),
    }

    // Merge detection running out of time. Without this entry a card whose
    // PR has merged just sits in Review, and nothing says why.
    if let Some(stall) = server_state.merge_detection_stall.borrow().as_ref() {
        issues.push(boss_engine_merge_poller::detection_stall_health_issue(
            stall, streak_now,
        ));
    }

    issues.extend(
        server_state
            .tmux_health_issues
            .read()
            .expect("tmux health lock poisoned")
            .clone(),
    );

    if let Some(error) = server_state
        .cube_resolution_error
        .read()
        .expect("cube error lock poisoned")
        .as_ref()
    {
        issues.push(EngineHealthIssue {
            kind: "cube_unresolved".to_owned(),
            severity: "error".to_owned(),
            title: "Bundled cube could not be found".to_owned(),
            body: format!(
                "Boss could not locate its cube binary, so workers cannot be started. \
                 Reinstall Boss, or set BOSS_CUBE_CMD or CUBE_CLI_BIN to an executable cube path. Details: {error}"
            ),
        });
    }

    if !anthropic_api_key_present {
        issues.push(EngineHealthIssue {
            kind: "missing_anthropic_api_key".to_owned(),
            severity: "warning".to_owned(),
            title: "ANTHROPIC_API_KEY is not set".to_owned(),
            body: "Live worker summaries and pane summarization are \
                   disabled until ANTHROPIC_API_KEY is exported in the \
                   environment Boss launches its engine from. Set the \
                   variable in your shell startup file, then quit and \
                   relaunch Boss to pick it up."
                .to_owned(),
        });
    }

    let tmux_preflight = server_state
        .tmux_preflight
        .read()
        .expect("tmux preflight lock poisoned")
        .clone();
    if let Some(reason) = tmux_preflight.unavailable_reason() {
        issues.push(EngineHealthIssue {
            kind: "tmux_unavailable".to_owned(),
            severity: "error".to_owned(),
            title: "tmux is required for durable worker sessions".to_owned(),
            body: reason.to_owned(),
        });
    }

    if dispatch_paused {
        // One snapshot so the banner's scope and origin describe the same
        // pause episode.
        let pause = server_state.execution_coordinator.dispatch_pause();
        let scope_title = match pause.as_ref().map(|p| p.scope) {
            Some(DispatchPauseScope::AllSpawns) => "all spawns held, PR reviews included",
            Some(DispatchPauseScope::NewWork) | None => "new work held, PR reviews exempt",
        };
        let scope_body = match pause.as_ref().map(|p| (p.origin, p.scope)) {
            Some((_, DispatchPauseScope::NewWork)) | None => {
                "Scope: new work only. The engine is not dispatching new executions from the main \
                 or automation pools. PR-review and review-guide executions are exempt and keep \
                 dispatching — a review is the lifecycle of a change already in flight, not new \
                 work. Currently-running workers continue to completion. Run `bossctl dispatch \
                 resume` to restore normal dispatch."
            }
            Some((DispatchPauseOrigin::Operator, DispatchPauseScope::AllSpawns)) => {
                "Scope: all spawns (operator). The engine is not dispatching any execution from \
                 any source except explicit `bossctl agents launch` overrides, including PR reviews and review guides — the operator held every \
                 spawn because the spawn path itself is suspect, and no recovery probe is \
                 admitted. Currently-running workers continue to completion. Run `bossctl \
                 dispatch resume` to restore normal dispatch."
            }
            Some((DispatchPauseOrigin::Breaker, DispatchPauseScope::AllSpawns)) => {
                "Scope: all spawns (circuit breaker). The engine is not dispatching new \
                 executions from any source, including PR reviews — the spawn-capability circuit \
                 breaker tripped, so review dispatch is held too until the engine's tmux spawn path is \
                 confirmed healthy. Currently-running workers continue to completion. Run \
                 `bossctl dispatch resume` to restore normal dispatch."
            }
        };
        let reason = server_state
            .execution_coordinator
            .dispatch_paused_reason()
            .unwrap_or_else(|| LEGACY_PAUSE_REASON_FALLBACK.to_owned());
        let body = format!("Reason: {reason}\n\n{scope_body}");
        // Same human "since" phrasing as automation_paused — never a raw
        // Zulu ISO timestamp in the user-facing banner title.
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let since_suffix = server_state
            .execution_coordinator
            .dispatch_paused_since_epoch_s()
            .map(|s| format_paused_since_phrase(s as i64, now))
            .filter(|s| !s.is_empty())
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        issues.push(EngineHealthIssue {
            kind: "dispatch_paused".to_owned(),
            severity: "warning".to_owned(),
            // The banner shows only the title inline, so the title is what
            // names the scope; the body spells it out.
            title: format!("Dispatch is globally paused — {scope_title}{since_suffix}"),
            body,
        });
    }

    let automation_paused = server_state.execution_coordinator.is_automation_paused();
    if automation_paused {
        // Relative elapsed ("3 days ago") matching the macOS app's
        // RelativeDateTimeFormatter convention. Never render a Zulu
        // `...Z` ISO string in a user-facing banner title.
        let now = boss_engine_utils::epoch_time::now_epoch_secs();
        let since_suffix = server_state
            .execution_coordinator
            .automation_paused_since_epoch_s()
            .map(|s| format_paused_since_phrase(s as i64, now))
            .filter(|s| !s.is_empty())
            .map(|s| format!(" {s}"))
            .unwrap_or_default();
        let reason = server_state
            .execution_coordinator
            .automation_paused_reason()
            .unwrap_or_else(|| LEGACY_PAUSE_REASON_FALLBACK.to_owned());
        issues.push(EngineHealthIssue {
            kind: "automation_paused".to_owned(),
            severity: "warning".to_owned(),
            title: format!("Automations paused{since_suffix}"),
            body: format!(
                "Reason: {reason}\n\n\
                 The automation scheduler is not starting new triage passes, and the \
                 automation pool is not claiming new work, including tasks a triage worker \
                 produces. Currently-running automation workers continue to completion. \
                 This is independent of dispatch pause. Run `bossctl automation resume` to \
                 restore normal automation activity."
            ),
        });
    }

    // macOS `syspolicyd` wedge: when the code-signing daemon is pinned at
    // ~100% CPU it stalls every build machine-wide. Surface it as an
    // error with the recovery steps so the operator doesn't waste time
    // expunging Bazel caches (which won't help). See
    // [`boss_engine_runtime::syspolicyd_monitor`].
    let syspolicyd = server_state.syspolicyd_health.snapshot();
    if syspolicyd.wedged {
        let pid_str = syspolicyd
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "<pid>".to_owned());
        issues.push(EngineHealthIssue {
            kind: "syspolicyd_wedged".to_owned(),
            severity: "error".to_owned(),
            title: "macOS syspolicyd is wedged — all builds are stalled".to_owned(),
            body: format!(
                "syspolicyd (pid {pid_str}) is pinned at ~{cpu:.0}% CPU and has stopped \
                 servicing code-signing assessments. While it's stuck, every dlopen of a \
                 signature-checked library blocks, so all Bazel servers hang at JVM startup \
                 (\"Starting local Bazel server… still trying to connect\", then exit 37 \
                 \"Server crashed during startup\") and every build on this machine stalls.\n\
                 \n\
                 This is a macOS fault, not a Boss bug — Boss's workload (rapidly launching \
                 freshly-built, ad-hoc-signed binaries) reliably triggers it. Killing or \
                 expunging Bazel will NOT help, because the bottleneck is the system daemon.\n\
                 \n\
                 Remedy: run `sudo kill -9 {pid_str}` — launchd will relaunch a fresh \
                 syspolicyd (SIP blocks `launchctl kickstart` of it). A reboot is the \
                 fallback. Note: Bazel servers already blocked in the kernel do NOT recover \
                 when syspolicyd restarts — kill those hung servers individually.",
                cpu = syspolicyd.cpu_pct,
            ),
        });
    }

    // Engine→app push channel wedged: consecutive `send_to_app` timeouts /
    // undeliverable enqueues mean small RPCs (reveal, pane release) are
    // stuck behind a saturated outbound queue. Surface it once here instead
    // of only as a stream of per-call `Send(Timeout)` WARNs, so the operator
    // sees a single actionable banner. See `AppChannelHealth`.
    let app_channel = server_state.app_channel_health.snapshot();
    if app_channel.consecutive_failures >= APP_CHANNEL_UNHEALTHY_STREAK {
        issues.push(EngineHealthIssue {
            kind: "app_session_unresponsive".to_owned(),
            severity: "error".to_owned(),
            title: "Engine cannot reach the Boss app".to_owned(),
            body: format!(
                "The engine's outbound channel to the Boss app is saturated: {failures} \
                 consecutive engine→app requests (e.g. reveal, worker-pane release) have failed \
                 to get a reply within their send deadline. At the last failure the app's \
                 outbound queue held {depth} envelope(s), the oldest waiting {age_ms}ms.\n\
                 \n\
                 The app process may still be alive but is not draining engine pushes fast \
                 enough (or its socket reader has stalled). Reveal and pane-release will keep \
                 timing out until the backlog clears. If the UI is unresponsive, quit and \
                 relaunch Boss — a fresh app session re-registers and clears the wedged one.",
                failures = app_channel.consecutive_failures,
                depth = app_channel.last_queue_depth,
                age_ms = app_channel.last_oldest_age_ms,
            ),
        });
    }

    match server_state.work_db.spoke_projection_status() {
        Ok(hosts) => {
            for host in hosts {
                if let Some(reason) = host.halt_reason.as_deref() {
                    issues.push(EngineHealthIssue {
                        kind: "spoke_projection_halted".to_owned(),
                        severity: "error".to_owned(),
                        title: format!("Spoke host {} projection is halted", host.position.host_id),
                        body: format!(
                            "Received evidence for host {} cannot be applied (applied={}, received={}). \
                             The host is retried after a hold and its records are not skipped. {reason}",
                            host.position.host_id, host.position.applied, host.position.received
                        ),
                    });
                }
                if let Some(reason) = host.stall_reason.as_deref() {
                    issues.push(EngineHealthIssue {
                        kind: "spoke_projection_stalled".to_owned(),
                        severity: "warning".to_owned(),
                        title: format!("Spoke host {} projection is stalled", host.position.host_id),
                        body: format!(
                            "Host {} is retrying a record in place (applied={}, received={}). {reason}",
                            host.position.host_id, host.position.applied, host.position.received
                        ),
                    });
                }
                if host.failed_effects > 0 {
                    issues.push(EngineHealthIssue {
                        kind: "spoke_projection_failed_effects".to_owned(),
                        severity: "warning".to_owned(),
                        title: format!(
                            "Spoke host {} has {} failed projection effect(s)",
                            host.position.host_id, host.failed_effects
                        ),
                        body: format!(
                            "Quarantined frames or abandoned decisions for host {} are stored as failed \
                             effects and never retried. Inspect spoke_effects for last_error.",
                            host.position.host_id
                        ),
                    });
                }
            }
        }
        Err(error) => {
            issues.push(EngineHealthIssue {
                kind: "spoke_projection_status_unreadable".to_owned(),
                severity: "warning".to_owned(),
                title: "Spoke projection status could not be read".to_owned(),
                body: format!("{error:#}"),
            });
        }
    }

    EngineHealthReport {
        engine_version: boss_engine_runtime::build_info::version().to_owned(),
        engine_git_sha: boss_engine_runtime::build_info::git_sha().to_owned(),
        anthropic_api_key_present,
        dispatch_paused,
        automation_paused,
        review_guide_reenqueue: server_state.review_guide_reenqueue_summary(),
        issues,
        spawn_failure_streaks,
    }
}

/// Build the per-slot diagnostic snapshot the `live-status debug`
/// verb returns. Reads the manager's debug store, joins with the
/// per-slot live state (for transcript_path lookup via WorkDb), and
/// stamps engine-level facts (version, build SHA, API key presence). No
/// blocking IO is acceptable here — this verb is called interactively
/// and must return promptly even when the engine is busy.
pub(super) fn build_live_status_debug_report(
    server_state: &Arc<ServerState>,
    work_db: &WorkDb,
) -> boss_protocol::LiveStatusDebugReport {
    use boss_protocol::{LiveStatusDebugReport, LiveStatusSlotDebug};
    let manager = &server_state.live_status_manager;
    let live_states = server_state.live_worker_states.snapshot();
    let store = manager.debug_store();
    let store_snapshots = store.snapshot_all();
    let active_slots = manager.active_slot_ids();
    let disabled_set: std::collections::HashSet<u8> = manager.disabled_snapshot().into_iter().collect();

    // Union of every slot id we have *any* signal for — live state,
    // diagnostic snapshot, or active task. Sorted ascending so the
    // table renderer can walk in order.
    let mut slot_ids: std::collections::BTreeSet<u8> = std::collections::BTreeSet::new();
    slot_ids.extend(live_states.iter().map(|s| s.slot_id));
    slot_ids.extend(store_snapshots.keys().copied());
    slot_ids.extend(active_slots.iter().copied());
    slot_ids.extend(disabled_set.iter().copied());

    let mut slots: Vec<LiveStatusSlotDebug> = Vec::with_capacity(slot_ids.len());
    for slot_id in slot_ids {
        let snap = store_snapshots.get(&slot_id).cloned().unwrap_or_default();
        let live = live_states.iter().find(|s| s.slot_id == slot_id);
        // Prefer the live-state run id (always present if there's a
        // live entry) over the registry walk: a slot whose worker has
        // just been released will have a snapshot frozen with the
        // prior run's transcript path, which is more honest than a
        // None.
        //
        // `live.run_id` here is actually the execution id — see the
        // resolver impl at the top of this file. The pre-fix fallback
        // called `work_db.get_run(run_id)` (joining on `work_runs.id`),
        // which produced `Err(unknown run)` every time and silently
        // collapsed to `None`. That left `transcript_path: null` on the
        // slot snapshot even when the underlying `work_runs` row had
        // the column populated.
        let transcript_path = snap.transcript_path.clone().or_else(|| {
            let execution_id = live.map(|s| s.run_id.as_str())?;
            work_db.transcript_path_for_execution(execution_id).ok().flatten()
        });
        slots.push(LiveStatusSlotDebug {
            slot_id,
            task_running: active_slots.contains(&slot_id),
            disabled: disabled_set.contains(&slot_id),
            last_trigger_kind: snap.last_trigger_kind.clone(),
            last_trigger_at: snap.last_trigger_at_epoch_s.map(format_epoch_iso8601),
            last_real_trigger_kind: snap.last_real_trigger_kind.clone(),
            last_real_trigger_at: snap.last_real_trigger_at_epoch_s.map(format_epoch_iso8601),
            last_synthetic_trigger_at: snap.last_synthetic_trigger_at_epoch_s.map(format_epoch_iso8601),
            last_outcome_tag: snap.last_outcome_tag.clone(),
            last_outcome_detail: snap.last_outcome_detail.clone(),
            last_outcome_at: snap.last_outcome_at_epoch_s.map(format_epoch_iso8601),
            last_success_at: snap.last_success_at_epoch_s.map(format_epoch_iso8601),
            last_success_text: snap.last_success_text.clone(),
            transcript_path,
            last_redacted_bytes: snap.last_redacted_bytes.map(|n| n as u64),
        });
    }

    let stats = server_state.dispatcher_stats.snapshot();
    let dispatcher_stats = boss_protocol::DispatcherStatsReport {
        hook_events_total: stats.hook_events_total,
        hook_events_dropped_missing_run_id: stats.hook_events_dropped_missing_run_id,
        hook_events_with_transcript_path_in_payload: stats.hook_events_with_transcript_path_in_payload,
        hook_events_without_transcript_path_in_payload: stats.hook_events_without_transcript_path_in_payload,
        transcript_path_persist_updated: stats.transcript_path_persist_updated,
        transcript_path_persist_noop: stats.transcript_path_persist_noop,
        transcript_path_persist_row_missing: stats.transcript_path_persist_row_missing,
        transcript_path_persist_err: stats.transcript_path_persist_err,
        transcript_path_persist_from_cache: stats.transcript_path_persist_from_cache,
        last_hook_run_id: stats.last_hook.as_ref().map(|h| h.run_id.clone()),
        last_hook_kind: stats.last_hook.as_ref().map(|h| h.kind.clone()),
        last_hook_at: stats.last_hook.as_ref().map(|h| format_epoch_iso8601(h.epoch_s)),
    };

    LiveStatusDebugReport {
        engine_version: boss_engine_runtime::build_info::version().to_owned(),
        engine_build_sha: boss_engine_runtime::build_info::git_sha().to_owned(),
        engine_build_dirty: boss_engine_runtime::build_info::git_dirty(),
        engine_build_time: boss_engine_runtime::build_info::build_time().to_owned(),
        engine_binary_fingerprint: boss_engine_runtime::build_info::binary_fingerprint().to_owned(),
        engine_process_started_at: boss_engine_runtime::build_info::process_started_at().to_owned(),
        dispatcher_stats,
        anthropic_api_key_present: server_state.anthropic_api_key.is_some(),
        tracked_slot_count: active_slots.len(),
        disabled_slot_count: disabled_set.len(),
        review_guide_reenqueue: server_state.review_guide_reenqueue_summary(),
        slots,
    }
}

/// Read the persisted disabled-slot list from the metadata KV.
/// Returns an empty vec on first boot or if the row is missing /
/// malformed (a stray comma is treated as "no entries" rather than
/// failing the engine startup).
pub(super) fn load_live_status_disabled_slots(work_db: &WorkDb) -> Vec<u8> {
    let Ok(Some(raw)) = work_db.get_metadata(META_LIVE_STATUS_DISABLED_SLOTS) else {
        return Vec::new();
    };
    raw.split(',').filter_map(|s| s.trim().parse::<u8>().ok()).collect()
}

/// Read the persisted dispatch-pause state from the metadata KV. Returns
/// `(paused, paused_since_epoch_s, origin, reason)`. On first boot or if
/// absent/malformed defaults to `(false, 0, DispatchPauseOrigin::Breaker,
/// None)` — origin and reason are irrelevant when `paused` is `false`.
/// `reason` is `Some(LEGACY_PAUSE_REASON_FALLBACK)` when `paused` is `true`
/// but no reason key was persisted — a pause set before this field existed;
/// no live pause call can produce that combination (see
/// [`LEGACY_PAUSE_REASON_FALLBACK`]).
pub(super) fn load_dispatch_paused_state(
    work_db: &WorkDb,
) -> (bool, u64, boss_execution_contracts::DispatchPauseOrigin, Option<String>) {
    let paused = work_db
        .get_metadata(METADATA_KEY_DISPATCH_PAUSED)
        .ok()
        .flatten()
        .map(|v| v == "1")
        .unwrap_or(false);
    let since_epoch_s = work_db
        .get_metadata(METADATA_KEY_DISPATCH_PAUSED_SINCE)
        .ok()
        .flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let origin_raw = work_db.get_metadata(METADATA_KEY_DISPATCH_PAUSE_ORIGIN).ok().flatten();
    let origin = boss_execution_contracts::DispatchPauseOrigin::from_metadata_str(origin_raw.as_deref());
    let reason = load_persisted_pause_reason(work_db, METADATA_KEY_DISPATCH_PAUSE_REASON, paused);
    (paused, since_epoch_s, origin, reason)
}

/// Read the persisted scope of the dispatch pause. Absent — a pause
/// persisted before the scope key existed, which then behaved as its origin's
/// default — restores as `origin`'s default scope. Anything else that is not
/// a recognised scope restores as the stricter
/// [`boss_protocol::DispatchPauseScope::AllSpawns`]: restoring an unknown
/// scope as the more permissive one could resume spawning into a path the
/// operator had held.
pub(super) fn load_dispatch_pause_scope(
    work_db: &WorkDb,
    origin: boss_execution_contracts::DispatchPauseOrigin,
) -> boss_protocol::DispatchPauseScope {
    let raw_scope = work_db.get_metadata(METADATA_KEY_DISPATCH_PAUSE_SCOPE).ok().flatten();
    boss_engine_storage_values::dispatch_pause::resolve_persisted_pause_scope(
        raw_scope.as_deref(),
        Some(origin.as_metadata_str()),
    )
}

/// Re-apply a persisted dispatch pause to `coordinator` at boot. No-op when
/// the persisted flag says dispatch was running. Returns whether a pause was
/// restored.
///
/// Origin, scope and reason are restored together: a restart must not
/// quietly turn an operator's all-spawns hold back into the review-exempt
/// default. `load_dispatch_paused_state` already substitutes
/// [`LEGACY_PAUSE_REASON_FALLBACK`] when the flag is set but no reason was
/// persisted; a garbage persisted value (e.g. whitespace-only, from a future
/// writer bug) still falls back here rather than aborting engine startup.
pub(super) fn restore_persisted_dispatch_pause(
    work_db: &WorkDb,
    coordinator: &boss_engine_dispatch::coordinator::ExecutionCoordinator,
) -> bool {
    let (paused, paused_since, origin, reason) = load_dispatch_paused_state(work_db);
    if !paused {
        return false;
    }
    let reason = reason
        .and_then(|r| boss_protocol::PauseReason::new(r).ok())
        .unwrap_or_else(|| {
            boss_protocol::PauseReason::new(LEGACY_PAUSE_REASON_FALLBACK)
                .expect("LEGACY_PAUSE_REASON_FALLBACK is a non-empty literal")
        });
    let scope = load_dispatch_pause_scope(work_db, origin);
    coordinator.pause_dispatch_scoped(paused_since, origin, scope, reason);
    tracing::info!(
        paused_since_epoch_s = paused_since,
        origin = origin.as_metadata_str(),
        scope = scope.as_str(),
        reason = coordinator.dispatch_paused_reason().as_deref(),
        "dispatch: restoring persisted pause state — dispatch remains \
         globally paused until `bossctl dispatch resume` is called",
    );
    if scope.holds_reviews()
        && let Err(err) = work_db.release_unstartable_pre_merge_review_reservations()
    {
        tracing::warn!(
            ?err,
            "dispatch: failed to release never-started pre-merge review reservations on pause restore"
        );
    }
    true
}

/// Read the persisted automation-pause state from the metadata KV. Returns
/// `(paused, paused_since_epoch_s, reason)`. On first boot or if
/// absent/malformed defaults to `(false, 0, None)`. Independent of
/// [`load_dispatch_paused_state`]. See that function's doc for the
/// `reason` legacy-fallback rule.
pub(super) fn load_automation_paused_state(work_db: &WorkDb) -> (bool, u64, Option<String>) {
    let paused = work_db
        .get_metadata(METADATA_KEY_AUTOMATION_PAUSED)
        .ok()
        .flatten()
        .map(|v| v == "1")
        .unwrap_or(false);
    let since_epoch_s = work_db
        .get_metadata(METADATA_KEY_AUTOMATION_PAUSED_SINCE)
        .ok()
        .flatten()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let reason = load_persisted_pause_reason(work_db, METADATA_KEY_AUTOMATION_PAUSE_REASON, paused);
    (paused, since_epoch_s, reason)
}

/// Shared helper for the dispatch/automation reason-restore rule: `None`
/// when not paused; otherwise the persisted reason, or
/// [`LEGACY_PAUSE_REASON_FALLBACK`] when a pause is active but no reason
/// was persisted for it, or [`FABRICATED_PAUSE_REASON_FALLBACK`] when the
/// persisted reason is byte-for-byte the retired `bossctl` client-side
/// default — that value was never actually authored by an operator, so it
/// must not be echoed back as though it were. Never back-filled into
/// `state.db`: this substitution happens only at read time.
fn load_persisted_pause_reason(work_db: &WorkDb, key: &str, paused: bool) -> Option<String> {
    if !paused {
        return None;
    }
    let stored = work_db
        .get_metadata(key)
        .ok()
        .flatten()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let reason = match stored {
        None => LEGACY_PAUSE_REASON_FALLBACK.to_owned(),
        Some(v) if is_retired_fabricated_pause_reason(&v) => FABRICATED_PAUSE_REASON_FALLBACK.to_owned(),
        Some(v) => v,
    };
    Some(reason)
}

/// Read the persisted interactive-pool concurrency cap from the metadata KV.
/// On first boot, or if absent/unparseable, defaults to
/// [`boss_engine_dispatch::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS`] — the same
/// default the coordinator's own field carries, so an engine that has never
/// had the cap changed behaves identically with or without this call.
pub(super) fn load_dispatch_concurrency_limit(work_db: &WorkDb) -> usize {
    work_db
        .get_metadata(METADATA_KEY_DISPATCH_CONCURRENCY_LIMIT)
        .ok()
        .flatten()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&limit| limit > 0)
        .unwrap_or(boss_engine_dispatch::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS)
}

/// Downcast `err` to `DuplicateTaskError` and return a structured
/// `WorkItemDuplicateBlocked` event; fall back to `WorkError` for any
/// other error kind. Keeps the `CreateTask` / `CreateChore` error arms
/// DRY.
pub(super) fn duplicate_or_work_error(err: anyhow::Error) -> FrontendEvent {
    if let Some(dup) = err.downcast_ref::<DuplicateTaskError>() {
        FrontendEvent::WorkItemDuplicateBlocked {
            existing_id: dup.existing_id.clone(),
            existing_short_id: dup.existing_short_id,
            name: dup.name.clone(),
            age_secs: dup.age_secs,
        }
    } else {
        FrontendEvent::WorkError {
            message: err.to_string(),
        }
    }
}

pub(super) fn send_response(sink: &SessionSink, request_id: &str, payload: FrontendEvent) {
    sink.enqueue(FrontendEventEnvelope::response(request_id.to_owned(), payload));
}

/// Enqueue a response whose caller needs proof that the session writer has
/// flushed it before proceeding with a destructive follow-up action.
pub(super) fn send_response_awaiting_delivery(
    sink: &SessionSink,
    request_id: &str,
    payload: FrontendEvent,
) -> oneshot::Receiver<bool> {
    sink.enqueue_response_awaiting_delivery(FrontendEventEnvelope::response(request_id.to_owned(), payload))
}

/// Reply to `request_id` with a `WorkError` carrying `err`'s display
/// string. Factors out the identical error-response arm repeated across
/// every `FrontendRequest` handler module. The `impl Display` bound lets
/// callers pass an `anyhow::Error` (`&err`), a `String`, or a `&str`.
pub(super) fn send_work_error(sink: &SessionSink, request_id: &str, err: impl std::fmt::Display) {
    send_response(
        sink,
        request_id,
        FrontendEvent::WorkError {
            message: err.to_string(),
        },
    );
}

/// A board gesture the engine refused or reverted: what to tell the user
/// next to the dragged card. Carried to the app as
/// [`FrontendEvent::WorkItemRefused`].
#[derive(Debug, Clone)]
pub(super) struct BoardRefusal {
    pub(super) code: boss_protocol::BoardRefusalCode,
    /// Plain-language sentence for the board card.
    pub(super) message: String,
    /// The engine's own text, sent as the `WorkError` to callers that are not
    /// board gestures (the CLI), whose users act on the exact wording (e.g.
    /// the `boss chore update --repo` hint). `None` when `message` is already
    /// the engine's text.
    pub(super) raw: Option<String>,
    pub(super) action: Option<boss_protocol::BoardRefusalAction>,
}

impl BoardRefusal {
    pub(super) fn new(code: boss_protocol::BoardRefusalCode, message: impl std::fmt::Display) -> Self {
        Self {
            code,
            message: message.to_string(),
            raw: None,
            action: None,
        }
    }

    /// A refusal whose board sentence differs from the engine's own text.
    fn phrased(code: boss_protocol::BoardRefusalCode, message: String, err: &anyhow::Error) -> Self {
        Self {
            code,
            message,
            raw: Some(format!("{err:#}")),
            action: None,
        }
    }

    /// A pause-override drag the engine will not force. `reason` is the
    /// admission decision's own sentence; the item is named by its title
    /// rather than its internal id.
    pub(super) fn pause_override(work_db: &WorkDb, id: &str, reason: impl std::fmt::Display) -> Self {
        let reason = reason.to_string();
        Self {
            code: boss_protocol::BoardRefusalCode::PauseOverrideRefused,
            message: format!("Can't start {} right now: {reason}.", item_label(work_db, id)),
            raw: Some(format!("cannot start {id}: {reason}")),
            action: None,
        }
    }

    /// Classify a failed status/field patch. A gated item names what it is
    /// waiting on; anything else keeps the engine's own text.
    pub(super) fn from_update_error(work_db: &WorkDb, id: &str, err: &anyhow::Error) -> Self {
        if let Some(gated) = err.downcast_ref::<boss_work_db::GatedByPrerequisites>() {
            return Self::phrased(
                boss_protocol::BoardRefusalCode::UpdateRejected,
                format!(
                    "{} is waiting on {}, so it can't be moved yet. Finish those first, or remove the dependency.",
                    item_label(work_db, id),
                    gated
                        .prerequisites
                        .iter()
                        .map(|prerequisite| item_name(work_db, prerequisite)
                            .map_or_else(|| prerequisite.clone(), |name| format!("\"{name}\"")))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                err,
            );
        }
        Self::new(boss_protocol::BoardRefusalCode::UpdateRejected, format!("{err:#}"))
    }

    /// Classify a dispatch failure. A bound-PR refusal names the PR and
    /// points at revisions only when `create_revision` would accept one; a
    /// missing repo says which item needs one; anything else keeps the
    /// engine's own text under `fallback`. `prior_status` is the item's status
    /// before the refused move, if known. `live_pr_state` is the result of the
    /// same live probe `create_revision`'s gate uses (see
    /// [`board_dispatch_refusal`]).
    pub(super) fn from_dispatch_error(
        work_db: &WorkDb,
        id: &str,
        err: &anyhow::Error,
        fallback: boss_protocol::BoardRefusalCode,
        prior_status: Option<boss_protocol::TaskStatus>,
        live_pr_state: Option<boss_work_db::PrOpenState>,
    ) -> Self {
        if err.downcast_ref::<boss_work_db::BoundPrRefusal>().is_some() {
            let pr_url = match work_db.get_work_item(id) {
                Ok(WorkItem::Task(task)) | Ok(WorkItem::Chore(task)) => task.pr_url,
                _ => None,
            };
            let pr_number = pr_url.as_deref().and_then(boss_github::pr_url::pr_number_from_url);
            let pr_phrase = pr_number.map_or_else(|| "a PR".to_owned(), |number| format!("a PR (#{number})"));
            // Mirror `assert_parent_revisable_and_insert`: a Done item's PR has
            // merged (the move has already flipped the stored status, so the
            // pre-move status is the signal); otherwise the caller's live probe
            // (`live_pr_state`, `None` when unread) decides between Open,
            // Merged and ClosedUnmerged.
            let state = if prior_status == Some(boss_protocol::TaskStatus::Done) {
                Some(boss_work_db::PrOpenState::Merged)
            } else {
                live_pr_state
            };
            let not_revisable = |what: &str| Self {
                code: boss_protocol::BoardRefusalCode::BoundPrNotRevisable,
                message: format!(
                    "This item already has {pr_phrase}, and it {what}, so it can't be run again. Create a new item for follow-up work."
                ),
                raw: Some(format!("{err:#}")),
                action: None,
            };
            return match state {
                Some(boss_work_db::PrOpenState::Merged) => not_revisable("has been merged"),
                Some(boss_work_db::PrOpenState::ClosedUnmerged) => not_revisable("was closed without merging"),
                Some(boss_work_db::PrOpenState::Open) => Self {
                    code: boss_protocol::BoardRefusalCode::BoundPr,
                    message: format!("This item already has {pr_phrase}. To change it, add a revision."),
                    raw: Some(format!("{err:#}")),
                    action: Some(boss_protocol::BoardRefusalAction::AddRevision),
                },
                // The PR's state could not be read, so a revision can't be
                // promised: say what is known and offer nothing that may fail.
                None => Self {
                    code: boss_protocol::BoardRefusalCode::BoundPr,
                    message: format!("This item already has {pr_phrase}, so it can't be run again."),
                    raw: Some(format!("{err:#}")),
                    action: None,
                },
            };
        }
        // A start the dispatcher itself refused (a pause, a pool at its hard
        // cap, a lease storm): the card says why, without execution ids.
        if let Some(refusal) = err.downcast_ref::<boss_engine_dispatch::coordinator::ForcedDispatchRefusal>() {
            return Self::phrased(
                fallback,
                format!(
                    "Can't start {} right now: {}.",
                    item_label(work_db, id),
                    refusal.plain_reason()
                ),
                err,
            );
        }
        if fallback == boss_protocol::BoardRefusalCode::MissingRepo {
            return Self::phrased(
                fallback,
                format!(
                    "{} has no repository to run in, so it can't be started. Give it a repo and try again.",
                    item_label(work_db, id)
                ),
                err,
            );
        }
        Self::phrased(
            fallback,
            format!("Couldn't start {}: {err:#}", item_label(work_db, id)),
            err,
        )
    }
}

/// Longest a board refusal waits on GitHub for the bound PR's state.
const PR_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Build the refusal for a failed dispatch. Call it after the status patch
/// has been reverted: the live PR-state probe (only run for a board gesture
/// refused over a bound PR, off the async thread, bounded by
/// [`PR_PROBE_TIMEOUT`]) can be slow. A probe error or timeout leaves the
/// state unknown, which the refusal words without promising a revision.
pub(super) async fn board_dispatch_refusal(
    server_state: &ServerState,
    work_db: &WorkDb,
    id: &str,
    err: &anyhow::Error,
    fallback: boss_protocol::BoardRefusalCode,
    prior_status: Option<boss_protocol::TaskStatus>,
    board_gesture: bool,
) -> BoardRefusal {
    let mut live_pr_state = None;
    if board_gesture
        && prior_status != Some(boss_protocol::TaskStatus::Done)
        && err.downcast_ref::<boss_work_db::BoundPrRefusal>().is_some()
        && let Ok(WorkItem::Task(task) | WorkItem::Chore(task)) = work_db.get_work_item(id)
        && let Some(pr_url) = task.pr_url
    {
        let checker = server_state.pr_state_checker.clone();
        let probe = tokio::task::spawn_blocking(move || checker.check(&pr_url));
        live_pr_state = match tokio::time::timeout(PR_PROBE_TIMEOUT, probe).await {
            Ok(Ok(Ok(state))) => Some(state),
            _ => None,
        };
    }
    BoardRefusal::from_dispatch_error(work_db, id, err, fallback, prior_status, live_pr_state)
}

fn item_name(work_db: &WorkDb, id: &str) -> Option<String> {
    match work_db.get_work_item(id) {
        Ok(WorkItem::Task(task)) | Ok(WorkItem::Chore(task)) => Some(task.name),
        _ => None,
    }
}

/// How a refusal names an item: its title in quotes, or a generic phrase
/// when the title cannot be read.
fn item_label(work_db: &WorkDb, id: &str) -> String {
    item_name(work_db, id).map_or_else(|| "This item".to_owned(), |name| format!("\"{name}\""))
}

/// Answer a request with a refusal: the structured
/// [`FrontendEvent::WorkItemRefused`] for a board gesture (`board_gesture`),
/// a plain [`FrontendEvent::WorkError`] for every other caller, whose
/// clients match on that shape.
pub(super) fn send_refusal(sink: &SessionSink, request_id: &str, board_gesture: bool, id: &str, refusal: BoardRefusal) {
    if board_gesture {
        send_response(
            sink,
            request_id,
            FrontendEvent::WorkItemRefused {
                id: id.to_owned(),
                code: refusal.code,
                message: refusal.message,
                suggested_action: refusal.action,
            },
        );
    } else {
        send_work_error(sink, request_id, refusal.raw.unwrap_or(refusal.message));
    }
}

pub(super) fn send_response_with_revision(sink: &SessionSink, request_id: &str, revision: u64, payload: FrontendEvent) {
    sink.enqueue(FrontendEventEnvelope::response_with_revision(
        request_id.to_owned(),
        revision,
        payload,
    ));
}

pub(super) fn send_push(sink: &SessionSink, payload: FrontendEvent) {
    sink.enqueue(FrontendEventEnvelope::push(payload));
}

pub(super) async fn publish_work_invalidation(
    server_state: &ServerState,
    origin_session_id: &str,
    origin_request_id: &str,
    topics: Vec<String>,
    reason: &str,
    product_id: Option<String>,
    item_ids: Vec<String>,
) -> u64 {
    publish_classified_work_invalidation(
        server_state,
        origin_session_id,
        origin_request_id,
        topics,
        reason,
        InvalidationScope {
            product_id,
            item_ids,
            class: InvalidationClass::Structural,
        },
    )
    .await
}

/// [`publish_work_invalidation`] for a mutation that changed only runtime
/// fields of the named cards (a hand-set doc pointer): no card moved, so the
/// product's executions cannot have changed shape and the reconcile and
/// scheduler kick are skipped, and subscribers re-read only the named cards.
/// Anything that may add, remove, re-parent or re-status a card, or touch a
/// dependency, stays on [`publish_work_invalidation`].
pub(super) async fn publish_runtime_work_invalidation(
    server_state: &ServerState,
    origin_session_id: &str,
    origin_request_id: &str,
    topics: Vec<String>,
    reason: &str,
    product_id: Option<String>,
    item_ids: Vec<String>,
) -> u64 {
    publish_classified_work_invalidation(
        server_state,
        origin_session_id,
        origin_request_id,
        topics,
        reason,
        InvalidationScope {
            product_id,
            item_ids,
            class: InvalidationClass::Runtime,
        },
    )
    .await
}

/// What one work invalidation says changed: the product and cards it names and
/// how much of the board they can have touched.
struct InvalidationScope {
    product_id: Option<String>,
    item_ids: Vec<String>,
    class: InvalidationClass,
}

async fn publish_classified_work_invalidation(
    server_state: &ServerState,
    origin_session_id: &str,
    origin_request_id: &str,
    topics: Vec<String>,
    reason: &str,
    scope: InvalidationScope,
) -> u64 {
    let InvalidationScope {
        product_id,
        item_ids,
        class,
    } = scope;
    tracing::info!(
        source = "mutation",
        reason,
        class = class.as_str(),
        product_id = ?product_id,
        item_count = item_ids.len(),
        topic_count = topics.len(),
        "work invalidation fanout"
    );
    boss_engine_runtime::board_invalidation_metrics::record_push(
        &server_state.metrics,
        boss_engine_runtime::board_invalidation_metrics::SOURCE_MUTATION,
        class,
    );
    // Reconciliation and the scheduler kick are structural work: they exist to
    // react to a changed task graph. A runtime-class mutation does not change
    // it, so it must not pay a product-wide write transaction for the privilege.
    let structural_product = product_id.as_deref().filter(|_| class == InvalidationClass::Structural);
    if let Some(product_id) = structural_product {
        match server_state.work_db.reconcile_product_executions(product_id) {
            Ok(result) => {
                if !result.created.is_empty() || !result.updated.is_empty() {
                    tracing::info!(
                        product_id,
                        created = result.created.len(),
                        updated = result.updated.len(),
                        "reconciled product executions"
                    );
                }
            }
            Err(err) => {
                tracing::error!(
                    ?err,
                    product_id,
                    "failed to reconcile product executions after work invalidation"
                );
            }
        }

        let coordinator = server_state.execution_coordinator.clone();
        coordinator.kick();
        server_state.notify_queued_dispatch_may_have_changed();
    }

    server_state
        .topic_broker
        .refresh_decisions(&server_state.work_db, false)
        .await;
    let revision = server_state.bump_work_revision();
    let event = FrontendEvent::TopicEvent {
        topic: String::new(),
        revision,
        origin_session_id: origin_session_id.to_owned(),
        origin_request_id: Some(origin_request_id.to_owned()),
        event: TopicEventPayload::WorkInvalidated {
            reason: reason.to_owned(),
            product_id,
            item_ids,
            class,
        },
    };

    let mut unique_topics = HashSet::new();
    for topic in topics {
        if !unique_topics.insert(topic.clone()) {
            continue;
        }
        let mut event = event.clone();
        if let FrontendEvent::TopicEvent { topic: event_topic, .. } = &mut event {
            *event_topic = topic.clone();
        }
        server_state
            .topic_broker
            .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
            .await;
    }

    tracing::debug!(target: "work_write_timing", boundary = "published");
    revision
}

/// Publish a comment-artifact invalidation on the `comments.artifact.*`
/// topic so other subscribers refetch. Deliberately lighter than
/// [`publish_work_invalidation`]: comment changes never touch the
/// work-item / execution graph, so this skips the product-execution
/// reconcile + coordinator kick. Reuses the `WorkInvalidated` payload
/// (invalidation-not-patch) carrying the artifact id as the sole item id.
pub(super) async fn publish_comment_invalidation(
    server_state: &ServerState,
    origin_session_id: &str,
    origin_request_id: &str,
    artifact_kind: &str,
    artifact_id: &str,
    reason: &str,
) -> u64 {
    let revision = server_state.bump_work_revision();
    let topic = comment_topic(artifact_kind, artifact_id);
    let event = FrontendEvent::TopicEvent {
        topic: topic.clone(),
        revision,
        origin_session_id: origin_session_id.to_owned(),
        origin_request_id: Some(origin_request_id.to_owned()),
        event: TopicEventPayload::WorkInvalidated {
            reason: reason.to_owned(),
            product_id: None,
            item_ids: vec![artifact_id.to_owned()],
            class: InvalidationClass::Structural,
        },
    };
    server_state
        .topic_broker
        .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
        .await;
    revision
}

/// Bulk counterpart of [`publish_work_invalidation`]. Emits one
/// `WorkInvalidated` topic event per distinct `product_id` carrying
/// only that product's item ids, all at the same fresh revision —
/// kanban consumers reload their product once. Returns the shared
/// revision so the caller can stamp it on the unicast response.
pub(super) async fn publish_batch_work_invalidation(
    server_state: &ServerState,
    origin_session_id: &str,
    origin_request_id: &str,
    reason: &str,
    items: &[WorkItem],
) -> u64 {
    let mut by_product: HashMap<String, Vec<String>> = HashMap::new();
    for item in items {
        by_product
            .entry(item.product_id().to_string())
            .or_default()
            .push(work_item_id(item));
    }

    for product_id in by_product.keys() {
        match server_state.work_db.reconcile_product_executions(product_id) {
            Ok(result) => {
                if !result.created.is_empty() || !result.updated.is_empty() {
                    tracing::info!(
                        product_id,
                        created = result.created.len(),
                        updated = result.updated.len(),
                        "reconciled product executions",
                    );
                }
            }
            Err(err) => {
                tracing::error!(
                    ?err,
                    product_id,
                    "failed to reconcile product executions after batch create",
                );
            }
        }
    }

    if !by_product.is_empty() {
        server_state.execution_coordinator.clone().kick();
        server_state.notify_queued_dispatch_may_have_changed();
    }

    let revision = server_state.bump_work_revision();
    for (product_id, item_ids) in by_product {
        tracing::info!(
            source = "batch_mutation",
            reason,
            product_id = %product_id,
            item_count = item_ids.len(),
            topic_count = 1,
            class = InvalidationClass::Structural.as_str(),
            "work invalidation fanout"
        );
        boss_engine_runtime::board_invalidation_metrics::record_push(
            &server_state.metrics,
            boss_engine_runtime::board_invalidation_metrics::SOURCE_BATCH_MUTATION,
            InvalidationClass::Structural,
        );
        let topic = work_product_topic(&product_id);
        let event = FrontendEvent::TopicEvent {
            topic: topic.clone(),
            revision,
            origin_session_id: origin_session_id.to_owned(),
            origin_request_id: Some(origin_request_id.to_owned()),
            event: TopicEventPayload::WorkInvalidated {
                reason: reason.to_owned(),
                product_id: Some(product_id),
                item_ids,
                class: InvalidationClass::Structural,
            },
        };
        server_state
            .topic_broker
            .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
            .await;
    }

    revision
}

/// Common dispatch for the two batch-create requests. Wraps the
/// engine-level result, builds the per-item `WorkItem` list, fans
/// out a `WorkInvalidated` topic event per distinct product, and
/// replies to the caller with a single `WorkItemsCreated` event
/// (or a `WorkError` on failure — the engine work_db rolled the
/// transaction back atomically).
pub(super) async fn handle_create_many(
    db_result: anyhow::Result<Vec<Task>>,
    reason: &str,
    wrap: fn(Task) -> WorkItem,
    server_state: &Arc<ServerState>,
    session_id: &str,
    request_id: &str,
    sink: &SessionSink,
) {
    match db_result {
        Ok(rows) => {
            let items: Vec<WorkItem> = rows.into_iter().map(wrap).collect();
            let revision = publish_batch_work_invalidation(server_state, session_id, request_id, reason, &items).await;
            send_response_with_revision(sink, request_id, revision, FrontendEvent::WorkItemsCreated { items });
        }
        Err(err) => {
            send_response(sink, request_id, duplicate_or_work_error(err));
        }
    }
}

/// Run a `jj` subcommand in `dir` with the standard stdio / kill-on-drop
/// envelope and map its outcome to a `Result<()>`. `display` is a
/// human-readable rendering of the command reused in both the
/// spawn-failure and non-zero-exit error messages. Callers feed the
/// returned error through `fail_with_release!`.
async fn run_jj(dir: &std::path::Path, args: &[&str], display: &str) -> Result<()> {
    let out = TokioCommand::new("jj")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("failed to spawn {display}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("{display} failed: {}", stderr.trim());
    }
    Ok(())
}

/// Orchestrate the review-terminal workspace setup for
/// [`FrontendRequest::OpenReviewTerminal`].
///
/// 1. Ensure the repo is registered with cube.
/// 2. Lease a workspace for that repo.
/// 3. Resolve the PR head branch via `gh pr view`.
/// 4. Fetch remote state with `jj git fetch`.
/// 5. Create a new jj commit atop `<branch>@origin` with `jj new`.
/// 6. Return `(workspace_path, lease_id)` to the caller.
///
/// On any failure after a lease is acquired, the lease is released
/// before returning the error so we don't leak idle workspaces.
pub(super) async fn open_review_terminal_async(
    cube_client: &Arc<dyn CubeClient>,
    repo_remote_url: &str,
    pr_url: &str,
    work_item_id: &str,
) -> Result<(String, String)> {
    // Step 1: ensure repo
    let repo = cube_client
        .ensure_repo(repo_remote_url)
        .await
        .with_context(|| format!("cube repo ensure failed for {repo_remote_url}"))?;

    // Step 2: lease workspace
    let task_label = format!("review terminal for {work_item_id}");
    let lease = cube_client
        .lease_workspace(&repo.repo_id, &task_label, None, false, &[])
        .await
        .with_context(|| format!("cube workspace lease failed for repo {}", repo.repo_id))?;

    // Helper: release lease and propagate the original error.
    macro_rules! fail_with_release {
        ($err:expr) => {{
            let e = $err;
            let _ = cube_client.release_workspace(&lease.lease_id).await;
            return Err(e);
        }};
    }

    // Step 3: resolve PR head branch
    let head_branch = match get_pr_head_branch(pr_url).await {
        Ok(b) => b,
        Err(e) => fail_with_release!(e),
    };

    // Step 4: jj git fetch
    if let Err(e) = run_jj(&lease.workspace_path, &["git", "fetch"], "jj git fetch").await {
        fail_with_release!(e);
    }

    // Step 5: jj new <branch>@origin
    let rev = format!("{head_branch}@origin");
    if let Err(e) = run_jj(&lease.workspace_path, &["new", &rev], &format!("jj new {rev}")).await {
        fail_with_release!(e);
    }

    Ok((lease.workspace_path.display().to_string(), lease.lease_id))
}

/// Call `gh pr view <pr_url> --json headRefName --jq .headRefName` and
/// return the head branch name. Mirrors the approach in
/// `design_detector::do_scan_pr` but requests only the one field we need.
pub(super) async fn get_pr_head_branch(pr_url: &str) -> Result<String> {
    let output = boss_gh_telemetry::scope(
        boss_gh_telemetry::callers::REQUEST_HANDLER,
        boss_engine_gh_invocation::gh_output(&["pr", "view", pr_url, "--json", "headRefName", "--jq", ".headRefName"]),
    )
    .await
    .with_context(|| format!("failed to spawn gh pr view for {pr_url}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("gh pr view {pr_url} failed: {}", stderr.trim());
    }

    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if branch.is_empty() {
        anyhow::bail!("gh pr view {pr_url} returned empty headRefName");
    }
    Ok(branch)
}

/// Transport-layer fallback for `created_via` when a caller didn't
/// stamp it themselves. The macOS app self-identifies via
/// `RegisterAppSession`, so any request from the registered app
/// session defaults to `mac_app`; everything else (CLI, bossctl,
/// ad-hoc test client) falls through to `unknown`. CLI / bossctl
/// always set the field explicitly, so `unknown` here only fires for
/// off-the-beaten-path callers — exactly the case we want to flag in
/// the database rather than mislabel.
pub(super) async fn transport_default_created_via(server_state: &Arc<ServerState>, session_id: &str) -> String {
    let app_session_id = server_state
        .app_session
        .lock()
        .await
        .as_ref()
        .map(|h| h.session_id.clone());
    if app_session_id.as_deref() == Some(session_id) {
        boss_protocol::CREATED_VIA_MAC_APP.to_owned()
    } else {
        boss_protocol::CREATED_VIA_UNKNOWN.to_owned()
    }
}

pub(super) fn work_item_id(item: &WorkItem) -> String {
    match item {
        WorkItem::Product(product) => product.id.clone(),
        WorkItem::Project(project) => project.id.clone(),
        WorkItem::Task(task) | WorkItem::Chore(task) => task.id.clone(),
    }
}

/// Validate a kind-specific external tracker config JSON.
/// Returns `Err` with a human-readable message when validation fails.
pub(super) fn validate_external_tracker_config(kind: &str, config: &serde_json::Value) -> Result<(), String> {
    match kind {
        "github" => {
            for field in ["org", "repo"] {
                match config.get(field).and_then(|v| v.as_str()) {
                    None | Some("") => {
                        return Err(format!("missing required field '{field}' for kind=github"));
                    }
                    _ => {}
                }
            }
            match config.get("project_number") {
                None => {
                    return Err("missing required field 'project_number' for kind=github".to_owned());
                }
                Some(v) if !v.is_number() => {
                    return Err("'project_number' must be a number for kind=github".to_owned());
                }
                _ => {}
            }
            Ok(())
        }
        other => Err(format!("unknown tracker kind '{other}'; supported: github")),
    }
}

/// Look up the current `tasks.status` for `id`, returning `None` if
/// `id` does not name a task/chore or the work item can't be loaded
/// (already deleted, garbled id). Used by the UpdateWorkItem handler
/// to detect a transition into `active` so it can auto-dispatch.
pub(super) fn task_status_for_id(work_db: &WorkDb, id: &str) -> Option<TaskStatus> {
    match work_db.get_work_item(id) {
        Ok(WorkItem::Task(task)) | Ok(WorkItem::Chore(task)) => Some(task.status),
        Ok(_) => None,
        Err(_) => None,
    }
}

/// True iff the work item has no execution of its own work at all, or
/// the latest one is in a terminal status. Used by the UpdateWorkItem
/// handler to decide whether to create a fresh execution after a status
/// flip to `active`. An existing non-terminal execution (`ready` /
/// `running` / `waiting_*`) already owns the dispatch slot, so we leave
/// it alone — the steady-state rescan and the dispatcher's normal flow
/// take care of stale ones.
///
/// A progression run is not such an execution. It is keyed by the stuck
/// item it examines, so while one is queued or running it is that item's
/// newest row, but it never does the item's work. Counting it would let a
/// move to `active` flip the status and start nothing.
pub(super) fn work_item_needs_dispatch(work_db: &WorkDb, work_item_id: &str) -> bool {
    match work_db.latest_dispatch_execution_for_work_item(work_item_id) {
        Ok(Some(existing)) => matches!(
            existing.status.as_str(),
            "completed" | "failed" | "abandoned" | "cancelled" | "orphaned"
        ),
        Ok(None) => true,
        Err(err) => {
            tracing::warn!(
                %work_item_id,
                ?err,
                "work_item_needs_dispatch: failed to read latest execution; skipping auto-dispatch",
            );
            false
        }
    }
}

/// True iff `item` is a task/chore whose status just flipped from
/// something other than `active` to `active`. Re-applying an `active`
/// status on top of `active` (idempotent client retry) does not count.
pub(super) fn task_transitioned_to_active(previous_status: &Option<TaskStatus>, item: &WorkItem) -> bool {
    let task = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        _ => return false,
    };
    if task.status != TaskStatus::Active {
        return false;
    }
    match previous_status {
        Some(prev) => prev != &TaskStatus::Active,
        // We didn't see the row before the update — assume this is the
        // first time the engine has rendered it and treat it as a real
        // transition. Idempotent `request_execution_with_live_check`
        // collapses the duplicate-spawn case safely.
        None => true,
    }
}

/// If `item` is a task or chore that has just landed in a terminal
/// status (`done`, `archived`), return the id of its
/// most recent execution so the caller can tear down its worker pane
/// and cube workspace. Returns `None` for non-task work items, for
/// non-terminal statuses, and when the work item has no executions.
pub(super) fn terminal_chore_execution(work_db: &WorkDb, item: &WorkItem) -> Option<String> {
    let task = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        _ => return None,
    };
    if !matches!(task.status, TaskStatus::Done | TaskStatus::Archived) {
        return None;
    }
    match work_db.latest_execution_for_work_item(&task.id) {
        Ok(Some(execution)) => Some(execution.id),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(
                work_item_id = %task.id,
                ?err,
                "terminal_chore_execution: failed to look up latest execution",
            );
            None
        }
    }
}

/// Every execution on a newly terminal task/chore that may still hold a
/// worker pane or a cube workspace lease: the newest execution overall plus
/// any earlier execution that still carries a lease id or is the newest
/// non-progression execution (needed when a progression run asked the question
/// that archived the item after an earlier worker run).
pub(super) fn terminal_chore_executions_to_release(work_db: &WorkDb, item: &WorkItem) -> Vec<String> {
    let task = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        _ => return Vec::new(),
    };
    if !matches!(task.status, TaskStatus::Done | TaskStatus::Archived) {
        return Vec::new();
    }
    let mut ids = Vec::new();
    let mut push_unique = |id: String| {
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    if let Some(latest) = terminal_chore_execution(work_db, item) {
        push_unique(latest);
    }
    if let Ok(executions) = work_db.list_executions(Some(&task.id)) {
        if let Some(latest_work) = executions
            .iter()
            .rev()
            .find(|exec| exec.kind != boss_protocol::ExecutionKind::Progression)
        {
            push_unique(latest_work.id.clone());
        }
        for exec in executions {
            if exec.cube_lease_id.as_deref().is_some_and(|lease| !lease.is_empty()) {
                push_unique(exec.id);
            }
        }
    }
    ids
}

/// If `item` is a task or chore that has just entered `in_review`
/// status, return the id of its most recent execution so the caller
/// can tear down its worker pane and cube workspace. Returns `None`
/// for non-task work items, for non-`in_review` statuses, and when
/// the work item has no executions.
///
/// Covers the human-drag kanban path. The worker auto-transition path
/// (Stop hook → `finalize_pr_transition`) handles its own teardown
/// inline; this function is the reconciliation safety net.
pub(super) fn in_review_chore_execution(work_db: &WorkDb, item: &WorkItem) -> Option<String> {
    let task = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        _ => return None,
    };
    if task.status != TaskStatus::InReview {
        return None;
    }
    match work_db.latest_execution_for_work_item(&task.id) {
        Ok(Some(execution)) => Some(execution.id),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(
                work_item_id = %task.id,
                ?err,
                "in_review_chore_execution: failed to look up latest execution",
            );
            None
        }
    }
}

/// If `item` is a task or chore whose status just changed from `active`
/// to `todo` (i.e., the user dragged an agent-assigned Doing card back
/// to Backlog), return the id of its most recent execution so the caller
/// can cancel the worker and release its resources.
///
/// Returns `None` for non-task work items, when the current status is
/// not `todo`, when the previous status was not `active`, and when the
/// work item has no executions.
pub(super) fn active_to_todo_execution(
    work_db: &WorkDb,
    previous_status: &Option<TaskStatus>,
    item: &WorkItem,
) -> Option<String> {
    let task = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        _ => return None,
    };
    if task.status != TaskStatus::Todo {
        return None;
    }
    if previous_status.as_ref() != Some(&TaskStatus::Active) {
        return None;
    }
    match work_db.latest_execution_for_work_item(&task.id) {
        Ok(Some(execution)) => Some(execution.id),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(
                work_item_id = %task.id,
                ?err,
                "active_to_todo_execution: failed to look up latest execution",
            );
            None
        }
    }
}

/// If the task/chore named by `task_id` has a latest execution that is
/// still live (non-terminal), return that execution's id so a caller
/// deleting the work item can tear down the worker. A live execution
/// (`ready` / `running` / `waiting_*`) is still holding a worker pool
/// slot and possibly a leased cube workspace; deleting the backing row
/// must stop it, or the agent keeps running with no work item behind
/// it. Terminal executions (`completed` / `failed` / `abandoned` /
/// `cancelled` / `orphaned`) need no teardown.
///
/// Id-based rather than `WorkItem`-based so it also works for a row
/// `delete_work_item` has already tombstoned — `latest_execution_for_work_item`
/// queries the `work_executions` table by `work_item_id`, which the
/// soft-delete does not touch, but loading a `WorkItem` for the id goes
/// through paths that filter out `deleted_at` rows. This is what lets
/// the delete handler check every id `delete_work_item` cascade-deletes
/// (the parent AND each revision in its chain, each carrying its own
/// independent execution) rather than only the top-level id it started
/// from.
pub(super) fn live_execution_for_task_id(work_db: &WorkDb, task_id: &str) -> Option<String> {
    // Restore the task/chore kind guard the old `WorkItem`-based
    // `live_execution_for_deleted_item` enforced (it matched
    // `WorkItem::Task | WorkItem::Chore` and returned `None` for anything
    // else). Tasks and chores are the only kinds sharing the `task_` id
    // prefix — `ProductDesign` / `ProjectDesign` executions bind
    // `work_item_id` to a `prod_` / `proj_` id, and `latest_execution_for_
    // work_item` has no kind filter of its own, so without this a
    // product/project id would resolve a live design worker's execution
    // for teardown instead of correctly returning `None`.
    if !task_id.starts_with("task_") {
        return None;
    }
    match work_db.latest_execution_for_work_item(task_id) {
        Ok(Some(execution))
            if !matches!(
                execution.status.as_str(),
                "completed" | "failed" | "abandoned" | "cancelled" | "orphaned"
            ) =>
        {
            Some(execution.id)
        }
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(
                work_item_id = task_id,
                ?err,
                "live_execution_for_task_id: failed to look up latest execution",
            );
            None
        }
    }
}

/// Return `(name, description)` for a task/chore id, or `None` when
/// the id does not name a task/chore or cannot be read from the DB.
/// Used by the `UpdateWorkItem` handler to snapshot the spec before an
/// edit so the chore-update worker notification can show old vs. new.
pub(super) fn task_name_description_for_id(work_db: &WorkDb, id: &str) -> Option<(String, String)> {
    match work_db.get_work_item(id) {
        Ok(WorkItem::Task(t)) | Ok(WorkItem::Chore(t)) => Some((t.name, t.description)),
        Ok(_) => None,
        Err(_) => None,
    }
}

/// Return the `run_id` of the live worker currently bound to `item`
/// when `item` is an active task/chore with a non-terminal registry
/// entry. Returns `None` for products/projects, for statuses other than
/// `active`, and when no live worker slot carries this item's id.
pub(super) fn active_chore_run_id(server_state: &ServerState, item: &WorkItem) -> Option<String> {
    let task = match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => t,
        _ => return None,
    };
    if task.status != TaskStatus::Active {
        return None;
    }
    server_state.live_worker_states.run_id_for_work_item(&task.id)
}

/// Build the `[task-update]` notice text. Returns `None` when neither
/// name nor description actually changed (so the caller can skip the
/// send).
pub(super) fn build_chore_update_message(
    old_name: &str,
    new_name: &str,
    old_description: &str,
    new_description: &str,
) -> Option<String> {
    if old_name == new_name && old_description == new_description {
        return None;
    }
    let mut changes = Vec::new();
    if old_name != new_name {
        changes.push(format!("- name: \"{}\" → \"{}\"", old_name, new_name));
    }
    if old_description != new_description {
        changes.push(format!(
            "- description: \"{}\" → \"{}\"",
            old_description, new_description
        ));
    }
    let body = changes.join("\n");
    Some(format!(
        "[task-update] The task you're working on was edited.\nField changes:\n{body}\nPlease re-read the task and adjust your in-flight work to match. If the change invalidates work you've already done, surface that in your final response.\n"
    ))
}

/// Read the trailing `lines` lines of `transcript_path`. Returns the
/// raw line contents (no trailing newline) plus a flag indicating
/// whether the file held more lines than were returned.
///
/// The transcript file is expected to be JSONL the worker writes
/// incrementally; this helper does not parse it, so the caller can
/// decide how to render. A missing file is reported as an io error
/// instead of returning an empty result so callers can distinguish
/// "no transcript yet" from "transcript is empty".
/// Machine-parseable prefix for the "transcript not yet available"
/// WorkError. Callers can match against this to distinguish a live
/// worker whose first transcript-bearing hook hasn't fired yet
/// (transient, retry) from a run id that's genuinely unknown to the
/// engine (terminal, surface as user error). Keep stable — the
/// coordinator parses it.
pub(super) const TRANSCRIPT_NOT_YET_AVAILABLE_PREFIX: &str = "transcript not yet available for run ";

/// Outcome of [`resolve_transcript_for_tail`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TranscriptResolution {
    /// A transcript path was resolved and can be read.
    Found { transcript_path: String },
    /// The id refers to a worker the engine knows is live (or whose
    /// execution row exists) but no hook event has yet carried a
    /// `transcript_path` for it — the dispatcher hasn't populated the
    /// column or the in-memory cache yet. Surfacing this separately
    /// from `Unknown` is the structural fix for the 2026-05-12
    /// incident where `bossctl agents list` knew about a live run but
    /// `bossctl agents transcript` rejected the same id as `unknown
    /// run`, breaking the coordinator's diagnostic path.
    Buffering,
    /// The execution exists but was never dispatched — no `work_runs`
    /// row was ever created for it (the execution was abandoned or
    /// orphaned before the scheduler could start it). No worker ran
    /// so no transcript was recorded.
    ///
    /// This is the graceful-degradation path for conflict-resolution
    /// and CI-fix revision executions that are abandoned when the
    /// spawning attempt retires before dispatch. The
    /// `execution_status` field carries the DB status for the error
    /// message so the caller can explain _why_ there is no transcript.
    NeverDispatched { execution_status: String },
    /// The id resolves to a `work_runs` row or `work_executions` row
    /// that has finished (or never recorded a transcript path).
    KnownNoTranscript,
    /// No `work_runs` row, no `work_executions` row, no live registry
    /// entry — the id is genuinely unknown to the engine.
    Unknown,
}

/// Resolve a transcript path for the `TailRunTranscript` verb.
///
/// `bossctl agents transcript` always passes
/// [`LiveWorkerState::run_id`], which aliases the *execution* id
/// (`exec_*`) — the spawn flow stamps `WorkItemBinding.execution_id`
/// onto the registry entry. The pre-fix handler called
/// `work_db.get_run(run_id)`, which joins against `work_runs.id`
/// (`run_*`), so every transcript tail for a live worker returned
/// `unknown run` even when `agents list` reported the same worker
/// as `working`. This mirrors the cross-namespace bug fixed on the
/// write side in PR #384 and on the [`TranscriptPathResolver`] read
/// side immediately after. The resolver here is the
/// `TailRunTranscript` analogue: it tries the cache first (the
/// dispatcher's hot path), then both DB namespaces, and finally falls
/// back to the live registry so a worker that's been registered but
/// hasn't yet emitted a transcript-bearing hook surfaces as
/// `Buffering` rather than `Unknown`.
pub(super) fn resolve_transcript_for_tail(server_state: &ServerState, run_id: &str) -> TranscriptResolution {
    let result = resolve_transcript_path(server_state, run_id);
    if let TranscriptResolution::Found { transcript_path } = &result
        && boss_engine_runtime::run_cost::transcript_read_limit(
            &server_state.work_db,
            std::path::Path::new(transcript_path),
        )
        .is_err()
    {
        return TranscriptResolution::KnownNoTranscript;
    }
    result
}

fn resolve_transcript_path(server_state: &ServerState, run_id: &str) -> TranscriptResolution {
    // Hot path: the dispatcher's in-memory cache, keyed on the same
    // execution-id namespace the live registry uses. Populated by
    // every hook event that carries `transcript_path`, so once the
    // first transcript-bearing hook lands this resolves immediately
    // even if the SQL write hasn't completed yet.
    if let Some(transcript_path) = server_state.transcript_path_cache.get(run_id) {
        return TranscriptResolution::Found { transcript_path };
    }

    // Persisted path: try the `run_*` namespace, then the `exec_*`
    // namespace. Either may succeed depending on what the caller had
    // in hand. `bossctl` passes `exec_*`; programmatic callers may
    // pass `run_*`.
    let run_lookup = server_state.work_db.get_run(run_id).ok();
    if let Some(transcript_path) = run_lookup.as_ref().and_then(|run| run.transcript_path.clone()) {
        return TranscriptResolution::Found { transcript_path };
    }
    let exec_path = server_state
        .work_db
        .transcript_path_for_execution(run_id)
        .ok()
        .flatten();
    if let Some(transcript_path) = exec_path {
        return TranscriptResolution::Found { transcript_path };
    }

    // No path on either row. Decide between "known but no transcript",
    // "live worker still buffering", and "genuinely unknown".
    let run_known = run_lookup.is_some();
    let execution = server_state.work_db.get_execution(run_id).ok();
    let execution_known = execution.is_some();
    let is_live = server_state.live_worker_states.is_run_live(run_id);

    if is_live {
        return TranscriptResolution::Buffering;
    }
    if run_known || execution_known {
        // Distinguish between "execution was abandoned before a worker was
        // ever started" (no work_runs row) and "worker ran but path wasn't
        // recorded". The former is the case where a conflict-resolution
        // or CI-fix revision execution gets abandoned by
        // `reconcile_revision_execution` when the spawning attempt retires
        // before the scheduler can pick up the execution. In that case the
        // work_runs table has no row at all (current_run_id=null on the
        // task), so pointing the user at transcript tail is misleading —
        // instead surface a clear "never dispatched" message.
        if !run_known && execution_known {
            let has_any_run = server_state.work_db.has_run_row_for_execution(run_id).unwrap_or(true); // on DB error, default to "yes" → fall through to KnownNoTranscript
            if !has_any_run {
                let status = execution
                    .as_ref()
                    .map(|e| e.status.as_str().to_owned())
                    .unwrap_or_else(|| "unknown".to_owned());
                return TranscriptResolution::NeverDispatched {
                    execution_status: status,
                };
            }
        }
        return TranscriptResolution::KnownNoTranscript;
    }
    TranscriptResolution::Unknown
}

/// Convert an internal `TranscriptSegment` from the converter crate to the
/// wire-protocol `TranscriptSegment` that travels over the RPC socket.
pub(super) fn segment_to_wire(s: boss_transcript_markdown::TranscriptSegment) -> boss_protocol::TranscriptSegment {
    use boss_transcript_markdown::SegmentRole;
    boss_protocol::TranscriptSegment {
        seq: s.seq,
        role: match s.role {
            SegmentRole::User => boss_protocol::SegmentRole::User,
            SegmentRole::Assistant => boss_protocol::SegmentRole::Assistant,
            SegmentRole::Thinking => boss_protocol::SegmentRole::Thinking,
            SegmentRole::Tool => boss_protocol::SegmentRole::Tool,
            SegmentRole::System => boss_protocol::SegmentRole::System,
        },
        label: s.label,
        timestamp: s.timestamp,
        model: s.model,
        markdown: s.markdown,
        collapsible: s.collapsible,
        default_collapsed: s.default_collapsed,
        truncated: s.truncated.map(|t| boss_protocol::TruncationInfo {
            shown_bytes: t.shown_bytes,
            total_bytes: t.total_bytes,
        }),
    }
}

pub(super) async fn read_transcript_tail(transcript_path: &str, lines: usize) -> std::io::Result<(Vec<String>, bool)> {
    let contents = tokio::fs::read_to_string(transcript_path).await?;
    Ok(tail_lines_from_content(&contents, lines))
}

/// Split raw transcript text into its last `lines` JSONL lines, plus a
/// `truncated` flag (true when earlier lines were dropped). Shared by
/// the local read above and the remote-over-SSH pull
/// ([`boss_engine_runtime::remote_transcript`]) so both transports produce an
/// identical `RunTranscriptTail` payload. `lines == 0` returns ALL lines
/// (the whole file, no truncation).
pub(super) fn tail_lines_from_content(contents: &str, lines: usize) -> (Vec<String>, bool) {
    let split_lines: Vec<&str> = contents.lines().collect();
    if lines == 0 {
        // 0 = "all lines" — return the complete transcript, never truncated.
        return (split_lines.into_iter().map(str::to_owned).collect(), false);
    }
    let total = split_lines.len();
    let take = lines.min(total);
    let truncated = total > take;
    let tail = split_lines.into_iter().skip(total - take).map(str::to_owned).collect();
    (tail, truncated)
}

/// Whether a socket read error means the peer went away, as opposed to the
/// engine failing. Linux reports `ECONNRESET` on a Unix stream whose peer
/// closed while frames were still unread in its receive buffer: the normal
/// end of a `boss` CLI invocation that exits on its reply without draining
/// later pushes, or of the app quitting mid-burst. macOS reports the same
/// close as plain EOF. Either way the session simply ends.
pub(super) fn read_error_is_peer_disconnect(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── validate_external_tracker_config ────────────────────────────────────

    #[test]
    fn validate_tracker_valid_github_is_ok() {
        let config = serde_json::json!({
            "org": "acme",
            "repo": "widgets",
            "project_number": 7,
        });
        assert_eq!(validate_external_tracker_config("github", &config), Ok(()));
    }

    #[test]
    fn validate_tracker_missing_org() {
        let config = serde_json::json!({ "repo": "widgets", "project_number": 7 });
        assert_eq!(
            validate_external_tracker_config("github", &config),
            Err("missing required field 'org' for kind=github".to_owned()),
        );
    }

    #[test]
    fn validate_tracker_missing_repo() {
        let config = serde_json::json!({ "org": "acme", "project_number": 7 });
        assert_eq!(
            validate_external_tracker_config("github", &config),
            Err("missing required field 'repo' for kind=github".to_owned()),
        );
    }

    #[test]
    fn validate_tracker_empty_org_treated_as_missing() {
        let config = serde_json::json!({ "org": "", "repo": "widgets", "project_number": 7 });
        assert_eq!(
            validate_external_tracker_config("github", &config),
            Err("missing required field 'org' for kind=github".to_owned()),
        );
    }

    #[test]
    fn validate_tracker_empty_repo_treated_as_missing() {
        let config = serde_json::json!({ "org": "acme", "repo": "", "project_number": 7 });
        assert_eq!(
            validate_external_tracker_config("github", &config),
            Err("missing required field 'repo' for kind=github".to_owned()),
        );
    }

    #[test]
    fn validate_tracker_missing_project_number() {
        let config = serde_json::json!({ "org": "acme", "repo": "widgets" });
        assert_eq!(
            validate_external_tracker_config("github", &config),
            Err("missing required field 'project_number' for kind=github".to_owned()),
        );
    }

    #[test]
    fn validate_tracker_non_numeric_project_number() {
        let config = serde_json::json!({
            "org": "acme",
            "repo": "widgets",
            "project_number": "7",
        });
        assert_eq!(
            validate_external_tracker_config("github", &config),
            Err("'project_number' must be a number for kind=github".to_owned()),
        );
    }

    #[test]
    fn validate_tracker_unknown_kind() {
        let config = serde_json::json!({});
        assert_eq!(
            validate_external_tracker_config("jira", &config),
            Err("unknown tracker kind 'jira'; supported: github".to_owned()),
        );
    }

    // ── task_transitioned_to_active ─────────────────────────────────────────

    fn task_with_status(status: TaskStatus) -> WorkItem {
        let task = boss_protocol::Task::builder()
            .id("task_test")
            .product_id("prod_test")
            .kind(boss_protocol::TaskKind::Task)
            .name("Test task")
            .description("desc")
            .status(status)
            .autostart(false)
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .build();
        WorkItem::Task(task)
    }

    fn non_task_work_item() -> WorkItem {
        let product = boss_protocol::Product::builder()
            .id("prod_test")
            .name("Test product")
            .slug("test-product")
            .description("")
            .status("active")
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .build();
        WorkItem::Product(product)
    }

    #[test]
    fn transitioned_non_task_is_false() {
        // Even with a "from non-active" previous status, a Product never
        // counts as a task transition.
        assert!(!task_transitioned_to_active(
            &Some(TaskStatus::Blocked),
            &non_task_work_item(),
        ));
    }

    #[test]
    fn transitioned_status_not_active_is_false() {
        assert!(!task_transitioned_to_active(
            &Some(TaskStatus::Blocked),
            &task_with_status(TaskStatus::Blocked),
        ));
    }

    #[test]
    fn transitioned_previous_none_is_true() {
        // No prior row seen → treat as a real transition into active.
        assert!(task_transitioned_to_active(
            &None,
            &task_with_status(TaskStatus::Active)
        ));
    }

    #[test]
    fn transitioned_previous_active_is_false() {
        // Idempotent retry: active-on-active is not a transition.
        assert!(!task_transitioned_to_active(
            &Some(TaskStatus::Active),
            &task_with_status(TaskStatus::Active),
        ));
    }

    #[test]
    fn transitioned_previous_other_is_true() {
        assert!(task_transitioned_to_active(
            &Some(TaskStatus::Blocked),
            &task_with_status(TaskStatus::Active),
        ));
    }
}
