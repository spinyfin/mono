//! `bossctl flags list|set|unset` — read and change engine feature flags,
//! including the token-experiment flags, through the same engine RPCs the
//! macOS app's Debug → Feature Flags pane uses. The CLI owns no flag state:
//! every read and write goes through the engine's one store.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use boss_client::BossClient;
use boss_engine::cost_report::outcomes::experiment_list_entry;
use boss_engine::feature_flags::{EXPERIMENT_FLAG_CATEGORY, EXPERIMENT_REGISTRY, ab_split_flag_name, list_experiments};
use boss_protocol::{ExperimentListEntry, FeatureFlagSnapshot, FrontendEvent, FrontendRequest};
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
    /// treats every family. So `bossctl flags set delta_rereview on` starts a
    /// split, and `bossctl flags set delta_rereview_ab_split off` then moves
    /// it to every family. `bossctl flags set token_experiments off` stops
    /// every experiment at once. Flipping a running split mixes the families
    /// in flight; see tools/boss/docs/token-experiments.md.
    Set {
        /// Flag key, e.g. `delta_rereview` or `delta_rereview_ab_split`.
        key: String,
        /// New value: `on` or `off` (also `true`/`false`, `1`/`0`).
        #[arg(value_parser = parse_flag_value, value_name = "on|off", action = clap::ArgAction::Set)]
        value: bool,
    },
    /// Clear a flag's explicit override so it reads its registry default again.
    Unset {
        /// Flag key, e.g. `delta_rereview_ab_split`.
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
    match client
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
            Ok(FlagsSnapshot { flags, experiments })
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("listing feature flags failed: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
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
        "capability_present": flag.capability_present,
    })
}

