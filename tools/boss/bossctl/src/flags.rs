//! `bossctl flags list|set|unset` — read and change engine feature flags,
//! including the token-experiment flags, through the same engine RPCs the
//! macOS app's Debug → Feature Flags pane uses. The CLI owns no flag state:
//! every read and write goes through the engine's one store.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use boss_client::BossClient;
use boss_engine::cost_report::outcomes::experiment_list_entry;
use boss_engine::feature_flags::{EXPERIMENT_FLAG_CATEGORY, EXPERIMENT_REGISTRY, ab_split_flag_name, list_experiments};
use boss_protocol::{
    CREATED_VIA_FLAG_CLEANUP_PREFIX, ExperimentListEntry, FeatureFlagSnapshot, FrontendEvent, FrontendRequest,
    TaskStatus,
};
use clap::Subcommand;
use serde_json::json;

/// Recorded with every change so the engine log names the surface behind it.
const FLAG_CHANGE_SOURCE: &str = "bossctl";

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum FlagsAction {
    /// List every feature flag with its current value, default and section.
    ///
    /// A flag marked `set` has an explicit override; the others read their
    /// default. The `experiments` section is followed by where each token
    /// experiment stands (off / split / all / held / waiting). With the
    /// global `--json`, prints `{"flags": [...], "experiments": [...]}`.
    List,
    /// Set a feature flag on or off. Refuses unknown keys.
    ///
    /// Writes through the engine's flag store, so the app's Feature Flags
    /// pane shows the change on its next refresh and every consumer reads it
    /// at once; the change is logged by the engine with source `bossctl`.
    ///
    /// Experiments follow the `<key>_ab_split` convention. `<key>` is the
    /// experiment's own switch (off: nothing is treated). With it on,
    /// `<key>_ab_split` on is a half-and-half split and `<key>_ab_split` off
    /// treats every family. So `bossctl flags set blocking_waits on` starts a
    /// split, and `bossctl flags set blocking_waits_ab_split off` then moves
    /// it to every family. `bossctl flags set token_experiments off` stops
    /// every experiment at once. Flipping a running split mixes the families
    /// in flight; see tools/boss/docs/token-experiments.md.
    Set {
        /// Flag key, e.g. `blocking_waits` or `blocking_waits_ab_split`.
        key: String,
        /// New value: `on` or `off` (also `true`/`false`, `1`/`0`).
        #[arg(value_parser = parse_flag_value, value_name = "on|off", action = clap::ArgAction::Set)]
        value: bool,
    },
    /// Clear a flag's explicit override so it reads its registry default again.
    Unset {
        /// Flag key, e.g. `blocking_waits_ab_split`.
        key: String,
    },
}

fn parse_flag_value(text: &str) -> std::result::Result<bool, String> {
    match text.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" | "enable" | "enabled" => Ok(true),
        "off" | "false" | "0" | "no" | "disable" | "disabled" => Ok(false),
        other => Err(format!("expected `on` or `off`, got `{other}`")),
    }
}

struct FlagsSnapshot {
    flags: Vec<FeatureFlagSnapshot>,
    experiments: Vec<ExperimentListEntry>,
    /// Flag names claimed by an open cleanup task, used to suppress the
    /// overdue summary for switches that already have cleanup in flight.
    open_cleanup_flags: std::collections::HashSet<String>,
}

pub(crate) async fn run(socket_path: &Option<String>, json: bool, action: FlagsAction) -> Result<()> {
    let mut client = super::connect(socket_path).await?;
    let output = match action {
        FlagsAction::List => render_list(&fetch(&mut client).await?, json)?,
        FlagsAction::Set { key, value } => {
            let before = known_flag(&fetch(&mut client).await?.flags, &key)?;
            change(
                &mut client,
                FrontendRequest::SetFeatureFlag {
                    name: key.clone(),
                    enabled: value,
                    source: Some(FLAG_CHANGE_SOURCE.to_owned()),
                },
            )
            .await?;
            render_change(&before, &fetch(&mut client).await?, json)?
        }
        FlagsAction::Unset { key } => {
            let before = known_flag(&fetch(&mut client).await?.flags, &key)?;
            change(
                &mut client,
                FrontendRequest::UnsetFeatureFlag {
                    name: key.clone(),
                    source: Some(FLAG_CHANGE_SOURCE.to_owned()),
                },
            )
            .await?;
            render_change(&before, &fetch(&mut client).await?, json)?
        }
    };
    println!("{output}");
    Ok(())
}

