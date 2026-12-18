//! `FrontendRequest` handlers — token-cost reporting (`boss cost`).
//!
//! Each handler is a thin fetch-then-build shim: pull the flat
//! `work_runs` rows the request needs via `WorkDb`, hand them to the pure
//! builders in [`boss_engine_runtime::cost_report`] (or, for the usage rows
//! request, [`boss_usage_report`]), and send the result. See
//! [`super::Dispatch`] for the per-request context every handler
//! receives.

use super::*;

/// Minimum spacing between background coordinator usage refreshes.
const COORDINATOR_USAGE_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(2);

use boss_engine_runtime::cost_pricing::RateTableUsdEstimator;
use boss_usage_report::{UsageRowsQuery, UsageSeriesQuery, build_usage_rows_report, build_usage_series_report};

impl ServerState {
    /// Refresh coordinator usage in the background and return immediately, so
    /// a cost request or a supervisor tick never waits on transcript reads.
    /// Overlapping refreshes collapse into the one already running; readers
    /// see the stored slices and pick up new turns on their next request.
    pub(crate) fn spawn_coordinator_usage_refresh(self: &Arc<Self>) {
        let state = self.clone();
        tokio::spawn(async move {
            state
                .sync_coordinator_usage_best_effort(Some(COORDINATOR_USAGE_REFRESH_MIN_INTERVAL))
                .await;
        });
    }

    /// Best-effort sync of coordinator session token usage into `work_db`.
    /// When `min_interval` is `Some`, skips if a sync completed more recently
    /// than that bound. Never fails the caller: capture errors are logged so
    /// cost reads and supervisor ticks remain resilient.
    pub(crate) async fn sync_coordinator_usage_best_effort(&self, min_interval: Option<Duration>) {
        let working_directory = self.resolved_coordinator_session_directory().ok();
        let bg_paths = self.bg_coordinator_paths();
        let bg_working_directory = bg_paths.as_ref().map(|paths| paths.directory.clone());
        let bg_generations_dir = bg_paths.as_ref().map(|paths| paths.generations.clone());
        if working_directory.is_none() && bg_working_directory.is_none() {
            return;
        }
        let db = self.work_db.clone();
        let codex_usage = self
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_CODEX_USAGE_FLAG);
        let records = boss_work_db::db_diagnostics::spawn_blocking(move || {
            let interactive = db.coordinator_tmux_record().ok().flatten();
            let (bg_live, bg_retired) = bg_coordinator_usage_records(db.bg_coordinator_record().ok().flatten());
            (interactive, bg_live, bg_retired)
        })
        .await
        .ok();
        let (live_record, bg_live_record, bg_retired_record) = records.unwrap_or((None, None, None));
        if !should_sync_coordinator_usage(
            working_directory.as_deref(),
            live_record.is_some(),
            bg_working_directory.as_deref(),
            bg_live_record.is_some() || bg_retired_record.is_some(),
        ) {
            return;
        }
        // Arms come from the live tmux record written at spawn. A transcript
        // with no matching launch stays unrecorded; live flags are not sampled.
        let context = boss_engine_runtime::coordinator_usage::CoordinatorUsageContext::builder()
            .maybe_chat_store_root(self.coordinator_chat_store_root())
            .codex_capture_enabled(codex_usage)
            .maybe_working_directory(working_directory)
            .maybe_live_record(live_record)
            .maybe_bg_working_directory(bg_working_directory)
            .maybe_bg_generations_dir(bg_generations_dir)
            .maybe_bg_live_record(bg_live_record)
            .maybe_bg_retired_record(bg_retired_record)
            .now_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs())
            .build();
        let outcome = match min_interval {
            Some(interval) => {
                self.coordinator
                    .usage_recorder
                    .sync_if_stale(self.work_db.as_ref(), &context, interval)
                    .await
            }
            None => {
                self.coordinator
                    .usage_recorder
                    .sync(self.work_db.as_ref(), &context)
                    .await
            }
        };
        if let Err(error) = outcome {
            tracing::warn!(
                error = %format!("{error:#}"),
                "coordinator usage capture failed (best-effort)"
            );
        }
    }

    fn bg_coordinator_paths(&self) -> Option<boss_engine_runtime::bg_coordinator::environment::Paths> {
        if let Some(paths) = self
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned")
            .paths
            .as_ref()
        {
            return Some(paths.clone());
        }
        let socket = self
            .coordinator
            .fixture
            .as_ref()
            .map(|fixture| fixture.socket_path.as_path());
        self.resolve_bg_coordinator_paths(socket)
    }

    #[cfg(test)]
    fn bg_coordinator_working_directory(&self) -> Option<std::path::PathBuf> {
        self.bg_coordinator_paths().map(|paths| paths.directory)
    }
}

fn lane_has_sync_work(directory: Option<&Path>, has_live_record: bool) -> bool {
    directory.is_some_and(|path| has_live_record || path.is_dir())
}

fn should_sync_coordinator_usage(
    working_directory: Option<&Path>,
    has_live_record: bool,
    bg_working_directory: Option<&Path>,
    has_bg_live_record: bool,
) -> bool {
    lane_has_sync_work(working_directory, has_live_record)
        || lane_has_sync_work(bg_working_directory, has_bg_live_record)
}

fn bg_coordinator_usage_records(
    record: Option<boss_work_db::bg_coordinator::BgCoordinatorRecord>,
) -> (
    Option<boss_work_db::CoordinatorTmuxRecord>,
    Option<boss_work_db::CoordinatorTmuxRecord>,
) {
    match record {
        Some(record) if record.is_active() => (Some(bg_coordinator_live_record(record)), None),
        Some(record) => (None, Some(bg_coordinator_live_record(record))),
        None => (None, None),
    }
}

fn bg_coordinator_live_record(
    record: boss_work_db::bg_coordinator::BgCoordinatorRecord,
) -> boss_work_db::CoordinatorTmuxRecord {
    boss_work_db::CoordinatorTmuxRecord::builder()
        .session_name(boss_engine_runtime::bg_coordinator::lifecycle::SESSION)
        .spawn_token(record.spawn_token)
        .spawn_state("created")
        .model(record.model)
        .maybe_effort(record.effort)
        .maybe_effort_source(record.effort_source)
        .spawned_at(record.started_at)
        .maybe_pane_id(record.pane_id)
        .chat_generation_id(record.generation_id)
        .build()
}

pub(super) async fn handle_stuck_report(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::GetStuckReport {
        minimum_age_secs,
        entered_since_epoch_s,
    } = req
    else {
        unreachable!()
    };
    match ctx.work_db.stuck_report_filtered(
        minimum_age_secs,
        entered_since_epoch_s,
        boss_engine_utils::epoch_time::now_epoch_secs(),
        &|pid| boss_engine_runtime::durable_liveness::probe_recorded_pid(pid).is_alive(),
    ) {
        Ok(report) => send_response(&ctx.sink, &ctx.request_id, FrontendEvent::StuckReport { report }),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, error),
    }
}

pub(super) async fn handle_finding_disposition_report(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::GetFindingDispositionReport { filter } = req else {
        unreachable!()
    };
    let result = if filter.rows_only {
        ctx.work_db.finding_disposition_rows(&filter)
    } else {
        ctx.work_db.finding_disposition_report(&filter)
    };
    match result {
        Ok(report) => send_response(
            &ctx.sink,
            &ctx.request_id,
            FrontendEvent::FindingDispositionReport { report },
        ),
        Err(error) => send_work_error(&ctx.sink, &ctx.request_id, error),
    }
}

pub(super) async fn handle_get_work_item_cost_report(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetWorkItemCostReport {
        work_item_id,
        estimate_usd,
        include_revisions,
    } = req
    else {
        unreachable!()
    };
    let work_item_id = match server_state.resolve_work_item_id(&work_item_id).await {
        Ok(id) => id,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    {
        let task = match work_db.get_work_item(&work_item_id) {
            Ok(WorkItem::Task(task) | WorkItem::Chore(task)) => task,
            Ok(WorkItem::Product(_) | WorkItem::Project(_)) => {
                return send_work_error(
                    &sink,
                    &request_id,
                    format!(
                        "{work_item_id} is a product/project, not a task — cost reports run/execution rows, which only tasks have"
                    ),
                );
            }
            Err(err) => return send_work_error(&sink, &request_id, &err),
        };
        let (records, revisions_included) = if include_revisions {
            match work_db.cost_records_for_work_item_with_revisions(&task.id) {
                Ok(found) => found,
                Err(err) => return send_work_error(&sink, &request_id, &err),
            }
        } else {
            match work_db.cost_records_for_work_item(&task.id) {
                Ok(records) => (records, 0),
                Err(err) => return send_work_error(&sink, &request_id, &err),
            }
        };
        let generated_at_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
        let mut report = boss_engine_runtime::cost_report::build_task_cost_report(
            &task.id,
            task.short_id,
            &task.name,
            &records,
            estimate_usd,
            generated_at_epoch_s,
        );
        report.revisions_included = revisions_included;
        send_response(&sink, &request_id, FrontendEvent::WorkItemCostReport { report });
    }
}

pub(super) async fn handle_get_cost_window_report(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetCostWindowReport {
        since_epoch_s,
        until_epoch_s,
        estimate_usd,
    } = req
    else {
        unreachable!()
    };
    server_state.spawn_coordinator_usage_refresh();
    {
        let mut records = match work_db.cost_records_for_window(since_epoch_s, until_epoch_s) {
            Ok(records) => records,
            Err(err) => return send_work_error(&sink, &request_id, &err),
        };
        work_db.resolve_cost_record_drivers(&mut records);
        let generated_at_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
        let report = boss_engine_runtime::cost_report::build_window_cost_report(
            since_epoch_s,
            until_epoch_s,
            &records,
            estimate_usd,
            generated_at_epoch_s,
        );
        send_response(&sink, &request_id, FrontendEvent::CostWindowReport { report });
    }
}

pub(super) async fn handle_get_top_cost_consumers(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetTopCostConsumers {
        since_epoch_s,
        until_epoch_s,
        limit,
        estimate_usd,
    } = req
    else {
        unreachable!()
    };
    server_state.spawn_coordinator_usage_refresh();
    {
        let mut records = match work_db.cost_records_for_window(since_epoch_s, until_epoch_s) {
            Ok(records) => records,
            Err(err) => return send_work_error(&sink, &request_id, &err),
        };
        work_db.resolve_cost_record_drivers(&mut records);
        let generated_at_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
        let report = boss_engine_runtime::cost_report::build_top_cost_report(
            since_epoch_s,
            until_epoch_s,
            limit,
            &records,
            estimate_usd,
            generated_at_epoch_s,
        );
        send_response(&sink, &request_id, FrontendEvent::TopCostConsumers { report });
    }
}

pub(super) async fn handle_get_run_history(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetRunHistory(boss_protocol::GetRunHistoryRequest {
        since_epoch_s,
        until_epoch_s,
        driver,
        kind,
        status,
        work_item_id,
        limit,
    }) = req
    else {
        unreachable!()
    };

    let resolved_work_item_id = match work_item_id {
        Some(raw) => match server_state.resolve_work_item_id(&raw).await {
            Ok(id) => Some(id),
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
                return;
            }
        },
        None => None,
    };

    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let (since_epoch_s, until_epoch_s) =
        resolve_run_history_bounds(since_epoch_s, until_epoch_s, resolved_work_item_id.is_some(), now);

    let mut records = match work_db.run_records(
        &boss_work_db::RunQueryFilter::builder()
            .maybe_since_epoch_s(since_epoch_s)
            .maybe_until_epoch_s(until_epoch_s)
            .maybe_driver(driver.as_deref())
            .maybe_kind(kind.as_deref())
            .maybe_status(status.as_deref())
            .maybe_work_item_id(resolved_work_item_id.as_deref())
            .maybe_limit(run_history_fetch_limit(limit))
            .newest_first(true)
            .build(),
    ) {
        Ok(records) => records,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };

    let truncated = truncate_run_history_rows(&mut records, limit);

    let report = boss_engine_runtime::cost_report::build_runs_list_report(
        &records,
        &boss_engine_runtime::cost_report::RunsListQuery::builder()
            .maybe_since_epoch_s(since_epoch_s)
            .maybe_until_epoch_s(until_epoch_s)
            .maybe_driver_filter(driver)
            .maybe_kind_filter(kind)
            .maybe_status_filter(status)
            .maybe_work_item_filter(resolved_work_item_id)
            .maybe_limit(limit)
            .build(),
        truncated,
        now,
    );
    send_response(&sink, &request_id, FrontendEvent::RunHistory { report });
}

