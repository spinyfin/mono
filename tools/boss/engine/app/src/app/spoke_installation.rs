//! Install dispatch on the shared authenticated hub listener.
//!
//! The published `HubStream` handle is the stream manager, not the accept
//! socket. It outlives a listener failure so in-flight spoke sessions keep
//! their command path; a new listener is bound on the next engine start.
use anyhow::{Context, Result};
use async_trait::async_trait;
use boss_engine_runtime::hub::{BoundHub, HubConfig, HubStream};
use boss_execution_contracts::{HostAdapterProvider, RunOutcome, RunWaitState};
use boss_spoke_adapter::{ComposedSpawn, SpawnComposer, SpawnInput, SpokeAdapterConfig, SpokeHostAdapterProvider};
use boss_work_db::WorkDb;
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[derive(Default, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    hosts: BTreeMap<String, HostPaths>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostPaths {
    events_socket: PathBuf,
    bazel_workspace: bool,
}

struct Composer {
    db: WorkDb,
    hosts: BTreeMap<String, HostPaths>,
    feature_flags: Option<Arc<boss_feature_flags::FeatureFlagsStore>>,
}

#[async_trait]
impl SpawnComposer for Composer {
    async fn compose(&self, input: SpawnInput<'_>) -> Result<ComposedSpawn> {
        let paths = self
            .hosts
            .get(&input.assignment.host_id)
            .with_context(|| format!("host {} spawn paths are not configured", input.assignment.host_id))?;
        let terminal_policy = self.feature_flags.as_deref().map_or_else(
            || boss_feature_flags::FeatureFlagsStore::new(PathBuf::new()).worker_terminal_policy(),
            boss_feature_flags::FeatureFlagsStore::worker_terminal_policy,
        );
        let composed = boss_engine_runtime::hub_spawn::compose_remote_spawn_with_config(
            boss_engine_runtime::hub_spawn::ComposeRemoteSpawn::builder()
                .db(&self.db)
                .worker_id(input.worker_id)
                .record_launch_evidence(input.record_launch_evidence)
                .host_id(&input.assignment.host_id)
                .execution(input.execution)
                .item(input.work_item)
                .workspace_path(input.workspace)
                .events_socket_path(&paths.events_socket)
                .maybe_cube_change_id(input.cube_change_id)
                .lease_id(input.assignment.lease_id.as_deref().context("missing spoke lease")?)
                .workspace_id(
                    input
                        .assignment
                        .workspace_id
                        .as_deref()
                        .context("missing spoke workspace")?,
                )
                .opts(
                    boss_execution_runner::WorkerSpawnOpts::builder()
                        .worker_terminal_protocol(if terminal_policy.normal_instructions {
                            boss_execution_runner::worker_setup::WorkerTerminalProtocol::Normal
                        } else {
                            boss_execution_runner::worker_setup::WorkerTerminalProtocol::Legacy
                        })
                        .run_done_proposals_seam_enabled(terminal_policy.run_done)
                        .review_signal_checks(boss_engine_runtime::merge_poller::review_signal_checks_for_owner)
                        .bazel_workspace(paths.bazel_workspace)
                        .build(),
                )
                .maybe_replica_feature_flags(self.feature_flags.as_deref())
                .build(),
        )
        .await?;
        let (spawn, spawn_config) = match composed {
            Ok(ready) => ready,
            Err(reason) => {
                if input.record_launch_evidence {
                    self.db
                        .set_dispatch_wait_reason(&input.execution.id, boss_github::GITHUB_PAUSED_MESSAGE)?;
                }
                return Ok(ComposedSpawn {
                    spawn: None,
                    outcome: RunOutcome {
                        wait_state: RunWaitState::Deferred,
                        result_summary: Some(format!("Review deferred: {reason}")),
                        attention: None,
                        slot_id: None,
                        spawn_config: None,
                    },
                });
            }
        };
        Ok(ComposedSpawn {
            spawn: Some(spawn),
            outcome: RunOutcome {
                wait_state: RunWaitState::WorkerPaneAlive,
                result_summary: None,
                attention: None,
                slot_id: None,
                spawn_config: Some(spawn_config),
            },
        })
    }
}

pub(super) struct Prepared {
    db: WorkDb,
    bound: BoundHub,
    hosts: BTreeMap<String, HostPaths>,
}

pub(super) fn prepare(db: WorkDb, config: &HubConfig) -> Result<Option<Prepared>> {
    let Some(bound) = boss_engine_runtime::hub::bind_hub_listener_sync(config, db.clone())? else {
        for host in db.list_hosts()? {
            anyhow::ensure!(
                !db.host_has_spoke_history(&host.id)?
                    && db.host_transport(&host.id)? != boss_work_db::HostTransport::SpokeReady,
                "hub listener configuration is required for recorded spoke host {}",
                host.id
            );
        }
        return Ok(None);
    };
    let hosts = load_spoke_host_paths(config)?;
    ensure_spoke_ready_hosts_have_paths(&db, &hosts, config.spoke_hub_config.as_deref())?;
    Ok(Some(Prepared { db, bound, hosts }))
}

fn load_spoke_host_paths(config: &HubConfig) -> Result<BTreeMap<String, HostPaths>> {
    let Some(path) = config.spoke_hub_config.as_ref() else {
        return Ok(BTreeMap::new());
    };
    let bytes =
        std::fs::read(path).with_context(|| format!("reading spoke host launch paths from {}", path.display()))?;
    let parsed: Configuration = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing spoke host launch paths from {}", path.display()))?;
    Ok(parsed.hosts)
}

fn ensure_spoke_ready_hosts_have_paths(
    db: &WorkDb,
    hosts: &BTreeMap<String, HostPaths>,
    source: Option<&std::path::Path>,
) -> Result<()> {
    let source = source.map_or(boss_engine_runtime::hub::SPOKE_HUB_CONFIG_ENV.to_owned(), |path| {
        path.display().to_string()
    });
    for host in db.list_hosts()? {
        if db.host_transport(&host.id)? == boss_work_db::HostTransport::SpokeReady {
            anyhow::ensure!(
                hosts.contains_key(&host.id),
                "spoke-ready host {} has no launch paths in {source}",
                host.id
            );
        }
    }
    Ok(())
}

impl Prepared {
    pub(super) fn stream(&self) -> HubStream {
        self.bound.stream.clone()
    }

    pub(super) fn install(
        self,
        inner: Arc<dyn HostAdapterProvider>,
        signals: Arc<dyn boss_execution_contracts::DriverSignals>,
        feature_flags: Arc<boss_feature_flags::FeatureFlagsStore>,
    ) -> Arc<dyn HostAdapterProvider> {
        let Self { db, bound, hosts } = self;
        let custody_db = db.clone();
        let provider = Arc::new(SpokeHostAdapterProvider::new(
            inner,
            bound.stream.manager().clone(),
            Arc::new(db.clone()),
            Arc::new(Composer {
                db,
                hosts,
                feature_flags: Some(Arc::clone(&feature_flags)),
            }),
            SpokeAdapterConfig::builder().build(),
            signals,
        ));
        let split_flags = Arc::clone(&feature_flags);
        provider.install_divergence_split_gate(Arc::new(move || split_flags.is_enabled("recovery_divergence_split")));
        // The same custody directory the projector writes, so transcript,
        // worker-log and structured-output reads of a spoke run find its bytes.
        if let Ok(root) = boss_engine_driver::transcript_store::transcript_store_root() {
            provider.install_custody(Arc::new(boss_engine_runtime::hub::projection::Custody::new(
                custody_db, root,
            )));
        }
        let sync_stream = bound.stream.clone();
        boss_task_scope::spawn(async move {
            sync_stream
                .sync_feature_flags_on_connect(move || match feature_flags.snapshot_toml() {
                    Ok(snapshot) => Some(snapshot),
                    Err(err) => {
                        tracing::warn!(?err, "feature-flags: could not snapshot overrides for connected spoke");
                        None
                    }
                })
                .await;
        });
        boss_task_scope::spawn(async move {
            if let Err(error) = bound.serve().await {
                tracing::error!(error = %error, "spoke listener stopped");
            }
        });
        provider
    }
}

/// Look up the current listener handle for each probe without retaining server
/// state through the progression sweep's lifetime.
pub(super) fn progression_network_probe(
    state: &Arc<super::ServerState>,
) -> boss_engine_runtime::progression_network_gate::HostProbe {
    let state = Arc::downgrade(state);
    Arc::new(move |host, endpoints| {
        let stream = state.upgrade().and_then(|state| state.hub_stream());
        Box::pin(async move {
            let keys = endpoints.iter().map(|endpoint| endpoint.key()).collect();
            use boss_engine_runtime::progression_network_gate::HostProbeFailure;
            let Some(stream) = stream else {
                return Err(HostProbeFailure::Unavailable);
            };
            match stream.network_probe(&host, keys).await {
                boss_engine_runtime::hub::NetworkProbeOutcome::Evidence(evidence) => evidence
                    .iter()
                    .map(|json| {
                        serde_json::from_str(json)
                            .map_err(|error| HostProbeFailure::Invalid(format!("invalid evidence JSON: {error}")))
                    })
                    .collect(),
                boss_engine_runtime::hub::NetworkProbeOutcome::Invalid(reason) => {
                    Err(HostProbeFailure::Invalid(reason))
                }
                boss_engine_runtime::hub::NetworkProbeOutcome::Unavailable => Err(HostProbeFailure::Unavailable),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_work_db::WorkDbTestCreators;

    fn assert_terminal_instructions(spawn: &boss_protocol_spoke::v1::Spawn, normal: bool) {
        let prompt = std::str::from_utf8(&spawn.prompt_utf8).unwrap();
        for text in [prompt, spawn.agent_rules.as_deref().expect("written agent rules")] {
            assert_eq!(text.contains("## Worker completion protocol"), normal);
            if normal {
                assert!(text.contains("propose pr-created --url <PR URL>"));
                assert!(text.contains("propose done --outcome delivered"));
                assert!(!text.contains("$BOSS_PR_URL_OUTPUT"));
                assert!(!text.contains("PR creation is your terminal act"));
            }
        }
        assert_eq!(prompt.contains("PR creation is your terminal act"), !normal);
        assert_eq!(prompt.contains("$BOSS_PR_URL_OUTPUT"), !normal);
    }

    #[tokio::test]
    async fn composer_defers_paused_review_without_spawn_or_launch_config() {
        let workspace = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Review")
                    .repo_remote_url("https://github.com/org/repo")
                    .build(),
            )
            .unwrap();
        let project = db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(product.id.clone())
                    .name("review-guides")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
            project_id: project.id.clone(),
            unset: false,
            design_doc_path: Some("tools/boss/docs/designs/automatic-pr-review-guides.md".into()),
            design_doc_branch: Some("main".into()),
            design_doc_repo_remote_url: None,
        })
        .unwrap();
        let task = db
            .create_task(
                boss_protocol::CreateTaskInput::builder()
                    .product_id(product.id.clone())
                    .project_id(project.id.clone())
                    .name("Review implementation")
                    .description("Review the implementation against its design document.")
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/org/repo/pull/42";
        let execution = db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(task.id.clone())
                    .kind(boss_protocol::ExecutionKind::PrReview)
                    .status(boss_protocol::ExecutionStatus::Ready)
                    .pr_url(pr_url)
                    .build(),
            )
            .unwrap();
        db.update_work_item(
            &task.id,
            boss_protocol::WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.into()),
                ..Default::default()
            },
        )
        .unwrap();
        let work_item = db.get_work_item(&task.id).unwrap();

        db.add_host("spoke", "worker@spoke", 1, &[]).unwrap();
        let mut assignment = db.reserve_spoke_assignment(&execution.id, "spoke").unwrap();
        assignment.lease_id = Some("lease".into());
        assignment.workspace_id = Some("workspace".into());
        let composer = Composer {
            db: db.clone(),
            feature_flags: None,
            hosts: BTreeMap::from([(
                "spoke".into(),
                HostPaths {
                    events_socket: PathBuf::from("/spoke/events.sock"),
                    bazel_workspace: true,
                },
            )]),
        };
        let composed = boss_github::with_github_traffic_enabled_for_test(
            false,
            composer.compose(
                SpawnInput::builder()
                    .worker_id("review")
                    .execution(&execution)
                    .work_item(&work_item)
                    .assignment(&assignment)
                    .workspace(workspace.path())
                    .build(),
            ),
        )
        .await
        .unwrap();
        assert!(composed.spawn.is_none());
        assert!(matches!(composed.outcome.wait_state, RunWaitState::Deferred));
        assert!(composed.outcome.spawn_config.is_none());
        assert!(composed.outcome.attention.is_none());
        assert_eq!(
            db.get_execution(&execution.id).unwrap().dispatch_wait_reason.as_deref(),
            Some(boss_github::GITHUB_PAUSED_MESSAGE)
        );
    }

    #[tokio::test]
    async fn progression_probe_does_not_retain_server_and_missing_listener_is_unavailable() {
        let (state, _dir) = super::super::tests::test_server_state();
        let probe = progression_network_probe(&state);
        assert!(matches!(
            probe("spoke".into(), vec![]).await,
            Err(boss_engine_runtime::progression_network_gate::HostProbeFailure::Unavailable)
        ));
        let weak = Arc::downgrade(&state);
        drop(state);
        assert!(weak.upgrade().is_none());
        assert!(matches!(
            probe("spoke".into(), vec![]).await,
            Err(boss_engine_runtime::progression_network_gate::HostProbeFailure::Unavailable)
        ));
    }

    #[test]
    fn missing_configuration_is_inert_only_without_spoke_ownership_history() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("work.db")).unwrap();
        assert!(prepare(db.clone(), &HubConfig::default()).unwrap().is_none());
        db.add_host("spoke", "worker@spoke", 1, &[]).unwrap();
        db.set_host_transport("spoke", boss_work_db::HostTransport::SpokeReady)
            .unwrap();
        db.reserve_spoke_assignment("execution", "spoke").unwrap();
        let error = prepare(db, &HubConfig::default())
            .err()
            .expect("ownership must fail closed");
        assert!(error.to_string().contains("hub listener configuration is required"));
    }

    #[test]
    fn missing_launch_path_file_names_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("hosts.json");
        let err = load_spoke_host_paths(&HubConfig {
            spoke_hub_config: Some(missing.clone()),
            ..HubConfig::default()
        })
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains(&missing.display().to_string()), "{text}");
    }

    #[test]
    fn spoke_ready_host_without_paths_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(dir.path().join("work.db")).unwrap();
        db.add_host("spoke", "worker@spoke", 1, &[]).unwrap();
        db.set_host_transport("spoke", boss_work_db::HostTransport::SpokeReady)
            .unwrap();
        let err = ensure_spoke_ready_hosts_have_paths(&db, &BTreeMap::new(), None).unwrap_err();
        assert!(err.to_string().contains("spoke-ready host spoke"), "{err:#}");
    }

    #[tokio::test]
    async fn production_composer_composes_a_spawn_when_host_paths_are_set() {
        let workspace = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(workspace.path().join("work.db")).unwrap();
        let product = boss_work_db::test_support::create_test_product(&db);
        let mut task = boss_work_db::test_support::create_test_chore(&db, &product.id, "Compose");
        task.driver = Some("claude".into());
        task.effort_level = Some(boss_protocol::EffortLevel::Small);
        task.description = "Compose a remote spawn.".into();
        let mut execution = boss_work_db::test_support::create_ready_chore_execution(&db, &task.id);
        execution.status = boss_protocol::ExecutionStatus::Running;
        execution.repo_remote_url = "git@github.com:org/repo.git".into();
        execution.workspace_path = Some(workspace.path().to_string_lossy().into_owned());
        let item = boss_protocol::WorkItem::Chore(task);
        let assignment = boss_work_db::SpokeAssignment {
            execution_id: execution.id.clone(),
            assignment_generation: 1,
            run_id: "exec_compose-g1".into(),
            spawn_token: "token".into(),
            host_id: "spoke".into(),
            repo_id: Some("repo".into()),
            workspace_id: Some("ws".into()),
            lease_id: Some("lease".into()),
            display_path: Some("/remote/ws".into()),
            pane_pid: None,
            resolved: false,
        };
        let missing = Composer {
            db: db.clone(),
            hosts: BTreeMap::new(),
            feature_flags: None,
        }
        .compose(
            SpawnInput::builder()
                .worker_id("worker")
                .execution(&execution)
                .work_item(&item)
                .assignment(&assignment)
                .workspace(workspace.path())
                .build(),
        )
        .await
        .unwrap_err();
        assert!(
            missing
                .to_string()
                .contains("host spoke spawn paths are not configured"),
            "{missing:#}"
        );
        let mut hosts = BTreeMap::new();
        hosts.insert(
            "spoke".into(),
            HostPaths {
                events_socket: std::path::PathBuf::from("/spoke/events.sock"),
                bazel_workspace: true,
            },
        );
        let composed = Composer {
            db,
            hosts,
            feature_flags: None,
        }
        .compose(
            SpawnInput::builder()
                .worker_id("worker")
                .execution(&execution)
                .work_item(&item)
                .assignment(&assignment)
                .workspace(workspace.path())
                .build(),
        )
        .await
        .expect("production composer should compose when host paths are present");
        let spawn = composed.spawn.as_ref().expect("ready spawn");
        assert_terminal_instructions(spawn, true);
        assert_eq!(composed.outcome.wait_state, RunWaitState::WorkerPaneAlive);
        let spawn_config = composed
            .outcome
            .spawn_config
            .expect("spoke composer must return SpawnConfig so launch arms and qualification are recorded");
        assert_eq!(spawn_config.driver, "claude");
        assert_eq!(spawn_config.experiment_arms.as_deref(), Some("{}"));
        assert_eq!(spawn_config.matched_experiments, Some(Vec::new()));
        assert_eq!(spawn_config.investigation_routing_qualifies, Some(false));
    }

    #[tokio::test]
    async fn production_composer_does_not_enrol_spoke_workers_in_running_experiments() {
        let workspace = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(workspace.path().join("work.db")).unwrap();
        let product = boss_work_db::test_support::create_test_product(&db);
        let mut task = boss_work_db::test_support::create_test_chore(&db, &product.id, "Experiment isolation");
        task.driver = Some("claude".into());
        task.effort_level = Some(boss_protocol::EffortLevel::Small);
        task.description = "Verify spoke launches are never enrolled in experiments.".into();
        let mut execution = boss_work_db::test_support::create_ready_chore_execution(&db, &task.id);
        execution.status = boss_protocol::ExecutionStatus::Running;
        execution.repo_remote_url = "git@github.com:org/repo.git".into();
        execution.workspace_path = Some(workspace.path().to_string_lossy().into_owned());
        let item = boss_protocol::WorkItem::Chore(task);
        let assignment = boss_work_db::SpokeAssignment {
            execution_id: execution.id.clone(),
            assignment_generation: 1,
            run_id: "exec_exp_iso-g1".into(),
            spawn_token: "token".into(),
            host_id: "spoke".into(),
            repo_id: Some("repo".into()),
            workspace_id: Some("ws".into()),
            lease_id: Some("lease".into()),
            display_path: Some("/remote/ws".into()),
            pane_pid: None,
            resolved: false,
        };
        let feature_flags = Arc::new(boss_feature_flags::FeatureFlagsStore::new(
            workspace.path().join("feature-flags.toml"),
        ));
        feature_flags.set("token_experiments", true).unwrap();
        feature_flags
            .set(boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG, false)
            .unwrap();
        let mut hosts = BTreeMap::<String, HostPaths>::new();
        hosts.insert(
            "spoke".into(),
            HostPaths {
                events_socket: std::path::PathBuf::from("/spoke/events.sock"),
                bazel_workspace: true,
            },
        );
        for flag in [
            "worker_proposals",
            "pr_created_proposals_seam",
            "run_done_proposals_seam",
        ] {
            feature_flags.set(flag, false).unwrap();
        }
        for setting in [None, Some(false), Some(true)] {
            // Leave the protocol switch unset initially to exercise its default.
            if let Some(enabled) = setting {
                feature_flags.set("worker_terminal_protocol", enabled).unwrap();
            }
            let normal = setting.unwrap_or(true);
            let composed = Composer {
                db: db.clone(),
                hosts: BTreeMap::from([(
                    "spoke".into(),
                    HostPaths {
                        events_socket: hosts["spoke"].events_socket.clone(),
                        bazel_workspace: hosts["spoke"].bazel_workspace,
                    },
                )]),
                feature_flags: Some(Arc::clone(&feature_flags)),
            }
            .compose(
                SpawnInput::builder()
                    .worker_id("worker")
                    .execution(&execution)
                    .work_item(&item)
                    .assignment(&assignment)
                    .workspace(workspace.path())
                    .build(),
            )
            .await
            .expect("production composer should compose with a feature-flags store");
            assert_terminal_instructions(composed.spawn.as_ref().expect("ready spawn"), normal);
            let spawn_config = composed
                .outcome
                .spawn_config
                .expect("spoke composer must return SpawnConfig");
            assert_eq!(
                spawn_config.experiment_arms.as_deref(),
                Some("{}"),
                "spoke workers must not enrol in running experiments"
            );
            assert_eq!(spawn_config.matched_experiments, Some(Vec::new()));
            let replica_toml = composed
                .spawn
                .as_ref()
                .expect("ready spawn")
                .env
                .iter()
                .find(|env| env.name == boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_TOML_ENV)
                .map(|env| env.value.as_str())
                .expect("replica TOML must still be shipped to the spoke");
            assert!(
                replica_toml.contains("github_repo_admin_guard = false"),
                "persisted guard override must still propagate: {replica_toml:?}"
            );
        }
    }
}
