//! Per-installation engine settings.
//!
//! Backed by a TOML file at `<state_root>/settings.toml`. Mirrors the
//! `feature_flags` design: a static registry declares every known key
//! with a default; the file overrides only touched keys. Missing file
//! = all defaults. Atomic writes via temp-then-rename.
//!
//! ## Adding a setting
//!
//! Append a [`SettingSpec`] entry to [`REGISTRY`] with the key,
//! human-readable description, and default. Read at consumer sites via
//! [`SettingsStore::is_enabled`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result};
use boss_engine_offsite_backup::{CONFIG_SECTION, OffsiteConfig};
use serde::{Deserialize, Serialize};

/// One registered setting entry. Boolean-valued for v1; extend the
/// value type if future settings need strings or numbers.
#[derive(Debug, Clone)]
pub struct SettingSpec {
    pub key: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
}

/// One registered integer-valued setting. Bounded so a typo in
/// `settings.toml` (a zero interval, a negative retention) can never wedge
/// the consumer: out-of-range values are clamped on load.
#[derive(Debug, Clone)]
pub struct IntSettingSpec {
    pub key: &'static str,
    pub description: &'static str,
    pub default: i64,
    pub min: i64,
    pub max: i64,
}

/// Startup-only agent selections; unknown model slugs are validated by ACP.
pub const STRING_DEFAULTS: &[(&str, &str)] = &[("bg_coordinator.model", "opus"), ("bg_coordinator.effort", "medium")];

/// Presence in `settings.toml` is a hard error so a stale empty list cannot
/// silently select a hosting mode that no longer exists.
const TMUX_HOSTING_SETTING: &str = "workers.tmux_hosting";

/// Remediation text for [`RemovedTmuxHostingKey`].
const TMUX_HOSTING_REMOVED_MESSAGE: &str = "remove `workers.tmux_hosting`; local workers are always tmux-hosted";

/// Typed marker for the stale-`workers.tmux_hosting` refusal, so callers can
/// identify it by type instead of matching remediation prose.
#[derive(Debug)]
struct RemovedTmuxHostingKey;

impl std::fmt::Display for RemovedTmuxHostingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{TMUX_HOSTING_REMOVED_MESSAGE}")
    }
}

impl std::error::Error for RemovedTmuxHostingKey {}

/// True when `err` (or a cause) is the stale-`workers.tmux_hosting` refusal.
pub fn is_removed_tmux_hosting_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<RemovedTmuxHostingKey>().is_some())
}

fn is_removed_tmux_hosting_key(key: &str, value: &toml::Value) -> bool {
    key == TMUX_HOSTING_SETTING
        || (key == "workers" && value.as_table().is_some_and(|table| table.contains_key("tmux_hosting")))
}

/// Scans every entry for the removed key before any fallible value
/// validation runs, so the refusal fires regardless of `HashMap` iteration
/// order over sibling keys.
fn reject_removed_tmux_hosting_key(settings: &HashMap<String, toml::Value>) -> Result<()> {
    if settings
        .iter()
        .any(|(key, value)| is_removed_tmux_hosting_key(key, value))
    {
        return Err(RemovedTmuxHostingKey.into());
    }
    Ok(())
}

/// Top-level table preserved verbatim across writes (`[backup.offsite]`).
const BACKUP_TABLE_KEY: &str = "backup";

/// Key for enabling automatic idle coordinator upgrades.
pub const COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING: &str = "coordinator.auto_upgrade_when_idle";