/// PR-family outcomes per arm of one experiment (or for every family), plus the
/// registered experiments and where each stands. The flag store is read only for
/// the listing: which arm a family is in comes from what its executions recorded
/// at launch, never from the flags as they are now.
pub(super) async fn handle_get_experiment_outcomes(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetExperimentOutcomes {
        experiment,
        since_epoch_s,
        until_epoch_s,
        reached_stage,
    } = req
    else {
        unreachable!()
    };
    if let Some(key) = experiment.as_deref()
        && !boss_feature_flags::is_valid_key(key)
    {
        return send_work_error(
            &sink,
            &request_id,
            format!("{key:?} is not an experiment key: keys are lowercase snake case, like `batched_search`"),
        );
    }
    if let (Some(since), Some(until)) = (since_epoch_s, until_epoch_s)
        && until <= since
    {
        return send_work_error(
            &sink,
            &request_id,
            format!("until_epoch_s ({until}) must be greater than since_epoch_s ({since})"),
        );
    }
    let focus = experiment.as_deref().and_then(|key| {
        server_state
            .feature_flags
            .experiment_specs()
            .iter()
            .find(|spec| spec.key == key)
            .map(|spec| spec.focus)
            .or_else(|| boss_feature_flags::experiment_reporting_focus(key))
    });
    if reached_stage {
        match (experiment.as_deref(), focus) {
            (None, _) => {
                return send_work_error(&sink, &request_id, "--reached-stage requires an experiment key");
            }
            (Some(key), None) => {
                return send_work_error(
                    &sink,
                    &request_id,
                    format!("`{key}` has no registered primary stage, so --reached-stage cannot restrict it"),
                );
            }
            (Some(_), Some(_)) => {}
        }
    }
    let (records, event_records) = match experiment.as_deref() {
        Some(key) => match work_db.experiment_comparison_records(key, since_epoch_s, until_epoch_s) {
            Ok(pair) => pair,
            Err(err) => return send_work_error(&sink, &request_id, &err),
        },
        None => match work_db.family_outcome_records(None, since_epoch_s, until_epoch_s) {
            Ok(records) => (records, Vec::new()),
            Err(err) => return send_work_error(&sink, &request_id, &err),
        },
    };
    let applicable_drivers = focus.and_then(|s| s.applicable_drivers.drivers());
    let run_predicate = focus.and_then(|s| s.run_predicate);
    let listing = server_state.feature_flags.list_experiments();
    let expected_treatment_share = listing
        .iter()
        .find(|entry| Some(entry.spec.key) == experiment.as_deref())
        .map(|entry| {
            if matches!(entry.state, boss_feature_flags::ExperimentListState::All) {
                1.0
            } else {
                f64::from(boss_feature_flags::TREATMENT_BUCKET_LIMIT) / 100.0
            }
        });
    let observed_at = boss_engine_utils::epoch_time::now_epoch_secs();
    let quota_calibration = super::quota_calibration::load_stored(&work_db);
    let kiro = super::quota_calibration::kiro_allowance(&server_state, &work_db);
    let options = boss_engine_runtime::cost_report::outcomes::ExperimentOutcomesOptions {
        legacy_live_verdict: !server_state
            .feature_flags
            .is_enabled("experiment_completed_run_verdict"),
        event_records: Some(&event_records),
        guardrail: focus.and_then(|s| s.guardrail),
        qualification_source: focus.map(|s| s.qualification_source),
        expected_treatment_share,
        observed_at_epoch_s: Some(observed_at),
        experiment: experiment.as_deref(),
        primary_stage: focus.map(|s| s.primary_stage),
        run_predicate_label: run_predicate.map(|p| p.label()),
        has_run_predicate: run_predicate.is_some(),
        reached_stage,
        applicable_drivers,
        since_epoch_s,
        until_epoch_s,
        quota_calibration: quota_calibration.as_ref(),
        kiro: Some(&kiro),
    };
    let mut outcomes =
        boss_engine_runtime::cost_report::outcomes::build_experiment_outcomes_with_options(&records, &options);
    if let Some(key) = experiment.as_deref() {
        let flags = &server_state.feature_flags;
        outcomes.experiment_description = listing
            .iter()
            .find(|entry| entry.spec.key == key)
            .map(|entry| entry.spec.description.to_owned());
        if flags.is_enabled("experiment_readout_intervals") {
            boss_engine_runtime::cost_report::outcomes::attach_readout(&mut outcomes, &records, &options);
            let first_launch = match work_db.experiment_first_launch_epoch_s(key) {
                Ok(first_launch) => first_launch,
                Err(err) => return send_work_error(&sink, &request_id, &err),
            };
            outcomes.timing = Some(boss_engine_runtime::cost_report::outcomes::experiment_timing(
                first_launch,
                flags.experiment_switch_time(key),
                since_epoch_s,
                until_epoch_s,
            ));
        }
    }
    if let Some(key) = experiment.as_deref() {
        let duration_query = boss_usage_report::UsageRowsQuery::builder()
            .experiment(key)
            .since_epoch_s(since_epoch_s.unwrap_or(0))
            .until_epoch_s(until_epoch_s.unwrap_or(i64::MAX))
            .generated_at_epoch_s(observed_at)
            .capture_start_epoch_s(boss_engine_runtime::cost_report::TOKEN_CAPTURE_START_EPOCH_S)
            .retention_max_age_secs(boss_work_db::DEFAULT_RETENTION_MAX_AGE_SECS)
            .build();
        let (duration_records, off_stage_executions) = match work_db.usage_duration_records_for_window(
            duration_query.since_epoch_s,
            duration_query.until_epoch_s,
            run_predicate.is_some(),
            Some(key),
            focus.map(|s| s.primary_stage),
        ) {
            Ok(pair) => pair,
            Err(err) => return send_work_error(&sink, &request_id, &err),
        };
        // The family report above already read every launch of the families it
        // covers; only families outside its window need a separate read.
        let execution_roots: std::collections::BTreeSet<&str> = duration_records
            .duration_executions
            .iter()
            .filter_map(|execution| execution.experiment_family_root.as_deref())
            .collect();
        let mut family_enrolments: Vec<boss_engine_storage_values::FamilyEnrolmentRecord> = records
            .iter()
            .map(|family| boss_engine_storage_values::FamilyEnrolmentRecord {
                family_root: family.family_root.clone(),
                first_driver: family.first_driver.clone(),
                launch_arms: family.launch_arms.clone(),
            })
            .collect();
        let covered: std::collections::HashSet<&str> = family_enrolments
            .iter()
            .map(|family| family.family_root.as_str())
            .collect();
        // An unbounded family window already read every ledger family's
        // launches. Only a bounded window can leave enrolled families out of
        // `records` (opened before `since`) while still having executions in
        // the duration window.
        if since_epoch_s.is_some() {
            let uncovered: Vec<&str> = execution_roots
                .iter()
                .copied()
                .filter(|root| !covered.contains(root))
                .collect();
            match work_db.experiment_family_enrolment_records(key, &uncovered) {
                Ok(extra) => family_enrolments.extend(extra),
                Err(err) => return send_work_error(&sink, &request_id, &err),
            }
        }
        let execution_ids: Vec<_> = duration_records
            .duration_executions
            .iter()
            .map(|e| e.execution_id.clone())
            .collect();
        let guardrail_events = match work_db.execution_guardrail_counts(&execution_ids, observed_at) {
            Ok(events) => events,
            Err(err) => return send_work_error(&sink, &request_id, &err),
        };
        let guardrails_since = match work_db.execution_guardrails_since() {
            Ok(since) => since,
            Err(err) => return send_work_error(&sink, &request_id, &err),
        };
        outcomes.execution_durations = Some(
            boss_engine_runtime::cost_report::duration_outcomes::build_experiment_execution_outcomes(
                &duration_query,
                &duration_records,
                guardrails_since,
                &guardrail_events,
                boss_engine_runtime::cost_report::duration_outcomes::ExperimentExecutionCohort {
                    experiment: key,
                    focus,
                    family_enrolments: &family_enrolments,
                    off_stage_executions,
                },
            ),
        );
    }
    if expected_treatment_share.is_some_and(|p| p == 0.0 || p == 1.0) {
        outcomes
            .notes
            .push("Sample-ratio test is unavailable: the experiment is not split.".into());
    }
    if let Some(key) = experiment.as_deref()
        && !listing.iter().any(|entry| entry.spec.key == key)
    {
        // An experiment that was adopted or dropped leaves its recorded arms
        // behind, so the key still reads; a typo reads as an empty experiment.
        let note = if let Some(retired) = boss_feature_flags::retired_experiment(key) {
            let mut note = match retired.outcome {
                boss_feature_flags::RetiredExperimentOutcome::Adopted => format!(
                    "`{key}` was adopted on {} and is now permanent. The figures are what executions recorded under that key while the experiment ran.",
                    retired.on
                ),
                boss_feature_flags::RetiredExperimentOutcome::Restarted => format!(
                    "`{key}` was closed on {} and restarted under a new key, without an outcome decision. These figures include only launches recorded under the old key.",
                    retired.on
                ),
                boss_feature_flags::RetiredExperimentOutcome::Dropped => format!(
                    "`{key}` was dropped on {}. The figures are what executions recorded under that key while the experiment ran.",
                    retired.on
                ),
            };
            if let Some(successor) = retired.successor {
                note.push_str(&format!(
                    " It was replaced by a new version, so runs under the replacement are reported separately, under `{successor}`."
                ));
            }
            if key == boss_feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT {
                note.push_str(" Retired: failure, called 2026-12-05. Recorded outcome: treatment 39 / control 56 families (binomial p=0.10); tokens per merged family 10.96M / 9.59M; mean tokens per run 17.1M / 10.5M; median tokens per run 10.5M / 8.3M; output tokens per merged family 110,458 / 103,569; cache-read tokens per merged family 19.48M / 18.27M; merge rate 74.1% / 73.2%; first CI pass 88.0% / 84.2%; median time to merge 20h 57m / 23h 50m. Narration was only 3-5% of output, with a cost-saving ceiling around 1%; per-driver groups were below the 15-family comparison gate.");
            }
            note
        } else {
            format!(
                "`{key}` is not a registered experiment. The figures are what executions recorded under that key, which is nothing if it is misspelled."
            )
        };
        outcomes.notes.insert(0, note);
    }
    let report = boss_protocol::ExperimentOutcomesReport {
        master_switch_on: server_state
            .feature_flags
            .is_enabled(boss_feature_flags::TOKEN_EXPERIMENTS_FLAG),
        experiments: listing
            .into_iter()
            .map(boss_engine_runtime::cost_report::outcomes::experiment_list_entry)
            .collect(),
        outcomes,
    };
    send_response(&sink, &request_id, FrontendEvent::ExperimentOutcomesReport { report });
}

/// Run-grain usage rows for the window. The engine constants the report
/// depends on (capture start, retention bound, rate table) are handed to the
/// pure builder as data, so the builder crate owns none of them.
pub(super) async fn handle_get_token_usage_rows(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetTokenUsageRows(boss_protocol::TokenUsageRowsRequest {
        time_zone,
        since_epoch_s,
        until_epoch_s,
        filters,
        group_by,
        experiment,
        roll_up_revisions,
        estimate_usd,
        page,
    }) = req
    else {
        unreachable!()
    };
    let query = UsageRowsQuery::builder()
        .maybe_time_zone(time_zone)
        .since_epoch_s(since_epoch_s)
        .until_epoch_s(until_epoch_s)
        .generated_at_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs())
        .capture_start_epoch_s(boss_engine_runtime::cost_report::TOKEN_CAPTURE_START_EPOCH_S)
        .retention_max_age_secs(boss_work_db::DEFAULT_RETENTION_MAX_AGE_SECS)
        .filters(filters)
        .maybe_experiment(experiment)
        .group_by(group_by)
        .roll_up_revisions(roll_up_revisions)
        .build();
    if let Err(message) = query.validate() {
        return send_work_error(&sink, &request_id, message);
    }
    server_state.spawn_coordinator_usage_refresh();
    let build = || {
        work_db
            .usage_records_for_window(since_epoch_s, until_epoch_s)
            .map(|records| build_usage_rows_report(&query, &records, estimate_usd.then_some(&RateTableUsdEstimator)))
    };
    // With the flag off a page request is answered with every row, which the
    // app recognises by the missing aggregates.
    let paging = page.filter(|_| {
        server_state
            .feature_flags
            .is_enabled(boss_feature_flags::TOKEN_USAGE_PAGING_FLAG)
    });
    let report = match paging {
        Some(page) => server_state.usage_page_cache.reply(
            &query,
            estimate_usd,
            &page,
            work_db.usage_generation(),
            std::time::Instant::now(),
            build,
        ),
        None => build(),
    };
    match report {
        Ok(report) => send_response(&sink, &request_id, FrontendEvent::TokenUsageRows { report }),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

/// Spend by pipeline stage and driver for the window. Folds the same facts as
/// the rows handler but through the stage-breakdown builder, which applies no
/// run cap, so a long window is aggregated in full.
pub(super) async fn handle_get_token_usage_stage_breakdown(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetTokenUsageStageBreakdown(boss_protocol::TokenUsageStageBreakdownRequest {
        since_epoch_s,
        until_epoch_s,
        estimate_usd,
    }) = req
    else {
        unreachable!()
    };
    let query = UsageRowsQuery::builder()
        .since_epoch_s(since_epoch_s)
        .until_epoch_s(until_epoch_s)
        .generated_at_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs())
        .capture_start_epoch_s(boss_engine_runtime::cost_report::TOKEN_CAPTURE_START_EPOCH_S)
        .retention_max_age_secs(boss_work_db::DEFAULT_RETENTION_MAX_AGE_SECS)
        .build();
    server_state.spawn_coordinator_usage_refresh();
    let mut records = match work_db.usage_records_for_window(since_epoch_s, until_epoch_s) {
        Ok(records) => records,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };
    // The waste breakdown needs each PR's revision history from before the window.
    if let Err(err) = work_db.fill_usage_chain_executions(&mut records) {
        return send_work_error(&sink, &request_id, &err);
    }
    let report = boss_usage_report::build_usage_stage_breakdown_report(
        &query,
        &records,
        estimate_usd.then_some(&RateTableUsdEstimator),
    );
    send_response(&sink, &request_id, FrontendEvent::TokenUsageStageBreakdown { report });
}

