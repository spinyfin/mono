//! Flag cleanup policy and durable chore reconciliation.
use boss_feature_flags::{ExperimentState, FeatureFlagsStore, ab_split_flag_name};
use boss_protocol::{CreateChoreInput, EffortLevel, ReasoningMode};
pub use boss_work_db::flag_cleanup_gate::AUTO_FLAG_CLEANUP;

pub const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
pub const BOOT_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

pub struct Context<'a> {
    pub work_db: &'a boss_work_db::WorkDb,
    pub feature_flags: &'a FeatureFlagsStore,
}

const APP_STALL_FLAG: &str = "boss.uiStalls.monitoring";
const APP_LOCK_RECOVERY_FLAG: &str = "boss.engine.lockRecovery";

pub struct Target {
    pub name: String,
    description: String,
    registration: String,
    experiment: Option<boss_feature_flags::ExperimentSpec>,
}

impl Target {
    pub fn resolve(name: &str, flags: &FeatureFlagsStore) -> anyhow::Result<Self> {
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
            registration: if boss_feature_flags::REGISTRY.iter().any(|legacy| legacy.name == name) {
                format!("tools/boss/engine/feature-flags/src/flags/{name}.rs (search companion registrations too)")
            } else {
                format!(
                    "Typed declaration in its owning crate: search for `{name}` in declare_flags! and companion registrations"
                )
            },
            experiment,
        })
    }

    pub fn state(&self, flags: &FeatureFlagsStore, local: Option<bool>) -> anyhow::Result<(String, Option<bool>)> {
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
        Ok((on_off(enabled).into(), Some(enabled)))
    }

    pub fn brief(&self, enabled: bool) -> String {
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

pub fn on_off(enabled: bool) -> &'static str {
    if enabled { "ON" } else { "OFF" }
}

