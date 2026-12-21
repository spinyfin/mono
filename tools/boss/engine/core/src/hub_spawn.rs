//! Compose a typed spoke `Spawn` payload for a remote worker.
//!
//! Uses the same [`crate::runner::compose_worker_spawn`] policy as local and
//! SSH dispatch, then maps the result onto the protocol-spoke message the
//! spoke supervisor launches from. The composer does not probe the hub's
//! local filesystem for a remote workspace: Bazel membership is an explicit
//! override, PR templates and manifest hints are explicitly empty, and
//! structured-output paths are `$BOSS_STRUCTURED_OUTPUT`. The
//! settings use an absolute spoke events socket supplied by the caller.
//! The supervisor honours `effort` and allocates private host output paths
//! from `structured_output_kind` and `pr_url_output` before launching.
//! `lease_id` and `workspace_id`
//! are supplied by the caller (the adapter that already leased the remote
//! workspace); they are not invented from hub-local cube state.

use std::path::Path;

use anyhow::{Context, Result, bail};
use boss_protocol::ExecutionKind;
use boss_protocol_spoke::v1::{Env, Spawn};
use boss_protocol_spoke::{Validate, ValidationError};

use boss_execution_runner::WorkerSpawnOpts;

use crate::driver::{DriverRegistry, EnvDirective};
use crate::runner::compose_worker_spawn;
use crate::work::{WorkDb, WorkExecution, WorkItem};
use crate::worker_setup::{
    WorkerSetupInput, render_remote_settings_json_with_options, with_compact_instructions_for_driver,
    worker_boss_invocation, worker_kind_for_execution,
};

/// Shim binary name resolved on the remote PATH by both the SSH and spoke
/// transports. Cube's standard install puts `boss-event` on the worker's PATH,
/// so hook commands resolve it by name rather than an engine-local path.
pub(crate) const REMOTE_BOSS_EVENT_BIN: &str = "boss-event";

use boss_host_execution::worker::HOST_ENV_DENY;

/// Provider and hub credential names that must never appear in `Spawn.env`.
const CREDENTIAL_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "XAI_API_KEY",
    "GH_TOKEN",
    "GITHUB_TOKEN",
];

/// Inputs for [`compose_remote_spawn`]. `lease_id` and `workspace_id` are
/// the cube identities the adapter already allocated; `workspace_path` is
/// the remote path used in prompt text and is never probed on the hub filesystem. PR templates and manifest
/// hints are explicitly empty; the worker discovers repository guidance on its host.
/// Review guides are rejected because their prompts require a host-local git store.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct ComposeRemoteSpawn<'a> {
    /// False when the adapter will deliver an already stored command.
    #[builder(default = true)]
    pub record_launch_evidence: bool,
    pub db: &'a WorkDb,
    pub worker_id: &'a str,
    pub host_id: &'a str,
    pub execution: &'a WorkExecution,
    pub item: &'a WorkItem,
    pub workspace_path: &'a Path,
    /// Absolute socket path supplied by the spoke host configuration.
    pub events_socket_path: &'a Path,
    pub cube_change_id: Option<&'a str>,
    pub lease_id: &'a str,
    pub workspace_id: &'a str,
    pub opts: WorkerSpawnOpts,
    /// Registry used to resolve the composed driver for remote eligibility
    /// and agent-rules. `None` uses [`crate::driver::DriverRegistry::default`].
    pub driver_registry: Option<&'a crate::driver::DriverRegistry>,
    /// The hub's feature-flags store: snapshotted into the spoke replica
    /// payload (`BOSS_FEATURE_FLAGS_TOML` / `BOSS_FEATURE_FLAGS_GENERATION`)
    /// and read for the launch kill switch. Kept separate from
    /// [`WorkerSpawnOpts::feature_flags`] so spoke spawns never enrol in
    /// experiments.
    pub replica_feature_flags: Option<&'a crate::feature_flags::FeatureFlagsStore>,
}

/// Why an execution kind cannot yet run on a spoke. The kinds listed here are
/// told, by their prompts, to run commands that the spoke worker gateway
/// (`boss_spoke_worker_api`) denies: it queues only run-scoped writes bound to
/// the claimed run, and cannot answer a synchronous hub verdict or perform
/// engine administration. Composing them remotely would let the run start and
/// then fail at the command that records its outcome. CI remediation reaches
/// workers both directly and through revisions with ci-fix provenance.
fn remote_unsupported(kind: &ExecutionKind, item: &WorkItem) -> Option<&'static str> {
    let ci_fix =
        matches!(item, WorkItem::Task(task) | WorkItem::Chore(task) if task.created_via.starts_with("ci-fix:"));
    if *kind == ExecutionKind::RevisionImplementation && ci_fix {
        return remote_unsupported(&ExecutionKind::CiRemediation, item);
    }
    match kind {
        ExecutionKind::PrReviewGuide => {
            Some("remote review-guide composition requires host-local git store resolution")
        }
        ExecutionKind::CiRemediation => Some(
            "remote CI remediation needs engine ci mark-noop (a live-CI verdict), mark-retriggered, classify and \
             mark-succeeded-via-rebase, which the spoke worker gateway does not carry",
        ),
        ExecutionKind::AutomationTriage => Some(
            "remote automation triage needs task create --automation, which the spoke worker gateway does not carry",
        ),
        ExecutionKind::Progression => Some(
            "remote progression supervision needs task reads, design-doc commands, stuck reports and merge recovery \
             verbs, which the spoke worker gateway does not carry",
        ),
        ExecutionKind::ProductDesign | ExecutionKind::ProjectDesign => {
            Some("remote design runs need project set-design-doc, which the spoke worker gateway does not carry")
        }
        ExecutionKind::AnswerAgent
        | ExecutionKind::ChoreImplementation
        | ExecutionKind::ConflictResolution
        | ExecutionKind::InvestigationImplementation
        | ExecutionKind::PrReview
        | ExecutionKind::RevisionImplementation
        | ExecutionKind::TaskImplementation => None,
    }
}

/// Compose a validated spoke [`Spawn`] from the shared worker-spawn policy.
pub async fn compose_remote_spawn(request: ComposeRemoteSpawn<'_>) -> Result<Spawn> {
    compose_remote_spawn_with_config(request)
        .await?
        .map(|(spawn, _)| spawn)
        .map_err(anyhow::Error::msg)
}

/// A ready remote launch, or the reason composition must be deferred.
pub type RemoteSpawnComposition = std::result::Result<(Spawn, crate::effort::SpawnConfig), String>;