/// Bucketed token usage series over time with engine-computed normalizers and
/// range coverage notes.
pub(super) async fn handle_get_token_usage_series(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetTokenUsageSeries(boss_protocol::TokenUsageSeriesRequest {
        time_zone,
        since_epoch_s,
        until_epoch_s,
        bucket,
        group_by,
        experiment,
        filters,
        estimate_usd,
    }) = req
    else {
        unreachable!()
    };
    let query = UsageSeriesQuery::builder()
        .maybe_time_zone(time_zone)
        .since_epoch_s(since_epoch_s)
        .until_epoch_s(until_epoch_s)
        .generated_at_epoch_s(boss_engine_utils::epoch_time::now_epoch_secs())
        .capture_start_epoch_s(boss_engine_runtime::cost_report::TOKEN_CAPTURE_START_EPOCH_S)
        .completed_at_start_epoch_s(boss_engine_runtime::cost_report::COMPLETED_AT_MIGRATION_EPOCH_S)
        .retention_max_age_secs(boss_work_db::DEFAULT_RETENTION_MAX_AGE_SECS)
        .maybe_bucket(bucket)
        .maybe_group_by(group_by)
        .filters(filters)
        .maybe_experiment(experiment)
        .build();
    if let Err(message) = query.validate() {
        return send_work_error(&sink, &request_id, message);
    }
    server_state.spawn_coordinator_usage_refresh();
    let records = match work_db.usage_series_records_for_window(since_epoch_s, until_epoch_s) {
        Ok(records) => records,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };
    let mut report = build_usage_series_report(&query, &records, estimate_usd.then_some(&RateTableUsdEstimator));
    attach_quota_history(
        &mut report,
        super::engine_meta::load_quota_history(&work_db, Some(since_epoch_s), Some(until_epoch_s)).await,
    );
    send_response(&sink, &request_id, FrontendEvent::TokenUsageSeries { report });
}

fn quota_series_max_gap_seconds() -> i64 {
    (boss_work_db::DRIVER_QUOTA_SAMPLE_INTERVAL.as_secs() * 2) as i64
}

/// Attach quota snapshot buckets to an already-built usage series. A load
/// failure leaves the token / USD / ratio cards intact and records why
/// quota history is missing instead of failing the whole reply.
fn attach_quota_history(
    report: &mut boss_protocol::TokenUsageSeriesReport,
    history: anyhow::Result<Option<boss_protocol::DriverQuotaHistory>>,
) {
    report.max_gap_seconds = Some(quota_series_max_gap_seconds());
    report.retention_days = Some(boss_work_db::DRIVER_QUOTA_RETENTION_DAYS);
    match history {
        Ok(Some(history)) => {
            report.quota_buckets = boss_engine_runtime::cost_report::build_quota_usage_buckets(
                &history,
                report.bucket_width,
                report.time_zone.as_deref(),
                quota_series_max_gap_seconds(),
            );
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), "quota history unavailable for usage series");
            report.quota_history_error = Some(err.to_string());
        }
    }
}

/// Default window when `GetRunHistory` is called with neither `since` nor a
/// work-item owner, so a windowless listing cannot walk the whole table.
pub(crate) const DEFAULT_RUN_HISTORY_WINDOW_SECS: i64 = 86_400;

pub(crate) fn resolve_run_history_bounds(
    since_epoch_s: Option<i64>,
    until_epoch_s: Option<i64>,
    has_work_item: bool,
    now_epoch_s: i64,
) -> (Option<i64>, Option<i64>) {
    if since_epoch_s.is_none() && !has_work_item {
        let until = until_epoch_s.unwrap_or(now_epoch_s);
        (Some(until.saturating_sub(DEFAULT_RUN_HISTORY_WINDOW_SECS)), Some(until))
    } else {
        (since_epoch_s, until_epoch_s)
    }
}

/// Fetch one extra row so the handler can set `truncated` without a second query.
pub(crate) fn run_history_fetch_limit(limit: Option<u32>) -> Option<u32> {
    limit.map(|n| n.saturating_add(1))
}

pub(crate) fn truncate_run_history_rows<T>(rows: &mut Vec<T>, limit: Option<u32>) -> bool {
    let truncated = limit.is_some_and(|n| rows.len() > n as usize);
    if let Some(n) = limit {
        rows.truncate(n as usize);
    }
    truncated
}

