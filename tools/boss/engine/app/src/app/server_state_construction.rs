//! Building the engine's `ServerState`: opening the work database, applying
//! feature flags and settings, wiring the coordinator and its collaborators,
//! and restoring persisted dispatch state.

use super::*;

impl ServerState {
    /// Construct `ServerState` with optional collaborator overrides.
    /// Production (via [`server::serve_with_overrides`]) passes
    /// [`ServerStateOverrides::default`] and gets the real
    /// `CommandMergeProbe` (shell out to `gh`), `boss_trunk_auth::TrunkTokenStore`
    /// (OS keychain), a `TrunkClient` built from that same store,
    /// `CommandDirectMergeExecutor`, `CommandCubeClient`, `PaneSpawnRunner`,
    /// and a fresh [`WorkerRegistry`]. Tests inject fakes — see
    /// `MergeProbe`'s doc comment ("test doubles can stub it directly"),
    /// `trunk_auth::TrunkTokenSource`, `boss_trunk_client::TrunkClient::new`
    /// (point `CallConfig::base_url` at a `wiremock::MockServer`),
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsCube`] /
    /// [`boss_engine_runtime::test_support::AlwaysSucceedsRunner`] to claim without a
    /// real cube/pane, or a cloned registry so a subprocess `boss propose`
    /// can be attributed as a live worker.
    pub(in crate::app) fn new_arc_with_credentials(
        cfg: Arc<RuntimeConfig>,
        app_pid: Option<libc::pid_t>,
        control_token: Option<Arc<String>>,
        overrides: ServerStateOverrides,
        credentials: Credentials,
    ) -> Result<Arc<Self>> {
        let ServerStateOverrides {
            work_db: work_db_override,
            design_docs: design_docs_override,
            pr_diff: pr_diff_override,
            pr_file_contents: pr_file_contents_override,
            pr_file_source: pr_file_source_override,
            read_admission: read_admission_override,
            live_read_admission: live_read_admission_override,
            run_cost_capture: run_cost_capture_override,
            driver_quota: driver_quota_override,
            guidance_fetches: guidance_fetches_override,
            org_recheck: org_recheck_override,
            merge_probe: merge_probe_override,
            ci_log_reader: ci_log_reader_override,
            trunk_token_store: trunk_token_store_override,
            trunk_client: trunk_client_override,
            direct_merge_executor: direct_merge_executor_override,
            cube_client: cube_client_override,
            execution_runner: execution_runner_override,
            host_adapter_provider: host_adapter_provider_override,
            worker_registry: worker_registry_override,
            branch_verifier: branch_verifier_override,
            workspace_diff_verifier: workspace_diff_verifier_override,
            source_packet_collector: source_packet_collector_override,
            pr_detector: pr_detector_override,
            pr_state_checker: pr_state_checker_override,
            coordinator_handoff_timeout: coordinator_handoff_timeout_override,
            coordinator_handoff_delivery: coordinator_handoff_delivery_override,
            coordinator_chat_delivery_timeout: coordinator_chat_delivery_timeout_override,
            tmux: tmux_override,
            coordinator_tmux: coordinator_tmux_override,
            coordinator_working_directory: coordinator_working_directory_override,
            coordinator_usage_recorder: coordinator_usage_recorder_override,
            skip_hub_installation,
            boss_event_stable_bin_dir,
            utility_model: utility_model_override,
            propose_agent_program,
            feature_flag_registries: feature_flag_registries_override,
            capture_runtime: capture_runtime_override,
        } = overrides;
        // Constructed here (rather than left to `ServerState::builder`'s
        // default) so it can be injected into `work_db` via
        // `with_event_bus` below — without that, `WorkDb`'s state-transition
        // publishers (e.g. `Event::HostDisabled` from `WorkDb::set_host_enabled`
        // in `work/host_storage.rs`) and `ServerState`'s subscribers (e.g.
        // `host_reconcile`) would sit on two disjoint bus instances and no
        // event would ever reach a subscriber.
        let mut timeline = boss_engine_runtime::startup_timing::StartupTimeline::begin("server_state");
        let event_bus = Arc::new(EventBus::new());
        // Engine counter-metrics registry. Built up front so it can be cloned
        // into ServerState and handed to WorkDb (persona overflow counter); the
        // registry is plumbed explicitly rather than stashed in a global per
        // the framework design. `init_all` runs further down once the
        // Arc<ServerState> is in hand so a duplicate registration panics
        // during this boot path instead of inside the first increment.
        let metrics_registry = Arc::new(boss_metrics::Registry::new());
        let work_db = match work_db_override {
            Some(db) => db,
            None => WorkDb::open(cfg.work.db_path.clone())?,
        };
        let work_db = Arc::new(
            work_db
                .with_event_bus(event_bus.clone())
                .with_pr_state_checker(
                    pr_state_checker_override
                        .clone()
                        .unwrap_or_else(|| Arc::new(GhPrStateChecker)),
                )
                .with_review_pool_size(cfg.work.review_pool_size)
                .with_persona_metrics(metrics_registry.clone())
                .with_token_generator(std::sync::Arc::new(boss_engine_runtime::engine_control::generate_token))
                .with_engine_build_identity(boss_engine_runtime::build_info::build_identity()),
        );
        timeline.mark("work_db_open");
        // Attach before any other subsystem can write through this handle:
        // the projection must observe every write that changes a snapshot
        // input. Failure is fatal because a snapshot would otherwise serve
        // stale inputs with no way to notice.
        let live_worker_board_projection = live_worker_board_projection::LiveWorkerBoardProjection::default();
        live_worker_board_projection.attach(&work_db)?;
        let anthropic_api_key = cfg.anthropic_api_key();
        // A cube that cannot resolve is a distinct, loud failure: log it and
        // surface it in the health report rather than letting it masquerade
        // as an unrelated missing setting.
        let cube_resolution_error = cfg.agent().err().map(|error| format!("{error:#}"));
        if let Some(error) = &cube_resolution_error {
            tracing::error!(%error, "cube command could not be resolved; worker dispatch will fail");
        }
        timeline.mark("agent_config");
        // Engine build identity, logged once at startup so the user
        // can grep `live_status:` and confirm which binary is live.
        //
        // `build_info::init()` here is load-bearing: it pins the
        // binary fingerprint to the engine's on-disk bytes *as they
        // exist right now*, before any installer can replace the file
        // out from under us. Without it, the OnceLock would populate
        // on the first GetEngineVersion query, hashing whatever bytes
        // happen to be on disk at that moment — and if Boss.app was
        // updated while the engine was still running, those are the
        // *new* bytes. The macOS app would see "fingerprint matches
        // bundled engine" and silently attach to the stale engine
        // instead of triggering the version-mismatch restart.
        // See `build_info::binary_fingerprint` doc comment.
        boss_engine_runtime::build_info::init();
        timeline.mark("build_info_init");
        tracing::info!(
            engine_version = boss_engine_runtime::build_info::version(),
            engine_build_sha = boss_engine_runtime::build_info::git_sha(),
            engine_build_dirty = boss_engine_runtime::build_info::git_dirty(),
            engine_build_time = boss_engine_runtime::build_info::build_time(),
            engine_binary_fingerprint = boss_engine_runtime::build_info::binary_fingerprint(),
            "live_status: engine starting (build identity)",
        );
        launch_environment::log_launch_environment();
        // Phase 3 of distributed-agent-execution: sweep stale
        // OpenSSH ControlMaster sockets left behind by a previous
        // engine run that crashed before `SshTransport::close`. Per
        // the design's "Risks and Open Questions": this sweep is
        // non-negotiable — without it, a stale socket file can
        // prevent the next dispatch from binding a fresh master.
        if let Some(dir) = boss_ssh_transport::default_control_socket_dir() {
            match boss_ssh_transport::sweep_stale_control_sockets(&dir) {
                Ok(n) if n > 0 => {
                    tracing::info!(
                        swept = n,
                        dir = %dir.display(),
                        "engine startup: swept stale ssh control sockets",
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        dir = %dir.display(),
                        "engine startup: ssh control-socket sweep failed (non-fatal)",
                    );
                }
            }
        }
        let worker_pool = WorkerPool::new(cfg.work.worker_pool_size);
        let automation_pool = WorkerPool::new_automation(cfg.work.automation_pool_size);
        let review_pool = WorkerPool::new_review(cfg.work.review_pool_size);
        let progression_pool = WorkerPool::new_progression(cfg.work.progression.effective_pool_size());
        // Capture clamped pool sizes before they move into the coordinator so
        // we can embed them into ServerState and push EnginePoolConfig to the
        // macOS app on every RegisterAppSession.
        let worker_pool_size = cfg.work.worker_pool_size as u8;
        let automation_pool_size = cfg.work.automation_pool_size as u8;
        let review_pool_size = cfg.work.review_pool_size as u8;
        let topic_broker = Arc::new(TopicBroker::default());
        let work_revision = Arc::new(AtomicU64::new(0));
        let publisher_impl = Arc::new(
            BrokerExecutionPublisher::builder()
                .work_db(work_db.clone())
                .event_bus(event_bus.clone())
                .topic_broker(topic_broker.clone())
                .work_revision(work_revision.clone())
                .metrics(metrics_registry.clone())
                .build(),
        );
        let publisher: Arc<dyn ExecutionPublisher> = publisher_impl.clone();
        let lifecycle: Arc<dyn LifecycleServices> =
            boss_engine_runtime::lifecycle_adapter::CoreLifecycleServices::new(work_db.clone());
        let pr_detector: Arc<dyn PrDetector> =
            pr_detector_override.unwrap_or_else(|| Arc::new(CommandPrDetector::new()));
        // The pane releaser and probe queuer both need a Weak<ServerState>
        // to call back into ServerState methods, so they're late-bound
        // after the Arc<ServerState> exists. Same pattern as
        // `PaneSpawnRunner` below.
        let pane_releaser = Arc::new(ServerStatePaneReleaser::default());
        let probe_queuer = Arc::new(ServerStateProbeQueuer::default());
        let background = BackgroundState::new();

        // Resolve the Boss state root early — both the feature-flags
        // store (loaded below, before the completion handler is
        // built) and the dispatch-event sink (set up further down)
        // land next to `state.db` under the same root. Empty parent
        // (test configs with `:memory:` for the DB path) falls back
        // to `cwd` so test artifacts stay co-located.
        let state_root: PathBuf = cfg
            .work
            .db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cfg.work.cwd.clone());

        // Load the feature-flags store from disk. A missing or unreadable file is
        // logged but does not block startup: flags fall back to registry defaults,
        // as on a fresh install. Persist failures in `set` are caught by the RPC handler.
        let flags_path = boss_feature_flags::FeatureFlagsStore::default_path(&state_root);
        let feature_flags = Arc::new(match feature_flag_registries_override {
            Some((flags, experiments)) => {
                boss_feature_flags::FeatureFlagsStore::with_registries(flags_path, flags, experiments)
            }
            None => boss_feature_flags::FeatureFlagsStore::new(flags_path),
        });
        if let Err(err) = feature_flags.load() {
            tracing::warn!(
                ?err,
                path = %feature_flags.path().display(),
                "feature-flags: load failed; falling back to registry defaults",
            );
        }
        // Resolve the engine's own inference provider once, here. Every call
        // it resolves is recorded in the utility-call usage ledger, which is
        // why this waits for the feature flags. Process-wide installation
        // (`boss_engine_utility_model::install`) happens in
        // `server::serve_with_overrides` rather than here so throwaway test
        // `ServerState` instances do not permanently pin their `Arc<WorkDb>`
        // inside the global `OnceLock`.
        let utility_model = cfg.install_utility_model(utility_model_override, |provider| {
            boss_engine_utility_usage::metered(provider, work_db.clone(), feature_flags.clone())
        });
        // One-time startup signal so the missing-credential case is
        // immediately visible in engine stderr — the chore calls out
        // that the summarizer used to drop this silently and the user
        // wants to confirm it's not the failure mode they're hitting.
        // Logged at `info` for the happy path so a `grep "live_status:"`
        // sweep still shows the engine made a decision. Asked of the
        // provider rather than of the raw env var, so an operator who has
        // pointed the summarizer somewhere else gets a truthful answer.
        match utility_model.resolve(boss_engine_utility_model::UtilityTask::LiveStatus) {
            Ok(call) => tracing::info!(
                provider = call.provider.as_str(),
                model = call.model.as_str(),
                "live_status: utility model resolved; summarizer enabled",
            ),
            Err(err) => tracing::error!(
                %err,
                "live_status: no utility-model credential — \
                 every summarizer call will return no_api_key and no \
                 worker will get a live_status sentence.",
            ),
        }
        work_db.set_driver_cli_admission_enabled(
            feature_flags.is_enabled(boss_feature_flags::DRIVER_CLI_ADMISSION_FLAG),
        )?;
        // Built after the flag store so every cube command it runs carries
        // the current fetch-coalescing kill switch.
        let cube_client: Arc<dyn CubeClient> = cube_client_override.unwrap_or_else(|| {
            Arc::new(
                CommandCubeClient::new(cfg.clone(), Arc::clone(&lifecycle))
                    .with_feature_flags(Arc::clone(&feature_flags)),
            )
        });
        // Homes can be provisioned before the first pane spawn refreshes this.
        boss_engine_driver::scoped_home::set_buildkite_cli_delegate_enabled(
            feature_flags.is_enabled(boss_feature_flags::SCOPED_HOME_BUILDKITE_CLI_FLAG),
        );
        boss_engine_driver::set_bedrock_opencode_acp_enabled(
            feature_flags
                .get(boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG)
                .unwrap_or(true),
        );
        boss_engine_driver::opencode::set_runtime_flags(&feature_flags);
        boss_engine_driver::set_restricted_posture_gate_enabled(
            feature_flags.is_enabled(boss_feature_flags::RESTRICTED_POSTURE_DRIVER_GATE_FLAG),
        );
        boss_engine_driver::codex::set_batched_command_results_enabled(
            feature_flags.is_enabled(boss_feature_flags::CODEX_BATCHED_COMMAND_RESULTS_FLAG),
        );
        boss_engine_driver::set_agy_helium_default_enabled(
            feature_flags
                .get(boss_feature_flags::AGY_HELIUM_DEFAULT_FLAG)
                .unwrap_or(true),
        );
        work_db.set_metadata(
            boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::COORDINATOR_THREAD_PER_REQUEST_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_OPENCODE_ACP_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_USAGE_CAPTURE_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::RECONCILE_FINAL_COST_CAPTURE_FLAG)
                .to_string(),
        )?;
        work_db.record_driver_cli_admission(boss_protocol::DRIVER_SLUG_BEDROCK, None)?;
        work_db
            .set_review_driver_recovery(feature_flags.is_enabled(boss_feature_flags::REVIEW_DRIVER_RECOVERY_FLAG))?;
        work_db.set_metadata(
            boss_feature_flags::REVIEW_CURRENT_PAIR_FALLBACK_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::REVIEW_CURRENT_PAIR_FALLBACK_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::REVIEW_BATCH_HEAD_FRESHNESS_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::REVIEW_BATCH_HEAD_FRESHNESS_FLAG)
                .to_string(),
        )?;
        work_db.set_light_review_agy_fallback(
            feature_flags.is_enabled(boss_feature_flags::LIGHT_REVIEW_AGY_FALLBACK_FLAG),
        )?;
        work_db.set_agy_credit_aware(feature_flags.is_enabled(boss_feature_flags::AGY_CREDIT_AWARE_FLAG))?;
        work_db.set_metadata(
            boss_feature_flags::HUMAN_ANSWER_GUARDS_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::HUMAN_ANSWER_GUARDS_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::HUMAN_GATE_QUESTION_GUARD_FLAG)
                .to_string(),
        )?;
        work_db.set_review_waiting_on_person_in_ready(
            feature_flags.is_enabled(boss_feature_flags::REVIEW_WAITING_ON_PERSON_IN_READY_FLAG),
        )?;
        work_db.set_human_prerequisite_answers(
            feature_flags.is_enabled(boss_feature_flags::HUMAN_PREREQUISITE_ANSWERS_FLAG),
        )?;
        work_db.set_review_quota_hold(feature_flags.is_enabled(boss_feature_flags::REVIEW_QUOTA_HOLD_FLAG))?;
        work_db.set_deferred_scope_classified_routing(
            feature_flags.is_enabled(boss_feature_flags::DEFERRED_SCOPE_CLASSIFIED_ROUTING_FLAG),
        )?;
        boss_engine_merge_poller::set_merge_mutation_rate_limit_guard_enabled(
            feature_flags.is_enabled(boss_feature_flags::MERGE_MUTATION_RATE_LIMIT_GUARD_FLAG),
        );
        merge_when_ready::set_merge_transient_retry_enabled(
            feature_flags.is_enabled(boss_feature_flags::MERGE_TRANSIENT_RETRY_FLAG),
        );
        boss_engine_merge_poller::set_sweep_enabled(
            feature_flags.is_enabled(boss_feature_flags::MERGE_POLLER_SWEEP_FLAG),
        );
        work_db.set_driver_credential_availability(
            feature_flags.is_enabled(boss_work_db::DRIVER_CREDENTIAL_AVAILABILITY_FLAG),
        )?;
        work_db.set_claude_credit_aware(feature_flags.is_enabled(boss_feature_flags::CLAUDE_CREDIT_AWARE_FLAG))?;
        work_db.set_codex_credit_aware(feature_flags.is_enabled(boss_feature_flags::CODEX_CREDIT_AWARE_FLAG))?;
        work_db.set_usage_credit_refusal_recovery(
            feature_flags.is_enabled(boss_feature_flags::USAGE_CREDIT_REFUSAL_RECOVERY_FLAG),
        )?;
        work_db.set_driver_short_window_pacing(
            feature_flags.is_enabled(boss_feature_flags::DRIVER_SHORT_WINDOW_PACING_FLAG),
        )?;
        work_db
            .set_bedrock_concurrency_cap(feature_flags.is_enabled(boss_feature_flags::BEDROCK_CONCURRENCY_CAP_FLAG))?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG)
                .to_string(),
        )?;
        work_db.set_bedrock_monthly_budget_enforcement(
            feature_flags.is_enabled(boss_feature_flags::BEDROCK_MONTHLY_BUDGET_FLAG),
        )?;
        work_db.set_bedrock_adaptive_concurrency(
            feature_flags.is_enabled(boss_feature_flags::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_THROTTLE_TELEMETRY_FLAG)
                .to_string(),
        )?;
        for flag in [
            boss_feature_flags::CI_RETRY_REQUIRES_REPAIR_FLAG,
            boss_feature_flags::TERMINAL_RUN_CLOSURE_FLAG,
        ] {
            work_db.set_metadata(flag, &feature_flags.is_enabled(flag).to_string())?;
        }
        work_db.repair_terminal_run_rows()?;
        work_db.set_metadata(
            boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BEDROCK_OPENCODE_TRIAL_5PCT_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::UNPIN_AUTOMATION_TRIAGE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::UNPIN_AUTOMATION_TRIAGE_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::ZERO_SHARE_CAPABILITY_FALLBACK_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::ZERO_SHARE_CAPABILITY_FALLBACK_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::TRAFFIC_SPLIT_HOST_CAPABILITY_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::RESOLVE_COMMENTS_ON_REVIEW_RELEASE_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::MERGE_INTENT_SCOPE_HOLD_VETO_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::BG_COORDINATOR_CROSS_PRODUCT_EDGE_REMOVAL_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::SPLIT_PREREQUISITE_RESUME_FLAG)
                .to_string(),
        )?;
        for flag in [
            boss_feature_flags::COORDINATOR_THREAD_TOPIC_GROUPING_FLAG,
            boss_feature_flags::ACTIVITY_EVENTS_FLAG,
        ] {
            work_db.set_metadata(flag, &feature_flags.is_enabled(flag).to_string())?;
        }
        work_db.set_cross_product_dependencies_enabled(
            feature_flags.is_enabled(boss_feature_flags::CROSS_PRODUCT_DEPENDENCIES_FLAG),
        )?;
        work_db.set_bg_cross_product_creation_enabled(
            feature_flags.is_enabled(boss_feature_flags::BG_CROSS_PRODUCT_CREATION_FLAG),
        )?;
        match work_db.backfill_released_revision_comments() {
            Ok(resolved) if resolved > 0 => {
                tracing::info!(resolved, "startup: resolved comments on already-released revisions");
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "startup: failed to resolve comments on already-released revisions",
                );
            }
        }
        work_db.set_review_guide_doc_only_files(feature_flags.is_enabled("review_guide_doc_only_files"))?;
        work_db.set_doc_link_doc_only_prs(feature_flags.is_enabled(boss_feature_flags::DOC_LINK_DOC_ONLY_PRS_FLAG))?;
        work_db.set_review_skip_settlement(feature_flags.is_enabled("review_skip_settlement"))?;
        work_db.set_merge_review_standing_request_readmission(
            feature_flags.is_enabled(boss_feature_flags::MERGE_REVIEW_STANDING_REQUEST_READMISSION_FLAG),
        )?;
        work_db.set_merge_request_current_head_review(
            feature_flags.is_enabled(boss_feature_flags::MERGE_REQUEST_CURRENT_HEAD_REVIEW_FLAG),
        )?;
        work_db.set_merge_request_end_withdraws_submission(
            feature_flags.is_enabled(boss_feature_flags::MERGE_REQUEST_END_WITHDRAWS_SUBMISSION_FLAG),
        )?;
        work_db.set_review_fix_hold_withdraws_trunk_submission(
            feature_flags.is_enabled(boss_feature_flags::REVIEW_FIX_HOLD_WITHDRAWS_TRUNK_SUBMISSION_FLAG),
        )?;
        work_db.set_merge_intent_end_reconciliation(
            feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_END_RECONCILIATION_FLAG),
        )?;
        work_db.set_merge_intent_durable_repair_evidence(
            feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_DURABLE_REPAIR_EVIDENCE_FLAG),
        )?;
        work_db.set_merge_intent_review_fix_settlement(
            feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_REVIEW_FIX_SETTLEMENT_FLAG),
        )?;
        work_db.set_merge_conflict_engine_owned(
            feature_flags.is_enabled(boss_feature_flags::MERGE_CONFLICT_ENGINE_OWNED_FLAG),
        )?;
        work_db.set_bg_coordinator_resume_answers(
            feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_RESUME_ANSWERS_FLAG),
        )?;
        work_db.set_bg_coordinator_resume_question_repair(
            feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_RESUME_QUESTION_REPAIR_FLAG),
        )?;
        work_db.set_owner_question_placement(
            feature_flags.is_enabled(boss_feature_flags::OWNER_QUESTION_PLACEMENT_FLAG),
        )?;
        work_db.set_forwarded_question_rewrites(
            feature_flags.is_enabled(boss_feature_flags::FORWARDED_QUESTION_REWRITES_FLAG),
        )?;
        work_db
            .set_forwarded_card_decision(feature_flags.is_enabled(boss_feature_flags::FORWARDED_CARD_DECISION_FLAG))?;
        work_db.set_gatekeeper_closed_item_card_guard(
            feature_flags.is_enabled(boss_feature_flags::GATEKEEPER_CLOSED_ITEM_CARD_GUARD_FLAG),
        )?;
        work_db.set_gatekeeper_card_effect_guard(
            feature_flags.is_enabled(boss_feature_flags::GATEKEEPER_CARD_EFFECT_GUARD_FLAG),
        )?;
        work_db.set_bg_coordinator_infra_ci_rerun(
            feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_INFRA_CI_RERUN_FLAG),
        )?;
        work_db
            .set_owner_approved_ci_rerun(feature_flags.is_enabled(boss_feature_flags::OWNER_APPROVED_CI_RERUN_FLAG))?;
        work_db.set_gatekeeper_over_limit_split_guard(
            feature_flags.is_enabled(boss_feature_flags::GATEKEEPER_OVER_LIMIT_SPLIT_GUARD_FLAG),
        )?;
        work_db.set_churn_guard_ignores_accepted_splits(
            feature_flags.is_enabled(boss_feature_flags::CHURN_GUARD_IGNORES_ACCEPTED_SPLITS_FLAG),
        )?;
        work_db.set_merge_intent_board(feature_flags.is_enabled(boss_feature_flags::MERGE_INTENT_BOARD_FLAG))?;
        work_db.set_merge_running_repair_cards(
            feature_flags.is_enabled(boss_feature_flags::MERGE_RUNNING_REPAIR_CARDS_FLAG),
        )?;
        work_db.set_reconcile_parent_on_active_revision(
            feature_flags.is_enabled(boss_feature_flags::RECONCILE_PARENT_ON_ACTIVE_REVISION_FLAG),
        )?;
        work_db.set_metadata(
            boss_feature_flags::DESIGN_PLAN_ANSWER_RESTART_FLAG,
            &feature_flags
                .is_enabled(boss_feature_flags::DESIGN_PLAN_ANSWER_RESTART_FLAG)
                .to_string(),
        )?;
        work_db.set_metadata(
            boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG,
            if feature_flags.is_enabled(boss_feature_flags::DECLARED_INCOMPLETE_DECISIONS_FLAG) {
                "true"
            } else {
                "false"
            },
        )?;
        work_db.set_metadata(
            boss_feature_flags::BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG,
            if feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_EVIDENCE_PARKING_POLICY_FLAG) {
                "true"
            } else {
                "false"
            },
        )?;
        work_db.set_bg_coordinator_workspace_retry(
            feature_flags.is_enabled(boss_feature_flags::BG_COORDINATOR_WORKSPACE_RETRY_FLAG),
        )?;
        engine_meta::mirror_project_plan_flags(&work_db, &feature_flags)?;
        match work_db.reset_zero_share_post_start_streaks(
            feature_flags.is_enabled(boss_feature_flags::ZERO_SHARE_FAILURE_STREAK_RESET_FLAG),
        ) {
            Ok(cleared) if cleared > 0 => {
                tracing::info!(
                    cleared,
                    "startup: cleared post-start failure streaks for zero-share drivers",
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    "startup: failed to clear post-start failure streaks for zero-share drivers",
                );
            }
        }
        work_db.set_cost_review_attribution_enabled(
            feature_flags.is_enabled(boss_feature_flags::COST_REVIEW_ATTRIBUTION_FLAG),
        )?;
        work_db.set_work_item_provenance_enabled(
            feature_flags.is_enabled(boss_feature_flags::WORK_ITEM_PROVENANCE_FLAG),
        )?;
        work_db.set_post_start_streak_intentional_outcomes(
            feature_flags.is_enabled(boss_feature_flags::POST_START_STREAK_INTENTIONAL_OUTCOMES_FLAG),
        )?;
        publisher_impl.set_feature_flags(feature_flags.clone());
        let feature_flags_for_handler = feature_flags.clone();
        let feature_flags_for_state = feature_flags.clone();

        // Load per-installation settings. A missing or unreadable file
        // falls back to registry defaults; ordinary parse failures are
        // logged but don't block startup. A leftover removed hosting-mode
        // key (see `settings::is_removed_tmux_hosting_error`) is the
        // exception: accepting it as a no-op would start workers under a
        // different ownership model than the file claims.
        let settings = Arc::new(boss_engine_runtime::settings::SettingsStore::new(
            boss_engine_runtime::settings::SettingsStore::default_path(&state_root),
        ));
        if let Err(err) = settings.load() {
            if boss_engine_runtime::settings::is_removed_tmux_hosting_error(&err) {
                return Err(err).with_context(|| {
                    format!(
                        "settings: refuse to start with removed key in {}",
                        settings.path().display()
                    )
                });
            }
            tracing::warn!(
                ?err,
                path = %settings.path().display(),
                "settings: load failed; falling back to registry defaults",
            );
        }
        // Log active (non-default) settings at startup so the operator
        // can diagnose unexpected worker behaviour (e.g. draft PRs).
        for snap in settings.snapshot_all() {
            if snap.enabled != snap.default_enabled {
                tracing::info!(
                    key = %snap.key,
                    enabled = snap.enabled,
                    "settings: active non-default setting at startup",
                );
            }
        }
        let settings_for_state = settings.clone();

        // Dispatch-event JSONL stream lands next to state.db / events.sock
        // under the same state root. Build it before the completion handler
        // so merge-triggered cancellation and ordinary dispatch share one
        // timeline sink.
        let dispatch_event_root: PathBuf = state_root.clone();
        // Shared by `ServerState` and by the remote-host adapter provider, so
        // a remote worker's `BOSS.md` read hits the same sha-keyed body cache.
        let design_docs = design_docs_override.unwrap_or_else(|| {
            Arc::new(boss_engine_design_docs::DesignDocsService::new(
                state_root.join(boss_engine_design_docs::BODY_CACHE_DIR_NAME),
            ))
        });
        let pr_diff = pr_diff_override.unwrap_or_else(|| Arc::new(boss_engine_pr_diff::PrDiffService::new()));
        let pr_file_contents = pr_file_contents_override
            .unwrap_or_else(|| Arc::new(boss_engine_pr_diff::PrFileContentsService::new(pr_diff.clone())));
        let pr_files = Arc::new(boss_engine_pr_diff::PrFileReader::with_source(
            pr_diff.clone(),
            pr_file_source_override.unwrap_or_else(|| Arc::new(boss_engine_pr_diff::GhPrFileSource)),
        ));
        let dispatch_events: Arc<dyn boss_dispatch_events::DispatchEventSink> =
            Arc::new(boss_dispatch_events::JsonlFileSink::new(dispatch_event_root.clone()));
        let metrics_for_state = metrics_registry.clone();
        let metrics_for_dispatcher = metrics_registry.clone();
        let metrics_for_completion = metrics_registry.clone();
        let metrics_for_coordinator = metrics_registry.clone();
        let pr_reconciler_kick = Arc::new(Notify::new());
        let pr_reconciler_kick_for_state = pr_reconciler_kick.clone();
        let shutdown_trigger = Arc::new(Notify::new());
        let shutdown_trigger_for_state = shutdown_trigger.clone();
        let control_token_for_state = control_token.clone();

        let mut tracker_registry = boss_engine_runtime::external_tracker::TrackerRegistry::new();
        tracker_registry
            .register(Arc::new(
                boss_engine_runtime::external_tracker::github::GitHubTracker::new(),
            ))
            .expect("github tracker is the only registered kind; duplicate is impossible");
        let tracker_registry = Arc::new(tracker_registry);
        let tracker_registry_for_state = tracker_registry.clone();

        // GitHub OAuth device-flow controller (single per-host: github.com).
        // Backed by the OS keychain; the forwarder spawned in `serve` restores
        // any persisted token at boot and pushes state transitions to the app.
        let github_credential_store = credentials.github;
        let (github_auth_controller, _github_auth_rx) = GitHubAuthController::with_store(
            DeviceFlow::production(github_auth::github_oauth_http_client()),
            Arc::new(KeychainTokenStore::from_shared(github_credential_store.clone())),
        );
        let github_auth_for_state = Arc::new(github_auth_controller);

        // Set/status and API reads share the injected storage. Policy still
        // reads the environment override before each API request.
        let trunk_store = Arc::new(boss_trunk_auth::TrunkTokenStore::from_shared(credentials.trunk));
        let trunk_token_store_for_state: Arc<dyn trunk_auth::TrunkTokenSource> =
            trunk_token_store_override.unwrap_or_else(|| trunk_store.clone());
        let trunk_client_for_state = trunk_client_override.unwrap_or_else(|| {
            boss_trunk_client::TrunkClient::new(trunk_store, boss_trunk_client::CallConfig::default())
        });

        let tracker_credential_resolver: Arc<
            dyn boss_engine_runtime::external_tracker::credentials::TrackerCredentialResolver,
        > = Arc::new(
            boss_engine_runtime::external_tracker::credentials::KeychainOAuthResolver::from_credential_store(
                github_credential_store,
            ),
        );
        let ci_probe: Arc<dyn MergeProbe> = merge_probe_override
            .unwrap_or_else(|| Arc::new(CommandMergeProbe::new().with_feature_flags(feature_flags.clone())));
        let merge_probe_for_state = ci_probe.clone();
        // An injected executor is the whole submission boundary: it stands in
        // for GitHub, so the freshness gate's GitHub reads do not run around it.
        // Draft hold wraps every executor so Merge on an unpublished engine
        // draft waits for publication instead of failing.
        let inner_merge_executor = direct_merge_executor_override.unwrap_or_else(|| {
            boss_engine_runtime::merge_freshness_wiring::gate_merge_submissions(
                Arc::new(merge_when_ready::CommandDirectMergeExecutor),
                boss_engine_runtime::merge_freshness_wiring::MergeFreshnessWiring::builder()
                    .work_db(work_db.clone())
                    .publisher(publisher.clone())
                    .cube_client(cube_client.clone())
                    .probe(ci_probe.clone())
                    .feature_flags(feature_flags.clone())
                    .settings(settings.clone())
                    .build(),
            )
        });
        let adoption_gate_flags = feature_flags.clone();
        let direct_merge_executor_for_state: Arc<dyn merge_when_ready::DirectMergeExecutor> =
            Arc::new(boss_engine_runtime::draft_merge_hold::DraftHoldingMergeExecutor::new(
                inner_merge_executor,
                work_db.clone(),
                Arc::new(move || {
                    adoption_gate_flags.is_enabled(boss_feature_flags::DRAFT_PR_ADOPTION_BRANCH_GATE_FLAG)
                }),
            ));

        // Create the live per-slot worker registry and the operator-hold
        // registry before the completion handler is built, so the
        // completion handler (background-children probe, idle-park hold
        // check), the coordinator's occupancy guard, and `ServerState` all
        // share the SAME instances.
        let live_worker_states = Arc::new(LiveWorkerStateRegistry::with_work_db(work_db.clone()));
        let live_worker_states_for_coordinator = live_worker_states.clone();
        let live_worker_states_for_completion = live_worker_states.clone();
        let hold_registry = Arc::new(boss_engine_completion::hold_registry::HoldRegistry::new());
        let hold_registry_for_state = hold_registry.clone();
        let wait_registry = Arc::new(boss_engine_completion::wait_registry::WaitRegistry::with_work_db(
            work_db.clone(),
        ));
        let wait_registry_for_state = wait_registry.clone();
        // Parked workers' activity folds in their own declared wait, so the
        // live-state registry reads the same registry `boss propose wait`
        // writes to.
        live_worker_states.set_wait_source(wait_registry.clone());
        // ONE teardown registry shared by the completion handler (which
        // marks a teardown in flight before it terminalizes an execution)
        // and `terminal_work_sweep` (which must not reclaim a marked pane).
        // Two instances would silently protect nothing — see
        // `boss_engine_completion::teardown_registry`.
        let teardown_registry = Arc::new(boss_engine_completion::teardown_registry::TeardownRegistry::new());
        let teardown_registry_for_state = teardown_registry.clone();
        let mut completion_handler_builder = WorkerCompletionHandler::new(
            work_db.clone(),
            pr_detector,
            cube_client.clone(),
            publisher.clone(),
            pane_releaser.clone(),
            probe_queuer.clone(),
            boss_engine_runtime::completion_adapters::completion_collaborators(),
        )
        .with_dispatch_events(dispatch_events.clone())
        .with_staged_pr_urls(background.staged_pr_urls.clone())
        .with_live_worker_states(live_worker_states_for_completion.clone())
        .with_recovery_liveness(boss_engine_runtime::completion_adapters::recovery_liveness(
            work_db.clone(),
            live_worker_states_for_completion.clone(),
        ))
        .with_staged_revision_pushes(background.staged_revision_pushes.clone())
        .with_staged_proposal_channel_errors(background.staged_proposal_channel_errors.clone())
        .with_staged_unobserved_commands(background.staged_unobserved_commands.clone())
        .with_feature_flags(feature_flags_for_handler)
        .with_merge_probe(ci_probe)
        .with_merge_queue_timeline(Arc::new(MergePollerQueueTimeline))
        .with_pr_poll_state_writer(Arc::new(MergePollerPrPollStateWriter::new(publisher.clone())))
        .with_metrics(metrics_for_completion)
        .with_max_review_cycles(cfg.work.max_review_cycles)
        .with_min_review_changed_lines(cfg.work.min_review_changed_lines)
        .with_enable_revision_triggered_reviews(cfg.work.enable_revision_triggered_reviews)
        .with_background_activity_probe(Arc::new(
            boss_engine_runtime::background_children::RegistryBackgroundActivityProbe::new(
                live_worker_states_for_completion.clone(),
            ),
        ))
        .with_hold_registry(hold_registry)
        .with_wait_registry(wait_registry)
        .with_teardown_registry(teardown_registry)
        .with_review_pool_size(cfg.work.review_pool_size);
        if let Some(branch_verifier) = branch_verifier_override {
            completion_handler_builder = completion_handler_builder.with_branch_verifier(branch_verifier);
        }
        if let Some(checker) = pr_state_checker_override.clone() {
            completion_handler_builder = completion_handler_builder.with_pr_state_checker(checker);
        }
        if let Some(verifier) = workspace_diff_verifier_override {
            completion_handler_builder = completion_handler_builder.with_workspace_diff_verifier(verifier);
        }
        if let Some(collector) = source_packet_collector_override {
            completion_handler_builder = completion_handler_builder.with_source_packet_collector(collector);
        }
        let completion_handler = Arc::new(completion_handler_builder);

        // Build PaneSpawnRunner up front, hand its Weak<ServerState>
        // pointer back via set_server_state once the Arc exists. The
        // runner needs to call into ServerState (send_to_app +
        // worker_registry) while ServerState owns the runner —
        // Arc::new_cyclic breaks the cycle.
        // When a fake is injected (tests only), there is no concrete
        // `PaneSpawnRunner` to late-bind `set_server_state` onto below —
        // the fake owns its own collaborators, if any.
        let (runner_for_coordinator, pane_runner_for_late_bind): (
            Arc<dyn ExecutionRunner>,
            Option<Arc<boss_engine_runtime::runner::PaneSpawnRunner>>,
        ) = match execution_runner_override {
            Some(runner) => (runner, None),
            None => {
                let pane_runner = Arc::new(
                    boss_engine_runtime::runner::PaneSpawnRunner::new_with_boss_event_stable_bin_dir(
                        cfg.clone(),
                        work_db.clone(),
                        feature_flags.clone(),
                        boss_event_stable_bin_dir,
                    ),
                );
                (pane_runner.clone(), Some(pane_runner))
            }
        };
        let cube_client_for_state = cube_client.clone();
        let publisher_for_state = publisher.clone();
        let sweep_host_for_state = Arc::new(
            boss_engine_runtime::merge_poller_adapters::CoreSweepHost::new(
                work_db.clone(),
                publisher.clone(),
                cube_client.clone(),
            )
            .with_merge_executor(direct_merge_executor_for_state.clone())
            .with_review_pool_size(cfg.work.review_pool_size)
            .with_feature_flags(feature_flags.clone()),
        );

        // The evidence blob store lands under the same root, next to
        // `state.db`, so an install's data is one directory.
        let attachment_state_root: PathBuf = state_root.clone();
        let dispatch_events_for_state = dispatch_events.clone();
        let dispatch_event_root_for_state = dispatch_event_root.clone();
        let ipc_logger = IpcLogger::new(&dispatch_event_root);

        let completion_handler_for_coordinator = completion_handler.clone();
        // Distributed-execution PR3 inputs for the SSH-capable host-adapter
        // provider: the engine's local events socket (target of each remote
        // run's reverse `ssh -R` forward), the engine-owned control-socket
        // dir, and a config handle. Resolved out here so the move-closure
        // below can consume them.
        let cfg_for_provider = cfg.clone();
        let design_docs_for_provider = design_docs.clone();
        let design_docs_for_state = design_docs;
        let remote_non_opus_auto_mode = settings.is_enabled("workers.non_opus_permission_mode");
        // The socket this engine actually bound (stamped on the config by
        // `serve`), not a fresh read of `$BOSS_EVENTS_SOCKET` — an isolated
        // fixture that re-resolved here would point every remote worker's
        // reverse forward at the production engine.
        let provider_events_socket = boss_engine_runtime::runner::bound_events_socket_path(&cfg);
        let provider_control_dir = boss_ssh_transport::default_control_socket_dir();
        let remote_pane_releaser = pane_releaser.clone();
        let spoke_installation = if skip_hub_installation {
            None
        } else {
            spoke_installation::prepare(work_db.as_ref().clone(), &cfg.work.hub)?
        };
        let hub_stream = spoke_installation.as_ref().map(|prepared| prepared.stream());
        let capture_enabled = feature_flags.is_enabled(boss_feature_flags::REMOTE_SCREENSHOT_CAPTURE_FLAG);
        let capture_for_state = capture::CaptureService::open(&state_root, capture_runtime_override, capture_enabled)
            .unwrap_or_else(|error| {
                tracing::error!(
                    error = %format!("{error:#}"),
                    "capture service initialization failed; engine will start with capture unavailable"
                );
                capture::CaptureService::unavailable(capture_enabled)
            });
        let server_state = Arc::new_cyclic(move |weak_self: &Weak<ServerState>| {
            let mut execution_coordinator_inner = ExecutionCoordinator::with_host_adapter_and_publisher(
                work_db.clone(),
                worker_pool,
                Arc::new(
                    LocalHostAdapter::new(cube_client, runner_for_coordinator)
                        .with_feature_flags(feature_flags.clone()),
                ),
                publisher,
                lifecycle,
            );
            let run_lifetime_flags = feature_flags.clone();
            execution_coordinator_inner
                .set_worker_run_lifetime(Arc::new(move || run_lifetime_flags.is_enabled("worker_run_lifetime")));
            execution_coordinator_inner.set_dispatch_events(dispatch_events);
            execution_coordinator_inner.set_metrics(metrics_for_coordinator);
            execution_coordinator_inner.set_live_worker_states(live_worker_states_for_coordinator.clone());
            // Explicitly seed the coordinator's single `EventBus` (design
            // doc: "One engine process, one bus") rather than letting it
            // fall through to its private `EventBus::new()` default. A
            // future producer living outside the coordinator reaches this
            // same bus via `ExecutionCoordinator::event_bus()` (through
            // `server_state.execution_coordinator`) instead of standing up
            // a second, unreachable one — see the boot-time wiring check in
            // `serve_with_merge_probe`.
            execution_coordinator_inner.set_event_bus(Arc::new(boss_event_bus::EventBus::new()));
            // Bounded merge_order dispatch stagger (direction 2, default off).
            // Already clamped to MAX_MERGE_ORDER_STAGGER_SECS at config load.
            execution_coordinator_inner.set_merge_order_stagger_secs(cfg.work.merge_order_stagger_secs);
            // DispatchReady bus routing (default off) — see
            // `config::DEFAULT_ENABLE_DISPATCH_READY_BUS`. `server.rs` spawns
            // the matching subscriber once the coordinator is behind its `Arc`.
            execution_coordinator_inner.set_enable_dispatch_ready_bus(cfg.work.enable_dispatch_ready_bus);
            execution_coordinator_inner.set_automation_pool(automation_pool);
            execution_coordinator_inner.set_review_pool(review_pool);
            execution_coordinator_inner.set_progression_pool(progression_pool);
            // The engine can start a checkout-free progression agent, so lift
            // the dispatcher's hold on `progression` rows. The real guard is the
            // default-off `progression_agents` feature flag: the sweep mints no
            // `progression` row unless it is on.
            execution_coordinator_inner.set_progression_spawn_enabled(true);
            // Wire the SHA-delta gate's run-start snapshot: when an
            // execution transitions to `running`, the completion
            // handler captures the bound chore PR's head SHA into
            // `work_executions.pr_head_before`.
            execution_coordinator_inner.set_execution_started_hook(completion_handler_for_coordinator.clone());
            // Wire automation preemption: when mainline work is ready and
            // every interactive slot is occupied, the
            // dispatcher reclaims a slot from a spilled automation run
            // through the completion handler's `force_release` — the same
            // pane-reap + cube-lease-release teardown `bossctl agents
            // stop` performs. Without this the coordinator keeps its inert
            // default and preemption never fires.
            execution_coordinator_inner.set_automation_preemptor(completion_handler_for_coordinator.clone());
            // Install the SSH-capable provider so the dispatch loop can
            // build a per-host adapter (local vs SSH-remote) for whichever
            // host the scheduler selects. `local` returns the coordinator's
            // own local adapter verbatim, so the common local-only path is
            // unchanged; remote hosts get an `SshHostAdapter` over a cached
            // ControlMaster. Skipped (default local-only provider retained)
            // only when no engine-owned control-socket dir resolves.
            if let Some(control_dir) = provider_control_dir {
                let local_adapter = execution_coordinator_inner.host_adapter();
                execution_coordinator_inner.set_host_adapter_provider(Arc::new(
                    boss_engine_runtime::host_adapter::SshHostAdapterProvider::new(
                        local_adapter,
                        work_db.clone(),
                        cfg_for_provider,
                        remote_non_opus_auto_mode,
                        provider_events_socket,
                        control_dir,
                        Some(live_worker_states_for_coordinator.clone()),
                    )
                    .with_feature_flags(feature_flags.clone())
                    .with_repo_guidance(Arc::new(
                        boss_engine_runtime::repo_boss_guidance::RepoBossGuidanceLoader::new(
                            design_docs_for_provider.clone(),
                            work_db.clone(),
                        ),
                    )),
                ));
            }
            if let Some(installation) = spoke_installation {
                execution_coordinator_inner.set_host_adapter_provider(installation.install(
                    execution_coordinator_inner.host_adapter_provider(),
                    live_worker_states.clone(),
                    feature_flags.clone(),
                ));
            }
            if let Some(provider) = host_adapter_provider_override {
                execution_coordinator_inner.set_host_adapter_provider(provider);
            }
            execution_coordinator_inner.set_remote_pane_releaser(remote_pane_releaser);
            let execution_coordinator = Arc::new(execution_coordinator_inner);
            completion_handler.set_host_adapter_provider(execution_coordinator.host_adapter_provider());
            sweep_host_for_state.set_host_adapter_provider(execution_coordinator.host_adapter_provider());

