//! Runtime observations supplied to reporting handlers.
use super::*;
use boss_engine_runtime::coordinator_tmux::CoordinatorInstanceId;

const COORDINATOR_USAGE_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(2);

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
        let registry_instance_ids = self
            .coordinator
            .chat
            .lock()
            .expect("coordinator_chat lock")
            .instance_ids();
        let records = boss_work_db::db_diagnostics::spawn_blocking(move || {
            let interactive = db.coordinator_tmux_record().ok().flatten();
            let (bg_live, bg_retired) = bg_coordinator_usage_records(db.bg_coordinator_record().ok().flatten());
            let mut secondary_ids: std::collections::BTreeSet<String> = registry_instance_ids
                .into_iter()
                .filter(|id| id != boss_work_db::MAIN_COORDINATOR_INSTANCE_ID)
                .collect();
            if let Ok(persisted) = db.list_coordinator_instance_ids() {
                secondary_ids.extend(
                    persisted
                        .into_iter()
                        .filter(|id| id != boss_work_db::MAIN_COORDINATOR_INSTANCE_ID),
                );
            }
            let secondary_records: Vec<(String, Option<boss_work_db::CoordinatorTmuxRecord>)> = secondary_ids
                .into_iter()
                .map(|instance_id| {
                    let record = db.coordinator_tmux_record_for_instance(&instance_id).ok().flatten();
                    (instance_id, record)
                })
                .collect();
            (interactive, bg_live, bg_retired, secondary_records)
        })
        .await
        .ok();
        let (live_record, bg_live_record, bg_retired_record, secondary_records) =
            records.unwrap_or((None, None, None, Vec::new()));
        let secondary_sources = self.build_secondary_coordinator_usage_sources(secondary_records);
        if secondary_sources.is_empty()
            && !should_sync_coordinator_usage(
                working_directory.as_deref(),
                live_record.is_some(),
                bg_working_directory.as_deref(),
                bg_live_record.is_some() || bg_retired_record.is_some(),
            )
        {
            return;
        }
        // Arms come from the live tmux record written at spawn. A transcript
        // with no matching launch stays unrecorded; live flags are not sampled.
        let context = boss_engine_runtime::coordinator_usage::CoordinatorUsageContext::builder()
            .maybe_chat_store_root(self.coordinator_chat_store_root())
            .codex_capture_enabled(codex_usage)
            .maybe_working_directory(working_directory)
            .maybe_live_record(live_record)
            .secondary_sources(secondary_sources)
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

    /// Transcript inputs for every `device:<id>` coordinator instance, whose
    /// working directory and generation store are separate from main's.
    /// Records are preloaded inside `spawn_blocking` so this performs no SQLite I/O.
    fn build_secondary_coordinator_usage_sources(
        &self,
        secondary_records: Vec<(String, Option<boss_work_db::CoordinatorTmuxRecord>)>,
    ) -> Vec<boss_engine_runtime::coordinator_usage::InteractiveUsageSource> {
        secondary_records
            .into_iter()
            .filter_map(|(instance_id, record)| {
                let id = CoordinatorInstanceId::parse(&instance_id).ok()?;
                let paths = self.coordinator_instance_paths(&id).ok()?;
                Some(
                    boss_engine_runtime::coordinator_usage::InteractiveUsageSource::builder()
                        .working_directory(paths.working_directory)
                        .maybe_live_record(record)
                        .maybe_chat_store_root(self.coordinator_chat_store_root_for_instance(&instance_id))
                        .build(),
                )
            })
            .collect()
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

#[cfg(test)]
mod tests {
    use super::super::tests::{make_session_sink, test_server_state};
    use super::*;

    use boss_protocol::{WorkItemHistoryEventKind, WorkItemHistoryLinkKind};

    async fn run_history_request(state: &Arc<ServerState>, req: FrontendRequest) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .request_id("req_hist")
            .session_id("sess_hist")
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build();
        dispatch::dispatch_request(ctx, req, false).await;
        sink.close();
        sink.next().await.expect("expected one response event").payload
    }
    #[tokio::test]
    async fn unified_history_includes_family_pr_guide_views_and_cost() {
        let (state, _dir) = test_server_state();
        let conn = state.work_db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products (id, name, slug, status, created_at, updated_at)
               VALUES ('p1', 'Mono', 'mono', 'active', '1790000000', '1790000000');
             INSERT INTO tasks (id, short_id, product_id, kind, name, status, created_at, updated_at, created_via)
               VALUES ('wrk_root', 101, 'p1', 'task', 'Unified history', 'active', '1790000000', '1790000000', 'cli');
             UPDATE tasks
               SET pr_url = 'https://github.com/spinyfin/mono/pull/777',
                   pr_head_sha = 'deadbeef12345678',
                   ci_required_state = 'passed',
                   status = 'in_review'
               WHERE id = 'wrk_root';
             INSERT INTO tasks (id, short_id, product_id, kind, parent_task_id, name, status, created_at, updated_at, completed_at, created_via)
               VALUES ('wrk_rev', 102, 'p1', 'revision', 'wrk_root', 'Fix lint', 'done', '1790000500', '1790000900', '1790000900', 'review');
             INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, started_at, finished_at, driver, model, run_done_outcome)
               VALUES ('exec_1', 'wrk_root', 'task_implementation', 'completed', 'u', '1790000100', '1790000100', '1790000400', 'claude', 'claude-sonnet-5-5', 'delivered');
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at, started_at, finished_at, model, transcript_path, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens)
               VALUES ('run_1', 'exec_1', 'w1', 'completed', '1790000100', '1790000100', '1790000400', 'claude-sonnet-5-5', '/tmp/run1.jsonl', 500000, 50000, 0, 0);
             INSERT INTO pr_review_guide_source_series (id, root_task_id, canonical_pr_url, latest_observation_sequence, created_at, updated_at)
               VALUES ('series_1', 'wrk_root', 'https://github.com/spinyfin/mono/pull/777', 1, '1790000450', '1790000450');
             INSERT INTO pr_review_guide_source_comparisons (id, series_id, observation_sequence, observed_base_sha, merge_base_sha, head_sha, trigger, packet_hash, complete, captured_at)
               VALUES ('comp_1', 'series_1', 1, 'base', 'base', 'deadbeef12345678', 'creation', 'hash', 1, '1790000450');
             INSERT INTO pr_review_guide_attempts (id, series_id, comparison_id, request_epoch, ordinal, status, prompt_version, driver, model, created_at, finished_at)
               VALUES ('att_1', 'series_1', 'comp_1', 1, 1, 'completed', 'v1', 'claude', 'claude-sonnet-5-5', '1790000450', '1790000480');
             INSERT INTO pr_review_guide_versions (id, series_id, comparison_id, attempt_id, markdown, raw_output, content_hash, prompt_version, generated_at)
               VALUES ('rgv_1', 'series_1', 'comp_1', 'att_1', '# Guide', '# Guide', 'ch1', 'v1', '1790000480');",
        )
        .unwrap();
        drop(conn);

        // Opening the review guide records a durable review_guide_viewed observation.
        let guide_reply = run_history_request(
            &state,
            FrontendRequest::GetReviewGuideContent {
                version_id: "rgv_1".to_owned(),
                on_open: true,
            },
        )
        .await;
        assert!(matches!(guide_reply, FrontendEvent::ReviewGuideContent { .. }));

        // Querying by the revision ID returns the unified family history rooted at wrk_root.
        let reply = run_history_request(
            &state,
            FrontendRequest::GetWorkItemHistory {
                work_item_id: "wrk_rev".to_owned(),
                estimate_usd: true,
            },
        )
        .await;
        let FrontendEvent::WorkItemHistory { history } = reply else {
            panic!("expected WorkItemHistory, got {reply:?}");
        };
        assert_eq!(history.work_item_id, "wrk_rev");
        assert_eq!(history.root_work_item_id, "wrk_root");
        assert_eq!(
            history.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/777")
        );
        assert_eq!(history.summary.run_count, 1);
        assert_eq!(history.summary.revision_count, 1);
        assert_eq!(history.summary.cost.revisions_included, 1);
        assert_eq!(history.summary.cost.overall.total_tokens, 550_000);
        assert!(history.summary.cost.overall.estimated_usd.is_some());

        let has_kind = |k: WorkItemHistoryEventKind| history.events.iter().any(|e| e.kind == k);
        assert!(has_kind(WorkItemHistoryEventKind::WorkItemCreated));
        assert!(has_kind(WorkItemHistoryEventKind::RunStarted));
        assert!(has_kind(WorkItemHistoryEventKind::RunFinished));
        assert!(has_kind(WorkItemHistoryEventKind::PrOpened));
        assert!(has_kind(WorkItemHistoryEventKind::PrHeadUpdated));
        assert!(has_kind(WorkItemHistoryEventKind::CiResult));
        assert!(has_kind(WorkItemHistoryEventKind::RevisionCreated));
        assert!(has_kind(WorkItemHistoryEventKind::RevisionDelivered));
        assert!(has_kind(WorkItemHistoryEventKind::ReviewGuideGenerated));
        let viewed = history
            .events
            .iter()
            .find(|e| e.kind == WorkItemHistoryEventKind::ReviewGuideViewed)
            .expect("review guide view observation must be recorded");
        assert!(
            viewed
                .links
                .iter()
                .any(|l| l.kind == WorkItemHistoryLinkKind::ReviewGuide && l.target == "rgv_1")
        );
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
            let FrontendRequest::GetTokenUsageRows(mut rows) =
                FrontendRequest::GetTokenUsageRows(boss_protocol::TokenUsageRowsRequest {
                    time_zone: None,
                    since_epoch_s: 1_000,
                    until_epoch_s: 9_000,
                    filters: vec![],
                    group_by: vec![],
                    experiment: None,
                    roll_up_revisions: true,
                    estimate_usd: false,
                    page: None,
                })
            else {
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
            let sink = make_session_sink();
            let ctx = Dispatch::builder()
                .server_state(state.clone())
                .work_db(state.work_db.clone())
                .sink(sink.clone())
                .session_id("usage")
                .request_id("req-paged")
                .recv_instant(Instant::now())
                .decode_ms(0.0)
                .build();
            dispatch::dispatch_request(ctx, paged(), false).await;
            let payload = sink.next().await.unwrap().payload;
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

        let config_dir =
            boss_engine_utils::claude_config_dir().expect("test environment must set HOME or CLAUDE_CONFIG_DIR");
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
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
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