/// What automated reviews in the window found and what became of it. A
/// fetch-then-build shim over one `WorkDb` read; the builder is pure and lives
/// with the classifier it shares its definitions with.
pub(super) async fn handle_get_review_yield_report(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetReviewYieldReport(request) = req else {
        unreachable!()
    };
    if request.until_epoch_s <= request.since_epoch_s {
        return send_work_error(&sink, &request_id, "the window is empty: `until` must be after `since`");
    }
    if let Some(key) = &request.experiment
        && !boss_feature_flags::is_valid_key(key)
    {
        return send_work_error(
            &sink,
            &request_id,
            format!("`{key}` is not an experiment key: use lowercase letters, digits and underscores"),
        );
    }
    let generated_at_epoch_s = boss_engine_utils::epoch_time::now_epoch_secs();
    match work_db.review_yield_report_with_pricing(&request, generated_at_epoch_s, Some(&RateTableUsdEstimator)) {
        Ok(report) => send_response(&sink, &request_id, FrontendEvent::ReviewYieldReport { report }),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

#[cfg(test)]
#[path = "cost_guide_tests.rs"]
mod guide_tests;

#[cfg(test)]
#[path = "cost_scale_tests.rs"]
mod scale_tests;

#[cfg(test)]
mod tests {
    use super::super::tests::{make_session_sink, test_server_state, test_server_state_with_flag_registries};
    use super::*;
    use boss_protocol::{UsageDimension, UsageFilter};

    async fn ask(
        state: &Arc<ServerState>,
        request: FrontendRequest,
        request_id: &str,
    ) -> (Option<String>, FrontendEvent) {
        ask_handler(state, request, request_id, handle_get_token_usage_rows).await
    }

    async fn ask_handler<Handler, Done>(
        state: &Arc<ServerState>,
        request: FrontendRequest,
        request_id: &str,
        handler: Handler,
    ) -> (Option<String>, FrontendEvent)
    where
        Handler: FnOnce(Dispatch, FrontendRequest) -> Done,
        Done: std::future::Future<Output = ()>,
    {
        let sink = make_session_sink();
        let dispatch = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-usage")
            .request_id(request_id)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handler(dispatch, request).await;
        sink.close();
        let envelope = sink.next().await.expect("the handler sends a reply");
        assert!(sink.next().await.is_none(), "the handler sends exactly one reply");
        (envelope.request_id, envelope.payload)
    }

    fn request(group_by: Vec<UsageDimension>, filters: Vec<UsageFilter>) -> FrontendRequest {
        FrontendRequest::GetTokenUsageRows(boss_protocol::TokenUsageRowsRequest {
            time_zone: None,
            since_epoch_s: 1_000,
            until_epoch_s: 9_000,
            filters,
            group_by,
            experiment: None,
            roll_up_revisions: true,
            estimate_usd: false,
            page: None,
        })
    }

    #[tokio::test]
    async fn token_usage_rows_replies_correlated_with_the_windows_runs() {
        let (state, _dir) = test_server_state();
        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at) VALUES ('p', 'P', 'p', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at) VALUES ('t', 'p', 'chore', 'T', 'done', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver)
               VALUES ('e1', 't', 'chore_implementation', 'completed', 'u', '2000', 'claude'),
                      ('e2', 't', 'chore_implementation', 'completed', 'u', '3000', 'grok');
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens)
               VALUES ('r1', 'e1', 'w', 'completed', '2000', 10, 5, 1, 2);
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens, cache_read_tokens)
               VALUES ('r2', 'e2', 'w', 'completed', '3000', 7, 3, 4);",
        )
        .unwrap();
        drop(conn);

        let (request_id, payload) = ask(&state, request(Vec::new(), Vec::new()), "req-usage-1").await;
        assert_eq!(request_id.as_deref(), Some("req-usage-1"));
        let FrontendEvent::TokenUsageRows { report } = payload else {
            panic!("expected TokenUsageRows, got {payload:?}");
        };
        assert_eq!(report.overall.runs_total, 2);
        assert_eq!(
            report.coverage.runs_partial, 1,
            "the Grok-shaped run lacks cache creation"
        );
        assert_eq!(report.tasks.len(), 1);
        assert_eq!(report.tasks[0].executions.len(), 2);

        // Grouping and filtering reach the builder.
        let (_, payload) = ask(
            &state,
            request(
                vec![UsageDimension::Driver],
                vec![UsageFilter {
                    dimension: UsageDimension::Driver,
                    values: vec!["grok".into()],
                }],
            ),
            "req-usage-2",
        )
        .await;
        let FrontendEvent::TokenUsageRows { report } = payload else {
            panic!("expected TokenUsageRows, got {payload:?}");
        };
        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].key[0].value, "grok");
        assert_eq!(report.overall.runs_total, 1);
    }

    #[tokio::test]
    async fn token_usage_pages_and_pushes_only_while_the_flag_is_on() {
        let (state, _dir) = test_server_state();
        state
            .work_db
            .connect()
            .unwrap()
            .execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at) VALUES ('p', 'P', 'p', 'active', '1', '1');
                 INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at) VALUES ('t', 'p', 'chore', 'T', 'done', '1', '1');
                 INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver)
                   VALUES ('e1', 't', 'chore_implementation', 'running', 'u', '2000', 'claude');
                 INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens)
                   VALUES ('r1', 'e1', 'w', 'active', '2000', 10);",
            )
            .unwrap();
        let paged = || {
            let FrontendRequest::GetTokenUsageRows(mut rows) = request(Vec::new(), Vec::new()) else {
                unreachable!()
            };
            rows.page = Some(boss_protocol::UsagePageRequest::builder().limit(50).build());
            FrontendRequest::GetTokenUsageRows(rows)
        };
        let watcher = make_session_sink();
        state.topic_broker.register_session("watcher", watcher.clone()).await;
        let topics = [boss_protocol::TOPIC_TOKEN_USAGE.to_owned()];
        state.topic_broker.subscribe("watcher", &topics).await;

        let mut seen = Default::default();
        // The last step pushes nothing; turning the flag off pushes once.
        for (enabled, input, pushed) in [(true, 20, 1), (false, 30, 1), (false, 40, 0)] {
            state
                .feature_flags
                .set(boss_feature_flags::TOKEN_USAGE_PAGING_FLAG, enabled)
                .unwrap();
            let (_, payload) = ask(&state, paged(), "req-paged").await;
            let FrontendEvent::TokenUsageRows { report } = payload else {
                panic!("expected TokenUsageRows, got {payload:?}");
            };
            assert_eq!(report.listing.is_some(), enabled);
            assert_eq!(report.tasks[0].executions.is_empty(), enabled);

            let snapshot = boss_engine_storage_values::RunCostSnapshot {
                input_tokens: Some(input),
                ..Default::default()
            };
            state.work_db.set_run_cost_snapshot("e1", snapshot).unwrap();
            state.publish_token_usage_change(&mut seen).await;
            // Drained per step: pending invalidations of one topic coalesce.
            let pushes = std::iter::from_fn(|| watcher.try_next()).count();
            assert_eq!(pushes, pushed, "enabled={enabled} input={input}");
        }
    }

    #[tokio::test]
    async fn token_usage_rows_rejects_a_grouping_the_reply_cannot_express() {
        let (state, _dir) = test_server_state();
        let (_, payload) = ask(
            &state,
            request(
                vec![UsageDimension::Driver, UsageDimension::Model, UsageDimension::Host],
                Vec::new(),
            ),
            "req-usage-3",
        )
        .await;
        let FrontendEvent::WorkError { message } = payload else {
            panic!("expected WorkError, got {payload:?}");
        };
        assert!(message.contains("at most 2"), "{message}");
    }

    #[tokio::test]
    async fn token_usage_rows_usd_prices_cache_write_split_and_labels_unsplit() {
        let (state, _dir) = test_server_state();
        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at) VALUES ('p', 'P', 'p', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at) VALUES ('t', 'p', 'chore', 'T', 'done', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver)
               VALUES ('e1', 't', 'chore_implementation', 'completed', 'u', '2000', 'claude'),
                      ('e2', 't', 'chore_implementation', 'completed', 'u', '3000', 'claude'),
                      ('e3', 't', 'chore_implementation', 'completed', 'u', '4000', 'claude');
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, model, input_tokens, output_tokens, cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens, cache_read_tokens)
               VALUES ('r1', 'e1', 'w', 'completed', '2000', 'claude-fable-5-2', 0, 0, 1000000, 400000, 600000, 0);
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens)
               VALUES ('r2', 'e2', 'w', 'completed', '3000', 'claude-fable-5-2', 0, 0, 1000000, 0);
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, model, input_tokens, output_tokens, cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens, cache_read_tokens)
               VALUES ('r3', 'e3', 'w', 'completed', '4000', 'claude-haiku-5-5', 0, 0, 1000000, 400000, 600000, 0);",
        )
        .unwrap();
        drop(conn);

        let req = FrontendRequest::GetTokenUsageRows(boss_protocol::TokenUsageRowsRequest {
            time_zone: None,
            since_epoch_s: 1_000,
            until_epoch_s: 9_000,
            filters: Vec::new(),
            group_by: Vec::new(),
            experiment: None,
            roll_up_revisions: true,
            estimate_usd: true,
            page: None,
        });
        let (_, payload) = ask(&state, req, "req-usage-usd").await;
        let FrontendEvent::TokenUsageRows { report } = payload else {
            panic!("expected TokenUsageRows, got {payload:?}");
        };
        let r1 = &report.tasks[0].executions[0].runs[0];
        let r2 = &report.tasks[0].executions[1].runs[0];
        let r3 = &report.tasks[0].executions[2].runs[0];
        // r1: 0.4M * $10 + 0.6M * $16 = $13.60; no unsplit_cache_write caveat.
        assert!((r1.estimated_usd.unwrap() - 13.60).abs() < 1e-9);
        assert!(
            !r1.caveats
                .iter()
                .any(|c| c.code == boss_usage_report::caveat::UNSPLIT_CACHE_WRITE)
        );
        // r2: 1M * $10 = $10.00; carries unsplit_cache_write caveat.
        assert!((r2.estimated_usd.unwrap() - 10.00).abs() < 1e-9);
        assert!(
            r2.caveats
                .iter()
                .any(|c| c.code == boss_usage_report::caveat::UNSPLIT_CACHE_WRITE)
        );
        // r3: Haiku 5.5 uses both published lifetimes: 0.4 * $0.125 + 0.6 * $0.20.
        assert!((r3.estimated_usd.unwrap() - 0.17).abs() < 1e-9);
        assert!(
            !r3.caveats
                .iter()
                .any(|c| c.code == boss_usage_report::caveat::UNSPLIT_CACHE_WRITE)
        );
        assert!(
            r3.caveats
                .iter()
                .any(|c| c.detail.as_deref() == Some("base tier assumed: per-request prompt size not recorded"))
        );
        assert_eq!(report.overall.unsplit_cache_write_runs, 1);
        assert_eq!(report.overall.unpriced_tokens, Some(0));
    }

    async fn ask_series(
        state: &Arc<ServerState>,
        request: FrontendRequest,
        request_id: &str,
    ) -> (Option<String>, FrontendEvent) {
        let sink = make_session_sink();
        let dispatch = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-usage-series")
            .request_id(request_id)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        handle_get_token_usage_series(dispatch, request).await;
        sink.close();
        let envelope = sink.next().await.expect("the handler sends a reply");
        assert!(sink.next().await.is_none(), "the handler sends exactly one reply");
        (envelope.request_id, envelope.payload)
    }

    #[tokio::test]
    async fn token_usage_series_replies_correlated_and_validates_window() {
        let (state, _dir) = test_server_state();
        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at) VALUES ('p', 'P', 'p', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at, completed_at)
               VALUES ('t', 'p', 'chore', 'T', 'done', '1', '1', '3500');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, finished_at, driver, pr_url)
               VALUES ('e1', 't', 'chore_implementation', 'completed', 'u', '2000', '2500', 'claude', 'https://github.com/org/repo/pull/1'),
                      ('e2', 't', 'chore_implementation', 'completed', 'u', '3000', '3400', 'grok', 'https://github.com/org/repo/pull/1');
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, agent_active_ms)
               VALUES ('r1', 'e1', 'w', 'completed', '2000', 1000, 500, 100, 200, 3600000);
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, input_tokens, output_tokens, cache_read_tokens)
               VALUES ('r2', 'e2', 'w', 'completed', '3000', 700, 300, 400);",
        )
        .unwrap();
        drop(conn);

        let req = FrontendRequest::GetTokenUsageSeries(
            boss_protocol::TokenUsageSeriesRequest::builder()
                .since_epoch_s(1_000)
                .until_epoch_s(9_000)
                .bucket(boss_protocol::UsageBucketWidth::Day)
                .build(),
        );
        let (request_id, payload) = ask_series(&state, req, "req-series-1").await;
        assert_eq!(request_id.as_deref(), Some("req-series-1"));
        let FrontendEvent::TokenUsageSeries { report } = payload else {
            panic!("expected TokenUsageSeries, got {payload:?}");
        };
        assert_eq!(report.buckets.len(), 1);
        let cell = &report.buckets[0].cells[0];
        assert_eq!(cell.measurement.runs_total, 2);
        assert!(cell.measurement.tokens_partial);
        assert_eq!(cell.measurement.cache_creation_tokens, None);
        assert_eq!(cell.executions_completed, 2);
        assert_eq!(cell.distinct_prs, 1);
        assert_eq!(cell.tasks_completed, 1);
        assert_eq!(report.coverage.runs_excluded_from_active_hour, 1);
        assert_eq!(report.max_gap_seconds, Some(quota_series_max_gap_seconds()));
        assert_eq!(report.retention_days, Some(boss_work_db::DRIVER_QUOTA_RETENTION_DAYS));
        assert!(report.quota_history_error.is_none());
        // Active hour restricts numerator to r1 (1800 tokens / 1h = 1800.0).
        assert!((cell.ratios.tokens_per_active_hour.unwrap() - 1800.0).abs() < 1e-6);

        // Reversed range returns WorkError.
        let bad = FrontendRequest::GetTokenUsageSeries(
            boss_protocol::TokenUsageSeriesRequest::builder()
                .since_epoch_s(9_000)
                .until_epoch_s(1_000)
                .build(),
        );
        let (_, payload) = ask_series(&state, bad, "req-series-bad").await;
        let FrontendEvent::WorkError { message } = payload else {
            panic!("expected WorkError, got {payload:?}");
        };
        assert!(message.contains("until_epoch_s"), "{message}");
    }

    #[test]
    fn a_quota_history_load_error_keeps_the_series_and_records_why() {
        let mut report = boss_protocol::TokenUsageSeriesReport::builder()
            .bucket_secs(86_400)
            .bucket_width(boss_protocol::UsageBucketWidth::Day)
            .capture_start_epoch_s(0)
            .coverage(boss_protocol::UsageSeriesCoverage::builder().build())
            .generated_at_epoch_s(1)
            .since_epoch_s(0)
            .spans_capture_boundary(false)
            .until_epoch_s(86_400)
            .build();
        attach_quota_history(&mut report, Err(anyhow::anyhow!("quota tables could not be read")));
        assert_eq!(
            report.quota_history_error.as_deref(),
            Some("quota tables could not be read")
        );
        assert!(report.quota_buckets.is_empty());
        assert_eq!(report.max_gap_seconds, Some(quota_series_max_gap_seconds()));
        assert_eq!(report.retention_days, Some(boss_work_db::DRIVER_QUOTA_RETENTION_DAYS));
    }

    #[test]
    fn quota_history_buckets_use_the_reports_local_day_zone() {
        use boss_protocol::{CostMeasurement, DriverQuotaHistory, DriverQuotaHistoryInterval, DriverQuotaWindow};
        let ts = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp();
        let end = ts("2026-03-08T12:00:00Z");
        let interval = DriverQuotaHistoryInterval::builder()
            .driver("claude")
            .start_epoch_s(end - 900)
            .end_epoch_s(end)
            .start_used_percent(10.0)
            .end_used_percent(12.0)
            .window(DriverQuotaWindow::Weekly)
            .tokens(
                CostMeasurement::builder()
                    .input_tokens(100)
                    .output_tokens(20)
                    .cache_read_tokens(300)
                    .runs_total(1)
                    .runs_measured(1)
                    .runs_unmeasured(0)
                    .runs_zero(0)
                    .total_tokens(420)
                    .estimated_usd_partial(false)
                    .build(),
            )
            .build();
        let mut report = boss_protocol::TokenUsageSeriesReport::builder()
            .time_zone("America/Los_Angeles")
            .bucket_secs(86_400)
            .bucket_width(boss_protocol::UsageBucketWidth::Day)
            .capture_start_epoch_s(0)
            .coverage(boss_protocol::UsageSeriesCoverage::builder().build())
            .generated_at_epoch_s(end)
            .since_epoch_s(end - 3_600)
            .spans_capture_boundary(false)
            .until_epoch_s(end)
            .build();
        attach_quota_history(
            &mut report,
            Ok(Some(DriverQuotaHistory {
                intervals: vec![interval],
                samples: vec![],
            })),
        );
        assert_eq!(report.quota_buckets.len(), 1);
        assert_eq!(report.quota_buckets[0].start_epoch_s, ts("2026-03-08T08:00:00Z"));
    }

    #[tokio::test]
    async fn cost_handlers_include_coordinator_usage_in_window_top_rows_and_series() {
        let (state, _dir) = test_server_state();
        state
            .work_db
            .upsert_coordinator_session_usage(
                &boss_work_db::CoordinatorSessionSnapshot::builder()
                    .session_id("sess-rpc-1")
                    .slices(vec![
                        boss_work_db::CoordinatorUsageSlice::builder()
                            .session_id("sess-rpc-1")
                            .source("claude_transcript")
                            .driver("claude")
                            .launched_model("opus")
                            .bucket_start_epoch_s(3_600)
                            .first_event_at(3_700)
                            .last_event_at(4_100)
                            .model("claude-opus-4-6")
                            .input_tokens(600)
                            .output_tokens(200)
                            .cache_creation_tokens(100)
                            .cache_read_tokens(1_100)
                            .rounds(4)
                            .agent_active_ms(10_000)
                            .build(),
                    ])
                    .build(),
            )
            .unwrap();

        let (_, rows_payload) = ask(&state, request(Vec::new(), Vec::new()), "req-coord-rows").await;
        let FrontendEvent::TokenUsageRows { report: rows_report } = rows_payload else {
            panic!("expected TokenUsageRows, got {rows_payload:?}");
        };
        assert_eq!(rows_report.overall.total_tokens, 2_000);
        assert_eq!(
            rows_report.coordinator_measurement.as_ref().map(|m| m.total_tokens),
            Some(2_000)
        );
        assert_eq!(rows_report.taskless.len(), 1);
        assert_eq!(rows_report.taskless[0].kind, boss_protocol::COORDINATOR_USAGE_KIND);

        let series_req = FrontendRequest::GetTokenUsageSeries(
            boss_protocol::TokenUsageSeriesRequest::builder()
                .since_epoch_s(1_000)
                .until_epoch_s(9_000)
                .bucket(boss_protocol::UsageBucketWidth::Day)
                .group_by(UsageDimension::ExecutionKind)
                .build(),
        );
        let (_, series_payload) = ask_series(&state, series_req, "req-coord-series").await;
        let FrontendEvent::TokenUsageSeries { report: series_report } = series_payload else {
            panic!("expected TokenUsageSeries, got {series_payload:?}");
        };
        assert_eq!(series_report.groups, vec![boss_protocol::COORDINATOR_USAGE_KIND]);
        assert_eq!(series_report.buckets[0].cells[0].measurement.total_tokens, 2_000);

        let window_sink = make_session_sink();
        handle_get_cost_window_report(
            Dispatch::builder()
                .server_state(state.clone())
                .work_db(state.work_db.clone())
                .sink(window_sink.clone())
                .session_id("session-cost-window")
                .request_id("req-coord-window")
                .recv_instant(std::time::Instant::now())
                .decode_ms(0.0)
                .build(),
            FrontendRequest::GetCostWindowReport {
                since_epoch_s: 1_000,
                until_epoch_s: 9_000,
                estimate_usd: false,
            },
        )
        .await;
        window_sink.close();
        let FrontendEvent::CostWindowReport { report: window_report } = window_sink.next().await.unwrap().payload
        else {
            panic!("expected CostWindowReport");
        };
        assert_eq!(window_report.overall.total_tokens, 2_000);
        assert_eq!(window_report.by_kind[0].label, boss_protocol::COORDINATOR_USAGE_KIND);

        let top_sink = make_session_sink();
        handle_get_top_cost_consumers(
            Dispatch::builder()
                .server_state(state.clone())
                .work_db(state.work_db.clone())
                .sink(top_sink.clone())
                .session_id("session-cost-top")
                .request_id("req-coord-top")
                .recv_instant(std::time::Instant::now())
                .decode_ms(0.0)
                .build(),
            FrontendRequest::GetTopCostConsumers {
                since_epoch_s: 1_000,
                until_epoch_s: 9_000,
                limit: 10,
                estimate_usd: false,
            },
        )
        .await;
        top_sink.close();
        let FrontendEvent::TopCostConsumers { report: top_report } = top_sink.next().await.unwrap().payload else {
            panic!("expected TopCostConsumers");
        };
        assert_eq!(top_report.rows.len(), 1);
        assert_eq!(top_report.rows[0].kind, boss_protocol::COORDINATOR_USAGE_KIND);
        assert_eq!(top_report.rows[0].total_tokens, 2_000);
    }

    async fn ask_experiment(
        state: &Arc<ServerState>,
        experiment: Option<&str>,
        request_id: &str,
    ) -> (Option<String>, FrontendEvent) {
        ask_experiment_window(state, experiment, None, None, request_id).await
    }

    async fn ask_experiment_window(
        state: &Arc<ServerState>,
        experiment: Option<&str>,
        since_epoch_s: Option<i64>,
        until_epoch_s: Option<i64>,
        request_id: &str,
    ) -> (Option<String>, FrontendEvent) {
        ask_experiment_opts(state, experiment, since_epoch_s, until_epoch_s, false, request_id).await
    }

    async fn ask_experiment_opts(
        state: &Arc<ServerState>,
        experiment: Option<&str>,
        since_epoch_s: Option<i64>,
        until_epoch_s: Option<i64>,
        reached_stage: bool,
        request_id: &str,
    ) -> (Option<String>, FrontendEvent) {
        let sink = make_session_sink();
        let dispatch = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-experiment")
            .request_id(request_id)
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        let request = FrontendRequest::GetExperimentOutcomes {
            experiment: experiment.map(str::to_owned),
            since_epoch_s,
            until_epoch_s,
            reached_stage,
        };
        handle_get_experiment_outcomes(dispatch, request).await;
        sink.close();
        let envelope = sink.next().await.expect("the handler sends a reply");
        assert!(sink.next().await.is_none(), "the handler sends exactly one reply");
        (envelope.request_id, envelope.payload)
    }

    /// A family with a published PR whose first execution launched under `arms`.
    fn seed_family(state: &Arc<ServerState>, product: &str, name: &str, arms: &str, merged: bool) -> String {
        use boss_work_db::test_support::{create_ready_chore_execution, create_test_chore};
        let db = &state.work_db;
        let root = create_test_chore(db, product, name);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = 'https://github.com/org/repo/pull/1' WHERE id = ?1",
                [&root.id],
            )
            .unwrap();
        let execution = create_ready_chore_execution(db, &root.id);
        db.record_execution_launch(
            &boss_work_db::ExecutionLaunchRecord::builder()
                .execution_id(&execution.id)
                .driver("claude")
                .model("model")
                .experiment_arms(arms)
                .build(),
        )
        .unwrap();
        if merged {
            // Launch times and opened_at must sit before the merge stamp, or
            // the merge cutoff would drop the family's own enrolment.
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET created_at = '10', started_at = '10', status = 'completed' WHERE id = ?1",
                    [&execution.id],
                )
                .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE pr_family_outcomes SET opened_at = '10', merged_at = '100' WHERE work_item_id = ?1",
                    [&root.id],
                )
                .unwrap();
        }
        root.id
    }

    #[tokio::test]
    async fn health_reads_launches_without_prs_and_outside_family_open_window() {
        use boss_feature_flags::test_support::{self, experiment};
        use boss_feature_flags::{ExperimentFocus, ExperimentRunPredicate, ExperimentSpec, QualificationSource};
        const LOCAL_NO_PR: &str = "local_no_pr";
        const LOCAL_CI_FIX: &str = "local_ci_fix";
        let no_pr_spec = ExperimentSpec {
            focus: ExperimentFocus {
                qualification_source: QualificationSource::InvestigationRouting,
                ..experiment(LOCAL_NO_PR, None).focus
            },
            ..experiment(LOCAL_NO_PR, None)
        };
        let ci_fix_spec = ExperimentSpec {
            focus: ExperimentFocus {
                qualification_source: QualificationSource::ExperimentMatches,
                run_predicate: Some(ExperimentRunPredicate::CiFixStandardReasoning),
                primary_stage: "ci_fix_revision",
                ..experiment(LOCAL_CI_FIX, None).focus
            },
            ..experiment(LOCAL_CI_FIX, None)
        };
        let (state, _dir) = test_server_state_with_flag_registries(
            vec![
                test_support::token_experiments(),
                test_support::experiment_switch(LOCAL_NO_PR),
                test_support::experiment_split("local_no_pr_ab_split"),
                test_support::experiment_switch(LOCAL_CI_FIX),
                test_support::experiment_split("local_ci_fix_ab_split"),
            ],
            vec![no_pr_spec, ci_fix_spec],
        );
        let product = boss_work_db::test_support::create_product(&state.work_db);
        for (key, no_pr) in [(LOCAL_NO_PR, true), (LOCAL_CI_FIX, false)] {
            let arms = format!(r#"{{"{key}":"treatment"}}"#);
            let root = seed_family(&state, &product, key, &arms, false);
            let conn = state.work_db.connect().unwrap();
            conn.execute(
                "UPDATE pr_family_outcomes SET opened_at = '1' WHERE work_item_id = ?1",
                [&root],
            )
            .unwrap();
            if no_pr {
                conn.execute("UPDATE tasks SET pr_url = NULL WHERE id = ?1", [&root])
                    .unwrap();
            } else {
                conn.execute("UPDATE tasks SET created_via = 'ci-fix:queue' WHERE id = ?1", [&root])
                    .unwrap();
                conn.execute(
                    "UPDATE work_executions SET kind = 'revision_implementation' WHERE work_item_id = ?1",
                    [&root],
                )
                .unwrap();
            }
            let execution: String = conn
                .query_row(
                    "SELECT id FROM work_executions WHERE work_item_id = ?1",
                    [&root],
                    |row| row.get(0),
                )
                .unwrap();
            drop(conn);
            let run = state
                .work_db
                .create_run(
                    boss_protocol::CreateRunInput::builder()
                        .execution_id(&execution)
                        .agent_id("worker")
                        .status("completed")
                        .build(),
                )
                .unwrap();
            state
                .work_db
                .connect()
                .unwrap()
                .execute("UPDATE work_runs SET created_at = '86400' WHERE id = ?1", [&run.id])
                .unwrap();
            state
                .work_db
                .record_run_experiment_matches(&run.id, &[key.to_owned()], Some(no_pr))
                .unwrap();
            let (_, payload) =
                ask_experiment_opts(&state, Some(key), Some(86_400), Some(172_800), false, "health").await;
            let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
                panic!("expected report, got {payload:?}");
            };
            assert_eq!(report.outcomes.arms[0].outcomes.families, 0);
            let health = report.outcomes.health.unwrap();
            assert_eq!(health.overall.arms[0].qualifying_events, Some(1), "{key}");
            assert_eq!(health.overall.arms[0].qualifying_events_per_day, Some(1.0), "{key}");
        }
    }

    #[tokio::test]
    async fn experiment_readout_intervals_flag_gates_readout_and_timing() {
        use boss_feature_flags::test_support::{self, experiment};
        const LOCAL_EXP: &str = "local_readout_exp";
        let (state, _dir) = test_server_state_with_flag_registries(
            vec![
                test_support::token_experiments(),
                test_support::flag("experiment_readout_intervals", true),
                test_support::experiment_switch(LOCAL_EXP),
                test_support::experiment_split("local_readout_exp_ab_split"),
            ],
            vec![experiment(LOCAL_EXP, None)],
        );
        state.feature_flags.set(LOCAL_EXP, true).unwrap();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        let treated_root = seed_family(
            &state,
            &product,
            "treated",
            r#"{"local_readout_exp":"treatment"}"#,
            true,
        );
        seed_family(&state, &product, "control", r#"{"local_readout_exp":"control"}"#, false);
        let treated_execution: String = state
            .work_db
            .connect()
            .unwrap()
            .query_row(
                "SELECT id FROM work_executions WHERE work_item_id = ?1",
                [&treated_root],
                |row| row.get(0),
            )
            .unwrap();
        let run = state
            .work_db
            .create_run(
                boss_protocol::CreateRunInput::builder()
                    .execution_id(&treated_execution)
                    .agent_id("worker")
                    .status("completed")
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .connect()
            .unwrap()
            .execute("UPDATE work_runs SET created_at = '1234' WHERE id = ?1", [&run.id])
            .unwrap();

        let (_, payload) = ask_experiment(&state, Some(LOCAL_EXP), "req-readout-on").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        let readout = report
            .outcomes
            .readout
            .as_ref()
            .expect("readout should be attached when experiment_readout_intervals is enabled");
        assert_eq!((readout.treatment_families, readout.control_families), (1, 1));
        assert!(!readout.metrics.is_empty());
        let timing = report
            .outcomes
            .timing
            .as_ref()
            .expect("timing should be attached when experiment_readout_intervals is enabled");
        assert!(timing.running);
        assert_eq!(timing.first_launch_epoch_s, Some(1_234));
        assert!(timing.switched_on_epoch_s.is_some());
        assert!(report.outcomes.experiment_description.is_some());

        state.feature_flags.set("experiment_readout_intervals", false).unwrap();
        let (_, payload) = ask_experiment(&state, Some(LOCAL_EXP), "req-readout-off").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert!(report.outcomes.readout.is_none());
        assert!(report.outcomes.whole_family_readout.is_none());
        assert!(report.outcomes.timing.is_none());
        assert!(report.outcomes.experiment_description.is_some());
    }

    #[tokio::test]
    async fn experiment_outcomes_reads_arms_from_the_launch_record_and_lists_every_experiment() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        seed_family(
            &state,
            &product,
            "treated, merged",
            r#"{"batched_search":"treatment"}"#,
            true,
        );
        seed_family(
            &state,
            &product,
            "treated, open",
            r#"{"batched_search":"treatment"}"#,
            false,
        );
        seed_family(
            &state,
            &product,
            "control, merged",
            r#"{"batched_search":"control"}"#,
            true,
        );
        seed_family(&state, &product, "stopped", r#"{"batched_search":"stopped"}"#, false);
        seed_family(&state, &product, "other experiment", r#"{"other":"treatment"}"#, false);

        let (request_id, payload) = ask_experiment(&state, Some("batched_search"), "req-experiment-1").await;
        assert_eq!(request_id.as_deref(), Some("req-experiment-1"));
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        let outcomes = &report.outcomes;
        assert_eq!(outcomes.experiment.as_deref(), Some("batched_search"));
        let families = |arm: &str| {
            let arm = outcomes.arms.iter().find(|a| a.arm == arm).unwrap();
            (arm.outcomes.families, arm.outcomes.merged_families)
        };
        assert_eq!(families("treatment"), (2, 1));
        assert_eq!(families("control"), (1, 1));
        assert_eq!(
            (
                outcomes.mixed_families,
                outcomes.stopped_families,
                outcomes.not_enrolled_families,
                outcomes.not_recorded_families,
            ),
            (0, 1, 1, 0)
        );
        assert!(!outcomes.comparable);
        assert_eq!(
            outcomes.not_comparable_reason.as_deref(),
            Some("treatment has 2 families and control has 1 family; need 15 per arm")
        );
        assert!(outcomes.deltas.is_none());
        let durations = outcomes
            .execution_durations
            .as_ref()
            .expect("a keyed request reports execution durations");
        assert!(
            durations
                .groups
                .iter()
                .all(|group| group.duration.experiment_arm == "treatment" || group.duration.experiment_arm == "control"),
            "stopped and other-experiment families must not form duration groups: {:?}",
            durations.groups.iter().map(|g| g.duration.experiment_arm.as_str()).collect::<Vec<_>>()
        );
        let exclusion_reasons: Vec<&str> = durations.exclusions.iter().map(|e| e.reason.as_str()).collect();
        assert!(
            exclusion_reasons.contains(&"family_experiment_stopped"),
            "{exclusion_reasons:?}"
        );
        assert!(
            exclusion_reasons.contains(&"family_not_enrolled"),
            "{exclusion_reasons:?}"
        );
        assert_eq!(outcomes.arms[0].outcomes.merge_rate, Some(0.5));
        assert_eq!(outcomes.arms[0].outcomes.median_time_to_merge_secs, Some(90.0));
        let by_driver = &outcomes.arms[0].by_driver;
        assert_eq!(by_driver.len(), 1);
        assert_eq!(by_driver[0].driver, "claude");

        // The listing names every registered experiment and its state, from the flags.
        assert!(report.master_switch_on);
        assert!(
            report.experiments.iter().all(|entry| entry.key != "batched_search"),
            "batched_search is retired and must not hold a lane"
        );
        let worker_prompt_holders: Vec<&str> = report
            .experiments
            .iter()
            .filter(|entry| entry.lane.as_deref() == Some("worker_prompt"))
            .map(|entry| entry.key.as_str())
            .collect();
        assert_eq!(
            worker_prompt_holders,
            [
                "blocking_waits",
                "ci_fix_detailed_brief",
                "ci_as_checkleft",
                boss_feature_flags::CONTAINING_PROJECT_SLIM_EXPERIMENT
            ],
            "worker_prompt must list its registered experiments, got {:?}",
            report.experiments
        );
        assert!(
            report
                .outcomes
                .notes
                .iter()
                .any(|note| note.contains("`batched_search` was dropped on 2026-12-01")),
            "{:?}",
            report.outcomes.notes
        );
        assert!(
            report.experiments.iter().all(|entry| entry.key != "worker_autocompact"),
            "worker_autocompact is retired and must not remain listed"
        );
        let listed = report
            .experiments
            .iter()
            .find(|entry| entry.key == "claude_lean_environment_v2")
            .expect("claude_lean_environment_v2 is listed");
        assert_eq!(listed.state, "off", "experiments ship inert");
        state.feature_flags.set("claude_lean_environment_v2", true).unwrap();
        let (_, payload) = ask_experiment(&state, Some("batched_search"), "req-experiment-2").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert_eq!(
            report
                .experiments
                .iter()
                .find(|entry| entry.key == "claude_lean_environment_v2")
                .map(|entry| entry.state.as_str()),
            Some("split")
        );
        // Switching a live experiment on changes the listing, not what the families recorded.
        assert_eq!(report.outcomes.arms[0].outcomes.families, 2);
        state.feature_flags.set("claude_lean_environment_v2", false).unwrap();
        let (_, payload) = ask_experiment(&state, Some("batched_search"), "req-experiment-3").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert_eq!(
            report
                .experiments
                .iter()
                .find(|entry| entry.key == "claude_lean_environment_v2")
                .map(|entry| entry.state.as_str()),
            Some("off")
        );
        assert_eq!(report.outcomes.arms[0].outcomes.families, 2);
    }

    /// The terse-output directive moved from the prompt body to each driver's
    /// instruction channel under a new key. Families recorded under the old key
    /// and the new one read as separate experiments, never mixed, and the old
    /// key says where its successor is reported.
    #[tokio::test]
    async fn experiment_outcomes_report_the_prompt_and_instruction_placements_separately() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        seed_family(
            &state,
            &product,
            "old, treated",
            r#"{"terse_worker_output":"treatment"}"#,
            true,
        );
        seed_family(
            &state,
            &product,
            "old, control",
            r#"{"terse_worker_output":"control"}"#,
            true,
        );
        seed_family(
            &state,
            &product,
            "new, treated 1",
            r#"{"terse_worker_output_instructions":"treatment"}"#,
            true,
        );
        seed_family(
            &state,
            &product,
            "new, treated 2",
            r#"{"terse_worker_output_instructions":"treatment"}"#,
            true,
        );
        seed_family(
            &state,
            &product,
            "new, control",
            r#"{"terse_worker_output_instructions":"control"}"#,
            true,
        );

        let counts = |report: &boss_protocol::ExperimentOutcomesReport| {
            let families = |arm: &str| {
                report
                    .outcomes
                    .arms
                    .iter()
                    .find(|a| a.arm == arm)
                    .unwrap()
                    .outcomes
                    .families
            };
            (
                families("treatment"),
                families("control"),
                report.outcomes.not_enrolled_families,
            )
        };

        let (_, payload) = ask_experiment(&state, Some("terse_worker_output"), "req-terse-old").await;
        let FrontendEvent::ExperimentOutcomesReport { report: old } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert_eq!(
            counts(&old),
            (1, 1, 3),
            "new-placement families are not enrolled in the old key"
        );
        assert!(
            old.outcomes.notes.iter().any(|note| note
                .contains("`terse_worker_output` was closed on 2026-12-02 and restarted under a new key")
                && note.contains("`terse_worker_output_instructions`")),
            "{:?}",
            old.outcomes.notes
        );
        assert!(
            old.experiments.iter().all(|entry| entry.key != "terse_worker_output"),
            "the retired key holds no lane and is not listed as running"
        );

        let (_, payload) = ask_experiment(&state, Some("terse_worker_output_instructions"), "req-terse-new").await;
        let FrontendEvent::ExperimentOutcomesReport { report: new } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert_eq!(
            counts(&new),
            (2, 1, 2),
            "old-placement families are not enrolled in the new key"
        );
        assert!(
            new.outcomes
                .notes
                .iter()
                .any(|note| note.contains("was dropped on 2026-12-05")
                    && note.contains("Retired: failure")
                    && note.contains("treatment 39 / control 56")
                    && note.contains("10.96M / 9.59M")),
            "{:?}",
            new.outcomes.notes
        );
        assert!(
            new.experiments
                .iter()
                .all(|entry| entry.key != "terse_worker_output_instructions"),
            "both retired experiments are absent from the live listing"
        );
    }

    #[tokio::test]
    async fn experiment_outcomes_restricts_duration_cohort_to_matching_affected_stage_runs() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        let key = "ci_fix_standard_tier_v2";
        let arms = format!(r#"{{"{key}":"treatment"}}"#);
        let root = seed_family(&state, &product, "ci-fix family", &arms, false);
        let db = &state.work_db;
        db.connect()
            .unwrap()
            .execute(
                "UPDATE work_executions SET started_at = '100', finished_at = '140', status = 'completed' WHERE work_item_id = ?1",
                [&root],
            )
            .unwrap();
        for (name, matches, finish) in [("matching", &[key][..], "160"), ("investigation", &[][..], "180")] {
            let revision = boss_work_db::test_support::create_test_chore(db, &product, name);
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, created_via = 'ci-fix:attempt' WHERE id = ?1",
                    [&revision.id, &root],
                )
                .unwrap();
            let execution = boss_work_db::test_support::create_ready_chore_execution(db, &revision.id);
            db.record_execution_launch(
                &boss_work_db::ExecutionLaunchRecord::builder()
                    .execution_id(&execution.id)
                    .driver("claude")
                    .model("model")
                    .experiment_arms(&arms)
                    .build(),
            )
            .unwrap();
            db.connect()
                .unwrap()
                .execute(
                    "UPDATE work_executions SET kind = 'revision_implementation', started_at = '100', finished_at = ?2, status = 'completed' WHERE id = ?1",
                    [&execution.id, finish],
                )
                .unwrap();
            let run = db
                .create_run(
                    boss_protocol::CreateRunInput::builder()
                        .execution_id(&execution.id)
                        .agent_id("worker")
                        .status("completed")
                        .build(),
                )
                .unwrap();
            db.record_run_experiment_matches(
                &run.id,
                &matches.iter().map(|item| (*item).to_owned()).collect::<Vec<_>>(),
                None,
            )
            .unwrap();
        }
        let (_, payload) = ask_experiment(&state, Some(key), "req-duration-predicate").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        let durations = report
            .outcomes
            .execution_durations
            .as_ref()
            .expect("keyed request reports durations");
        assert_eq!(durations.report.wall.coverage.measured, 1, "{:?}", durations.exclusions);
        let group = durations
            .groups
            .iter()
            .find(|group| group.duration.pipeline_stage == "ci_fix_revision")
            .expect("matching CI-fix revision remains");
        assert_eq!(group.duration.wall.median_ms, Some(60_000.0));
        let reasons: Vec<&str> = durations.exclusions.iter().map(|e| e.reason.as_str()).collect();
        assert!(reasons.contains(&"execution_predicate_not_matched"), "{reasons:?}");
        let outside_stage = durations
            .exclusions
            .iter()
            .find(|exclusion| exclusion.reason == "execution_outside_affected_stage")
            .expect("filed-work execution is a named exclusion");
        assert_eq!(outside_stage.executions, 1);
        assert!(
            durations
                .groups
                .iter()
                .all(|group| group.duration.pipeline_stage == "ci_fix_revision"),
            "the family's filed-work execution is outside the affected stage and is not projected: {:?}",
            durations
                .groups
                .iter()
                .map(|group| group.duration.pipeline_stage.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn experiment_outcomes_without_a_key_reads_every_family_as_one_arm() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        seed_family(&state, &product, "no experiment", "{}", true);
        seed_family(&state, &product, "treated", r#"{"batched_search":"treatment"}"#, false);
        let (_, payload) = ask_experiment(&state, None, "req-experiment-all").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert_eq!(report.outcomes.experiment, None);
        assert_eq!(report.outcomes.arms.len(), 1);
        assert_eq!(report.outcomes.arms[0].arm, "all");
        assert_eq!(report.outcomes.arms[0].outcomes.families, 2);
        assert_eq!(report.outcomes.arms[0].outcomes.merged_families, 1);
        assert!(!report.experiments.is_empty());
        // Execution durations are only meaningful against one experiment's arms; a
        // keyless listing neither reads nor reports them.
        assert!(report.outcomes.execution_durations.is_none());
    }

    #[tokio::test]
    async fn experiment_outcomes_says_when_the_key_is_not_registered_and_rejects_a_malformed_one() {
        let (state, _dir) = test_server_state();
        let (_, payload) = ask_experiment(&state, Some("batched_serach"), "req-experiment-typo").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert_eq!(report.outcomes.arms.iter().map(|a| a.outcomes.families).sum::<u64>(), 0);
        assert!(
            report.outcomes.notes[0].contains("`batched_serach` is not a registered experiment"),
            "{:?}",
            report.outcomes.notes
        );

        let (_, payload) = ask_experiment(&state, Some("Batched Search"), "req-experiment-bad").await;
        let FrontendEvent::WorkError { message } = payload else {
            panic!("expected WorkError, got {payload:?}");
        };
        assert!(message.contains("lowercase snake case"), "{message}");
    }

    #[tokio::test]
    async fn experiment_outcomes_still_reads_retired_adopted_arms() {
        for (key, on) in [
            ("ci_as_build", "2026-12-09"),
            ("worker_autocompact", "2026-12-01"),
            ("supervisor_standard_tier", "2026-12-08"),
        ] {
            let (state, _dir) = test_server_state();
            let product = boss_work_db::test_support::create_product(&state.work_db);
            seed_family(
                &state,
                &product,
                "retired treatment",
                &format!(r#"{{"{key}":"treatment"}}"#),
                true,
            );
            seed_family(
                &state,
                &product,
                "retired control",
                &format!(r#"{{"{key}":"control"}}"#),
                false,
            );
            let (_, payload) = ask_experiment(&state, Some(key), "req-experiment-retired").await;
            let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
                panic!("expected ExperimentOutcomesReport, got {payload:?}");
            };
            assert!(
                report.experiments.iter().all(|entry| entry.key != key),
                "retired keys must not appear in the live listing: {:?}",
                report.experiments
            );
            assert!(
                report.outcomes.notes[0].contains(&format!("`{key}` was adopted on {on} and is now permanent")),
                "{:?}",
                report.outcomes.notes
            );
            assert_eq!(report.outcomes.experiment.as_deref(), Some(key));
            assert_eq!(report.outcomes.arms[0].arm, "treatment");
            assert_eq!(report.outcomes.arms[0].outcomes.families, 1);
            assert_eq!(report.outcomes.arms[1].arm, "control");
            assert_eq!(report.outcomes.arms[1].outcomes.families, 1);
        }
    }

    #[tokio::test]
    async fn experiment_outcomes_filters_by_optional_since_and_until_and_rejects_invalid_range() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        let early = seed_family(&state, &product, "early", r#"{"batched_search":"treatment"}"#, false);
        let inside = seed_family(&state, &product, "inside", r#"{"batched_search":"control"}"#, false);
        let late = seed_family(&state, &product, "late", r#"{"batched_search":"treatment"}"#, false);
        for (id, opened_at) in [(&early, "100"), (&inside, "200"), (&late, "300")] {
            state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE pr_family_outcomes SET opened_at = ?2 WHERE work_item_id = ?1",
                    [id.as_str(), opened_at],
                )
                .unwrap();
        }

        let (_, payload) =
            ask_experiment_window(&state, Some("batched_search"), Some(150), Some(300), "req-window-ok").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert_eq!(report.outcomes.since_epoch_s, Some(150));
        assert_eq!(report.outcomes.until_epoch_s, Some(300));
        assert_eq!(report.outcomes.arms[0].outcomes.families, 0, "early and late excluded");
        assert_eq!(report.outcomes.arms[1].outcomes.families, 1, "inside included");

        let (_, payload) =
            ask_experiment_window(&state, Some("batched_search"), Some(300), Some(300), "req-window-empty").await;
        let FrontendEvent::WorkError { message } = payload else {
            panic!("expected WorkError, got {payload:?}");
        };
        assert!(message.contains("must be greater than"), "{message}");
    }

    #[test]
    fn the_listing_entry_carries_what_a_waiting_or_held_experiment_needs() {
        use boss_engine_runtime::cost_report::outcomes::experiment_list_entry;
        use boss_feature_flags::{
            ApplicableDrivers, ExperimentFocus, ExperimentLane, ExperimentListState, ExperimentListing, ExperimentSpec,
        };
        let listing = |state| ExperimentListing {
            spec: ExperimentSpec {
                description: "test treatment against control",
                key: "delta",
                lane: Some(ExperimentLane::PreMergeReview),
                requires: &["prereq_flag"],
                splits: true,
                focus: ExperimentFocus {
                    guardrail: None,
                    qualification_source: boss_feature_flags::QualificationSource::PrimaryStage,
                    primary_stage: "pre_merge_review",
                    applicable_drivers: ApplicableDrivers::Only(&["claude"]),
                    run_predicate: None,
                },
            },
            state,
        };
        let waiting = experiment_list_entry(listing(ExperimentListState::WaitingOn(vec!["prereq_flag"])));
        assert_eq!(waiting.state, "waiting");
        assert_eq!(waiting.waiting_on, ["prereq_flag"]);
        assert_eq!(waiting.requires, ["prereq_flag"]);
        assert_eq!(waiting.lane.as_deref(), Some("pre_merge_review"));
        assert_eq!(waiting.applicable_drivers, ["claude"]);
        let held = experiment_list_entry(listing(ExperimentListState::Held { holder: "alpha" }));
        assert_eq!((held.state.as_str(), held.held_by.as_deref()), ("held", Some("alpha")));
        assert!(held.waiting_on.is_empty());
        assert_eq!(experiment_list_entry(listing(ExperimentListState::All)).state, "all");
    }
    #[tokio::test]
    async fn lean_environment_versions_have_separate_readouts() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        for (name, arms) in [
            ("old treatment", r#"{"claude_lean_environment":"treatment"}"#),
            ("old control", r#"{"claude_lean_environment":"control"}"#),
            ("new treatment", r#"{"claude_lean_environment_v2":"treatment"}"#),
            ("new control", r#"{"claude_lean_environment_v2":"control"}"#),
        ] {
            seed_family(&state, &product, name, arms, false);
        }
        let spanning = seed_family(
            &state,
            &product,
            "spanning versions",
            r#"{"claude_lean_environment":"treatment"}"#,
            false,
        );
        let later = boss_work_db::test_support::create_ready_chore_execution(&state.work_db, &spanning);
        state
            .work_db
            .record_execution_launch(
                &boss_work_db::ExecutionLaunchRecord::builder()
                    .execution_id(&later.id)
                    .driver("claude")
                    .model("model")
                    .experiment_arms(r#"{"claude_lean_environment_v2":"treatment"}"#)
                    .build(),
            )
            .unwrap();
        for key in ["claude_lean_environment", "claude_lean_environment_v2"] {
            let (_, payload) = ask_experiment(&state, Some(key), key).await;
            let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
                panic!("expected ExperimentOutcomesReport, got {payload:?}");
            };
            assert_eq!(report.outcomes.arms[0].outcomes.families, 1);
            assert_eq!(report.outcomes.arms[1].outcomes.families, 1);
            assert_eq!(report.outcomes.not_enrolled_families, 2);
            assert_eq!(
                report.outcomes.mixed_families, 1,
                "families spanning versions leave both comparisons"
            );
            if key == "claude_lean_environment" {
                assert!(
                    report
                        .outcomes
                        .notes
                        .iter()
                        .any(|note| note.contains("without an outcome decision"))
                );
                assert!(report.experiments.iter().all(|entry| entry.key != key));
            }
        }
    }

    #[tokio::test]
    async fn experiment_outcomes_applies_declared_driver_scope_to_historical_records() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        // Seed one Claude-first family and one historical Grok-first family that both
        // recorded `treatment` for `claude_lean_environment_v2`.
        let claude_root = seed_family(
            &state,
            &product,
            "claude",
            r#"{"claude_lean_environment_v2":"treatment"}"#,
            false,
        );
        let grok_root = seed_family(
            &state,
            &product,
            "grok",
            r#"{"claude_lean_environment_v2":"control"}"#,
            false,
        );
        state
            .work_db
            .connect()
            .unwrap()
            .execute(
                "UPDATE pr_family_outcomes SET first_driver = 'grok' WHERE work_item_id = ?1",
                [grok_root.as_str()],
            )
            .unwrap();
        assert_ne!(claude_root, grok_root);

        let (_, payload) = ask_experiment(&state, Some("claude_lean_environment_v2"), "req-driver-scope").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        let entry = report
            .experiments
            .iter()
            .find(|e| e.key == "claude_lean_environment_v2")
            .unwrap();
        assert_eq!(entry.applicable_drivers, ["claude"]);
        assert_eq!(report.outcomes.applicable_drivers, ["claude"]);
        assert_eq!(report.outcomes.arms[0].outcomes.families, 1);
        assert_eq!(report.outcomes.arms[1].outcomes.families, 0);
        assert_eq!(report.outcomes.not_applicable_families, 1);
    }

    #[tokio::test]
    async fn retired_revision_gate_reports_primary_stage_and_merged_guardrail() {
        let (state, _dir) = test_server_state();
        let product = boss_work_db::test_support::create_product(&state.work_db);
        seed_family(
            &state,
            &product,
            "merged without revision",
            r#"{"revision_gate_bar":"treatment"}"#,
            true,
        );
        for reached in [false, true] {
            let (_, payload) = ask_experiment_opts(
                &state,
                Some("revision_gate_bar"),
                None,
                None,
                reached,
                "req-retired-focus",
            )
            .await;
            let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
                panic!("expected historical report, got {payload:?}");
            };
            assert_eq!(
                report.outcomes.primary_stage.as_deref(),
                Some("review_finding_revision")
            );
            assert_eq!(report.outcomes.reached_stage, reached);
            assert_eq!(report.outcomes.arms[0].outcomes.families, if reached { 0 } else { 1 });
            let health = report.outcomes.health.unwrap();
            let guardrail = health.overall.arms[0].guardrail_projection.as_ref().unwrap();
            assert_eq!(guardrail.unit, "merged families");
            assert_eq!(guardrail.observed, 1);
            assert!(!report.experiments.iter().any(|entry| entry.key == "revision_gate_bar"));
        }
    }

    #[tokio::test]
    async fn experiment_outcomes_rejects_reached_stage_without_key_or_registered_stage() {
        let (state, _dir) = test_server_state();
        let (_, no_key) = ask_experiment_opts(&state, None, None, None, true, "req-rs-none").await;
        assert!(matches!(no_key, FrontendEvent::WorkError { message } if message.contains("experiment key")));

        let (_, retired) =
            ask_experiment_opts(&state, Some("batched_search"), None, None, true, "req-rs-retired").await;
        assert!(
            matches!(retired, FrontendEvent::WorkError { message } if message.contains("no registered primary stage"))
        );

        let (_, retired_v1) = ask_experiment_opts(
            &state,
            Some("ci_fix_standard_tier"),
            None,
            None,
            true,
            "req-rs-retired-v1",
        )
        .await;
        assert!(
            matches!(retired_v1, FrontendEvent::WorkError { message } if message.contains("no registered primary stage"))
        );

        let (_, ok) = ask_experiment_opts(&state, Some("ci_fix_standard_tier_v2"), None, None, true, "req-rs-ok").await;
        let FrontendEvent::ExperimentOutcomesReport { report } = ok else {
            panic!("expected ExperimentOutcomesReport, got {ok:?}");
        };
        assert!(report.outcomes.reached_stage);
        assert_eq!(report.outcomes.primary_stage.as_deref(), Some("ci_fix_revision"));
        assert_eq!(
            report.outcomes.run_predicate_label.as_deref(),
            Some("Standard CI-fix revision with failing-check evidence")
        );
    }

    #[tokio::test]
    async fn experiment_outcomes_reads_retired_post_merge_review_sonnet_stage() {
        let (state, _dir) = test_server_state();
        let (_, payload) = ask_experiment_opts(
            &state,
            Some("post_merge_review_sonnet"),
            None,
            None,
            true,
            "req-pm-sonnet",
        )
        .await;
        let FrontendEvent::ExperimentOutcomesReport { report } = payload else {
            panic!("expected ExperimentOutcomesReport, got {payload:?}");
        };
        assert!(report.experiments.iter().all(|e| e.key != "post_merge_review_sonnet"));
        assert!(report.outcomes.notes.iter().any(|note| note.contains("adopted")));
        assert!(report.outcomes.reached_stage);
        assert_eq!(report.outcomes.primary_stage.as_deref(), Some("post_merge_review"));
    }

    #[test]
    fn bg_coordinator_live_record_maps_spawn_identity_fields() {
        let record = boss_work_db::bg_coordinator::BgCoordinatorRecord::builder()
            .spawn_token("bg-tok-42")
            .generation_id("gen-99")
            .model("claude-opus-4-6")
            .pane_id("%7")
            .started_at(1_795_600_800)
            .build();
        let mapped = bg_coordinator_live_record(record);
        assert_eq!(
            mapped.session_name,
            boss_engine_runtime::bg_coordinator::lifecycle::SESSION
        );
        assert_eq!(mapped.spawn_token, "bg-tok-42");
        assert_eq!(mapped.spawn_state, "created");
        assert_eq!(mapped.model, "claude-opus-4-6");
        assert_eq!(mapped.spawned_at, Some(1_795_600_800));
        assert_eq!(mapped.pane_id.as_deref(), Some("%7"));
        assert_eq!(mapped.chat_generation_id.as_deref(), Some("gen-99"));
    }

    #[test]
    fn should_sync_coordinator_usage_allows_background_lane_independently() {
        let dir = tempfile::TempDir::new().unwrap();
        let existing = dir.path().join("exists");
        std::fs::create_dir_all(&existing).unwrap();
        let missing = dir.path().join("missing");

        assert!(!should_sync_coordinator_usage(None, false, None, false));
        assert!(!should_sync_coordinator_usage(
            Some(&missing),
            false,
            Some(&missing),
            false
        ));
        assert!(should_sync_coordinator_usage(Some(&existing), false, None, false));
        assert!(should_sync_coordinator_usage(Some(&missing), true, None, false));
        // Interactive directory unavailable (`None`): background lane still syncs.
        assert!(should_sync_coordinator_usage(None, false, Some(&existing), false));
        assert!(should_sync_coordinator_usage(None, false, Some(&missing), true));
        // Interactive live record without interactive directory does not force a sync.
        assert!(!should_sync_coordinator_usage(None, true, Some(&missing), false));
    }

    #[test]
    fn bg_coordinator_working_directory_uses_stored_startup_paths() {
        let (state, _dir) = test_server_state();
        let custom_root = tempfile::TempDir::new().unwrap();
        let expected = boss_engine_runtime::bg_coordinator::environment::Paths::under(custom_root.path());
        state
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned")
            .paths = Some(expected.clone());
        assert_eq!(state.bg_coordinator_working_directory(), Some(expected.directory));
    }

    #[tokio::test]
    async fn sync_coordinator_usage_attributes_bg_generation_retired_before_first_capture() {
        let (state, _dir) = test_server_state();
        let bg_root = tempfile::TempDir::new().unwrap();
        let bg_paths = boss_engine_runtime::bg_coordinator::environment::Paths::under(bg_root.path());
        std::fs::create_dir_all(&bg_paths.directory).unwrap();
        state
            .background
            .bg_coordinator
            .lock()
            .expect("background slot mutex poisoned")
            .paths = Some(bg_paths.clone());

        let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".claude")))
            .expect("test environment must set HOME or CLAUDE_CONFIG_DIR");
        let encoded: String = bg_paths
            .directory
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let projects_dir = config_dir.join("projects").join(encoded);
        std::fs::create_dir_all(&projects_dir).unwrap();
        let transcript = concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"m-cost-ret-1","model":"claude-opus-4-6","usage":{"input_tokens":60,"output_tokens":15,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}}"#,
            "\n",
        );
        std::fs::write(projects_dir.join("sess-retired-before-sync.jsonl"), transcript).unwrap();

        state
            .work_db
            .save_bg_coordinator_record(
                &boss_work_db::bg_coordinator::BgCoordinatorRecord::builder()
                    .spawn_token("tok-bg-retired-sync")
                    .generation_id("gen-ret-1")
                    .model("claude-opus-4-6")
                    .started_at(1_795_514_000)
                    .build(),
            )
            .unwrap();
        state.work_db.retire_bg_coordinator_record(1_795_601_500).unwrap();

        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at) VALUES ('p-bg', 'P', 'p-bg', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at) VALUES ('t-bg', 'p-bg', 'chore', 'T', 'done', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver)
               VALUES ('e-bg', 't-bg', 'chore_implementation', 'completed', 'u', '1795601000', 'claude');
             INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, created_at,
               original_payload_json, state, disposition, resolved_at, task_description_sha256,
               task_snapshot_updated_at, trigger_kind, coordinator_spawn_token)
               VALUES ('gk-ret-sync-1', 't-bg', 'p-bg', 'e-bg', '1795601000', '{}', 'resolved', 'answered', '1795601100', 'sha', '1795601000', 'operator_question', 'tok-bg-retired-sync');",
        )
        .unwrap();
        drop(conn);

        state.sync_coordinator_usage_best_effort(None).await;
        let _ = std::fs::remove_dir_all(&projects_dir);

        let tokens = state.work_db.bg_coordinator_session_spawn_tokens().unwrap();
        assert_eq!(
            tokens.get("sess-retired-before-sync").map(String::as_str),
            Some("tok-bg-retired-sync"),
        );
        let usage = state.work_db.usage_records_for_window(0, i64::MAX).unwrap();
        let bg_run = usage
            .runs
            .iter()
            .find(|r| r.execution_id.ends_with("sess-retired-before-sync"))
            .expect("retired background session must be captured");
        assert_eq!(bg_run.run_status, "completed");
        assert_eq!(bg_run.inbound_turns, Some(1));
    }
    fn review_yield_request(since_epoch_s: i64, until_epoch_s: i64, experiment: Option<&str>) -> FrontendRequest {
        FrontendRequest::GetReviewYieldReport(boss_protocol::ReviewYieldRequest {
            since_epoch_s,
            until_epoch_s,
            experiment: experiment.map(str::to_owned),
        })
    }

    #[tokio::test]
    async fn review_yield_replies_with_the_windows_batches_split_by_the_recorded_arm() {
        let (state, _dir) = test_server_state();
        let conn = state.work_db.connect().unwrap();
        let classification = serde_json::json!({
            "changed_files": ["src/lib.rs"], "complexity_flags": [], "has_production_code": true,
            "metadata_missing": [], "production_languages": ["rust"], "profile": "light",
            "subsystem_buckets": ["src"], "additions": 5, "deletions": 0,
        })
        .to_string();
        conn.execute_batch(&format!(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at) VALUES ('p', 'P', 'p', 'active', '1', '1');
             INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at) VALUES ('t', 'p', 'chore', 'T', 'in_review', '1', '1');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, experiment_arms)
               VALUES ('e1', 't', 'pr_review', 'completed', 'u', '1', '{{\"exp\":\"treatment\"}}');
             INSERT INTO pr_review_batches (id, cycle_root_id, base_sha, classification_json, created_at, phase,
                                            pr_number, pr_url, status, target_sha, updated_at)
               VALUES ('b1', 't', 'base', '{classification}', '2000', 'pre_merge', 7, 'https://github.com/o/r/pull/7',
                       'completed', 'head', '2000');
             INSERT INTO pr_review_batch_members (id, batch_id, attempt, created_at, provider_effort, requested_driver,
                                                  resolved_model, role, status, updated_at, execution_id)
               VALUES ('m1', 'b1', 1, '1', 'high', 'claude', 'm', 'supervisor', 'failed', '1', 'e1');"
        ))
        .unwrap();
        drop(conn);

        let (request_id, payload) = ask_handler(
            &state,
            review_yield_request(1_000, 9_000, Some("exp")),
            "req-yield-1",
            handle_get_review_yield_report,
        )
        .await;
        assert_eq!(request_id.as_deref(), Some("req-yield-1"));
        let FrontendEvent::ReviewYieldReport { report } = payload else {
            panic!("expected ReviewYieldReport, got {payload:?}");
        };
        assert_eq!(report.experiment.as_deref(), Some("exp"));
        assert_eq!(report.arms.len(), 1);
        assert_eq!(report.arms[0].arm, Some(boss_protocol::ReviewYieldArm::Treatment));
        assert_eq!(report.arms[0].batches, 1);
        assert_eq!(report.arms[0].phases[0].batches_without_verdict, 1);

        // Outside the window the batch is not reported.
        let (_, payload) = ask_handler(
            &state,
            review_yield_request(3_000, 9_000, None),
            "req-yield-2",
            handle_get_review_yield_report,
        )
        .await;
        let FrontendEvent::ReviewYieldReport { report } = payload else {
            panic!("expected ReviewYieldReport, got {payload:?}");
        };
        assert_eq!(report.arms[0].arm, None);
        assert_eq!(report.arms[0].batches, 0);
    }

    #[tokio::test]
    async fn review_yield_rejects_an_empty_window_and_a_malformed_experiment_key() {
        let (state, _dir) = test_server_state();
        for (request, expected) in [
            (review_yield_request(5, 5, None), "window is empty"),
            (review_yield_request(9, 5, None), "window is empty"),
            (
                review_yield_request(1, 5, Some("Not-A-Key")),
                "is not an experiment key",
            ),
            (review_yield_request(1, 5, Some("")), "is not an experiment key"),
        ] {
            let (_, payload) = ask_handler(&state, request, "req-yield", handle_get_review_yield_report).await;
            let FrontendEvent::WorkError { message } = payload else {
                panic!("expected WorkError, got {payload:?}");
            };
            assert!(message.contains(expected), "{message}");
        }
    }
}

