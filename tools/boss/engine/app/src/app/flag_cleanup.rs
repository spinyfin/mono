//! Human-confirmed cleanup briefs derived from the live flag registry.
use super::super::*;
use boss_feature_flags::{ExperimentState, FeatureFlagsStore, ab_split_flag_name};
use boss_protocol::{CreateChoreInput, EffortLevel, ReasoningMode};

const APP_STALL_FLAG: &str = "boss.uiStalls.monitoring";
const APP_LOCK_RECOVERY_FLAG: &str = "boss.engine.lockRecovery";

struct Target {
    name: String,
    description: String,
    registration: String,
    experiment: Option<boss_feature_flags::ExperimentSpec>,
}

impl Target {
    fn resolve(name: &str, flags: &FeatureFlagsStore) -> anyhow::Result<Self> {
        if name == APP_STALL_FLAG {
            return Ok(Self {
                name: name.into(),
                description: "App-local main-thread hang watchdog; records stalls with backtraces.".into(),
                registration: "tools/boss/app-macos/Sources/Diagnostics/MainThreadStallMonitor.swift (enabledKey), and AppFeatureFlagsSection in FeatureFlagsViewer.swift".into(),
                experiment: None,
            });
        }
        if name == APP_LOCK_RECOVERY_FLAG {
            return Ok(Self {
                name: name.into(),
                description: "App-local kill switch for adopting a healthy compatible engine lock holder or retrying launch failures with backoff.".into(),
                registration: "tools/boss/app-macos/Sources/EngineProcessController.swift (lockRecoveryEnabledKey), and AppFeatureFlagsSection in FeatureFlagsViewer.swift".into(),
                experiment: None,
            });
        }
        let experiment = flags
            .experiment_specs()
            .iter()
            .find(|spec| spec.key == name || (spec.splits && ab_split_flag_name(spec.key) == name))
            .copied();
        let name = experiment.map_or(name, |spec| spec.key);
        let spec = flags
            .flag_specs()
            .iter()
            .find(|spec| spec.name == name)
            .ok_or_else(|| anyhow::anyhow!("Unknown flag: {name}"))?;
        Ok(Self {
            name: name.into(),
            description: spec.description.into(),
            registration: format!(
                "tools/boss/engine/feature-flags/src/flags/{name}.rs (search companion registrations too)"
            ),
            experiment,
        })
    }

    fn state(&self, flags: &FeatureFlagsStore, local: Option<bool>) -> anyhow::Result<(String, Option<bool>)> {
        let enabled = if self.name == APP_STALL_FLAG || self.name == APP_LOCK_RECOVERY_FLAG {
            local.ok_or_else(|| anyhow::anyhow!("The app must report the current setting for {}", self.name))?
        } else {
            flags.is_enabled(&self.name)
        };
        if let Some(spec) = self.experiment {
            return Ok(match flags.experiment_state(spec.key) {
                ExperimentState::Split => ("Split between ON and OFF groups".into(), None),
                ExperimentState::Held { holder } => (
                    format!(
                        "Flag is {}; currently held by {holder}, so the experiment is inactive",
                        on_off(enabled)
                    ),
                    None,
                ),
                ExperimentState::Off if enabled => (
                    "Flag is ON, but the experiment is inactive because its master switch or a required flag is OFF"
                        .into(),
                    None,
                ),
                ExperimentState::All
                    if spec.focus.applicable_drivers.drivers().is_some() || spec.focus.run_predicate.is_some() =>
                {
                    ("ON for eligible runs; OFF outside the experiment's scope".into(), None)
                }
                ExperimentState::All => ("ON for all eligible runs".into(), Some(true)),
                ExperimentState::Off => ("OFF".into(), Some(false)),
            });
        }
        // This older rollout uses PR parity rather than the token registry.
        if self.name == boss_feature_flags::CONFLICT_RESOLUTION_DEFERRAL_FLAG
            && enabled
            && flags.is_enabled(boss_feature_flags::CONFLICT_RESOLUTION_DEFERRAL_AB_SPLIT_FLAG)
        {
            return Ok(("Split between ON and OFF pull requests".into(), None));
        }
        Ok((on_off(enabled).into(), Some(enabled)))
    }