/// Static registry. Append here, read with `SettingsStore::is_enabled`.
pub const REGISTRY: &[SettingSpec] = &[
    SettingSpec {
        key: "default_pr_draft_mode",
        description: "Workers will pass --draft to gh pr create unless the chore description overrides.",
        default_enabled: false,
    },
    SettingSpec {
        key: "workers.non_opus_permission_mode",
        // false = --dangerously-skip-permissions (personal laptop default).
        // true  = --permission-mode auto (corp laptop: dangerously-skip is
        // forbidden, but auto mode works for Sonnet/Haiku too).
        // Opus workers always get --permission-mode auto regardless of this
        // setting (corp env does not default to auto for Opus either).
        description: "Permission mode for Sonnet/Haiku workers. Disabled (default): --dangerously-skip-permissions. Enabled: --permission-mode auto.",
        default_enabled: false,
    },
    SettingSpec {
        key: "coordinator.direct_developer_mode",
        // false (default) = coordinator uses 'boss shake' for Boss bugs/features
        //                   (files a GitHub issue in spinyfin/mono).
        // true            = coordinator prefers filing a chore against the Boss
        //                   product directly; 'boss shake' is used only when the
        //                   user explicitly requests a GitHub issue.
        // Intended for the machine where Boss is actively developed using Boss.
        description: "Coordinator files Boss bugs/features as chores against the Boss product instead of GitHub issues. Use on a machine where you develop Boss with Boss.",
        default_enabled: false,
    },
    SettingSpec {
        key: COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING,
        description: "Automatically upgrade the coordinator chat session while idle when a newer Claude Code or ACP adapter is installed.",
        default_enabled: true,
    },
];

/// Integer settings. Read with [`SettingsStore::get_int`]; applied at
/// engine start (a restart picks up an edited file).
///
/// In `settings.toml` write the key quoted, as the store itself does
/// (`"host_load.retention_days" = 14`); the nested-table form
/// (`[host_load]` / `retention_days = 14`) is accepted too.
pub const INT_REGISTRY: &[IntSettingSpec] = &[
    IntSettingSpec {
        key: "host_load.sample_interval_seconds",
        description: "Seconds between host-load samples (load average, CPU, memory, swap) recorded into the retained host_load_samples series.",
        default: boss_engine_host_load::DEFAULT_INTERVAL_SECONDS as i64,
        min: boss_engine_host_load::MIN_INTERVAL_SECONDS as i64,
        max: 3600,
    },
    IntSettingSpec {
        key: "host_load.retention_days",
        description: "Days of host-load samples kept in state.db before pruning.",
        default: boss_engine_host_load::DEFAULT_RETENTION_DAYS as i64,
        min: boss_engine_host_load::MIN_RETENTION_DAYS as i64,
        max: 365,
    },
];

/// Wire/display snapshot of one setting's current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingSnapshot {
    pub key: String,
    pub description: String,
    pub default_enabled: bool,
    pub enabled: bool,
}

/// On-disk file shape. Settings are booleans keyed by registry name.
#[derive(Debug, Default, Serialize, Deserialize)]
struct FileShape {
    #[serde(flatten)]
    settings: HashMap<String, toml::Value>,
}

#[derive(Debug, Default)]
struct SettingsState {
    booleans: HashMap<String, bool>,
    /// The `[backup]` table. Not a boolean setting (it is read straight from
    /// the file by `database_backup::OffsiteRuntime`), but carried through
    /// so that toggling a boolean setting never erases it from disk.
    backup: Option<toml::Value>,
    integers: HashMap<String, i64>,
    strings: HashMap<String, String>,
}

/// Find `key` at the top level of the file, or as a path through nested
/// tables (`host_load.retention_days` written as `[host_load]` plus
/// `retention_days`).
fn lookup_nested<'a>(settings: &'a HashMap<String, toml::Value>, key: &str) -> Option<&'a toml::Value> {
    if let Some(value) = settings.get(key) {
        return Some(value);
    }
    let (head, rest) = key.split_once('.')?;
    let mut current = settings.get(head)?;
    for part in rest.split('.') {
        current = current.as_table()?.get(part)?;
    }
    Some(current)
}

/// Thread-safe store. In-memory overrides keyed by setting key;
/// falls back to registry default for any key not in the map.
pub struct SettingsStore {
    path: PathBuf,
    state: Mutex<SettingsState>,
}