#[cfg(test)]
mod run_history_tests {
    use super::{
        DEFAULT_RUN_HISTORY_WINDOW_SECS, resolve_run_history_bounds, run_history_fetch_limit, truncate_run_history_rows,
    };

    #[test]
    fn windowless_unscoped_query_is_bounded_to_the_last_24h() {
        let now = 2_000_000_000;
        let (since, until) = resolve_run_history_bounds(None, None, false, now);
        assert_eq!(since, Some(now - DEFAULT_RUN_HISTORY_WINDOW_SECS));
        assert_eq!(until, Some(now));
    }

    #[test]
    fn explicit_since_is_left_untouched() {
        let now = 2_000_000_000;
        let (since, until) = resolve_run_history_bounds(Some(50), Some(80), false, now);
        assert_eq!(since, Some(50));
        assert_eq!(until, Some(80));
    }

    #[test]
    fn work_item_scope_does_not_invent_a_window() {
        let now = 2_000_000_000;
        let (since, until) = resolve_run_history_bounds(None, None, true, now);
        assert_eq!(since, None);
        assert_eq!(until, None);
    }

    #[test]
    fn until_only_on_an_unscoped_query_anchors_the_24h_window_to_until() {
        let now = 2_000_000_000;
        let older_until = now - 2 * DEFAULT_RUN_HISTORY_WINDOW_SECS;
        let (since, until) = resolve_run_history_bounds(None, Some(older_until), false, now);
        assert_eq!(until, Some(older_until));
        assert_eq!(since, Some(older_until - DEFAULT_RUN_HISTORY_WINDOW_SECS));
        assert_eq!(until.unwrap() - since.unwrap(), DEFAULT_RUN_HISTORY_WINDOW_SECS);
    }