/// Compose a validated spoke [`Spawn`] together with the resolved [`crate::effort::SpawnConfig`]
/// so the dispatch coordinator persists the execution's launch record (`{}`
/// `not_enrolled` arm set) and per-run experiment predicate qualification.
pub async fn compose_remote_spawn_with_config(request: ComposeRemoteSpawn<'_>) -> Result<RemoteSpawnComposition> {
    let ComposeRemoteSpawn {
        record_launch_evidence,
        db,
        worker_id,
        host_id,
        execution,
        item,
        workspace_path,
        events_socket_path,
        cube_change_id,
        lease_id,
        workspace_id,
        mut opts,
        driver_registry,
        replica_feature_flags,
    } = request;
    if !events_socket_path.is_absolute() {
        bail!("spoke events socket must be absolute");
    }
    if opts.bazel_workspace.is_none() {
        bail!(
            "remote spawn requires an explicit bazel_workspace override; \
             the hub must not probe a remote workspace on the local filesystem"
        );
    }

    if let Some(reason) = remote_unsupported(&execution.kind, item) {
        bail!("{reason}");
    }
    opts.remote_workspace = true;
    // Spoke spawns leave `WorkerSpawnOpts::feature_flags` unset so they do
    // not enrol in experiments. Copy the waiting kill switches from the hub
    // replica store so prompt composition still rolls back when they are off.
    opts.restore_in_turn_polling =
        replica_feature_flags.is_some_and(|flags| !flags.is_enabled(boss_feature_flags::END_TURN_WHILE_WAITING_FLAG));
    opts.disable_native_command_waiting =
        replica_feature_flags.is_some_and(|flags| !flags.is_enabled(boss_feature_flags::NATIVE_COMMAND_WAITING_FLAG));
    let mut composed = compose_worker_spawn(
        db,
        worker_id,
        execution,
        item,
        workspace_path,
        cube_change_id,
        opts.clone(),
    )
    .await?;
    if let Some(reason) = composed.review_deferral {
        return Ok(Err(reason));
    }
    // Snapshot after async composition so a toggle during composition is seen,
    // and pair with a monotonic generation so the spoke ignores any older
    // snapshot if a live push arrives first.
    let (flags_generation, flags_toml) = replica_feature_flags
        .and_then(|store| store.snapshot_toml().ok())
        .unwrap_or((0, Vec::new()));
    let RemoteLaunch {
        prompt_text,
        driver,
        settings_json,
        structured_output_kind,
        pr_url_output,
        settings_input,
        launch_options,
    } = prepare_remote_launch(
        RemoteLaunchInput::builder()
            .db(db)
            .execution(execution)
            .item(item)
            .driver_slug(&composed.spawn_config.driver)
            .lease_id(lease_id)
            .host(host_id)
            .workspace_path(workspace_path)
            .events_socket_path(events_socket_path)
            .boss_event_path(Path::new(REMOTE_BOSS_EVENT_BIN))
            .opts(opts)
            .prompt_text(composed.prompt_text)
            .maybe_embedded_output_path(composed.embedded_output_path.as_deref())
            .maybe_driver_registry(driver_registry)
            .maybe_kill_switches(replica_feature_flags)
            .build(),
    )?;

    let plan = driver.spawn_invocation_with_options(
        crate::driver::SpawnRequest {
            model: &composed.spawn_config.model,
            effort: composed.spawn_config.effort_value,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: settings_input.worker_kind.forced_permission_mode(),
            run_id: Some(&execution.id),
        },
        &launch_options,
    );
    let mut env = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for directive in &plan.env {
        if let EnvDirective::Set(name, value) = directive
            && env_allowed(name)
            && seen.insert(name.clone())
        {
            env.push(Env {
                name: name.clone(),
                value: value.clone(),
            });
        }
    }
    if let Some((name, value)) =
        replica_feature_flags.and_then(boss_feature_flags::flags::checkleft_no_progress_ui::worker_env)
        && seen.insert(name.clone())
    {
        env.push(Env { name, value });
    }
    if seen.insert("BOSS_RUN_ID".to_owned()) {
        env.push(Env {
            name: "BOSS_RUN_ID".into(),
            value: execution.id.clone(),
        });
    }
    if seen.insert(boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_TOML_ENV.to_owned()) {
        env.push(Env {
            name: boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_TOML_ENV.into(),
            value: String::from_utf8(flags_toml).unwrap_or_default(),
        });
    }
    if flags_generation > 0
        && seen.insert(boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_GENERATION_ENV.to_owned())
    {
        env.push(Env {
            name: boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_GENERATION_ENV.into(),
            value: flags_generation.to_string(),
        });
    }

    let remote_rules = with_compact_instructions_for_driver(
        crate::worker_setup::render_claude_md_with_invocation(
            &settings_input,
            // Remote workspace: no REPOBIN.toml to read and no CHECKLEFT_BIN
            // export, so the repo-neutral checkleft instruction applies.
            &driver.agent_rules_preamble_with_options(false, &launch_options),
            driver.descriptor().config_dir,
            worker_boss_invocation(driver.descriptor().name, &settings_input.worker_kind),
        ),
        driver.descriptor().name,
    );
    let remote_rules = boss_execution_runner::turn_end_wording::apply(&remote_rules, &launch_options);

    let mut spawn = Spawn {
        lease_id: lease_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        driver_id: composed.spawn_config.driver.clone(),
        model: composed.spawn_config.model.clone(),
        prompt_utf8: prompt_text.into_bytes(),
        settings_json: settings_json.into_bytes(),
        disable_claude_noninteractive: launch_options.disable_claude_noninteractive,
        env,
        effort: composed.spawn_config.effort_value.map(str::to_owned),
        structured_output_kind,
        pr_url_output,
        permission_mode: settings_input.worker_kind.forced_permission_mode().map(str::to_owned),
        agent_rules: Some(remote_rules),
        ..Default::default()
    };
    require_launch_inputs(&mut spawn);
    spawn
        .validate()
        .map_err(|err: ValidationError| anyhow::anyhow!("spoke spawn: {err}"))?;
    if record_launch_evidence {
        boss_execution_runner::remote_launch_options(&mut composed.applications);
        let experiment_directives =
            boss_execution_runner::launch_experiment_directives(driver.as_ref(), &composed.applications);
        db.record_launch_evidence(
            &crate::work::LaunchEvidenceInput::builder()
                .execution_id(&execution.id)
                .driver(&composed.spawn_config.driver)
                .model(&composed.spawn_config.model)
                .prompt(std::str::from_utf8(&spawn.prompt_utf8)?)
                .maybe_arms(composed.evidence_arms.as_deref())
                .applications(&composed.applications)
                .instruction_payloads(&[])
                .experiment_directives(&experiment_directives)
                .transport("spoke")
                .build(),
        )?;
    }
    Ok(Ok((spawn, composed.spawn_config)))
}