async fn fetch(client: &mut BossClient) -> Result<FlagsSnapshot> {
    let (flags, experiments) = match client
        .send_request(&FrontendRequest::ListFeatureFlags)
        .await
        .context("listing feature flags")?
    {
        FrontendEvent::FeatureFlagsList { flags, experiments } => {
            let experiments = if experiments.is_empty() {
                // Older engines predate the `experiments` field on FeatureFlagsList.
                fallback_experiment_entries(&flags)
            } else {
                experiments
            };
            (flags, experiments)
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("listing feature flags failed: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    };
    // An older engine or a failed read must not hide the flag list. The
    // overdue summary simply has no open-cleanup suppression in that case.
    let open_cleanup_flags = fetch_open_cleanup_flags(client).await.unwrap_or_else(|error| {
        eprintln!("Could not read open flag cleanups: {error:#}");
        Default::default()
    });
    Ok(FlagsSnapshot {
        flags,
        experiments,
        open_cleanup_flags,
    })
}

/// Flag names claimed by an open manual or automatic cleanup chore. Used to
/// keep the `overdue` summary from repeating work already in flight.
async fn fetch_open_cleanup_flags(client: &mut BossClient) -> Result<std::collections::HashSet<String>> {
    let mut open = std::collections::HashSet::new();
    let products = match client.send_request(&FrontendRequest::ListProducts).await? {
        FrontendEvent::ProductsList { products } => products,
        _ => return Ok(open),
    };
    for product in products {
        let tasks = match client
            .send_request(&FrontendRequest::ListTasks {
                query: Default::default(),
                product_id: product.id,
                project_id: None,
                dep_filter: None,
                include_deleted: false,
            })
            .await?
        {
            FrontendEvent::TasksList { tasks, .. } => tasks,
            _ => continue,
        };
        for task in tasks {
            if !matches!(
                task.status,
                TaskStatus::Todo | TaskStatus::Active | TaskStatus::InReview | TaskStatus::Blocked
            ) {
                continue;
            }
            let Some(flags) = task.created_via.strip_prefix(CREATED_VIA_FLAG_CLEANUP_PREFIX) else {
                continue;
            };
            for flag in flags.split(',').map(str::trim).filter(|flag| !flag.is_empty()) {
                open.insert(flag.to_owned());
            }
        }
    }
    Ok(open)
}

async fn change(client: &mut BossClient, request: FrontendRequest) -> Result<()> {
    match client
        .send_request(&request)
        .await
        .context("sending feature flag change")?
    {
        FrontendEvent::FeatureFlagSet { .. } => Ok(()),
        FrontendEvent::WorkerTierDenied { denial } => {
            bail!("feature flag change refused: {}", denial.message)
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("feature flag change failed: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

/// The registered flag `key` names, or an error naming close matches. Checked
/// against the engine's own list, so a key the running engine does not know is
/// refused before anything is written.
fn known_flag(flags: &[FeatureFlagSnapshot], key: &str) -> Result<FeatureFlagSnapshot> {
    if let Some(flag) = flags.iter().find(|flag| flag.name == key) {
        return Ok(flag.clone());
    }
    let near: Vec<&str> = flags
        .iter()
        .map(|flag| flag.name.as_str())
        .filter(|name| name.contains(key) || key.contains(name))
        .take(5)
        .collect();
    let hint = if near.is_empty() {
        String::new()
    } else {
        format!("; did you mean: {}?", near.join(", "))
    };
    bail!("unknown feature flag '{key}' (see `bossctl flags list` for the registered flags){hint}")
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

fn format_local_date(epoch_s: i64) -> String {
    let formatted = boss_engine_utils::format_local::format_local_epoch(epoch_s);
    formatted.split('T').next().unwrap_or(&formatted).to_owned()
}

fn format_state_column(flag: &FeatureFlagSnapshot, now_epoch_s: i64) -> String {
    let state = on_off(flag.enabled);
    let Some(since) = flag.state_since_epoch_s else {
        return state.to_owned();
    };
    if flag.state_since_exact {
        let duration = crate::duration_fmt::format_compact_duration(now_epoch_s.saturating_sub(since));
        format!("{state} for {duration}")
    } else {
        format!("{state} since at least {}", format_local_date(since))
    }
}

fn fallback_experiment_entries(flags: &[FeatureFlagSnapshot]) -> Vec<ExperimentListEntry> {
    let values: HashMap<&str, bool> = flags.iter().map(|flag| (flag.name.as_str(), flag.enabled)).collect();
    list_experiments(&EXPERIMENT_REGISTRY, &|name| values.get(name).copied().unwrap_or(false))
        .into_iter()
        .map(experiment_list_entry)
        .collect()
}

fn flag_json(flag: &FeatureFlagSnapshot) -> serde_json::Value {
    json!({
        "name": flag.name,
        "section": flag.category,
        "enabled": flag.enabled,
        "default": flag.default_enabled,
        "overridden": flag.overridden,
        "description": flag.description,
        "kill_switch": flag.kill_switch,
        "capability_present": flag.capability_present,
        "state_since": flag.state_since_epoch_s.map(boss_engine_utils::format_local::format_local_epoch),
        "state_since_epoch_s": flag.state_since_epoch_s,
        "state_since_exact": flag.state_since_epoch_s.map(|_| flag.state_since_exact),
    })
}

fn render_list(snapshot: &FlagsSnapshot, json: bool) -> Result<String> {
    render_list_at(snapshot, json, boss_engine_utils::epoch_time::now_epoch_secs())
}

fn disabled_kill_switches(snapshot: &FlagsSnapshot) -> Vec<&FeatureFlagSnapshot> {
    snapshot
        .flags
        .iter()
        .filter(|flag| flag.kill_switch && !flag.enabled)
        .collect()
}

fn overdue_kill_switches(snapshot: &FlagsSnapshot, now_epoch_s: i64) -> Vec<&FeatureFlagSnapshot> {
    snapshot
        .flags
        .iter()
        .filter(|flag| {
            flag.kill_switch
                && flag.enabled
                && !snapshot.open_cleanup_flags.contains(&flag.name)
                && flag.state_since_epoch_s.is_some_and(|since| {
                    now_epoch_s.saturating_sub(since) > boss_engine::feature_flags::OVERDUE_KILL_SWITCH_SECS
                })
        })
        .collect()
}

fn kill_switch_summary_json(flag: &FeatureFlagSnapshot, now_epoch_s: i64) -> serde_json::Value {
    json!({
        "name": flag.name,
        "state": format_state_column(flag, now_epoch_s),
        "state_since_epoch_s": flag.state_since_epoch_s,
        "state_since_exact": flag.state_since_epoch_s.map(|_| flag.state_since_exact),
    })
}

fn render_list_at(snapshot: &FlagsSnapshot, json: bool, now_epoch_s: i64) -> Result<String> {
    let disabled = disabled_kill_switches(snapshot);
    let overdue = overdue_kill_switches(snapshot, now_epoch_s);
    if json {
        return Ok(serde_json::to_string(&json!({
            "flags": snapshot.flags.iter().map(flag_json).collect::<Vec<_>>(),
            "experiments": &snapshot.experiments,
            "disabled_kill_switches": disabled
                .iter()
                .map(|flag| kill_switch_summary_json(flag, now_epoch_s))
                .collect::<Vec<_>>(),
            "overdue_kill_switches": overdue
                .iter()
                .map(|flag| kill_switch_summary_json(flag, now_epoch_s))
                .collect::<Vec<_>>(),
        }))?);
    }
    let width = snapshot.flags.iter().map(|flag| flag.name.len()).max().unwrap_or(0);
    let state_labels: HashMap<&str, String> = snapshot
        .flags
        .iter()
        .map(|flag| (flag.name.as_str(), format_state_column(flag, now_epoch_s)))
        .collect();
    let state_width = state_labels.values().map(String::len).max().unwrap_or(3).max(3);
    let mut sections: Vec<&str> = Vec::new();
    for flag in &snapshot.flags {
        if !sections.contains(&flag.category.as_str()) {
            sections.push(&flag.category);
        }
    }
    let mut lines = Vec::new();
    for section in sections {
        lines.push(format!("{section}:"));
        for flag in snapshot.flags.iter().filter(|flag| flag.category == section) {
            let state_col = state_labels
                .get(flag.name.as_str())
                .map(String::as_str)
                .unwrap_or_else(|| on_off(flag.enabled));
            let mut line = format!(
                "  {:<width$}  {:<state_width$}  default {:<3}",
                flag.name,
                state_col,
                on_off(flag.default_enabled),
            );
            if flag.overridden {
                line.push_str("  set");
            }
            if flag.enabled && flag.capability_present == Some(false) {
                line.push_str("  (capability absent from this build)");
            }
            lines.push(line.trim_end().to_owned());
        }
    }
    if !disabled.is_empty() {
        lines.push(String::new());
        lines.push("disabled kill switches:".to_owned());
        for flag in &disabled {
            let state_col = state_labels
                .get(flag.name.as_str())
                .map(String::as_str)
                .unwrap_or("off");
            lines.push(format!("  {:<width$}  {state_col}", flag.name));
        }
    }
    if !overdue.is_empty() {
        lines.push(String::new());
        lines.push("overdue kill switches (on > 21d, no open cleanup task):".to_owned());
        for flag in &overdue {
            let state_col = state_labels.get(flag.name.as_str()).map(String::as_str).unwrap_or("on");
            lines.push(format!("  {:<width$}  {state_col}", flag.name));
        }
    }
    if snapshot
        .flags
        .iter()
        .any(|flag| flag.category == EXPERIMENT_FLAG_CATEGORY)
        && !snapshot.experiments.is_empty()
    {
        lines.push(String::new());
        lines.push("experiments now (from the flags above):".to_owned());
        let key_width = snapshot
            .experiments
            .iter()
            .map(|entry| entry.key.len())
            .max()
            .unwrap_or(0);
        for entry in &snapshot.experiments {
            lines.push(format!("  {:<key_width$}  {}", entry.key, entry.state_label()));
        }
    }
    Ok(lines.join("\n"))
}

/// After a change: `name: off -> on (default off)`, plus where the affected
/// experiment now stands when the flag is an experiment's switch or split.
fn render_change(before: &FeatureFlagSnapshot, after: &FlagsSnapshot, json: bool) -> Result<String> {
    let flag = known_flag(&after.flags, &before.name)?;
    let entry = after
        .experiments
        .iter()
        .find(|entry| entry.key == before.name || ab_split_flag_name(&entry.key) == before.name);
    if json {
        return Ok(serde_json::to_string(&json!({
            "name": flag.name,
            "previous": before.enabled,
            "enabled": flag.enabled,
            "default": flag.default_enabled,
            "overridden": flag.overridden,
            "state_since": flag.state_since_epoch_s.map(boss_engine_utils::format_local::format_local_epoch),
            "state_since_epoch_s": flag.state_since_epoch_s,
            "state_since_exact": flag.state_since_epoch_s.map(|_| flag.state_since_exact),
            "audited": true,
            "experiment": entry,
        }))?);
    }
    let mut text = format!(
        "{}: {} -> {} (default {}{})",
        flag.name,
        on_off(before.enabled),
        on_off(flag.enabled),
        on_off(flag.default_enabled),
        if flag.overridden { ", set" } else { "" },
    );
    if let Some(entry) = entry {
        text.push_str(&format!("\nexperiment {} is now: {}", entry.key, entry.state_label()));
    }
    text.push_str("\nrecorded in engine audit log");
    Ok(text)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use boss_engine::feature_flags::FeatureFlagsStore;
    use boss_engine::feature_flags::test_support::{self, experiment};
    use boss_protocol::{FrontendEventEnvelope, FrontendRequestEnvelope};
    use clap::Parser;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    const LOCAL_EXPERIMENT: &str = "local_experiment";
    const LOCAL_EXPERIMENT_SPLIT: &str = "local_experiment_ab_split";

    fn cleanup_fixture(id: &str, status: TaskStatus, names: &str) -> boss_protocol::Task {
        boss_protocol::Task::builder()
            .id(id)
            .product_id("prod_flags")
            .kind(boss_protocol::TaskKind::Chore)
            .name(id)
            .description("")
            .status(status)
            .created_via(format!("{CREATED_VIA_FLAG_CLEANUP_PREFIX}{names}"))
            .created_at("")
            .updated_at("")
            .build()
    }

    #[tokio::test]
    async fn open_batched_cleanup_claims_are_read_from_the_engine_and_suppress_only_open_flags() {
        let dir = tempfile::TempDir::new().unwrap();
        let (socket, _) = spawn_engine(&dir);
        let mut client = super::super::connect(&socket).await.unwrap();
        let open = fetch_open_cleanup_flags(&mut client).await.unwrap();
        assert!(open.contains("activity_events"));
        assert!(open.contains("claimed_switch"));
        assert!(!open.contains("old_switch"));
        let now = 1_800_000_000;
        let flags = ["activity_events", "claimed_switch", "old_switch"]
            .into_iter()
            .map(|name| FeatureFlagSnapshot {
                name: name.into(),
                description: String::new(),
                category: "completion".into(),
                default_enabled: true,
                enabled: true,
                capability_present: None,
                overridden: false,
                kill_switch: true,
                state_since_epoch_s: Some(now - 30 * 86_400),
                state_since_exact: true,
            })
            .collect();
        let text = render_list_at(
            &FlagsSnapshot {
                flags,
                experiments: vec![],
                open_cleanup_flags: open,
            },
            false,
            now,
        )
        .unwrap();
        let overdue = text.split("overdue kill switches").nth(1).unwrap();
        assert!(overdue.contains("old_switch"));
        assert!(!overdue.contains("activity_events"));
        assert!(!overdue.contains("claimed_switch"));
    }

    /// Serve the three flag RPCs from a real [`FeatureFlagsStore`], the way
    /// the engine does, and return it so a test can read it as the engine's
    /// own consumers do.
    fn spawn_engine(dir: &tempfile::TempDir) -> (Option<String>, Arc<FeatureFlagsStore>) {
        spawn_engine_store(dir, FeatureFlagsStore::new(dir.path().join("feature-flags.toml")))
    }

    fn spawn_local_engine(dir: &tempfile::TempDir) -> (Option<String>, Arc<FeatureFlagsStore>) {
        spawn_engine_store(
            dir,
            FeatureFlagsStore::with_registries(
                dir.path().join("feature-flags.toml"),
                test_support::splitting_experiment_flags(LOCAL_EXPERIMENT, LOCAL_EXPERIMENT_SPLIT),
                vec![experiment(LOCAL_EXPERIMENT, None)],
            ),
        )
    }

    fn spawn_engine_store(
        dir: &tempfile::TempDir,
        store: FeatureFlagsStore,
    ) -> (Option<String>, Arc<FeatureFlagsStore>) {
        let store = Arc::new(store);
        store.load().unwrap();
        let socket = dir.path().join("flags.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let served = store.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let store = served.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Some(line) = lines.next_line().await.unwrap() {
                        let request: FrontendRequestEnvelope = serde_json::from_str(&line).unwrap();
                        let event = match request.payload {
                            FrontendRequest::ListFeatureFlags => FrontendEvent::FeatureFlagsList {
                                flags: store
                                    .snapshot_all(None)
                                    .into_iter()
                                    .map(|snap| {
                                        let kill_switch = boss_engine::feature_flags::is_legacy_kill_switch(&snap.name);
                                        FeatureFlagSnapshot {
                                            name: snap.name,
                                            description: snap.description,
                                            category: snap.category,
                                            default_enabled: snap.default_enabled,
                                            enabled: snap.enabled,
                                            capability_present: snap.capability_present,
                                            kill_switch,
                                            overridden: snap.overridden,
                                            state_since_epoch_s: snap.state_since_epoch_s,
                                            state_since_exact: snap.state_since_exact,
                                        }
                                    })
                                    .collect(),
                                experiments: store
                                    .list_experiments()
                                    .into_iter()
                                    .map(experiment_list_entry)
                                    .collect(),
                            },
                            FrontendRequest::ListProducts => FrontendEvent::ProductsList {
                                products: vec![
                                    boss_protocol::Product::builder()
                                        .id("prod_flags")
                                        .name("flags")
                                        .slug("flags")
                                        .description("")
                                        .status("active")
                                        .created_at("")
                                        .updated_at("")
                                        .build(),
                                ],
                            },
                            FrontendRequest::ListTasks { product_id, .. } => FrontendEvent::TasksList {
                                product_id,
                                project_id: None,
                                tasks: vec![
                                    cleanup_fixture("open", TaskStatus::Todo, "activity_events,claimed_switch"),
                                    cleanup_fixture("done", TaskStatus::Done, "old_switch"),
                                ],
                            },
                            FrontendRequest::SetFeatureFlag { name, enabled, source } => {
                                assert_eq!(source.as_deref(), Some("bossctl"));
                                match store.set(&name, enabled) {
                                    Ok(()) => FrontendEvent::FeatureFlagSet { name, enabled },
                                    Err(err) => FrontendEvent::WorkError {
                                        message: err.to_string(),
                                    },
                                }
                            }
                            FrontendRequest::UnsetFeatureFlag { name, source } => {
                                assert_eq!(source.as_deref(), Some("bossctl"));
                                match store.unset(&name) {
                                    Ok(_) => FrontendEvent::FeatureFlagSet {
                                        enabled: store.is_enabled(&name),
                                        name,
                                    },
                                    Err(err) => FrontendEvent::WorkError {
                                        message: err.to_string(),
                                    },
                                }
                            }
                            other => panic!("unexpected request {other:?}"),
                        };
                        let mut bytes =
                            serde_json::to_vec(&FrontendEventEnvelope::response(request.request_id, event)).unwrap();
                        bytes.push(b'\n');
                        writer.write_all(&bytes).await.unwrap();
                    }
                });
            }
        });
        (Some(socket.to_string_lossy().into_owned()), store)
    }

    fn parse(args: &[&str]) -> FlagsAction {
        let mut full = vec!["bossctl", "flags"];
        full.extend_from_slice(args);
        match crate::Cli::try_parse_from(full).unwrap().command {
            crate::Command::Flags { action } => action,
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn parser_accepts_on_off_values_and_rejects_anything_else() {
        assert_eq!(
            parse(&["set", "blocking_waits", "on"]),
            FlagsAction::Set {
                key: "blocking_waits".into(),
                value: true
            }
        );
        assert_eq!(
            parse(&["set", "blocking_waits_ab_split", "off"]),
            FlagsAction::Set {
                key: "blocking_waits_ab_split".into(),
                value: false
            }
        );
        assert_eq!(parse(&["unset", "x"]), FlagsAction::Unset { key: "x".into() });
        assert_eq!(parse(&["list"]), FlagsAction::List);
        assert!(crate::Cli::try_parse_from(["bossctl", "flags", "set", "x", "maybe"]).is_err());
        assert!(crate::Cli::try_parse_from(["bossctl", "flags", "set", "x"]).is_err());
    }

    #[test]
    fn set_help_documents_the_ab_split_convention() {
        let err = crate::Cli::try_parse_from(["bossctl", "flags", "set", "--help"]).unwrap_err();
        let help = err.to_string();
        assert!(help.contains("<key>_ab_split"), "{help}");
        assert!(help.contains("half-and-half split"), "{help}");
        assert!(help.contains("treats every family"), "{help}");
    }

    #[tokio::test]
    async fn list_shows_every_registered_flag_with_value_default_and_section() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, _store) = spawn_engine(&dir);
        let mut client = super::super::connect(&socket).await.unwrap();
        let snapshot = fetch(&mut client).await.unwrap();
        assert_eq!(snapshot.flags.len(), boss_engine::feature_flags::REGISTRY.len());
        assert_eq!(
            snapshot.experiments.len(),
            boss_engine::feature_flags::EXPERIMENT_REGISTRY.len()
        );

        let text = render_list(&snapshot, false).unwrap();
        assert!(text.contains("experiments:"), "{text}");
        for spec in boss_engine::feature_flags::REGISTRY.iter() {
            assert!(text.contains(spec.name), "{} missing from:\n{text}", spec.name);
        }
        assert!(text.contains("experiments now"), "{text}");

        let value: serde_json::Value = serde_json::from_str(&render_list(&snapshot, true).unwrap()).unwrap();
        let row = value["flags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "blocking_waits")
            .unwrap();
        assert_eq!(row["section"], "experiments");
        assert_eq!(row["enabled"], false);
        assert_eq!(row["default"], false);
        assert_eq!(row["overridden"], false);
        let split = value["flags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "blocking_waits_ab_split")
            .unwrap();
        assert_eq!(split["default"], true);
        let experiments: Vec<ExperimentListEntry> =
            serde_json::from_value(value["experiments"].clone()).expect("experiments serialize as ExperimentListEntry");
        assert_eq!(experiments.len(), boss_engine::feature_flags::EXPERIMENT_REGISTRY.len());
    }

    #[tokio::test]
    async fn set_is_read_back_by_the_engine_store_and_moves_the_experiment_state() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, store) = spawn_local_engine(&dir);

        run(
            &socket,
            false,
            FlagsAction::Set {
                key: LOCAL_EXPERIMENT.into(),
                value: true,
            },
        )
        .await
        .unwrap();
        // The engine's own reader — what consumers of the flag call.
        assert!(store.is_enabled(LOCAL_EXPERIMENT));
        assert_eq!(
            store.experiment_state(LOCAL_EXPERIMENT),
            boss_engine::feature_flags::ExperimentState::Split
        );

        run(
            &socket,
            false,
            FlagsAction::Set {
                key: LOCAL_EXPERIMENT_SPLIT.into(),
                value: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            store.experiment_state(LOCAL_EXPERIMENT),
            boss_engine::feature_flags::ExperimentState::All
        );

        // A fresh store on the same file (the engine after a restart) agrees.
        let reloaded = store.with_path(store.path().to_owned());
        reloaded.load().unwrap();
        assert!(reloaded.is_enabled(LOCAL_EXPERIMENT));
        assert!(!reloaded.is_enabled(LOCAL_EXPERIMENT_SPLIT));

        // `unset` hands the split flag back to its default (on) and the
        // experiment returns to a half-and-half split.
        run(
            &socket,
            false,
            FlagsAction::Unset {
                key: LOCAL_EXPERIMENT_SPLIT.into(),
            },
        )
        .await
        .unwrap();
        assert!(store.is_enabled(LOCAL_EXPERIMENT_SPLIT));
        assert_eq!(store.is_overridden(LOCAL_EXPERIMENT_SPLIT), Some(false));
        assert_eq!(
            store.experiment_state(LOCAL_EXPERIMENT),
            boss_engine::feature_flags::ExperimentState::Split
        );
    }

    #[tokio::test]
    async fn set_refuses_an_unknown_key_without_writing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, store) = spawn_local_engine(&dir);
        for action in [
            FlagsAction::Set {
                key: "local_experiment_ab_spit".into(),
                value: true,
            },
            FlagsAction::Unset {
                key: "no_such_flag".into(),
            },
        ] {
            let err = run(&socket, false, action).await.unwrap_err().to_string();
            assert!(err.contains("unknown feature flag"), "{err}");
        }
        assert!(!store.path().exists(), "a refused change must not write the store");

        let err = run(
            &socket,
            false,
            FlagsAction::Set {
                key: "local_experiment_ab".into(),
                value: true,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("did you mean:") && err.contains(LOCAL_EXPERIMENT_SPLIT),
            "{err}"
        );
    }

    #[test]
    fn change_output_names_the_transition_and_the_experiment_state() {
        let flags = |enabled: bool, overridden: bool| -> Vec<FeatureFlagSnapshot> {
            ["token_experiments", LOCAL_EXPERIMENT, LOCAL_EXPERIMENT_SPLIT]
                .iter()
                .map(|name| FeatureFlagSnapshot {
                    name: (*name).to_owned(),
                    description: String::new(),
                    category: "experiments".to_owned(),
                    default_enabled: *name != LOCAL_EXPERIMENT,
                    enabled: if *name == LOCAL_EXPERIMENT { enabled } else { true },
                    capability_present: None,
                    overridden: overridden && *name == LOCAL_EXPERIMENT,
                    kill_switch: false,
                    state_since_epoch_s: Some(1_765_000_000),
                    state_since_exact: overridden && *name == LOCAL_EXPERIMENT,
                })
                .collect()
        };
        let before = flags(false, false).remove(1);
        let after_flags = flags(true, true);
        let after = FlagsSnapshot {
            experiments: vec![
                ExperimentListEntry::builder()
                    .key(LOCAL_EXPERIMENT)
                    .state("split")
                    .splits(true)
                    .build(),
            ],
            flags: after_flags,
            open_cleanup_flags: Default::default(),
        };
        let text = render_change(&before, &after, false).unwrap();
        assert!(
            text.contains("local_experiment: off -> on (default off, set)"),
            "{text}"
        );
        assert!(text.contains("experiment local_experiment is now: split"), "{text}");
        assert!(text.contains("recorded in engine audit log"), "{text}");
        let value: serde_json::Value = serde_json::from_str(&render_change(&before, &after, true).unwrap()).unwrap();
        assert_eq!(value["previous"], false);
        assert_eq!(value["enabled"], true);
        assert_eq!(value["audited"], true);
        let entry: ExperimentListEntry =
            serde_json::from_value(value["experiment"].clone()).expect("experiment serializes as ExperimentListEntry");
        assert_eq!(entry.state, "split");
    }

    #[test]
    fn list_reuses_cost_experiment_state_wording() {
        let snapshot = FlagsSnapshot {
            flags: vec![FeatureFlagSnapshot {
                name: LOCAL_EXPERIMENT.into(),
                description: String::new(),
                category: EXPERIMENT_FLAG_CATEGORY.into(),
                default_enabled: false,
                enabled: true,
                capability_present: None,
                overridden: true,
                kill_switch: false,
                state_since_epoch_s: Some(1_765_000_000),
                state_since_exact: true,
            }],
            experiments: vec![
                ExperimentListEntry::builder()
                    .key(LOCAL_EXPERIMENT)
                    .state("waiting")
                    .splits(true)
                    .waiting_on(vec!["prereq_flag".into()])
                    .build(),
                ExperimentListEntry::builder()
                    .key("other_exp")
                    .state("held")
                    .lane("worker_prompt")
                    .splits(true)
                    .held_by("worker_autocompact")
                    .build(),
            ],
            open_cleanup_flags: Default::default(),
        };
        let text = render_list(&snapshot, false).unwrap();
        assert!(text.contains("waiting on prereq_flag"), "{text}");
        assert!(text.contains("held by worker_autocompact"), "{text}");
    }

    #[test]
    fn list_renders_exact_durations_lower_bounds_and_json_timestamps() {
        let now = 1_765_695_600; // 2025-12-14T07:00:00Z
        let snapshot = FlagsSnapshot {
            flags: vec![
                FeatureFlagSnapshot {
                    name: "flag_days".into(),
                    description: "exact days".into(),
                    category: "completion".into(),
                    default_enabled: false,
                    enabled: true,
                    capability_present: None,
                    overridden: true,
                    kill_switch: false,
                    state_since_epoch_s: Some(now - 12 * 86_400),
                    state_since_exact: true,
                },
                FeatureFlagSnapshot {
                    name: "flag_hours".into(),
                    description: "exact hours".into(),
                    category: "completion".into(),
                    default_enabled: true,
                    enabled: false,
                    capability_present: None,
                    overridden: true,
                    kill_switch: false,
                    state_since_epoch_s: Some(now - 3 * 3_600),
                    state_since_exact: true,
                },
                FeatureFlagSnapshot {
                    name: "flag_minutes".into(),
                    description: "exact minutes".into(),
                    category: "completion".into(),
                    default_enabled: false,
                    enabled: true,
                    capability_present: None,
                    overridden: true,
                    kill_switch: false,
                    state_since_epoch_s: Some(now - 15 * 60),
                    state_since_exact: true,
                },
                FeatureFlagSnapshot {
                    name: "flag_lower_bound".into(),
                    description: "never changed".into(),
                    category: "completion".into(),
                    default_enabled: false,
                    enabled: false,
                    capability_present: None,
                    overridden: false,
                    kill_switch: false,
                    state_since_epoch_s: Some(now - 12 * 86_400),
                    state_since_exact: false,
                },
                FeatureFlagSnapshot {
                    name: "flag_legacy_engine".into(),
                    description: "older engine without timestamp".into(),
                    category: "completion".into(),
                    default_enabled: true,
                    enabled: true,
                    capability_present: None,
                    overridden: false,
                    kill_switch: false,
                    state_since_epoch_s: None,
                    state_since_exact: false,
                },
            ],
            experiments: vec![],
            open_cleanup_flags: Default::default(),
        };

        let text = render_list_at(&snapshot, false, now).unwrap();
        assert!(text.contains("flag_days"), "{text}");
        assert!(text.contains("on for 12d"), "{text}");
        assert!(text.contains("off for 3h"), "{text}");
        assert!(text.contains("on for 15m"), "{text}");
        let expected_date = format_local_date(now - 12 * 86_400);
        assert!(
            text.contains(&format!("off since at least {expected_date}")),
            "lower-bound flag must show 'since at least <date>':\n{text}"
        );
        // Legacy engine row falls back to bare on/off without a bogus duration.
        let legacy_line = text.lines().find(|line| line.contains("flag_legacy_engine")).unwrap();
        assert!(
            !legacy_line.contains("for ") && !legacy_line.contains("since"),
            "{legacy_line}"
        );

        let json: serde_json::Value = serde_json::from_str(&render_list_at(&snapshot, true, now).unwrap()).unwrap();
        let rows = json["flags"].as_array().unwrap();
        let days = rows.iter().find(|r| r["name"] == "flag_days").unwrap();
        assert_eq!(days["state_since_epoch_s"], now - 12 * 86_400);
        assert_eq!(days["state_since_exact"], true);
        assert_eq!(
            days["state_since"],
            boss_engine_utils::format_local::format_local_epoch(now - 12 * 86_400)
        );
        let lower = rows.iter().find(|r| r["name"] == "flag_lower_bound").unwrap();
        assert_eq!(lower["state_since_exact"], false);
        assert!(lower["state_since"].as_str().is_some());
        let legacy = rows.iter().find(|r| r["name"] == "flag_legacy_engine").unwrap();
        assert!(legacy["state_since"].is_null());
        assert!(legacy["state_since_epoch_s"].is_null());
        assert!(legacy["state_since_exact"].is_null());
    }

    #[test]
    fn list_summarizes_disabled_and_overdue_kill_switches() {
        let now = 1_800_000_000;
        let flag = |name: &str, kill_switch: bool, enabled: bool, since: i64| FeatureFlagSnapshot {
            name: name.into(),
            description: String::new(),
            category: "completion".into(),
            default_enabled: true,
            enabled,
            capability_present: None,
            overridden: true,
            kill_switch,
            state_since_epoch_s: Some(since),
            state_since_exact: true,
        };
        let snapshot = FlagsSnapshot {
            flags: vec![
                flag("off_switch", true, false, now - 3 * 86_400),
                flag("old_switch", true, true, now - 22 * 86_400),
                flag("claimed_switch", true, true, now - 30 * 86_400),
                flag("young_switch", true, true, now - 20 * 86_400),
                flag("ordinary_flag", false, true, now - 40 * 86_400),
            ],
            experiments: vec![],
            open_cleanup_flags: std::collections::HashSet::from(["claimed_switch".to_owned()]),
        };

        let text = render_list_at(&snapshot, false, now).unwrap();
        let disabled = text
            .split("disabled kill switches:")
            .nth(1)
            .unwrap()
            .split("overdue kill switches")
            .next()
            .unwrap();
        assert!(disabled.contains("off_switch"), "{disabled}");
        assert!(!disabled.contains("old_switch"), "{disabled}");
        let overdue = text.split("overdue kill switches").nth(1).unwrap();
        assert!(overdue.contains("old_switch"), "{overdue}");
        assert!(!overdue.contains("claimed_switch"), "{overdue}");
        assert!(!overdue.contains("young_switch"), "{overdue}");
        assert!(!overdue.contains("ordinary_flag"), "{overdue}");

        let json: serde_json::Value = serde_json::from_str(&render_list_at(&snapshot, true, now).unwrap()).unwrap();
        assert_eq!(json["disabled_kill_switches"][0]["name"], "off_switch");
        assert_eq!(json["overdue_kill_switches"][0]["name"], "old_switch");
        assert_eq!(json["overdue_kill_switches"].as_array().unwrap().len(), 1);
    }
}