impl SettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(SettingsState::default()),
        }
    }

    pub fn default_path(state_root: &Path) -> PathBuf {
        state_root.join("settings.toml")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-read the file into memory. Missing file = empty overrides
    /// (all defaults). A parse error returns `Err` without touching the
    /// in-memory map.
    pub fn load(&self) -> Result<()> {
        let contents = match std::fs::read_to_string(&self.path) {
            Ok(s) => s,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut guard = self.state.lock().expect("settings lock poisoned");
                *guard = SettingsState::default();
                return Ok(());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("read settings file: {}", self.path.display()));
            }
        };
        let parsed: FileShape =
            toml::from_str(&contents).with_context(|| format!("parse settings file: {}", self.path.display()))?;
        reject_removed_tmux_hosting_key(&parsed.settings)?;
        let mut next = SettingsState {
            backup: parsed.settings.get(BACKUP_TABLE_KEY).cloned(),
            ..SettingsState::default()
        };
        for (key, _) in STRING_DEFAULTS {
            if let Some(value) = lookup_nested(&parsed.settings, key) {
                let value = value
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| anyhow::anyhow!("setting {key:?} must be a nonempty string"))?;
                if *key == "bg_coordinator.effort" && !["low", "medium", "high", "xhigh", "max"].contains(&value) {
                    anyhow::bail!("bg_coordinator.effort must be low, medium, high, xhigh, or max");
                }
                next.strings.insert((*key).to_owned(), value.to_owned());
            }
        }
        for spec in INT_REGISTRY {
            let Some(value) = lookup_nested(&parsed.settings, spec.key) else {
                continue;
            };
            let raw = value
                .as_integer()
                .ok_or_else(|| anyhow::anyhow!("setting {:?} must be an integer, got {value}", spec.key))?;
            let clamped = raw.clamp(spec.min, spec.max);
            if clamped != raw {
                tracing::warn!(
                    key = spec.key,
                    value = raw,
                    used = clamped,
                    "settings: value out of range ({}..={}); clamping",
                    spec.min,
                    spec.max,
                );
            }
            next.integers.insert(spec.key.to_owned(), clamped);
        }
        for (key, value) in parsed.settings {
            // `workers.always_use_opus` was replaced by
            // `workers.non_opus_permission_mode`. If the old key is still in the
            // file it is a no-op; log once so it can be cleaned up.
            if key == "workers.always_use_opus" {
                tracing::warn!(
                    "settings: ignoring obsolete key 'workers.always_use_opus' \
                     (superseded by 'workers.non_opus_permission_mode'); \
                     you can remove it from settings.toml"
                );
                continue;
            }
            if REGISTRY.iter().any(|spec| spec.key == key) {
                let value = value
                    .as_bool()
                    .ok_or_else(|| anyhow::anyhow!("setting {key:?} must be a boolean, got {value}"))?;
                next.booleans.insert(key, value);
            }
        }
        let mut guard = self.state.lock().expect("settings lock poisoned");
        *guard = next;
        Ok(())
    }

    /// Current value for `key`. Returns the registry default when no
    /// override exists; `None` when the key is unknown.
    pub fn get(&self, key: &str) -> Option<bool> {
        let spec = REGISTRY.iter().find(|spec| spec.key == key)?;
        let guard = self.state.lock().expect("settings lock poisoned");
        Some(guard.booleans.get(key).copied().unwrap_or(spec.default_enabled))
    }

    /// Current value of an integer setting: the override if present,
    /// else the registry default. `None` when the key is unknown.
    pub fn get_int(&self, key: &str) -> Option<i64> {
        let spec = INT_REGISTRY.iter().find(|spec| spec.key == key)?;
        let guard = self.state.lock().expect("settings lock poisoned");
        Some(guard.integers.get(key).copied().unwrap_or(spec.default))
    }

    pub fn get_string(&self, key: &str) -> Option<String> {
        let (_, default) = STRING_DEFAULTS.iter().find(|(name, _)| *name == key)?;
        let guard = self.state.lock().expect("settings lock poisoned");
        Some(guard.strings.get(key).cloned().unwrap_or_else(|| (*default).to_owned()))
    }

    /// Convenience for the one-line consumer check.
    pub fn is_enabled(&self, key: &str) -> bool {
        self.get(key).unwrap_or(false)
    }

    /// Set `key` to `enabled` and atomically persist.
    pub fn set(&self, key: &str, enabled: bool) -> Result<()> {
        if !REGISTRY.iter().any(|spec| spec.key == key) {
            anyhow::bail!("unknown setting: {key}");
        }
        {
            let mut guard = self.state.lock().expect("settings lock poisoned");
            guard.booleans.insert(key.to_owned(), enabled);
        }
        self.write_to_disk()
    }

    /// The stored `[backup.offsite]` configuration. `Err` when the section
    /// is present but does not parse as an off-machine config.
    pub fn offsite_config(&self) -> Result<OffsiteConfig> {
        let backup = self.state.lock().expect("settings lock poisoned").backup.clone();
        let Some(backup) = backup else {
            return Ok(OffsiteConfig::default());
        };
        let mut root = toml::Table::new();
        root.insert(BACKUP_TABLE_KEY.to_owned(), backup);
        OffsiteConfig::from_toml_str(&toml::to_string(&root).context("serialize backup table")?)
    }

    /// Replace `[backup.offsite]` with `config` and atomically persist. An
    /// enabled config must name an absolute destination and keep at least one
    /// copy; a rejected config leaves memory and disk untouched. Other keys of
    /// the `[backup]` table are preserved. The running engine does not pick
    /// the change up until it restarts.
    pub fn set_offsite_config(&self, config: &OffsiteConfig) -> Result<()> {
        if config.enabled {
            config.destination_setting()?;
        }
        let mut offsite = toml::Table::new();
        offsite.insert("enabled".to_owned(), toml::Value::Boolean(config.enabled));
        if let Some(destination) = &config.destination {
            let destination = destination
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("{CONFIG_SECTION} destination is not valid UTF-8"))?;
            offsite.insert("destination".to_owned(), toml::Value::String(destination.to_owned()));
        }
        offsite.insert(
            "keep_hourly".to_owned(),
            toml::Value::Integer(config.keep_hourly as i64),
        );
        offsite.insert("keep_daily".to_owned(), toml::Value::Integer(config.keep_daily as i64));

        let mut backup = self
            .state
            .lock()
            .expect("settings lock poisoned")
            .backup
            .clone()
            .and_then(|value| match value {
                toml::Value::Table(table) => Some(table),
                _ => None,
            })
            .unwrap_or_default();
        backup.insert("offsite".to_owned(), toml::Value::Table(offsite));
        let backup = toml::Value::Table(backup);

        // Round-trip through the real parser so the stored section is exactly
        // what the engine will accept at startup.
        let mut root = toml::Table::new();
        root.insert(BACKUP_TABLE_KEY.to_owned(), backup.clone());
        OffsiteConfig::from_toml_str(&toml::to_string(&root).context("serialize backup table")?)?;

        let prior = {
            let mut guard = self.state.lock().expect("settings lock poisoned");
            guard.backup.replace(backup)
        };
        if let Err(err) = self.write_to_disk() {
            self.state.lock().expect("settings lock poisoned").backup = prior;
            return Err(err);
        }
        Ok(())
    }

    /// Snapshot of every registered setting in registry order.
    pub fn snapshot_all(&self) -> Vec<SettingSnapshot> {
        let guard = self.state.lock().expect("settings lock poisoned");
        REGISTRY
            .iter()
            .map(|spec| SettingSnapshot {
                key: spec.key.to_owned(),
                description: spec.description.to_owned(),
                default_enabled: spec.default_enabled,
                enabled: guard.booleans.get(spec.key).copied().unwrap_or(spec.default_enabled),
            })
            .collect()
    }

    fn write_to_disk(&self) -> Result<()> {
        let serialized = {
            let guard = self.state.lock().expect("settings lock poisoned");
            let mut settings = guard
                .booleans
                .iter()
                .map(|(key, value)| (key.clone(), toml::Value::Boolean(*value)))
                .chain(
                    guard
                        .integers
                        .iter()
                        .map(|(key, value)| (key.clone(), toml::Value::Integer(*value))),
                )
                .chain(
                    guard
                        .strings
                        .iter()
                        .map(|(key, value)| (key.clone(), toml::Value::String(value.clone()))),
                )
                .collect::<HashMap<_, _>>();
            if let Some(backup) = &guard.backup {
                settings.insert(BACKUP_TABLE_KEY.to_owned(), backup.clone());
            }
            let shape = FileShape { settings };
            toml::to_string_pretty(&shape).context("serialize settings to TOML")?
        };

        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create settings parent dir: {}", parent.display()))?;
        }

        let tmp = self.path.with_extension("toml.tmp");
        std::fs::write(&tmp, serialized).with_context(|| format!("write settings temp file: {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("rename {} → {}", tmp.display(), self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn background_agent_settings_load_validate_and_survive_boolean_updates() {
        let dir = TempDir::new().unwrap();
        let store = make_store(&dir);
        assert_eq!(store.get_string("bg_coordinator.model").as_deref(), Some("opus"));
        assert_eq!(store.get_string("bg_coordinator.effort").as_deref(), Some("medium"));
        std::fs::write(store.path(), "[bg_coordinator]\nmodel = 'sonnet'\neffort = 'low'\n").unwrap();
        store.load().unwrap();
        store.set("default_pr_draft_mode", true).unwrap();
        store.load().unwrap();
        assert_eq!(store.get_string("bg_coordinator.model").as_deref(), Some("sonnet"));
        assert_eq!(store.get_string("bg_coordinator.effort").as_deref(), Some("low"));
        std::fs::write(store.path(), "'bg_coordinator.effort' = 'unbounded'\n").unwrap();
        assert!(store.load().is_err());
        assert_eq!(store.get_string("bg_coordinator.effort").as_deref(), Some("low"));
    }

    fn make_store(tmp: &TempDir) -> SettingsStore {
        SettingsStore::new(tmp.path().join("settings.toml"))
    }

    #[test]
    fn missing_file_returns_registry_default() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled("default_pr_draft_mode"));
    }

    #[test]
    fn set_then_load_round_trips() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set("default_pr_draft_mode", true).unwrap();
        assert!(store.is_enabled("default_pr_draft_mode"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("default_pr_draft_mode"));
    }

    #[test]
    fn unknown_key_set_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        let err = store.set("not_a_real_setting", true).unwrap_err();
        assert!(err.to_string().contains("not_a_real_setting"));
    }

    #[test]
    fn backup_table_survives_a_boolean_toggle() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "[backup.offsite]\nenabled = true\ndestination = \"/mnt/sync\"\n").unwrap();
        let store = SettingsStore::new(path.clone());
        store.load().unwrap();
        store.set("default_pr_draft_mode", true).unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("/mnt/sync"), "backup table lost: {on_disk}");
        let cfg = boss_engine_offsite_backup::OffsiteConfig::from_toml_str(&on_disk).unwrap();
        assert!(cfg.enabled);
    }

    #[test]
    fn offsite_config_round_trips_and_keeps_booleans() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.offsite_config().unwrap().enabled);
        store.set("default_pr_draft_mode", true).unwrap();
        let config = OffsiteConfig {
            enabled: true,
            destination: Some(PathBuf::from("/mnt/sync")),
            keep_hourly: 6,
            keep_daily: 3,
        };
        store.set_offsite_config(&config).unwrap();
        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert_eq!(reloaded.offsite_config().unwrap(), config);
        assert!(reloaded.is_enabled("default_pr_draft_mode"));
    }

    #[test]
    fn invalid_offsite_config_is_rejected_without_writing() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        for config in [
            OffsiteConfig {
                enabled: true,
                destination: None,
                ..OffsiteConfig::default()
            },
            OffsiteConfig {
                enabled: true,
                destination: Some(PathBuf::from("relative")),
                ..OffsiteConfig::default()
            },
            OffsiteConfig {
                enabled: true,
                destination: Some(PathBuf::from("/mnt/sync")),
                keep_hourly: 0,
                keep_daily: 0,
            },
        ] {
            assert!(store.set_offsite_config(&config).is_err(), "{config:?}");
        }
        assert!(!store.path().exists());
        assert!(!store.offsite_config().unwrap().enabled);
    }

    #[test]
    fn disabled_offsite_config_may_keep_an_unset_destination() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set_offsite_config(&OffsiteConfig::default()).unwrap();
        assert_eq!(store.offsite_config().unwrap(), OffsiteConfig::default());
    }

    #[test]
    fn unknown_key_is_enabled_is_false() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled("not_a_real_setting"));
    }

    #[test]
    fn snapshot_lists_every_registered_setting() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        let snap = store.snapshot_all();
        assert_eq!(snap.len(), REGISTRY.len());
        let draft = snap.iter().find(|s| s.key == "default_pr_draft_mode").unwrap();
        assert!(!draft.default_enabled);
        assert!(!draft.enabled);
    }

    #[test]
    fn unknown_key_in_file_is_dropped_on_load() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "default_pr_draft_mode = true\nstale_setting = false\n").unwrap();
        let store = SettingsStore::new(path);
        store.load().unwrap();
        assert!(store.is_enabled("default_pr_draft_mode"));
        assert!(store.get("stale_setting").is_none());
    }

    #[test]
    fn int_settings_default_then_load_from_flat_and_nested_keys() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert_eq!(store.get_int("host_load.sample_interval_seconds"), Some(60));
        assert_eq!(store.get_int("host_load.retention_days"), Some(7));
        assert_eq!(store.get_int("not_a_real_setting"), None);

        std::fs::write(
            store.path(),
            "\"host_load.sample_interval_seconds\" = 30\n[host_load]\nretention_days = 14\n",
        )
        .unwrap();
        store.load().unwrap();
        assert_eq!(store.get_int("host_load.sample_interval_seconds"), Some(30));
        assert_eq!(store.get_int("host_load.retention_days"), Some(14));
    }

    #[test]
    fn int_settings_are_clamped_and_must_be_integers() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        std::fs::write(
            store.path(),
            "\"host_load.sample_interval_seconds\" = 0\n\"host_load.retention_days\" = 100000\n",
        )
        .unwrap();
        store.load().unwrap();
        assert_eq!(store.get_int("host_load.sample_interval_seconds"), Some(5));
        assert_eq!(store.get_int("host_load.retention_days"), Some(365));

        std::fs::write(store.path(), "\"host_load.retention_days\" = \"week\"\n").unwrap();
        let err = store.load().unwrap_err();
        assert!(err.to_string().contains("host_load.retention_days"), "{err}");
    }

    #[test]
    fn setting_a_boolean_preserves_integer_overrides_on_disk() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        std::fs::write(store.path(), "\"host_load.retention_days\" = 3\n").unwrap();
        store.load().unwrap();
        store.set("default_pr_draft_mode", true).unwrap();
        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert!(reloaded.is_enabled("default_pr_draft_mode"));
        assert_eq!(reloaded.get_int("host_load.retention_days"), Some(3));
    }

    #[test]
    fn non_opus_permission_mode_defaults_to_false() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled("workers.non_opus_permission_mode"));
    }

    fn assert_tmux_hosting_removed(error: &anyhow::Error) {
        assert!(
            is_removed_tmux_hosting_error(error),
            "expected removed-key error, got {error:#}"
        );
        assert!(
            error.to_string().contains(TMUX_HOSTING_REMOVED_MESSAGE),
            "expected remediation text, got {error:#}"
        );
    }

    #[test]
    fn tmux_hosting_key_is_a_hard_error_on_load() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "\"workers.tmux_hosting\" = [\"review\"]\n").unwrap();

        let error = SettingsStore::new(path).load().unwrap_err();
        assert_tmux_hosting_removed(&error);
    }

    #[test]
    fn tmux_hosting_empty_array_is_still_a_hard_error() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "\"workers.tmux_hosting\" = []\n").unwrap();

        let error = SettingsStore::new(path).load().unwrap_err();
        assert_tmux_hosting_removed(&error);
    }

    #[test]
    fn nested_workers_tmux_hosting_table_is_a_hard_error() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "[workers]\ntmux_hosting = [\"review\"]\n").unwrap();

        let error = SettingsStore::new(path).load().unwrap_err();
        assert_tmux_hosting_removed(&error);
    }

    #[test]
    fn tmux_hosting_key_does_not_load_sibling_settings() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "\"workers.tmux_hosting\" = []\ndefault_pr_draft_mode = true\n").unwrap();
        let store = SettingsStore::new(path);
        store.load().unwrap_err();
        assert!(
            !store.is_enabled("default_pr_draft_mode"),
            "a refused load must not apply sibling keys"
        );
    }

    #[test]
    fn tmux_hosting_key_wins_over_sibling_validation_error_regardless_of_order() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        // A wrong-typed registered value alongside the removed key: if the
        // removed-key scan didn't run as its own pass before validation, a
        // HashMap iteration visiting this entry first would surface the
        // ordinary boolean-type error instead, and app.rs would boot on
        // defaults with the forbidden key still in the file.
        std::fs::write(
            &path,
            "\"workers.tmux_hosting\" = []\ndefault_pr_draft_mode = \"yes\"\n",
        )
        .unwrap();

        let error = SettingsStore::new(path).load().unwrap_err();
        assert_tmux_hosting_removed(&error);
    }

    #[test]
    fn invalid_toml_is_not_mistaken_for_removed_tmux_hosting_key() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "not valid toml {{{\n").unwrap();

        let error = SettingsStore::new(path).load().unwrap_err();
        assert!(!is_removed_tmux_hosting_error(&error));
    }

    #[test]
    fn wrong_typed_registered_value_is_not_mistaken_for_removed_tmux_hosting_key() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(&path, "default_pr_draft_mode = \"yes\"\n").unwrap();

        let error = SettingsStore::new(path).load().unwrap_err();
        assert!(!is_removed_tmux_hosting_error(&error));
    }

    #[test]
    fn direct_developer_mode_defaults_to_false() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(!store.is_enabled("coordinator.direct_developer_mode"));
    }

    #[test]
    fn direct_developer_mode_can_be_toggled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set("coordinator.direct_developer_mode", true).unwrap();
        assert!(store.is_enabled("coordinator.direct_developer_mode"));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(store2.is_enabled("coordinator.direct_developer_mode"));
    }

    #[test]
    fn coordinator_auto_upgrade_when_idle_defaults_to_true() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(store.is_enabled(COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING));
    }

    #[test]
    fn coordinator_auto_upgrade_when_idle_can_be_toggled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        store.set(COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING, false).unwrap();
        assert!(!store.is_enabled(COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING));
        let store2 = make_store(&tmp);
        store2.load().unwrap();
        assert!(!store2.is_enabled(COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING));
    }

    #[test]
    fn obsolete_always_use_opus_key_is_ignored_on_load() {
        // The obsolete workers.always_use_opus key must not cause an error;
        // it is silently skipped (and a tracing warning is emitted, not tested here).
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.toml");
        std::fs::write(
            &path,
            "\"workers.always_use_opus\" = true\ndefault_pr_draft_mode = true\n",
        )
        .unwrap();
        let store = SettingsStore::new(path);
        store.load().unwrap();
        assert!(store.is_enabled("default_pr_draft_mode"));
        assert!(store.get("workers.always_use_opus").is_none());
    }

    #[test]
    fn set_persists_only_to_target_path() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.set("default_pr_draft_mode", true).unwrap();
        let on_disk = std::fs::read_to_string(store.path()).unwrap();
        assert!(on_disk.contains("default_pr_draft_mode"));
        assert!(on_disk.contains("true"));
        assert!(!tmp.path().join("settings.toml.tmp").exists());
    }
}