    fn brief(&self, enabled: bool) -> String {
        let behavior = if enabled {
            "Make the feature permanently ON: make the chosen behavior unconditional and delete the OFF branch."
        } else {
            "Make the feature permanently OFF: delete the feature code path and keep the OFF behavior unconditionally."
        };
        let mut brief = format!(
            "Remove the `{}` flag.\n\nRegistration: {}\nRegistered behavior: {}\n\n{}\n\nLocate the registration and every reference, including configuration, UI, launch-time snapshots and tests. Delete the flag registration and all flag checks; never leave it registered but defaulted. Delete any split flag and lane membership belonging to this feature. Preserve unrelated features and their registrations. Update documentation that describes this flag as live, and update tests for the permanent behavior. Run the relevant bazel build and bazel test targets and bin/checkleft run. Describe the change by subject in commits and the PR; do not include Boss work-item ids.",
            self.name, self.registration, self.description, behavior,
        );
        if let Some(spec) = self.experiment {
            brief.push_str(&format!(
                "\n\nRetire experiment key `{}` using RETIRED_EXPERIMENTS in tools/boss/engine/feature-flags/src/experiments.rs, with the {} outcome and retirement date. Preserve historical outcome readouts and recorded arms; never reuse the key. Remove its experiment registration, lane membership and dependency references.",
                spec.key, if enabled { "Adopted" } else { "Dropped" },
            ));
            if spec.splits {
                brief.push_str(&format!(
                    " Delete its split companion `{}`.",
                    ab_split_flag_name(spec.key)
                ));
            }
            brief.push_str(" Apply the chosen behavior within the feature's intended eligibility scope; preserve unrelated driver and stage routing.");
        }
        brief
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "ON" } else { "OFF" }
}

pub(in crate::app) async fn handle(ctx: Dispatch, req: FrontendRequest) {
    let FrontendRequest::FeatureFlagCleanup {
        name,
        keep_enabled,
        app_local_enabled,
    } = req
    else {
        unreachable!()
    };
    let result = prepare(&ctx, &name, keep_enabled, app_local_enabled);
    match result {
        Ok(event) => {
            if keep_enabled.is_some()
                && let FrontendEvent::FeatureFlagCleanup {
                    task_id: Some(id),
                    product_id,
                    ..
                } = &event
            {
                publish_work_invalidation(
                    &ctx.server_state,
                    &ctx.session_id,
                    &ctx.request_id,
                    vec![work_product_topic(product_id)],
                    "flag_cleanup_filed",
                    Some(product_id.clone()),
                    vec![id.clone()],
                )
                .await;
                ctx.server_state.execution_coordinator.kick();
            }
            send_response(&ctx.sink, &ctx.request_id, event);
        }
        Err(err) => send_work_error(&ctx.sink, &ctx.request_id, &err),
    }
}

fn prepare(ctx: &Dispatch, name: &str, keep: Option<bool>, local: Option<bool>) -> anyhow::Result<FrontendEvent> {
    anyhow::ensure!(
        ctx.server_state
            .settings
            .is_enabled("coordinator.direct_developer_mode"),
        "Flag cleanup is available only in Direct Boss developer mode"
    );
    let target = Target::resolve(name, &ctx.server_state.feature_flags)?;
    let (mut current_state, mut suggested_enabled) = target.state(&ctx.server_state.feature_flags, local)?;
    if suggested_enabled == Some(true)
        && ctx
            .server_state
            .feature_flags
            .flag_specs()
            .iter()
            .find(|spec| spec.name == target.name)
            .and_then(|spec| spec.capability_id)
            .is_some_and(|cap| !ctx.server_state.capability_registry.is_present(cap))
    {
        current_state = "Flag is ON, but its backing capability is absent from this build".into();
        suggested_enabled = None;
    }
    let product = ctx
        .work_db
        .list_products()?
        .into_iter()
        .find(|product| product.slug == "boss")
        .ok_or_else(|| anyhow::anyhow!("The Boss product is not configured"))?;
    // An existing cleanup wins even if the flag changed since the dialog opened.
    let existing = ctx.work_db.flag_cleanup_task(&product.id, &target.name, None)?;
    let task = match (existing, keep) {
        (Some(task), _) => Some(task),
        (None, None) => None,
        (None, Some(keep)) => {
            anyhow::ensure!(
                suggested_enabled.is_none_or(|current| current == keep),
                "The flag state changed. Open Clean up again to review its current state."
            );
            ctx.work_db.flag_cleanup_task(
                &product.id,
                &target.name,
                Some(
                    CreateChoreInput::builder()
                        .product_id(product.id.clone())
                        .name(format!(
                            "Remove the {} flag and make it permanently {}",
                            target.name,
                            on_off(keep).to_lowercase()
                        ))
                        .description(target.brief(keep))
                        .autostart(true)
                        .effort_level(EffortLevel::Small)
                        .reasoning(ReasoningMode::Standard)
                        .build(),
                ),
            )?
        }
    };
    Ok(FrontendEvent::FeatureFlagCleanup {
        name: target.name,
        current_state,
        suggested_enabled,
        task_id: task.map(|task| task.id),
        product_id: product.id,
    })
}