    #[test]
    fn limit_plus_one_marks_truncation_and_keeps_limit_rows() {
        assert_eq!(run_history_fetch_limit(Some(2)), Some(3));
        let mut rows = vec!["a", "b", "c"];
        assert!(truncate_run_history_rows(&mut rows, Some(2)));
        assert_eq!(rows, vec!["a", "b"]);
    }

    #[test]
    fn limit_none_keeps_every_row() {
        assert_eq!(run_history_fetch_limit(None), None);
        let mut rows = vec!["a", "b"];
        assert!(!truncate_run_history_rows(&mut rows, None));
        assert_eq!(rows, vec!["a", "b"]);
    }

    #[test]
    fn limit_zero_returns_no_rows_and_truncated_when_any_matched() {
        assert_eq!(run_history_fetch_limit(Some(0)), Some(1));
        let mut rows = vec!["a"];
        assert!(truncate_run_history_rows(&mut rows, Some(0)));
        assert!(rows.is_empty());
        let mut empty: Vec<&str> = Vec::new();
        assert!(!truncate_run_history_rows(&mut empty, Some(0)));
    }

    #[test]
    fn bg_coordinator_live_record_forwards_effort_and_effort_source() {
        let bg = boss_work_db::bg_coordinator::BgCoordinatorRecord::builder()
            .spawn_token("tok-bg")
            .generation_id("gen-1")
            .model("opus")
            .effort("high")
            .effort_source("coordinator_setting")
            .started_at(1_700_000_000)
            .build();
        let live = super::bg_coordinator_live_record(bg);
        assert_eq!(live.effort.as_deref(), Some("high"));
        assert_eq!(live.effort_source.as_deref(), Some("coordinator_setting"));
    }