/// Peers that predate the launch-input fields would launch with default
/// effort and without the output variables the prompt references, so a spawn
/// that depends on them is refused for those peers rather than silently
/// degraded.
fn require_launch_inputs(spawn: &mut Spawn) {
    if spawn.permission_mode.is_some() || spawn.agent_rules.is_some() {
        spawn.required_features.push(boss_protocol_spoke::v1::Feature {
            name: boss_protocol_spoke::negotiate::feature::SPAWN_WORKER_POSTURE.to_owned(),
            revision: 1,
        });
    }
    if spawn.effort.is_some() || spawn.structured_output_kind.is_some() || spawn.pr_url_output {
        spawn.required_features.push(boss_protocol_spoke::v1::Feature {
            name: boss_protocol_spoke::negotiate::feature::SPAWN_LAUNCH_INPUTS.to_owned(),
            revision: 1,
        });
    }
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct RemoteLaunch {
    pub prompt_text: String,
    pub settings_input: WorkerSetupInput,
    pub driver: std::sync::Arc<dyn crate::driver::AgentDriver>,
    pub settings_json: String,
    /// Launch options the settings were rendered with; the remote worker
    /// rules are rendered with the same ones.
    pub launch_options: crate::driver::LaunchOptions,
    /// Slug of the designated structured-output payload the prompt now reads
    /// from `$BOSS_STRUCTURED_OUTPUT`; `None` when the prompt embeds none.
    pub structured_output_kind: Option<String>,
    /// Whether the prompt reads `$BOSS_PR_URL_OUTPUT`.
    pub pr_url_output: bool,
}

/// Named inputs shared by SSH and spoke launch composition.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct RemoteLaunchInput<'a> {
    pub db: &'a WorkDb,
    pub execution: &'a WorkExecution,
    pub item: &'a WorkItem,
    pub driver_slug: &'a str,
    pub lease_id: &'a str,
    pub host: &'a str,
    pub workspace_path: &'a Path,
    pub events_socket_path: &'a Path,
    pub boss_event_path: &'a Path,
    pub opts: WorkerSpawnOpts,
    pub prompt_text: String,
    pub embedded_output_path: Option<&'a str>,
    /// Registry used to resolve `driver_slug`. `None` uses
    /// [`crate::driver::DriverRegistry::default`].
    pub driver_registry: Option<&'a crate::driver::DriverRegistry>,
    /// The hub's feature-flags store, read for launch kill switches. Separate
    /// from [`WorkerSpawnOpts::feature_flags`], which also enables experiment
    /// arm resolution and so stays unset on remote spawns.
    pub kill_switches: Option<&'a crate::feature_flags::FeatureFlagsStore>,
}

/// Shared prompt relocation, remote eligibility and driver settings policy.
pub(crate) fn prepare_remote_launch(input: RemoteLaunchInput<'_>) -> Result<RemoteLaunch> {
    let RemoteLaunchInput {
        db,
        execution,
        item,
        driver_slug,
        lease_id,
        host,
        workspace_path,
        events_socket_path,
        boss_event_path,
        opts,
        prompt_text,
        embedded_output_path,
        driver_registry,
        kill_switches,
    } = input;
    let mut prompt_text = prompt_text;
    if let Some(local_path) = embedded_output_path {
        if !prompt_text.contains(local_path) {
            bail!(
                "remote spawn prompt omitted structured-output path {local_path:?} for execution {}",
                execution.id
            );
        }
        prompt_text = prompt_text.replace(local_path, "$BOSS_STRUCTURED_OUTPUT");
    }

    let pr_url_path = crate::structured_output::default_path_string(
        &execution.id,
        crate::structured_output::StructuredOutputKind::PrUrl,
    );
    prompt_text = prompt_text.replace(&pr_url_path, "$BOSS_PR_URL_OUTPUT");

    let registry_owned;
    let registry = match driver_registry {
        Some(registry) => registry,
        None => {
            registry_owned = DriverRegistry::default();
            &registry_owned
        }
    };
    let driver = registry
        .require(driver_slug)
        .map_err(|err| anyhow::anyhow!("remote spawn: {err}"))?;
    crate::host_adapter::reject_host_local_remote_spawn_plan(driver.as_ref(), driver_slug, host)?;

    let review_batch_member_role = if execution.kind == ExecutionKind::PrReview {
        db.review_batch_member_for_execution(&execution.id)
            .with_context(|| format!("review-batch role for execution {}", execution.id))?
            .map(|member| member.role)
    } else {
        None
    };
    let settings_input = WorkerSetupInput::builder()
        .run_id(execution.id.clone())
        .lease_id(lease_id)
        .workspace_path(workspace_path.to_path_buf())
        .events_socket_path(events_socket_path.to_path_buf())
        .boss_event_path(boss_event_path.to_path_buf())
        .execution_kind(execution.kind.as_str().to_owned())
        .maybe_task_kind(crate::runner::work_item_task_kind(item).map(str::to_owned))
        .worker_kind(worker_kind_for_execution(&execution.kind))
        .run_done_proposals_seam_enabled(opts.run_done_proposals_seam_enabled)
        .worker_terminal_protocol(opts.worker_terminal_protocol)
        .is_review_supervisor(review_batch_member_role == Some(boss_protocol::ReviewBatchMemberRole::Supervisor))
        .is_post_merge_reviewer(
            review_batch_member_role == Some(boss_protocol::ReviewBatchMemberRole::PostMergeReviewer),
        )
        .build();
    crate::host_adapter::reject_unobservable_remote_driver(driver.as_ref(), driver_slug, &settings_input, host)?;
    let waiting_flags = kill_switches.or(opts.feature_flags.as_deref());
    let remote_launch_options = crate::driver::LaunchOptions {
        disable_claude_noninteractive: kill_switches
            .is_some_and(|flags| !flags.is_enabled(boss_feature_flags::CLAUDE_NONINTERACTIVE_WORKERS_FLAG)),
        disable_ci_polling_guard: opts
            .feature_flags
            .as_deref()
            .is_some_and(|flags| !flags.is_enabled(boss_feature_flags::CI_POLLING_GUARD_FLAG)),
        restore_in_turn_polling: waiting_flags
            .is_some_and(|flags| !flags.is_enabled(boss_feature_flags::END_TURN_WHILE_WAITING_FLAG)),
        disable_native_command_waiting: waiting_flags
            .is_some_and(|flags| !flags.is_enabled(boss_feature_flags::NATIVE_COMMAND_WAITING_FLAG)),
        ..crate::driver::LaunchOptions::default()
    };
    let settings_json =
        render_remote_settings_json_with_options(&settings_input, driver.as_ref(), &remote_launch_options);

    let structured_output_kind = embedded_output_path
        .and_then(|_| crate::runner::designated_output_kind(execution, item))
        .map(|kind| kind.slug().to_owned());
    let pr_url_output = matches!(
        execution.kind,
        ExecutionKind::TaskImplementation
            | ExecutionKind::ChoreImplementation
            | ExecutionKind::ProjectDesign
            | ExecutionKind::InvestigationImplementation
    );

    Ok(RemoteLaunch::builder()
        .maybe_structured_output_kind(structured_output_kind)
        .pr_url_output(pr_url_output)
        .prompt_text(prompt_text)
        .settings_input(settings_input)
        .driver(driver)
        .settings_json(settings_json)
        .launch_options(remote_launch_options)
        .build())
}

