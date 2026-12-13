//! Startup registration of every counter / gauge the engine declares.
//!
//! The metrics framework itself lives in the [`boss_metrics`] crate
//! and knows nothing about the engine's modules. Naming them is this
//! module's job — it is the one place that has to reach across the
//! whole engine, which is exactly why it stays here rather than
//! moving down into `boss_metrics`.

use boss_metrics::Registry;

/// Force registration of every counter / gauge handle the engine
/// declares.
///
/// `LazyLock`-style registration would let a counter living in a
/// rarely-loaded module miss its first flush window (and would push
/// the duplicate-name panic from boot into the middle of a busy
/// sweep — see design §"Risks / open questions" item 6, which is
/// load-bearing for item 2). The cure is this single function that
/// touches every handle so registration happens once, deterministically,
/// at engine startup.
///
/// As each new counter module lands, add one line here to register
/// its handles so duplicate-name panics surface at boot rather than
/// at the first increment (design §"Risks / open questions" item 6).
pub fn init_all(registry: &Registry) {
    boss_work_db::personas::register_metrics(registry);
    boss_work_db::db_diagnostics::register_metrics(registry);
    // Off-machine state.db backup copies: success/failure counters and the
    // last-success-age staleness gauge.
    boss_engine_runtime::database_backup::register_metrics(registry);
    // Question → answer-agent lifecycle counters and queue-wait histogram.
    boss_engine_completion::answer_agent_observability::register_metrics(registry);
    // Phase 3: PR URL capture path counters.
    boss_engine_completion::register_metrics(registry);
    // Phase 3: Dependency-unblock sweep gauge.
    boss_engine_runtime::dep_unblock_sweep::register_metrics(registry);
    // Phase 3: Cube workspace lease counters.
    boss_engine_dispatch::coordinator::register_metrics(registry);
    // Phase 4: DispatcherStats counters migrated to the framework.
    boss_engine_runtime::live_status_loop::register_metrics(registry);
    // Phase 5: SweepOutcome / merge_poller counters.
    boss_engine_merge_poller::init(registry);
    // External tracker reconciler pass counters.
    boss_engine_runtime::external_tracker::reconcile::register_metrics(registry);
    // Speculative conflict-prediction sweep counters.
    boss_engine_runtime::speculative_conflict::init(registry);
    // Stacked-PR auto-structuring offer counters.
    boss_engine_runtime::stacked_pr_structuring::init(registry);
    // Queue-level dispatch telemetry: per-pool depth/oldest-wait gauges,
    // dispatch-completed counter, drain-pass-duration gauge.
    boss_engine_dispatch::dispatch_metrics::register_metrics(registry);
    // Trunk merge-queue poller: probe/lookup volume, state writes, intent
    // retirements, and attention items.
    boss_engine_merge_poller::trunk_queue_poller::init(registry);
    // Worker-proposal API: SubmitProposal counters (submissions by kind,
    // validation failures, rate-limit hits).
    crate::app::proposals::register_metrics(registry);
    // Worker-proposal API: proposal_channel_error detection counter.
    boss_engine_completion::proposal_channel_error::register_metrics(registry);
    // Screenshot-evidence attachments: SubmitAttachment ingest, replay, and
    // refusal counters.
    crate::app::attachments::register_metrics(registry);
    // Codex unobserved-command detection counter (item.started with no
    // item.completed before the turn boundary).
    boss_engine_completion::codex_unobserved_command::register_metrics(registry);
    // Codex PreToolUse guard observation: guard activity reported per turn,
    // and the silent-fail-open signal (tool calls with no guard invocation).
    boss_engine_runtime::codex_guard_trace::register_metrics(registry);
    // GitHub API usage telemetry: call/points/rate-limit totals and the
    // remaining-quota gauges. The per-caller breakdown is registered
    // dynamically on first use (the caller x bucket axis isn't a
    // compile-time-known set), so only the statics land here.
    boss_engine_runtime::github_api_usage::register_metrics(registry);
    // Frontend totals register at boot; bounded verb/kind/outcome breakdowns
    // register dynamically on their first decoded request or push attempt.
    crate::app::frontend_metrics::register_metrics(registry);
    // Work DB lock-contention rollup: timing-event / busy-failure counters
    // and the longest-hold-per-minute gauge.
    boss_work_db::lock_stats::register_metrics(registry);
    // Host-load sampler gauges (load average, CPU, memory, swap).
    boss_engine_runtime::host_load::register_metrics(registry);
    // Background pass durations and item counts, plus loop-owned cadence
    // for the singleton envelope and terminal-work sweeps.
    boss_engine_runtime::sweep_metrics::register_metrics(registry);
    // Daily stuck-work gauges, set from the persisted per-UTC-day report.
    boss_engine_runtime::stuck_metrics::register_metrics(registry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_all_registers_all_declared_counters() {
        let registry = Registry::new();
        init_all(&registry);
        let mut counter_names: Vec<_> = registry.counter_snapshots().into_iter().map(|s| s.name).collect();
        counter_names.sort();
        // Exhaustive and one-name-per-line on purpose: a hand-maintained
        // total would let two PRs that each add a counter bump it to the same
        // value and merge silently into a wrong number. Adjacent-line edits
        // here conflict textually (or merge correctly) instead. Keep sorted.
        // Dynamically registered counters (answer-agent error kinds,
        // `completion.mid_turn_reap.<source>.count`, github_api per-caller,
        // frontend request verbs and push kind/outcomes)
        // are not registered by `init_all` and stay out of this list.
        assert_eq!(
            counter_names,
            vec![
                "agent_jsonl_stream.passes",
                "agent_jsonl_stream.root_revalidations",
                "answer_agent.enqueued",
                "answer_agent.failed",
                "answer_agent.queue_wait_ms",
                "answer_agent.replied",
                "answer_agent.started",
                "answer_agent.superseded",
                "codex.guard_trace.reported",
                "codex.guard_trace.silent",
                "codex.unobserved_command",
                "codex.unobserved_command_overflow",
                "completion.mid_turn_reap.total",
                "cube_workspace_lease.attempts",
                "cube_workspace_lease.failure",
                "cube_workspace_lease.success",
                "database_backup.offsite.config_invalid",
                "database_backup.offsite.copies_failed",
                "database_backup.offsite.copies_skipped",
                "database_backup.offsite.copies_succeeded",
                "database_backup.offsite.retention_failed",
                "database_backup.offsite.success_record_failed",
                "db_lock.busy_failures",
                "db_lock.timing_events",
                "db_read.heavy_holds",
                "db_read.pages",
                "dead_pane_terminal.passes",
                "dispatch.completed",
                "dispatch.double_spawn_guard.fail_open",
                "dispatcher.hook_events.dropped_missing_run_id",
                "dispatcher.hook_events.for_terminal_execution",
                "dispatcher.hook_events.total",
                "dispatcher.hook_events.with_transcript_path",
                "dispatcher.hook_events.without_transcript_path",
                "dispatcher.transcript_path_persist.err",
                "dispatcher.transcript_path_persist.from_cache",
                "dispatcher.transcript_path_persist.noop",
                "dispatcher.transcript_path_persist.row_missing",
                "dispatcher.transcript_path_persist.updated",
                "driver_quota_sample.passes",
                "envelope_watch.passes",
                "external_tracker.closed",
                "external_tracker.fetch_failed",
                "external_tracker.fetch_succeeded",
                "external_tracker.imported",
                "external_tracker.in_progress_set_failed",
                "external_tracker.in_progress_set_succeeded",
                "external_tracker.pr_attached",
                "external_tracker.pr_merge_close_failed",
                "external_tracker.pr_merge_close_succeeded",
                "external_tracker.reverse_close_failed",
                "external_tracker.reverse_close_succeeded",
                "external_tracker.skip_no_credential",
                "external_tracker.skipped_closed_at_first_sight",
                "external_tracker.title_body_conflict",
                "external_tracker.title_body_synced",
                "external_tracker.tracked_label_attach_failed",
                "external_tracker.tracked_label_attach_succeeded",
                "external_tracker.unbound",
                "frontend_pushes_total",
                "frontend_requests_total",
                "github_api.calls.total",
                "github_api.calls.unattributed",
                "github_api.calls.without_reading",
                "github_api.points.total",
                "github_api.rate_limited.total",
                "merge_poller.adaptive_batches",
                "merge_poller.adaptive_prs_reconciled",
                "merge_poller.comments_reopened",
                "merge_poller.conflict_cleared",
                "merge_poller.conflict_flagged",
                "merge_poller.late_pr_recovered",
                "merge_poller.merge_queue_rebounced",
                "merge_poller.merged",
                "merge_poller.pass_overrun",
                "merge_poller.pass_timed_out",
                "merge_poller.passes",
                "merge_poller.pr_recheck_recovered",
                "merge_poller.pr_recheck_unresolved",
                "merge_poller.probe_query_rejected",
                "merge_poller.revision_invalidated",
                "merge_poller.trunk_episodes_adopted",
                "merge_poller.worker_stopped_on_review",
                "nudge_ladder.sweep_advanced",
                "persona_roster_exhausted",
                "pr_url_capture.artifact.hit",
                "pr_url_capture.driver_fallback.hit",
                "pr_url_capture.primary_path.hit",
                "pr_url_capture.recheck_staged.branch_mismatch",
                "pr_url_capture.reconstruction_path.failed",
                "pr_url_capture.reconstruction_path.hit",
                "review_pool.admission_deferred",
                "review_pool.admission_recovered",
                "review_pool.batch_reaped",
                "run_done.backstop_asked",
                "run_done.backstop_parked",
                "run_done.finalize_retry",
                "run_done.gate_held",
                "speculative_conflict.clean",
                "speculative_conflict.predicted",
                "stacked_pr_structuring.offered",
                "terminal_work_sweep.passes",
                "trunk_queue_poller.attentions_filed",
                "trunk_queue_poller.entry_lookups",
                "trunk_queue_poller.evictions_detected",
                "trunk_queue_poller.intents_retired",
                "trunk_queue_poller.queue_cancellations",
                "trunk_queue_poller.queue_probe_failures",
                "trunk_queue_poller.queue_probes",
                "trunk_queue_poller.resubmits",
                "trunk_queue_poller.state_writes",
                "work_attachments.rate_limited",
                "work_attachments.replayed",
                "work_attachments.stored",
                "work_attachments.validation_failed",
                "work_database_busy",
                "worker_proposals.channel_error",
                "worker_proposals.fallback_hit.automation_outcome",
                "worker_proposals.fallback_hit.followup_task",
                "worker_proposals.fallback_hit.pr_created",
                "worker_proposals.rate_limited",
                "worker_proposals.submitted.archive_revision",
                "worker_proposals.submitted.attention",
                "worker_proposals.submitted.automation_outcome",
                "worker_proposals.submitted.blocked",
                "worker_proposals.submitted.clear_signal",
                "worker_proposals.submitted.deferred_scope",
                "worker_proposals.submitted.depend",
                "worker_proposals.submitted.effort_escalation",
                "worker_proposals.submitted.finding_disposition",
                "worker_proposals.submitted.followup_task",
                "worker_proposals.submitted.pr_created",
                "worker_proposals.submitted.precursor",
                "worker_proposals.submitted.project_plan",
                "worker_proposals.submitted.redispatch",
                "worker_proposals.submitted.review_guide",
                "worker_proposals.submitted.review_outcomes",
                "worker_proposals.submitted.review_report",
                "worker_proposals.submitted.review_verdict",
                "worker_proposals.submitted.revise",
                "worker_proposals.submitted.run_done",
                "worker_proposals.submitted.supersede_revision",
                "worker_proposals.submitted.unblock",
                "worker_proposals.submitted.undepend",
                "worker_proposals.submitted.wait",
                "worker_proposals.validation_failed",
            ],
            "init_all must register exactly these counters",
        );
        // Phase 3: dep_unblock gauge, plus the queue-level dispatch gauges.
        let gauge_names: Vec<_> = registry.gauge_snapshots().into_iter().map(|s| s.name).collect();
        assert_eq!(
            gauge_names,
            vec![
                "agent_jsonl_stream.items_per_pass",
                "agent_jsonl_stream.pass_duration_ms",
                "database_backup.offsite.last_success_age_secs",
                "db_lock.longest_hold_ms",
                "db_read.heaviest_hold_pages",
                "dead_pane_terminal.items_per_pass",
                "dead_pane_terminal.pass_duration_ms",
                "dependency_unblock.longest_stale_seconds",
                "dispatch.drain_pass_duration_ms",
                "dispatch.queue_depth.automation",
                "dispatch.queue_depth.main",
                "dispatch.queue_depth.progression",
                "dispatch.queue_depth.review",
                "dispatch.queue_oldest_wait_seconds.automation",
                "dispatch.queue_oldest_wait_seconds.main",
                "dispatch.queue_oldest_wait_seconds.progression",
                "dispatch.queue_oldest_wait_seconds.review",
                "driver_quota_sample.items_per_pass",
                "driver_quota_sample.pass_duration_ms",
                "driver_quota_sample.tick_interval_ms",
                "envelope_watch.items_per_pass",
                "envelope_watch.pass_duration_ms",
                "envelope_watch.tick_interval_ms",
                "github_api.graphql.remaining",
                "github_api.rest.remaining",
                "host.cpu_busy_pct_x100",
                "host.cpu_idle_pct_x100",
                "host.cpu_system_pct_x100",
                "host.cpu_user_pct_x100",
                "host.load_avg_15m_x100",
                "host.load_avg_1m_x100",
                "host.load_avg_5m_x100",
                "host.logical_cpus",
                "host.mem_available_bytes",
                "host.mem_compressor_bytes",
                "host.mem_free_bytes",
                "host.mem_pressure_level_pct",
                "host.mem_total_bytes",
                "host.mem_used_bytes",
                "host.swap_total_bytes",
                "host.swap_used_bytes",
                "merge_poller.adaptive_tracked",
                "merge_poller.items_per_pass",
                "merge_poller.items_unfinished",
                "merge_poller.pass_duration_ms",
                "merge_poller.phase_ms.background_nudges",
                "merge_poller.phase_ms.late_pr",
                "merge_poller.phase_ms.list_candidates",
                "merge_poller.phase_ms.merge_disarm",
                "merge_poller.phase_ms.open_walk",
                "merge_poller.phase_ms.pr_recheck",
                "merge_poller.phase_ms.probe",
                "merge_poller.phase_ms.queue_rebounce",
                "merge_poller.phase_ms.review_admission",
                "merge_poller.phase_ms.review_batch_upkeep",
                "merge_poller.phase_ms.stalled_reviewer",
                "merge_poller.phase_ms.stranded_blocked",
                "merge_poller.phase_ms.stranded_ci",
                "merge_poller.phase_ms.terminal_walk",
                "review_pool.deferred_pre_merge",
                "review_pool.reserved_units",
                "task_stuck.engine_stuck",
                "task_stuck.engine_stuck_max_age_seconds",
                "task_stuck.parked",
                "task_stuck.parked_upstream",
                "task_stuck.progression_failing",
                "task_stuck.progression_in_flight",
                "task_stuck.waiting_on_capacity",
                "task_stuck.waiting_on_dependency",
                "task_stuck.waiting_on_human",
                "terminal_work_sweep.items_per_pass",
                "terminal_work_sweep.pass_duration_ms",
                "terminal_work_sweep.tick_interval_ms",
            ],
            "init_all must register the dep_unblock gauge, the queue-level dispatch gauges, \
             the GitHub remaining-quota gauges, the adaptive-schedule size gauge, the merge \
             poller's pass and per-phase timing gauges, and the background-sweep pass gauges",
        );
    }
}