    #[tokio::test]
    async fn interactive_and_background_coordinator_slices_persist_effort_value_and_source() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = boss_work_db::WorkDb::open(dir.path().join("state.db")).unwrap();
        let claude_config = dir.path().join("claude-config");
        let working_dir = dir.path().join("boss-session");
        let bg_working_dir = dir.path().join("bg-coordinator");
        std::fs::create_dir_all(&working_dir).unwrap();
        std::fs::create_dir_all(&bg_working_dir).unwrap();
        let projects_dir_for = |cwd: &std::path::Path| {
            let encoded: String = cwd
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            claude_config.join("projects").join(encoded)
        };
        let projects_dir = projects_dir_for(&working_dir);
        let bg_projects_dir = projects_dir_for(&bg_working_dir);
        std::fs::create_dir_all(&projects_dir).unwrap();
        std::fs::create_dir_all(&bg_projects_dir).unwrap();

        let line = concat!(
            r#"{"type":"assistant","timestamp":"2026-11-25T10:05:00Z","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":25,"cache_creation_input_tokens":0,"cache_read_input_tokens":500}}}"#,
            "\n",
        );
        std::fs::write(projects_dir.join("sess-interactive-default.jsonl"), line).unwrap();
        std::fs::write(bg_projects_dir.join("sess-bg-default.jsonl"), line).unwrap();

