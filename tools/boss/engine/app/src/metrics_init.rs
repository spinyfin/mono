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
    // Remote screenshot capture: submit, replay, refusal, and local-fallback
    // authorization counters.
    crate::app::capture::register_metrics(registry);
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
    use boss_metrics::DeclaredMetric;
    use std::collections::BTreeSet;

    fn snapshot_names(registry: &Registry) -> (Vec<String>, Vec<String>) {
        (
            registry.counter_snapshots().into_iter().map(|s| s.name).collect(),
            registry.gauge_snapshots().into_iter().map(|s| s.name).collect(),
        )
    }

    #[test]
    fn init_all_registers_all_declared_metrics() {
        let mut expected_counters = BTreeSet::new();
        let mut expected_gauges = BTreeSet::new();
        for metric in boss_metrics::declared_metrics() {
            match metric {
                DeclaredMetric::Counter(handle) => {
                    assert!(
                        expected_counters.insert(handle.name().to_owned()),
                        "duplicate declared counter {}",
                        handle.name()
                    );
                }
                DeclaredMetric::Gauge(handle) => {
                    assert!(
                        expected_gauges.insert(handle.name().to_owned()),
                        "duplicate declared gauge {}",
                        handle.name()
                    );
                }
            }
        }
        assert!(
            !expected_counters.is_empty(),
            "link-time metric collection found no declared counters"
        );
        assert!(
            !expected_gauges.is_empty(),
            "link-time metric collection found no declared gauges"
        );

        let registry = Registry::new();
        init_all(&registry);
        // Dynamically registered counters (answer-agent error kinds,
        // `completion.mid_turn_reap.<source>.count`, github_api per-caller,
        // frontend request verbs and push kind/outcomes) are not registered by
        // `init_all` and stay out of this set.
        let mut names = BTreeSet::new();
        let mut registered_counters = BTreeSet::new();
        for snap in registry.counter_snapshots() {
            boss_metrics::validate_name(&snap.name);
            assert!(
                !snap.description.is_empty(),
                "counter {} needs a description",
                snap.name
            );
            assert!(!snap.stale, "init_all registered counter {} as stale", snap.name);
            assert!(names.insert(snap.name.clone()), "duplicate metric name {}", snap.name);
            registered_counters.insert(snap.name);
        }
        let mut registered_gauges = BTreeSet::new();
        for snap in registry.gauge_snapshots() {
            boss_metrics::validate_name(&snap.name);
            assert!(!snap.description.is_empty(), "gauge {} needs a description", snap.name);
            assert!(!snap.stale, "init_all registered gauge {} as stale", snap.name);
            assert!(
                names.insert(snap.name.clone()),
                "gauge {} reuses a counter name",
                snap.name
            );
            registered_gauges.insert(snap.name);
        }

        let missing_counters: Vec<_> = expected_counters.difference(&registered_counters).collect();
        let extra_counters: Vec<_> = registered_counters.difference(&expected_counters).collect();
        assert!(
            missing_counters.is_empty() && extra_counters.is_empty(),
            "counter mismatch between declared handles and init_all: missing={missing_counters:?}, extra={extra_counters:?}"
        );

        let missing_gauges: Vec<_> = expected_gauges.difference(&registered_gauges).collect();
        let extra_gauges: Vec<_> = registered_gauges.difference(&expected_gauges).collect();
        assert!(
            missing_gauges.is_empty() && extra_gauges.is_empty(),
            "gauge mismatch between declared handles and init_all: missing={missing_gauges:?}, extra={extra_gauges:?}"
        );

        let again = Registry::new();
        init_all(&again);
        assert_eq!(snapshot_names(&registry), snapshot_names(&again));
    }
}