fn render_list(snapshot: &FlagsSnapshot, json: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string(&json!({
            "flags": snapshot.flags.iter().map(flag_json).collect::<Vec<_>>(),
            "experiments": &snapshot.experiments,
        }))?);
    }
    let width = snapshot.flags.iter().map(|flag| flag.name.len()).max().unwrap_or(0);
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
            let mut line = format!(
                "  {:<width$}  {:<3}  default {:<3}",
                flag.name,
                on_off(flag.enabled),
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
    use boss_protocol::{FrontendEventEnvelope, FrontendRequestEnvelope};
    use clap::Parser;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;

    /// Serve the three flag RPCs from a real [`FeatureFlagsStore`], the way
    /// the engine does, and return it so a test can read it as the engine's
    /// own consumers do.
    fn spawn_engine(dir: &tempfile::TempDir) -> (Option<String>, Arc<FeatureFlagsStore>) {
        let store = Arc::new(FeatureFlagsStore::new(dir.path().join("feature-flags.toml")));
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
                                    .map(|snap| FeatureFlagSnapshot {
                                        name: snap.name,
                                        description: snap.description,
                                        category: snap.category,
                                        default_enabled: snap.default_enabled,
                                        enabled: snap.enabled,
                                        capability_present: snap.capability_present,
                                        overridden: snap.overridden,
                                    })
                                    .collect(),
                                experiments: store
                                    .list_experiments()
                                    .into_iter()
                                    .map(experiment_list_entry)
                                    .collect(),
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
            parse(&["set", "delta_rereview", "on"]),
            FlagsAction::Set {
                key: "delta_rereview".into(),
                value: true
            }
        );
        assert_eq!(
            parse(&["set", "delta_rereview_ab_split", "off"]),
            FlagsAction::Set {
                key: "delta_rereview_ab_split".into(),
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
            .find(|row| row["name"] == "delta_rereview")
            .unwrap();
        assert_eq!(row["section"], "experiments");
        assert_eq!(row["enabled"], false);
        assert_eq!(row["default"], false);
        assert_eq!(row["overridden"], false);
        let split = value["flags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "delta_rereview_ab_split")
            .unwrap();
        assert_eq!(split["default"], true);
        let experiments: Vec<ExperimentListEntry> =
            serde_json::from_value(value["experiments"].clone()).expect("experiments serialize as ExperimentListEntry");
        assert_eq!(experiments.len(), boss_engine::feature_flags::EXPERIMENT_REGISTRY.len());
    }

    #[tokio::test]
    async fn set_is_read_back_by_the_engine_store_and_moves_the_experiment_state() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, store) = spawn_engine(&dir);

        // `delta_rereview` needs `review_batch_fanout`, so turn that on first.
        run(
            &socket,
            false,
            FlagsAction::Set {
                key: "review_batch_fanout".into(),
                value: true,
            },
        )
        .await
        .unwrap();
        run(
            &socket,
            false,
            FlagsAction::Set {
                key: "delta_rereview".into(),
                value: true,
            },
        )
        .await
        .unwrap();
        // The engine's own reader — what consumers of the flag call.
        assert!(store.is_enabled("delta_rereview"));
        assert_eq!(
            store.experiment_state("delta_rereview"),
            boss_engine::feature_flags::ExperimentState::Split
        );

        run(
            &socket,
            false,
            FlagsAction::Set {
                key: "delta_rereview_ab_split".into(),
                value: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            store.experiment_state("delta_rereview"),
            boss_engine::feature_flags::ExperimentState::All
        );

        // A fresh store on the same file (the engine after a restart) agrees.
        let reloaded = FeatureFlagsStore::new(store.path().to_owned());
        reloaded.load().unwrap();
        assert!(reloaded.is_enabled("delta_rereview"));
        assert!(!reloaded.is_enabled("delta_rereview_ab_split"));

        // `unset` hands the split flag back to its default (on) and the
        // experiment returns to a half-and-half split.
        run(
            &socket,
            false,
            FlagsAction::Unset {
                key: "delta_rereview_ab_split".into(),
            },
        )
        .await
        .unwrap();
        assert!(store.is_enabled("delta_rereview_ab_split"));
        assert_eq!(store.is_overridden("delta_rereview_ab_split"), Some(false));
        assert_eq!(
            store.experiment_state("delta_rereview"),
            boss_engine::feature_flags::ExperimentState::Split
        );
    }

    #[tokio::test]
    async fn set_refuses_an_unknown_key_without_writing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (socket, store) = spawn_engine(&dir);
        for action in [
            FlagsAction::Set {
                key: "delta_rereview_ab_spit".into(),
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
                key: "delta_rereview_ab".into(),
                value: true,
            },
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("did you mean:") && err.contains("delta_rereview_ab_split"),
            "{err}"
        );
    }

    #[test]
    fn change_output_names_the_transition_and_the_experiment_state() {
        let flags = |enabled: bool, overridden: bool| -> Vec<FeatureFlagSnapshot> {
            [
                "token_experiments",
                "claude_lean_environment_v2",
                "claude_lean_environment_v2_ab_split",
            ]
            .iter()
            .map(|name| FeatureFlagSnapshot {
                name: (*name).to_owned(),
                description: String::new(),
                category: "experiments".to_owned(),
                default_enabled: *name != "claude_lean_environment_v2",
                enabled: if *name == "claude_lean_environment_v2" {
                    enabled
                } else {
                    true
                },
                capability_present: None,
                overridden: overridden && *name == "claude_lean_environment_v2",
            })
            .collect()
        };
        let before = flags(false, false).remove(1);
        let after_flags = flags(true, true);
        let after = FlagsSnapshot {
            experiments: fallback_experiment_entries(&after_flags),
            flags: after_flags,
        };
        let text = render_change(&before, &after, false).unwrap();
        assert!(
            text.contains("claude_lean_environment_v2: off -> on (default off, set)"),
            "{text}"
        );
        assert!(
            text.contains("experiment claude_lean_environment_v2 is now: split"),
            "{text}"
        );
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
                name: "delta_rereview".into(),
                description: String::new(),
                category: EXPERIMENT_FLAG_CATEGORY.into(),
                default_enabled: false,
                enabled: true,
                capability_present: None,
                overridden: true,
            }],
            experiments: vec![
                ExperimentListEntry::builder()
                    .key("delta_rereview")
                    .state("waiting")
                    .splits(true)
                    .waiting_on(vec!["review_batch_fanout".into()])
                    .build(),
                ExperimentListEntry::builder()
                    .key("other_exp")
                    .state("held")
                    .lane("worker_prompt")
                    .splits(true)
                    .held_by("worker_autocompact")
                    .build(),
            ],
        };
        let text = render_list(&snapshot, false).unwrap();
        assert!(text.contains("waiting on review_batch_fanout"), "{text}");
        assert!(text.contains("held by worker_autocompact"), "{text}");
    }
}