        let interactive_rec = boss_work_db::CoordinatorTmuxRecord::builder()
            .session_name("boss-coordinator")
            .spawn_token("tok-int")
            .spawn_state("created")
            .model("opus")
            .effort_source("driver_default")
            .spawned_at(1_795_514_000)
            .build();
        let bg_rec = super::bg_coordinator_live_record(
            boss_work_db::bg_coordinator::BgCoordinatorRecord::builder()
                .spawn_token("tok-bg")
                .generation_id("gen-1")
                .model("opus")
                .effort("medium")
                .effort_source("coordinator_default")
                .started_at(1_795_514_000)
                .build(),
        );

        let recorder = boss_engine_runtime::coordinator_usage::CoordinatorUsageRecorder::for_claude_transcripts();
        let ctx = boss_engine_runtime::coordinator_usage::CoordinatorUsageContext::builder()
            .working_directory(working_dir)
            .claude_config_dir(claude_config)
            .live_record(interactive_rec)
            .bg_working_directory(bg_working_dir)
            .bg_live_record(bg_rec)
            .now_epoch_s(1_795_520_000)
            .build();
        assert_eq!(recorder.sync(&db, &ctx).await.unwrap(), 2);

        let conn = db.connect().unwrap();
        let slice_effort = |session_id: &str| -> (Option<String>, Option<String>) {
            conn.query_row(
                "SELECT effort_value, effort_source FROM coordinator_usage_slices WHERE session_id = ?1",
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        let state_effort = |session_id: &str| -> (Option<String>, Option<String>) {
            conn.query_row(
                "SELECT effort_value, effort_source FROM coordinator_usage_capture_state WHERE session_id = ?1",
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(
            slice_effort("sess-interactive-default"),
            (Some("default".to_owned()), Some("driver_default".to_owned()))
        );
        assert_eq!(
            state_effort("sess-interactive-default"),
            (Some("default".to_owned()), Some("driver_default".to_owned()))
        );
        assert_eq!(
            slice_effort("sess-bg-default"),
            (Some("medium".to_owned()), Some("coordinator_default".to_owned()))
        );
        assert_eq!(
            state_effort("sess-bg-default"),
            (Some("medium".to_owned()), Some("coordinator_default".to_owned()))
        );
    }
}