/// Group expired switches for one batch: prefer related categories, cap at 10
/// switches and at the estimated non-deleted-file budget.
pub fn cleanup_batches(
    expired: &[boss_feature_flags::ExpiredKillSwitch],
    specs: &[boss_feature_flags::FeatureFlagSpec],
) -> Vec<Vec<boss_feature_flags::ExpiredKillSwitch>> {
    let mut sorted = expired.to_vec();
    sorted.sort_by_key(|entry| {
        let category = specs
            .iter()
            .find(|spec| spec.name == entry.name)
            .map(|spec| spec.category)
            .unwrap_or("");
        (category, entry.name.clone())
    });
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut estimated_files = 0usize;
    for entry in sorted {
        let next_files = estimated_files + boss_feature_flags::ESTIMATED_FILES_PER_FLAG;
        if !current.is_empty()
            && (current.len() >= boss_feature_flags::CLEANUP_BATCH_MAX_FLAGS
                || next_files > boss_feature_flags::CLEANUP_BATCH_MAX_FILES)
        {
            batches.push(std::mem::take(&mut current));
            estimated_files = 0;
        }
        current.push(entry);
        estimated_files += boss_feature_flags::ESTIMATED_FILES_PER_FLAG;
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn boss_product_id(state: &Context<'_>) -> anyhow::Result<Option<String>> {
    Ok(state
        .work_db
        .list_products()?
        .into_iter()
        .find(|product| product.slug == "boss")
        .map(|product| product.id))
}

fn batch_brief(
    flags: &boss_feature_flags::FeatureFlagsStore,
    expired: &[boss_feature_flags::ExpiredKillSwitch],
    now_epoch_s: i64,
) -> String {
    let mut brief = format!(
        "Remove {} expired kill switch{} from the codebase. Each switch below has been continuously ON for at least 7 days, so the automatic cleanup sweep filed this chore. Delete each flag registration, its OFF fallback branch and its OFF-branch tests; never leave a flag registered but defaulted. Where the live ON state differs from the code default, the live ON state wins.",
        expired.len(),
        if expired.len() == 1 { "" } else { "es" },
    );
    for entry in expired {
        brief.push_str("\n\n---\n\n");
        match Target::resolve(&entry.name, flags) {
            Ok(target) => brief.push_str(&target.brief(true)),
            Err(_) => brief.push_str(&format!(
                "Remove the `{}` kill switch and make its ON behavior unconditional.",
                entry.name
            )),
        }
        let days_on = entry.days_on(now_epoch_s);
        if entry.state_since_exact {
            brief.push_str(&format!(
                "\n\nRecorded time on: on for {days_on} day{}.",
                if days_on == 1 { "" } else { "s" }
            ));
        } else {
            let date = boss_engine_utils::format_local::format_local_epoch(entry.state_since_epoch_s);
            let date = date.split('T').next().unwrap_or(&date);
            brief.push_str(&format!(
                "\n\nRecorded time on: on since at least {date} ({days_on} days)."
            ));
        }
    }
    brief.push_str(
        "\n\nRun the relevant bazel build and bazel test targets and bin/checkleft run. Describe the change by subject in commits and the PR; do not include Boss work-item ids.",
    );
    brief
}

fn file_expired_cleanup_batch(
    state: &Context<'_>,
    product_id: &str,
    now_epoch_s: i64,
) -> anyhow::Result<Option<(boss_protocol::Task, Vec<String>)>> {
    let expired = state.feature_flags.expired_kill_switches(now_epoch_s);
    let candidates: Vec<_> = cleanup_batches(&expired, state.feature_flags.flag_specs())
        .into_iter()
        .flatten()
        .collect();
    let outcome = state
        .work_db
        .flag_cleanup_tasks_batch(product_id, &candidates, |batch| {
            let names: Vec<String> = batch.iter().map(|entry| entry.name.clone()).collect();
            let title = if names.len() == 1 {
                format!("Remove the {} kill switch after 7 days on", names[0])
            } else {
                format!("Remove {} expired kill switches after 7 days on", names.len())
            };
            let input = CreateChoreInput::builder()
                .product_id(product_id.to_owned())
                .name(title)
                .description(batch_brief(state.feature_flags, batch, now_epoch_s))
                .autostart(true)
                .effort_level(EffortLevel::Small)
                .reasoning(ReasoningMode::Standard)
                .build();
            Some(input)
        })?;
    if !outcome.created {
        return Ok(None);
    }
    Ok(outcome.task.map(|task| (task, outcome.flags)))
}

fn is_legacy_cleanup_task(task: &boss_protocol::Task) -> bool {
    task.created_via
        .strip_prefix(boss_protocol::CREATED_VIA_FLAG_CLEANUP_PREFIX)
        .is_some_and(|flags| {
            flags
                .split(',')
                .any(boss_feature_flags::is_classified_legacy_kill_switch)
        })
}

/// Hold the final teardown at `autostart = false` until every classified
/// legacy switch has drained. Creation and project release stamp the hold before dispatch; the
/// sweep also holds older `todo` or `blocked` tasks and releases once when the drain completes.
fn gate_legacy_teardown(state: &Context<'_>, product_id: &str) -> anyhow::Result<()> {
    let Some(teardown) = state.work_db.flag_cleanup_teardown_task(product_id)? else {
        return Ok(());
    };
    let release_key = format!("flag_cleanup.teardown_released:{}", teardown.id);
    if state.work_db.get_metadata(&release_key)?.is_some() {
        return Ok(());
    }
    let hold_key = format!("flag_cleanup.teardown_hold_stamped:{}", teardown.id);
    let hold_stamped = state.work_db.get_metadata(&hold_key)?.is_some();
    if !hold_stamped
        && matches!(
            teardown.status,
            boss_protocol::TaskStatus::Todo | boss_protocol::TaskStatus::Blocked
        )
    {
        state.work_db.release_project_task_with_cleanup_hold(
            &teardown.id,
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            "flag_cleanup_teardown_gate",
        )?;
    }
    let current = state
        .work_db
        .get_task_including_deleted(&teardown.id)?
        .unwrap_or(teardown);
    if current.status == boss_protocol::TaskStatus::Todo {
        for cleanup in state.work_db.flag_cleanup_tasks(product_id)? {
            if cleanup.id == current.id || !is_legacy_cleanup_task(&cleanup) {
                continue;
            }
            state.work_db.add_dependency(boss_protocol::AddDependencyInput {
                dependent: current.id.clone(),
                prerequisite: cleanup.id.clone(),
                relation: Some("blocks".to_owned()),
            })?;
        }
    }

    if state.work_db.get_metadata(&release_key)?.is_some() {
        return Ok(());
    }
    if current.autostart {
        // Only a task that was already held can have been started over the hold.
        if hold_stamped {
            state.work_db.set_metadata(&release_key, "human_start")?;
        }
        return Ok(());
    }
    let any_legacy_on = state.feature_flags.flag_specs().iter().any(|spec| {
        boss_feature_flags::is_classified_legacy_kill_switch(spec.name) && state.feature_flags.is_enabled(spec.name)
    });
    if any_legacy_on {
        return Ok(());
    }
    let all_done = state
        .work_db
        .flag_cleanup_tasks(product_id)?
        .into_iter()
        .filter(is_legacy_cleanup_task)
        .all(|task| task.status.is_terminal());
    if !all_done {
        return Ok(());
    }
    let current = state
        .work_db
        .get_task_including_deleted(&current.id)?
        .unwrap_or(current);
    if current.status == boss_protocol::TaskStatus::Todo && !current.autostart {
        state.work_db.update_work_item_with_basis(
            &current.id,
            boss_protocol::WorkItemPatch::builder().autostart(true).build(),
            boss_protocol::LAST_STATUS_ACTOR_ENGINE,
            "flag_cleanup_teardown_release",
        )?;
        state.work_db.set_metadata(&release_key, "1")?;
    }
    Ok(())
}

/// File the owner decision chore for a default-on typed kill switch that has
/// been continuously off for 7+ days and is 30+ days past `added_on`.
pub fn decision_chore_sweep(
    state: &Context<'_>,
    now_epoch_s: i64,
    typed_kill_switches: &[boss_feature_flags::KillSwitch],
) -> anyhow::Result<Vec<boss_protocol::Task>> {
    let Some(product_id) = boss_product_id(state)? else {
        return Ok(Vec::new());
    };
    let snapshots = state.feature_flags.snapshot_all(None);
    let mut created = Vec::new();
    for kill_switch in typed_kill_switches {
        if !kill_switch.default_enabled {
            continue;
        }
        let Some(snapshot) = snapshots.iter().find(|snap| snap.name == kill_switch.name) else {
            continue;
        };
        if !boss_feature_flags::default_off_decision_due(
            now_epoch_s,
            kill_switch.added_on,
            kill_switch.default_enabled,
            snapshot.enabled,
            snapshot.state_since_epoch_s,
        ) {
            continue;
        }
        let since = snapshot.state_since_epoch_s.unwrap_or(now_epoch_s);
        let date = boss_engine_utils::format_local::format_local_epoch(since);
        let date = date.split('T').next().unwrap_or(&date);
        let added = kill_switch.added_on;
        let description = format!(
            "The default-on kill switch `{name}` has been continuously OFF since at least {date} and is at least 30 days past its `added_on` date ({added_year:04}-{added_month:02}-{added_day:02}). Repo owner: choose one outcome:\n\n1. Keep it as a `LastingOption` with `keep_reason` \"owner keeps this off since {date}\".\n2. Remove it as `off`: delete the flag and the behavior it guards.\n3. Fix it and turn it back on: set `added_on` to the fix date so the 45-day backstop restarts, then turn the switch on.\n\nUntil the owner answers, leave the saved `off` setting and both code paths exactly as they are. This decision chore does not count against the automatic cleanup cap.",
            name = kill_switch.name,
            added_year = added.year,
            added_month = added.month,
            added_day = added.day,
        );
        let input = CreateChoreInput::builder()
            .product_id(product_id.clone())
            .name(format!("Decide the future of the {} kill switch", kill_switch.name))
            .description(description)
            .human_driven(true)
            .effort_level(EffortLevel::Small)
            .reasoning(ReasoningMode::Standard)
            .build();
        let outcome = state
            .work_db
            .flag_decision_task(&product_id, kill_switch.name, since, Some(input))?;
        if let (Some(task), true) = (outcome.task, outcome.created) {
            created.push(task);
        }
    }
    Ok(created)
}

/// Work produced by one sweep, for the host to publish and notify.
pub fn run(
    state: &Context<'_>,
    now_epoch_s: i64,
    typed: &[boss_feature_flags::KillSwitch],
) -> anyhow::Result<Vec<boss_protocol::Task>> {
    if !state.feature_flags.is_enabled(&AUTO_FLAG_CLEANUP) {
        return Ok(Vec::new());
    }
    let Some(product_id) = boss_product_id(state)? else {
        return Ok(Vec::new());
    };
    let mut created = Vec::new();
    if let Some((task, _)) = file_expired_cleanup_batch(state, &product_id, now_epoch_s)? {
        created.push(task);
    }
    gate_legacy_teardown(state, &product_id)?;
    created.extend(decision_chore_sweep(state, now_epoch_s, typed)?);
    Ok(created)
}

#[cfg(test)]
mod tests;