            ServerState::builder()
                .work_db(work_db)
                .agent_jsonl_progress_manager(Arc::new(
                    AgentJsonlProgressManager::new().with_metrics(metrics_registry.clone()),
                ))
                .tmux(TmuxState::new(&cfg.work, tmux_override))
                .background(background)
                .coordinator(CoordinatorState::new(
                    &cfg.work,
                    coordinator_handoff_timeout_override,
                    coordinator_handoff_delivery_override,
                    coordinator_chat_delivery_timeout_override,
                    coordinator_tmux_override,
                    coordinator_working_directory_override,
                    coordinator_usage_recorder_override,
                ))
                .execution_coordinator(execution_coordinator)
                .completion_handler(completion_handler)
                .cube_client(cube_client_for_state)
                .publisher(publisher_for_state)
                .merge_probe(merge_probe_for_state)
                .ci_observations(boss_observation_contracts::ci_observations::CiObservations::default())
                .ci_log_reader(ci_log_reader_override.unwrap_or_else(ci_jobs::default_ci_log_reader_factory))
                .direct_merge_executor(direct_merge_executor_for_state)
                .dispatch_events(dispatch_events_for_state)
                .dispatch_event_root(dispatch_event_root_for_state)
                .topic_broker(topic_broker)
                .attachment_store(boss_engine_attachments::AttachmentStore::under_state_root(
                    &attachment_state_root,
                ))
                .capture(capture_for_state)
                .event_bus(event_bus)
                .worker_registry(worker_registry_override.unwrap_or_else(|| {
                    WorkerRegistry::with_sleep_assertion(Arc::new(
                        boss_engine_runtime::sleep_assertion::SleepAssertionController::new(),
                    ))
                }))
                .live_worker_states(live_worker_states)
                .hold_registry(hold_registry_for_state)
                .wait_registry(wait_registry_for_state)
                .teardown_registry(teardown_registry_for_state)
                .spawn_health(Arc::new(
                    boss_engine_runtime::spawn_health::SpawnHealthTracker::new()
                        .with_breaker_enabled(cfg.work.enable_spawn_capability_breaker),
                ))
                .live_status_manager(Arc::new(LiveStatusManager::new()))
                .dispatcher_stats(Arc::new(DispatcherStats::new(metrics_for_dispatcher)))
                .transcript_path_cache(Arc::new(TranscriptPathCache::new()))
                .run_cost_capture(
                    run_cost_capture_override.unwrap_or_else(transcript_persist::run_cost_capture_for_app),
                )
                .read_admission(read_admission_override.unwrap_or_default())
                .maybe_live_read_admission(live_read_admission_override)
                .maybe_guidance_fetches(guidance_fetches_override)
                .maybe_org_recheck(org_recheck_override)
                .design_docs(design_docs_for_state)
                .pr_diff(pr_diff)
                .pr_files(pr_files)
                .pr_file_contents(pr_file_contents)
                .editorial_deny_tracker(Arc::new(boss_engine_runtime::editorial_hook::DenyTracker::new()))
                .maybe_anthropic_api_key(anthropic_api_key)
                .cube_resolution_error(Arc::new(std::sync::RwLock::new(cube_resolution_error)))
                .utility_model(utility_model)
                .maybe_propose_agent_program(propose_agent_program)
                .worker_pool_size(worker_pool_size)
                .automation_pool_size(automation_pool_size)
                .review_pool_size(review_pool_size)
                .syspolicyd_health(Arc::new(
                    boss_engine_runtime::syspolicyd_monitor::SyspolicydHealth::new(),
                ))
                .work_revision(work_revision)
                .live_worker_board_projection(live_worker_board_projection)
                .app_pid(StdMutex::new(app_pid))
                .boss_pid(StdMutex::new(None))
                .app_session(Arc::new(Mutex::new(None)))
                .ipc_logger(ipc_logger)
                .self_weak(weak_self.clone())
                .driver_quota(driver_quota_override.unwrap_or_else(|| {
                    Arc::new(
                            boss_engine_driver_quota::QuotaCache::new(
                                boss_engine_runtime::grok_quota_refresh::production_probes(
                                    feature_flags_for_state.clone(),
                                ),
                            )
                            .with_credential_probes(
                                boss_engine_runtime::grok_quota_refresh::production_credential_probes(),
                            ),
                        )
                }))
                .feature_flags(feature_flags_for_state)
                .capability_registry(Arc::new(boss_feature_flags::CapabilityRegistry::new()))
                .pr_state_checker(pr_state_checker_override.unwrap_or_else(|| Arc::new(GhPrStateChecker)))
                .settings(settings_for_state)
                .metrics(metrics_for_state)
                .pr_reconciler_kick(pr_reconciler_kick_for_state)
                .sweep_host(sweep_host_for_state)
                .unpark_reconciler(Arc::new(boss_engine_runtime::unpark_reconcile::UnparkReconciler::new(
                    boss_engine_runtime::unpark_reconcile::UnparkLimits::default(),
                )))
                .max_review_cycles(cfg.work.max_review_cycles)
                .tracker_registry(tracker_registry_for_state)
                .github_auth(github_auth_for_state)
                .trunk_token_store(trunk_token_store_for_state)
                .trunk_client(trunk_client_for_state)
                .tracker_credential_resolver(tracker_credential_resolver)
                .maybe_control_token(control_token_for_state)
                .shutdown_trigger(shutdown_trigger_for_state)
                .build()
        });

        // Register every binary-known counter / gauge handle before
        // any rehydrate or increment runs. `init_all` is empty in
        // phase 1; subsequent phases append one line per new
        // counter module so duplicate-name panics trip during this
        // boot path rather than at runtime (design §"Risks / open
        // questions" item 6).
        crate::metrics_init::init_all(&server_state.metrics);

        // Seed the in-memory registry from `state.db` so monotonic
        // counter totals span engine restarts. Failures are logged
        // and the registry is left at zero — better than refusing to
        // start because the metrics table is corrupted.
        if let Err(err) = boss_metrics::seed_from_db(&server_state.metrics, &server_state.work_db) {
            tracing::warn!(?err, "metrics: seed_from_db failed; starting from zeroed counters",);
        }
        // The GitHub API usage sink is installed later, on the async
        // server-startup path (see `crate::app::server`), not here: it
        // spawns a writer task, and this constructor also runs from
        // synchronous unit tests with no Tokio reactor.

        // Late-bind the runner to the Arc<ServerState>. Going through
        // the WorkerSpawner trait keeps the runner unaware of
        // ServerState's private fields.
        let weak_spawner: Weak<dyn boss_engine_runtime::spawn_flow::WorkerSpawner> =
            Arc::downgrade(&server_state) as Weak<dyn boss_engine_runtime::spawn_flow::WorkerSpawner>;
        if let Some(pane_runner) = pane_runner_for_late_bind {
            pane_runner.set_server_state(weak_spawner);
        }
        pane_releaser.set_server_state(Arc::downgrade(&server_state));
        probe_queuer.set_server_state(Arc::downgrade(&server_state));

        // Late-bind the scheduler kick into the publisher so the
        // conflict-detection path can wake the scheduler after inserting
        // a ready execution. The coordinator must exist before this is
        // called — hence the late bind.
        // Weak: the coordinator owns this publisher, so a strong handle is a cycle.
        let coord_for_kick = Arc::downgrade(&server_state.execution_coordinator);
        publisher_impl.set_kick(move || coord_for_kick.upgrade().iter().for_each(|c| c.kick()));
        let weak_for_queue = Arc::downgrade(&server_state);
        let queue_changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(state) = weak_for_queue.upgrade() {
                state.schedule_queued_dispatch_republish();
            }
        });
        let _ = server_state
            .background
            .queued_dispatch_changed
            .set(queue_changed.clone());
        publisher_impl.set_queue_changed(move || queue_changed());
        publisher_impl.set_thread_state(Arc::downgrade(&server_state));
        // Restore the dispatch focus set before the first scheduler kick, so
        // a restart never lets out-of-scope rows through while focus is on.
        // It also precedes the queue-order seed below: the stored order is
        // classified under the focus set, and nothing republishes it when the
        // set is restored later.
        dispatch_focus::restore_persisted_dispatch_focus(&server_state);
        // Seed the stored order once; from here it changes only through
        // `refresh_queued_dispatch`.
        server_state.refresh_queued_dispatch();

        // Seed the live-status manager's disabled-slot set from the
        // engine metadata KV — survives restarts of the engine
        // process. Empty on first boot.
        let persisted = load_live_status_disabled_slots(&server_state.work_db);
        server_state.live_status_manager.set_initial_disabled_slots(persisted);

        // Seed the dispatch-pause flag from the engine metadata KV.
        // A persisted pause survives an engine restart — the flag is set
        // here before any scheduler kicks so no executions slip through
        // the gap between boot and pause restoration.
        restore_persisted_dispatch_pause(&server_state.work_db, &server_state.execution_coordinator);

        // Seed the automation-pause flag from the engine metadata KV —
        // independent of the dispatch-pause flag above. Same restart-safety
        // rationale: set before any scheduler kicks so no automation triage
        // pass or automation-pool spawn slips through the gap between boot
        // and pause restoration.
        let (automation_paused, automation_paused_since, automation_paused_reason) =
            load_automation_paused_state(&server_state.work_db);
        if automation_paused {
            // Same graceful-fallback rationale as the dispatch-pause restore
            // above: a garbage persisted reason must not abort engine
            // startup.
            let reason = automation_paused_reason
                .and_then(|r| boss_protocol::PauseReason::new(r).ok())
                .unwrap_or_else(|| {
                    boss_protocol::PauseReason::new(handler_helpers::LEGACY_PAUSE_REASON_FALLBACK)
                        .expect("LEGACY_PAUSE_REASON_FALLBACK is a non-empty literal")
                });
            server_state
                .execution_coordinator
                .pause_automation(automation_paused_since, reason);
            tracing::info!(
                paused_since_epoch_s = automation_paused_since,
                reason = server_state.execution_coordinator.automation_paused_reason().as_deref(),
                "automation: restoring persisted pause state — automation remains \
                 globally paused until `bossctl automation resume` is called",
            );
        }

        // Seed the interactive-pool concurrency cap from the engine metadata
        // KV — independent of the pause flags above. Set before any
        // scheduler kick so the cap is in place before the first drain pass.
        let dispatch_concurrency_limit = load_dispatch_concurrency_limit(&server_state.work_db);
        if dispatch_concurrency_limit != boss_engine_dispatch::coordinator::MAX_CONCURRENT_INTERACTIVE_WORKERS {
            // `load_dispatch_concurrency_limit` already filters out 0, so
            // this can only fail to apply verbatim by clamping — never by
            // rejecting outright.
            match server_state
                .execution_coordinator
                .set_max_concurrent_interactive_workers(dispatch_concurrency_limit)
            {
                Ok(outcome) => tracing::info!(
                    ?outcome,
                    "dispatch: restoring persisted interactive concurrency cap from state.db",
                ),
                Err(err) => tracing::warn!(
                    dispatch_concurrency_limit,
                    %err,
                    "dispatch: persisted interactive concurrency cap rejected — keeping compile-time default",
                ),
            }
        }
        timeline.mark("coordinator_and_subsystems");
        timeline.finish();

        if let Some(stream) = hub_stream {
            pane_viewers::bridge_hub_stream(&server_state, &stream);
            // Apply what the spokes' durable journals received. Receipt does not
            // wait for this, and a restart resumes from the application cursor.
            spoke_projection::start(&server_state, &stream);
            server_state.set_hub_stream(Some(stream));
        }
        Ok(server_state)
    }
}