fn env_allowed(name: &str) -> bool {
    if HOST_ENV_DENY.contains(&name) || CREDENTIAL_ENV.contains(&name) {
        return false;
    }
    if name.starts_with("BOSS_HUB_") {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::ExecutionStatus;
    use std::path::PathBuf;

    fn chore_fixture(workspace: &Path) -> (WorkDb, WorkExecution, WorkItem) {
        let db = boss_work_db::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let mut task = crate::test_support::create_test_chore(&db, &product.id, "Widget import");
        task.driver = Some("claude".into());
        task.effort_level = Some(boss_protocol::EffortLevel::Small);
        task.description = "Implement widget import.".into();
        let mut execution = crate::test_support::create_ready_chore_execution(&db, &task.id);
        execution.status = ExecutionStatus::Running;
        execution.repo_remote_url = "git@github.com:org/repo.git".into();
        execution.workspace_path = Some(workspace.to_string_lossy().into_owned());
        (db, execution, WorkItem::Chore(task))
    }

    fn opts(bazel_workspace: Option<bool>) -> WorkerSpawnOpts {
        WorkerSpawnOpts::builder()
            .review_signal_checks(|_| &[])
            .maybe_bazel_workspace(bazel_workspace)
            .build()
    }

    #[tokio::test]
    async fn remote_claude_kill_switch_matches_settings_and_wire_launch_options() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        let flags = boss_feature_flags::FeatureFlagsStore::new(workspace.path().join("flags.toml"));
        for enabled in [true, false] {
            flags
                .set(boss_feature_flags::CLAUDE_NONINTERACTIVE_WORKERS_FLAG, enabled)
                .unwrap();
            let spawn = compose_remote_spawn(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("worker")
                    .host_id("spoke")
                    .execution(&execution)
                    .item(&item)
                    .workspace_path(workspace.path())
                    .events_socket_path(Path::new("/spoke/events.sock"))
                    .lease_id("lease")
                    .workspace_id("workspace")
                    .opts(opts(Some(true)))
                    .replica_feature_flags(&flags)
                    .build(),
            )
            .await
            .unwrap();
            assert_eq!(spawn.disable_claude_noninteractive, !enabled);
            for name in ["DISABLE_AUTOUPDATER", "CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY"] {
                let value = spawn
                    .env
                    .iter()
                    .find(|env| env.name == name)
                    .map(|env| env.value.as_str());
                assert_eq!(value, enabled.then_some("1"), "{name}");
            }
            let settings: serde_json::Value = serde_json::from_slice(&spawn.settings_json).unwrap();
            assert_eq!(
                settings["enabledPlugins"]["cc-plugin-plan@builtin"].as_bool(),
                enabled.then_some(false)
            );
        }
    }

    #[tokio::test]
    async fn remote_waiting_kill_switches_roll_back_prompt_and_rules() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        let flags = boss_feature_flags::FeatureFlagsStore::new(workspace.path().join("flags.toml"));
        for native in [true, false] {
            flags
                .set(boss_feature_flags::NATIVE_COMMAND_WAITING_FLAG, native)
                .unwrap();
            let spawn = compose_remote_spawn(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("worker")
                    .host_id("spoke")
                    .execution(&execution)
                    .item(&item)
                    .workspace_path(workspace.path())
                    .events_socket_path(Path::new("/spoke/events.sock"))
                    .lease_id("lease")
                    .workspace_id("workspace")
                    .opts(opts(Some(true)))
                    .replica_feature_flags(&flags)
                    .build(),
            )
            .await
            .unwrap();
            let prompt = String::from_utf8(spawn.prompt_utf8.clone()).unwrap();
            let rules = spawn.agent_rules.as_ref().expect("remote spawn ships agent rules");
            for text in [&prompt, rules] {
                assert_eq!(
                    text.contains("propose wait --reason"),
                    !native,
                    "native={native}:\n{text}"
                );
            }
        }
        flags
            .set(boss_feature_flags::NATIVE_COMMAND_WAITING_FLAG, false)
            .unwrap();
        flags
            .set(boss_feature_flags::END_TURN_WHILE_WAITING_FLAG, false)
            .unwrap();
        let spawn = compose_remote_spawn(
            ComposeRemoteSpawn::builder()
                .db(&db)
                .worker_id("worker")
                .host_id("spoke")
                .execution(&execution)
                .item(&item)
                .workspace_path(workspace.path())
                .events_socket_path(Path::new("/spoke/events.sock"))
                .lease_id("lease")
                .workspace_id("workspace")
                .opts(opts(Some(true)))
                .replica_feature_flags(&flags)
                .build(),
        )
        .await
        .unwrap();
        let prompt = String::from_utf8(spawn.prompt_utf8).unwrap();
        let rules = spawn.agent_rules.expect("remote spawn ships agent rules");
        for text in [&prompt, &rules] {
            assert!(
                text.contains("keep polling"),
                "in-turn polling wording missing:\n{text}"
            );
        }
    }

    #[tokio::test]
    async fn remote_preparation_preserves_terminal_selection_in_prompt_and_rules() {
        use crate::worker_setup::WorkerTerminalProtocol;
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        for protocol in [WorkerTerminalProtocol::Legacy, WorkerTerminalProtocol::Normal] {
            let mut options = opts(Some(true));
            options.worker_terminal_protocol = protocol;
            let spawn = compose_remote_spawn(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("worker")
                    .host_id("spoke")
                    .execution(&execution)
                    .item(&item)
                    .workspace_path(workspace.path())
                    .events_socket_path(Path::new("/spoke/events.sock"))
                    .lease_id("lease")
                    .workspace_id("workspace")
                    .opts(options)
                    .build(),
            )
            .await
            .unwrap();
            let prompt = String::from_utf8(spawn.prompt_utf8).unwrap();
            for text in [&prompt, spawn.agent_rules.as_ref().unwrap()] {
                assert_eq!(
                    text.contains("## Worker completion protocol"),
                    protocol == WorkerTerminalProtocol::Normal
                );
                if protocol == WorkerTerminalProtocol::Normal {
                    assert!(text.contains(&protocol.directive(boss_engine_worker_bin::WORKER_BOSS_INVOCATION)));
                    assert!(!text.contains("$BOSS_PR_URL_OUTPUT"));
                }
            }
        }
    }

    #[tokio::test]
    async fn paused_review_never_prepares_a_remote_launch() {
        let workspace = tempfile::tempdir().unwrap();
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_test_product(&db);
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
                crate::work::CreateExecutionInput::builder()
                    .work_item_id(task.id.clone())
                    .kind(ExecutionKind::PrReview)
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

        let composed = boss_github::with_github_traffic_enabled_for_test(
            false,
            compose_remote_spawn_with_config(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("review")
                    .host_id("spoke")
                    .execution(&execution)
                    .item(&work_item)
                    .workspace_path(workspace.path())
                    .events_socket_path(Path::new("/spoke/events.sock"))
                    .lease_id("lease")
                    .workspace_id("workspace")
                    .opts(opts(Some(true)))
                    .build(),
            ),
        )
        .await
        .unwrap();
        let reason = composed.expect_err("paused review must not produce a spawn");
        assert!(reason.contains("GitHub API traffic is paused"), "{reason}");
    }

    #[tokio::test]
    async fn retired_terse_arm_never_applies_to_remote_agy_spawn() {
        use crate::feature_flags::{ExperimentArm, ExperimentArmSet, TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT};
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, mut item) = chore_fixture(workspace.path());
        if let WorkItem::Chore(task) = &mut item {
            task.driver = Some("agy".into());
        }
        // The real Agy plan is host-local. Reuse the remote-driver fixture
        // to exercise composition and persistence for its channel-less slug.
        let mut descriptor = crate::driver::test_support::stub_descriptor();
        descriptor.name = "agy";
        let stub = crate::driver::test_support::StubDriver::new(
            descriptor,
            crate::driver::CapabilitySet::new([crate::driver::Capability::Spawn]),
        )
        .with_remote_spawn_host_independent(true)
        .with_hooks_in_worker_settings(true);
        let registry = DriverRegistry::default().with_driver("agy", std::sync::Arc::new(stub));
        let mut arms = ExperimentArmSet::new();
        arms.insert(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ExperimentArm::Treatment);
        let spawn = compose_remote_spawn(
            ComposeRemoteSpawn::builder()
                .db(&db)
                .driver_registry(&registry)
                .worker_id("worker")
                .host_id("spoke")
                .execution(&execution)
                .item(&item)
                .workspace_path(workspace.path())
                .events_socket_path(Path::new("/spoke/events.sock"))
                .lease_id("lease")
                .workspace_id("workspace")
                .opts(
                    WorkerSpawnOpts::builder()
                        .review_signal_checks(|_| &[])
                        .bazel_workspace(true)
                        .experiment_arms(arms)
                        .build(),
                )
                .build(),
        )
        .await
        .unwrap();
        let crate::work::StoredLaunchEvidence::Recorded(records) = db.launch_evidence(&execution.id, None, 1).unwrap()
        else {
            panic!("missing remote launch evidence");
        };
        let directive = "**Do not narrate between tool calls.**";
        assert_eq!(records[0].transport, "spoke");
        assert_eq!(records[0].instruction_payloads.as_deref(), Some(&[][..]));
        assert_eq!(records[0].experiment_directives.as_deref(), Some(&[][..]));
        assert_eq!(
            records[0].applications.get(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT),
            Some(&crate::work::TreatmentApplication::not_applied("retired_dropped"))
        );
        assert!(!String::from_utf8(spawn.prompt_utf8).unwrap().contains(directive));
    }

    #[tokio::test]
    async fn restricted_worker_posture_is_preserved_and_kinds_needing_denied_commands_reject_remote_paths() {
        let workspace = Path::new("/remote/nonexistent/workspace");
        let (db, mut execution, item) = chore_fixture(workspace);
        for (kind, rejection) in [
            (ExecutionKind::AnswerAgent, None),
            (ExecutionKind::PrReviewGuide, Some("host-local git store")),
            (ExecutionKind::CiRemediation, Some("mark-noop")),
            (ExecutionKind::AutomationTriage, Some("task create --automation")),
            (ExecutionKind::Progression, Some("progression supervision")),
            (ExecutionKind::ProjectDesign, Some("set-design-doc")),
        ] {
            execution.kind = kind.clone();
            let result = compose_remote_spawn(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("worker")
                    .host_id("spoke")
                    .execution(&execution)
                    .item(&item)
                    .workspace_path(workspace)
                    .events_socket_path(Path::new("/spoke/events.sock"))
                    .lease_id("lease")
                    .workspace_id("workspace")
                    .opts(opts(Some(true)))
                    .build(),
            )
            .await;
            match rejection {
                Some(text) => assert!(result.unwrap_err().to_string().contains(text), "{kind:?}"),
                None => {
                    let spawn = result.unwrap();
                    assert_eq!(spawn.permission_mode.as_deref(), Some("dontAsk"));
                    let rules = spawn.agent_rules.as_deref().unwrap();
                    assert!(!rules.is_empty());
                    assert!(
                        rules.contains(crate::worker_setup::COMPACT_INSTRUCTIONS_HEADING),
                        "{kind:?}"
                    );
                    assert!(
                        spawn
                            .required_features
                            .iter()
                            .any(|f| f.name == "spawn-worker-posture" && f.revision == 1)
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn ci_fix_revisions_reject_remote_composition_but_other_revisions_remain_eligible() {
        let workspace = Path::new("/remote/workspace");
        let (db, mut execution, mut item) = chore_fixture(workspace);
        execution.kind = ExecutionKind::RevisionImplementation;
        for provenance in ["human", "merge-conflict:attempt", "ci-fix:attempt"] {
            if let WorkItem::Chore(task) = &mut item {
                task.created_via = provenance.into();
            }
            let result = compose_remote_spawn(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("worker")
                    .host_id("spoke")
                    .execution(&execution)
                    .item(&item)
                    .workspace_path(workspace)
                    .events_socket_path(Path::new("/spoke/events.sock"))
                    .lease_id("lease")
                    .workspace_id("workspace")
                    .opts(opts(Some(true)))
                    .build(),
            )
            .await;
            if provenance.starts_with("ci-fix:") {
                let error = result.unwrap_err().to_string();
                for verb in ["mark-noop", "mark-retriggered", "classify", "mark-succeeded-via-rebase"] {
                    assert!(error.contains(verb));
                }
            } else {
                assert!(result.is_ok(), "{provenance}: {result:?}");
            }
        }
    }

    #[tokio::test]
    async fn compose_remote_spawn_requires_bazel_override() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        let err = compose_remote_spawn(ComposeRemoteSpawn {
            db: &db,
            worker_id: "worker-1",
            host_id: "spoke-1",
            execution: &execution,
            item: &item,
            workspace_path: workspace.path(),
            events_socket_path: Path::new("/spoke/run/events.sock"),
            cube_change_id: None,
            lease_id: "lease-1",
            workspace_id: "ws-1",
            driver_registry: None,
            replica_feature_flags: None,
            record_launch_evidence: true,
            opts: opts(None),
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("bazel_workspace"), "error was: {err:#}");
    }

    #[tokio::test]
    async fn compose_remote_spawn_does_not_probe_local_workspace_markers() {
        let workspace = tempfile::tempdir().unwrap();
        // Without the explicit override, this directory has no Bazel marker.
        let (db, mut execution, mut item) = chore_fixture(workspace.path());
        let product_id = workspace.path().display().to_string();
        if let WorkItem::Chore(task) = &mut item {
            task.product_id = product_id.clone();
        }
        execution.cube_lease_id = Some("probe-lease".into());
        std::fs::write(workspace.path().join("package.json"), "{}").unwrap();
        std::fs::create_dir_all(workspace.path().join(".github")).unwrap();
        std::fs::write(
            workspace.path().join(".github/PULL_REQUEST_TEMPLATE.md"),
            "hub-local-template-sentinel",
        )
        .unwrap();
        let spawn = compose_remote_spawn(ComposeRemoteSpawn {
            db: &db,
            worker_id: "worker-1",
            host_id: "spoke-1",
            execution: &execution,
            item: &item,
            workspace_path: workspace.path(),
            events_socket_path: Path::new("/spoke/run/events.sock"),
            cube_change_id: None,
            lease_id: "lease-1",
            workspace_id: "ws-1",
            driver_registry: None,
            replica_feature_flags: None,
            record_launch_evidence: true,
            opts: opts(Some(true)),
        })
        .await
        .unwrap();
        let prompt = String::from_utf8(spawn.prompt_utf8.clone()).unwrap();
        assert!(
            prompt.contains("This repository is a Bazel workspace"),
            "explicit bazel_workspace=true must not be overwritten by a local empty dir"
        );
        assert!(
            prompt.contains("$BOSS_STRUCTURED_OUTPUT"),
            "structured output must be the spoke-side env var, not a hub-local path"
        );

        let original_prompt = prompt;
        std::fs::write(workspace.path().join("MODULE.bazel"), "").unwrap();
        let spawn = compose_remote_spawn(ComposeRemoteSpawn {
            db: &db,
            worker_id: "worker-1",
            host_id: "spoke-1",
            execution: &execution,
            item: &item,
            workspace_path: workspace.path(),
            events_socket_path: Path::new("/spoke/run/events.sock"),
            cube_change_id: None,
            lease_id: "lease-1",
            workspace_id: "ws-1",
            driver_registry: None,
            replica_feature_flags: None,
            record_launch_evidence: false,
            opts: opts(Some(false)),
        })
        .await
        .unwrap();
        let prompt = String::from_utf8(spawn.prompt_utf8).unwrap();
        assert!(!prompt.contains("hub-local-template-sentinel"));
        assert!(!prompt.contains("npm/Node"));
        assert!(
            prompt.contains("This repository is not a Bazel workspace"),
            "explicit bazel_workspace=false must ignore a local MODULE.bazel"
        );
        let crate::work::StoredLaunchEvidence::Recorded(history) = db.launch_evidence(&execution.id, None, 10).unwrap()
        else {
            panic!("missing original launch");
        };
        assert_eq!(history.len(), 1, "recomposition must not invent another launch");
        assert_eq!(
            db.launch_prompt(&execution.id, history[0].launch_id, 1_000_000)
                .unwrap(),
            crate::work::LaunchPrompt::Text(original_prompt)
        );
        let empty = tempfile::tempdir().unwrap();
        assert!(
            crate::pr_template::load(&product_id, "probe-lease", empty.path()).is_empty(),
            "remote composition must not cache hub-local PR templates"
        );
    }

    #[tokio::test]
    async fn review_output_contract_only_exists_when_rendered() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, mut execution, mut item) = chore_fixture(workspace.path());
        execution.kind = ExecutionKind::PrReview;
        for rendered in [false, true] {
            if let WorkItem::Chore(task) = &mut item {
                task.pr_url = rendered.then(|| "fixture-pr".into());
            }
            let spawn = compose_remote_spawn(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("worker")
                    .host_id("spoke-1")
                    .execution(&execution)
                    .item(&item)
                    .workspace_path(workspace.path())
                    .events_socket_path(Path::new("/spoke/run/events.sock"))
                    .lease_id("lease")
                    .workspace_id("workspace")
                    .opts(opts(Some(true)))
                    .build(),
            )
            .await
            .unwrap();
            assert_eq!(
                spawn.structured_output_kind.as_deref(),
                rendered.then_some("review-result")
            );
            assert!(!spawn.pr_url_output);
            assert_eq!(
                String::from_utf8(spawn.prompt_utf8)
                    .unwrap()
                    .contains("$BOSS_STRUCTURED_OUTPUT"),
                rendered
            );
        }
    }

    #[tokio::test]
    async fn compose_remote_spawn_payload_has_driver_prompt_settings_and_run_identity() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        let spawn = compose_remote_spawn(ComposeRemoteSpawn {
            db: &db,
            worker_id: "worker-1",
            host_id: "spoke-1",
            execution: &execution,
            item: &item,
            workspace_path: Path::new("/remote/ws"),
            events_socket_path: Path::new("/spoke/run/events.sock"),
            cube_change_id: None,
            lease_id: "lease-1",
            workspace_id: "ws-1",
            driver_registry: None,
            replica_feature_flags: None,
            record_launch_evidence: true,
            opts: opts(Some(true)),
        })
        .await
        .unwrap();
        spawn.validate().expect("composed spawn must validate");
        let crate::work::StoredLaunchEvidence::Recorded(records) = db.launch_evidence(&execution.id, None, 10).unwrap()
        else {
            panic!("missing remote launch evidence")
        };
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].transport, "spoke");
        assert_eq!(
            db.launch_prompt(&execution.id, records[0].launch_id, 1024 * 1024)
                .unwrap(),
            crate::work::LaunchPrompt::Text(String::from_utf8(spawn.prompt_utf8.clone()).unwrap())
        );

        assert_eq!(spawn.lease_id, "lease-1");
        assert_eq!(spawn.workspace_id, "ws-1");
        assert_eq!(spawn.driver_id, "claude");
        assert_eq!(spawn.effort.as_deref(), Some("medium"));
        assert_eq!(spawn.structured_output_kind.as_deref(), Some("followups"));
        assert!(spawn.pr_url_output);
        assert_eq!(
            spawn.required_features,
            vec![
                boss_protocol_spoke::v1::Feature {
                    name: "spawn-worker-posture".into(),
                    revision: 1,
                },
                boss_protocol_spoke::v1::Feature {
                    name: "spawn-launch-inputs".into(),
                    revision: 1,
                }
            ]
        );
        assert!(!spawn.model.is_empty());
        assert!(!spawn.prompt_utf8.is_empty());
        let settings = String::from_utf8(spawn.settings_json.clone()).unwrap();
        assert!(
            settings.contains("/spoke/run/events.sock"),
            "settings should name the spoke-owned socket"
        );
        assert!(
            !settings.contains("boss-path-guard.py") && !settings.contains("BOSS_DATA_DIR="),
            "remote settings must not install the hub data-dir path-guard: {settings}"
        );
        assert!(
            spawn
                .env
                .iter()
                .any(|env| env.name == "BOSS_RUN_ID" && env.value == execution.id),
            "run identity missing from env: {:?}",
            spawn.env
        );
        assert!(
            spawn
                .env
                .iter()
                .all(|env| env.name != "ANTHROPIC_API_KEY" && env.name != "BOSS_EVENTS_SOCKET"),
            "credential or hub events env leaked: {:?}",
            spawn.env
        );
        assert!(
            spawn
                .env
                .iter()
                .all(|env| { env.name != boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_PATH_ENV }),
            "hub must not send BOSS_FEATURE_FLAGS_PATH; the spoke owns the replica path: {:?}",
            spawn.env
        );
        assert!(
            !settings.contains("BOSS_FEATURE_FLAGS_PATH="),
            "hub must not bake BOSS_FEATURE_FLAGS_PATH into remote settings: {settings}"
        );
        assert!(
            spawn
                .env
                .iter()
                .any(|env| env.name == boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_TOML_ENV),
            "feature-flags replica payload missing from env: {:?}",
            spawn.env
        );
    }

    #[tokio::test]
    async fn compose_remote_spawn_propagates_persisted_github_repo_admin_guard_override() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        let flags_store = boss_feature_flags::FeatureFlagsStore::new(workspace.path().join("feature-flags.toml"));
        let (initial_generation, _) = flags_store.snapshot_toml().unwrap();
        flags_store
            .set(boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG, false)
            .unwrap();
        let spawn = compose_remote_spawn(
            ComposeRemoteSpawn::builder()
                .db(&db)
                .worker_id("worker-1")
                .host_id("spoke-a")
                .execution(&execution)
                .item(&item)
                .workspace_path(workspace.path())
                .events_socket_path(Path::new("/spoke/run/events.sock"))
                .lease_id("lease-1")
                .workspace_id("ws-1")
                .opts(opts(Some(false)))
                .replica_feature_flags(&flags_store)
                .build(),
        )
        .await
        .unwrap();
        let toml = spawn
            .env
            .iter()
            .find(|env| env.name == boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_TOML_ENV)
            .map(|env| env.value.as_str())
            .expect("BOSS_FEATURE_FLAGS_TOML must be present");
        assert!(
            toml.contains("github_repo_admin_guard = false"),
            "persisted override must be in Spawn.env: {toml:?}"
        );
        let generation: u64 = spawn
            .env
            .iter()
            .find(|env| env.name == boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_GENERATION_ENV)
            .and_then(|env| env.value.parse().ok())
            .expect("BOSS_FEATURE_FLAGS_GENERATION must be present");
        assert!(
            generation > initial_generation,
            "expected generation > {initial_generation} after set(), got {generation}"
        );
    }

    #[test]
    fn restarted_store_snapshot_replaces_pre_restart_snapshot_after_tracker_reset() {
        let dir = tempfile::tempdir().unwrap();
        let flags_path = dir.path().join("feature-flags.toml");
        let replica_path = dir.path().join("events.feature-flags.toml");

        let pre_restart = boss_feature_flags::FeatureFlagsStore::new(flags_path.clone());
        for _ in 0..40 {
            pre_restart
                .set(boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG, false)
                .unwrap();
        }
        let (stale_generation, stale_toml) = pre_restart.snapshot_toml().unwrap();
        // Flip back to true on disk before restart so the post-restart sync
        // carries a different state from the stale outbox command.
        pre_restart
            .set(boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG, true)
            .unwrap();

        // Simulate an engine restart at a later wall-clock microsecond.
        std::thread::sleep(std::time::Duration::from_millis(2));
        let post_restart = boss_feature_flags::FeatureFlagsStore::new(flags_path);
        post_restart.load().unwrap();
        let (fresh_generation, fresh_toml) = post_restart.snapshot_toml().unwrap();
        assert!(
            fresh_generation > stale_generation,
            "post-restart generation ({fresh_generation}) must exceed pre-restart generation ({stale_generation})"
        );

        // Spoke resets its tracker to 0 on Welcome, then executes an
        // unreceipted pre-restart command ahead of the new connect-time push.
        let tracker = std::sync::atomic::AtomicU64::new(0);
        assert!(
            boss_engine_driver::github_repo_admin_guard::apply_replica_if_fresh(
                &replica_path,
                &stale_toml,
                stale_generation,
                Some(&tracker),
            )
            .unwrap()
        );
        assert!(
            std::fs::read_to_string(&replica_path)
                .unwrap()
                .contains("github_repo_admin_guard = false")
        );

        // The restarted hub's connect-time snapshot must still replace it.
        assert!(
            boss_engine_driver::github_repo_admin_guard::apply_replica_if_fresh(
                &replica_path,
                &fresh_toml,
                fresh_generation,
                Some(&tracker),
            )
            .unwrap(),
            "post-restart snapshot must not be ignored as stale"
        );
        assert!(
            std::fs::read_to_string(&replica_path)
                .unwrap()
                .contains("github_repo_admin_guard = true")
        );
    }

    #[tokio::test]
    async fn compose_remote_spawn_omits_compact_instructions_for_non_claude_drivers() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, mut item) = chore_fixture(workspace.path());
        if let WorkItem::Chore(task) = &mut item {
            task.driver = Some("codex".into());
        }
        // Codex is a supported driver, but its production spawn plan is
        // host-local. A remote-eligible stub registered under the same slug
        // lets compose_remote_spawn finish so the agent-rules call site can
        // be asserted against a non-Claude driver_id.
        let mut descriptor = crate::driver::test_support::stub_descriptor();
        descriptor.name = "codex";
        let stub = crate::driver::test_support::StubDriver::new(
            descriptor,
            crate::driver::CapabilitySet::new([crate::driver::Capability::Spawn]),
        )
        .with_remote_spawn_host_independent(true)
        .with_hooks_in_worker_settings(true);
        let registry = crate::driver::DriverRegistry::default().with_driver("codex", std::sync::Arc::new(stub));
        let spawn = compose_remote_spawn(
            ComposeRemoteSpawn::builder()
                .db(&db)
                .worker_id("worker-1")
                .host_id("spoke-1")
                .execution(&execution)
                .item(&item)
                .workspace_path(workspace.path())
                .events_socket_path(Path::new("/spoke/run/events.sock"))
                .lease_id("lease-1")
                .workspace_id("ws-1")
                .opts(opts(Some(true)))
                .driver_registry(&registry)
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(spawn.driver_id, "codex");
        let rules = spawn.agent_rules.as_deref().unwrap();
        assert!(!rules.is_empty());
        assert!(
            !rules.contains(crate::worker_setup::COMPACT_INSTRUCTIONS_HEADING),
            "non-Claude remote agent rules must omit compact instructions"
        );
    }

    #[test]
    fn require_launch_inputs_only_when_a_launch_input_is_set() {
        let required = |mut spawn: Spawn| {
            require_launch_inputs(&mut spawn);
            spawn.required_features
        };
        assert!(required(Spawn::default()).is_empty());
        for spawn in [
            Spawn {
                effort: Some("high".into()),
                ..Default::default()
            },
            Spawn {
                structured_output_kind: Some("followups".into()),
                ..Default::default()
            },
            Spawn {
                pr_url_output: true,
                ..Default::default()
            },
        ] {
            let features = required(spawn);
            assert_eq!(features.len(), 1);
            assert_eq!(features[0].name, "spawn-launch-inputs");
            assert_eq!(features[0].revision, 1);
        }
    }

    #[tokio::test]
    async fn compose_remote_spawn_with_config_preserves_launch_record_and_qualification() {
        for (effort, model, qualifies) in [
            (boss_protocol::EffortLevel::Small, "opus", false),
            (boss_protocol::EffortLevel::Large, "fable", true),
        ] {
            let workspace = tempfile::tempdir().unwrap();
            let (db, mut execution, mut item) = chore_fixture(workspace.path());
            execution.kind = ExecutionKind::InvestigationImplementation;
            if let WorkItem::Chore(task) = &mut item {
                task.kind = boss_protocol::TaskKind::Investigation;
                task.reasoning = Some(boss_protocol::ReasoningMode::Investigation);
                task.effort_level = Some(effort);
            }
            let (_spawn, config) = compose_remote_spawn_with_config(
                ComposeRemoteSpawn::builder()
                    .db(&db)
                    .worker_id("worker-1")
                    .host_id("spoke-1")
                    .execution(&execution)
                    .item(&item)
                    .workspace_path(Path::new("/remote/ws"))
                    .events_socket_path(Path::new("/spoke/run/events.sock"))
                    .lease_id("lease-1")
                    .workspace_id("ws-1")
                    .opts(opts(Some(true)))
                    .build(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(config.driver, "claude");
            assert_eq!(config.experiment_arms.as_deref(), Some("{}"));
            assert_eq!(config.matched_experiments, Some(Vec::new()));
            assert_eq!(config.model, model);
            assert_eq!(config.investigation_routing_qualifies, Some(qualifies));
        }
    }

    #[tokio::test]
    async fn spoke_first_launch_opens_outcome_ledger_and_pins_empty_arms_on_local_relaunch() {
        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        let (_spawn, spoke_config) = compose_remote_spawn_with_config(
            ComposeRemoteSpawn::builder()
                .db(&db)
                .worker_id("worker-1")
                .host_id("spoke-1")
                .execution(&execution)
                .item(&item)
                .workspace_path(workspace.path())
                .events_socket_path(Path::new("/spoke/run/events.sock"))
                .lease_id("lease-1")
                .workspace_id("ws-1")
                .opts(opts(Some(true)))
                .build(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(spoke_config.driver, "claude");
        assert_eq!(spoke_config.experiment_arms.as_deref(), Some("{}"));

        // Persisting the spoke SpawnConfig opens the PR family outcome ledger with
        // the spoke's driver as first_driver and pins experiment_arms to "{}".
        db.record_execution_launch(
            &crate::work::ExecutionLaunchRecord::builder()
                .execution_id(&execution.id)
                .driver(&spoke_config.driver)
                .model(&spoke_config.model)
                .maybe_effort_level(spoke_config.effort_level)
                .maybe_effort_value(spoke_config.persisted_effort_value())
                .effort_source(spoke_config.effort_source.as_str())
                .maybe_experiment_arms(spoke_config.experiment_arms.as_deref())
                .build(),
        )
        .unwrap();
        assert_eq!(
            db.stored_experiment_arms(&execution.id).unwrap(),
            crate::work::StoredExperimentArms::Recorded("{}".into())
        );
        let root = db.experiment_family_root(&execution).unwrap();
        assert_eq!(
            db.experiment_family_first_driver(&root).unwrap().as_deref(),
            Some("claude")
        );

        // A later local relaunch of the same execution with active experiment flags
        // reuses the recorded "{}" arm set instead of drawing new arms mid-execution.
        let flags = std::sync::Arc::new(crate::feature_flags::FeatureFlagsStore::new(
            workspace.path().join("feature-flags.toml"),
        ));
        flags.set("token_experiments", true).unwrap();
        let local_relaunch = compose_worker_spawn(
            &db,
            "worker-2",
            &execution,
            &item,
            workspace.path(),
            None,
            WorkerSpawnOpts::builder()
                .review_signal_checks(|_| &[])
                .feature_flags(flags)
                .bazel_workspace(true)
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(local_relaunch.spawn_config.experiment_arms.as_deref(), Some("{}"));
    }

    #[tokio::test]
    async fn compose_remote_spawn_sets_checkleft_show_progress_when_flag_enabled_and_omits_when_disabled() {
        use boss_feature_flags::flags::checkleft_no_progress_ui::{
            CHECKLEFT_NO_PROGRESS_UI_FLAG, CHECKLEFT_SHOW_PROGRESS_ENV,
        };

        let workspace = tempfile::tempdir().unwrap();
        let (db, execution, item) = chore_fixture(workspace.path());
        let flags = crate::feature_flags::FeatureFlagsStore::new(workspace.path().join("feature-flags.toml"));

        let spawn_enabled = compose_remote_spawn(
            ComposeRemoteSpawn::builder()
                .db(&db)
                .worker_id("worker-1")
                .host_id("spoke-1")
                .execution(&execution)
                .item(&item)
                .workspace_path(workspace.path())
                .events_socket_path(Path::new("/spoke/run/events.sock"))
                .lease_id("lease-1")
                .workspace_id("ws-1")
                .opts(opts(Some(true)))
                .replica_feature_flags(&flags)
                .build(),
        )
        .await
        .unwrap();
        assert_eq!(
            spawn_enabled
                .env
                .iter()
                .find(|entry| entry.name == CHECKLEFT_SHOW_PROGRESS_ENV)
                .map(|entry| entry.value.as_str()),
            Some("false"),
            "default-ON checkleft_no_progress_ui flag must populate CHECKLEFT_SHOW_PROGRESS=false on spoke spawn",
        );

        flags.set(CHECKLEFT_NO_PROGRESS_UI_FLAG, false).unwrap();
        let spawn_disabled = compose_remote_spawn(
            ComposeRemoteSpawn::builder()
                .db(&db)
                .worker_id("worker-2")
                .host_id("spoke-1")
                .execution(&execution)
                .item(&item)
                .workspace_path(workspace.path())
                .events_socket_path(Path::new("/spoke/run/events.sock"))
                .lease_id("lease-2")
                .workspace_id("ws-1")
                .opts(opts(Some(true)))
                .replica_feature_flags(&flags)
                .build(),
        )
        .await
        .unwrap();
        assert!(
            !spawn_disabled
                .env
                .iter()
                .any(|entry| entry.name == CHECKLEFT_SHOW_PROGRESS_ENV),
            "disabling checkleft_no_progress_ui must omit CHECKLEFT_SHOW_PROGRESS from spoke spawn",
        );
    }
}
