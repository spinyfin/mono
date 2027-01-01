//! Human-confirmed cleanup briefs derived from the live flag registry.
use super::super::*;
use boss_protocol::{CreateChoreInput, EffortLevel, ReasoningMode};

use boss_flag_cleanup::{Target, on_off};

pub(in crate::app) async fn handle(ctx: Dispatch, req: rpc::FeatureFlagCleanup) {
    let rpc::FeatureFlagCleanup {
        name,
        keep_enabled,
        app_local_enabled,
    } = req;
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

// ── Automatic 7-day kill-switch cleanup ───────────────────────────────

use boss_flag_cleanup::{BOOT_DELAY, SWEEP_INTERVAL};

/// Spawn the 6-hour automatic cleanup sweep: once 60s after boot, then every
/// six hours. The sweep is the only writer of automatic flag-cleanup chores.
pub(in crate::app) fn spawn_auto_flag_cleanup_sweep(
    state: &std::sync::Arc<ServerState>,
) -> tokio::task::JoinHandle<()> {
    let weak_state = std::sync::Arc::downgrade(state);
    boss_event_bus::spawn_supervised("engine_auto_flag_cleanup_sweep", move || {
        let weak_state = weak_state.clone();
        async move {
            tokio::time::sleep(BOOT_DELAY).await;
            loop {
                let Some(state) = weak_state.upgrade() else {
                    return;
                };
                let now = boss_engine_utils::epoch_time::now_epoch_secs();
                if let Err(error) = run_auto_flag_cleanup_sweep(&state, now).await {
                    tracing::warn!(?error, "automatic flag cleanup sweep failed");
                }
                tokio::time::sleep(SWEEP_INTERVAL).await;
            }
        }
    })
}

pub(in crate::app) fn decision_chore_sweep(
    state: &ServerState,
    now: i64,
    typed: &[boss_feature_flags::KillSwitch],
) -> anyhow::Result<Vec<boss_protocol::Task>> {
    boss_flag_cleanup::decision_chore_sweep(
        &boss_flag_cleanup::Context {
            work_db: &state.work_db,
            feature_flags: &state.feature_flags,
        },
        now,
        typed,
    )
}

pub(in crate::app) async fn run_auto_flag_cleanup_sweep(
    state: &std::sync::Arc<ServerState>,
    now: i64,
) -> anyhow::Result<()> {
    let tasks = boss_flag_cleanup::run(
        &boss_flag_cleanup::Context {
            work_db: &state.work_db,
            feature_flags: &state.feature_flags,
        },
        now,
        &crate::flags::ENGINE_TYPED_KILL_SWITCHES,
    )?;
    for task in tasks {
        publish_work_invalidation(
            state,
            "engine",
            "auto_flag_cleanup",
            vec![work_product_topic(&task.product_id)],
            "flag_cleanup_filed",
            Some(task.product_id.clone()),
            vec![task.id.clone()],
        )
        .await;
        if task.autostart && !task.human_driven {
            state.execution_coordinator.kick();
        }
    }
    Ok(())
}
