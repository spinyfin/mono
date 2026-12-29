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

/// Coordinator driver and Codex provider-specific model/effort settings.
///
/// Claude remains the default interactive coordinator driver. Codex preferences
/// are stored independently so switching drivers never overwrites the other provider's saved
/// model or effort selection.
pub mod coordinator_driver {
    use anyhow::Result;

    pub const COORDINATOR_DRIVER_SETTING: &str = "coordinator.driver";
    pub const COORDINATOR_CODEX_MODEL_SETTING: &str = "coordinator.codex_model";
    pub const COORDINATOR_CODEX_EFFORT_SETTING: &str = "coordinator.codex_effort";

    pub const COORDINATOR_DRIVER_CLAUDE: &str = "claude";
    pub const COORDINATOR_DRIVER_CODEX: &str = "codex";

    pub const COORDINATOR_DRIVER_OPTIONS: &[&str] = &[COORDINATOR_DRIVER_CLAUDE, COORDINATOR_DRIVER_CODEX];

    /// Default Codex coordinator model from the pinned `codex-cli` bundled catalog.
    pub const DEFAULT_COORDINATOR_CODEX_MODEL: &str = "gpt-6.3-astra";

    /// Default Codex coordinator reasoning effort (matching the qualification baseline).
    pub const DEFAULT_COORDINATOR_CODEX_EFFORT: &str = "medium";

    /// Preset Codex models surfaced by Settings pickers (from the pinned bundled catalog).
    pub const CODEX_COORDINATOR_MODEL_OPTIONS: &[&str] = &[
        "gpt-6.3-astra",
        "gpt-6.2-sol",
        "gpt-6.2-astra",
        "gpt-6-astra",
        "gpt-6.1-sol",
    ];

    /// Supported reasoning effort selections for the Codex coordinator.
    pub const CODEX_COORDINATOR_EFFORT_OPTIONS: &[&str] = &["default", "low", "medium", "high", "xhigh", "max"];

    /// Validate a Codex coordinator model slug strictly.
    ///
    /// Accepts lowercase versioned `gpt-<segments>` identifiers (for example
    /// `gpt-6.3-astra`, `gpt-6.2-sol`, `gpt-5.3-codex`, `gpt-5.5`) whose first
    /// segment after `gpt-` begins with a digit and whose segments use only
    /// `[a-z0-9.]` without empty or double-dot runs.
    ///
    /// Rejects empty/blank strings, whitespace, control/shell characters,
    /// uppercase characters, Claude aliases/IDs, context-window suffixes like
    /// `[1m]`, `default`, and arbitrary unversioned strings.
    pub fn validate_codex_coordinator_model(raw: &str) -> Result<()> {
        if raw.is_empty() {
            anyhow::bail!("Codex coordinator model must not be empty");
        }
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            anyhow::bail!("Codex coordinator model must not contain whitespace or control characters: {raw:?}");
        }
        let Some(rest) = raw.strip_prefix("gpt-") else {
            anyhow::bail!(
                "unsupported Codex coordinator model {raw:?}; expected a versioned lowercase `gpt-...` model ID (for example {DEFAULT_COORDINATOR_CODEX_MODEL})"
            );
        };
        if rest.is_empty()
            || !rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        {
            anyhow::bail!("Codex coordinator model contains invalid characters: {raw:?}");
        }
        let segments: Vec<&str> = rest.split('-').collect();
        if segments
            .iter()
            .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with('.') || seg.contains(".."))
        {
            anyhow::bail!("Codex coordinator model has malformed version segments: {raw:?}");
        }
        if !segments[0].as_bytes().first().is_some_and(u8::is_ascii_digit) {
            anyhow::bail!("Codex coordinator model must start with a version number after `gpt-`: {raw:?}");
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn codex_coordinator_model_validation_accepts_valid_and_rejects_invalid() {
            for valid in [
                "gpt-6.3-astra",
                "gpt-6.2-sol",
                "gpt-6.2-astra",
                "gpt-6-astra",
                "gpt-6.1-sol",
                "gpt-5.3-codex",
                "gpt-5.5",
                "gpt-5.6-terra",
            ] {
                validate_codex_coordinator_model(valid)
                    .unwrap_or_else(|err| panic!("expected {valid:?} to be valid: {err:#}"));
            }

            for invalid in [
                "",
                "   ",
                " gpt-6.3-astra",
                "gpt-6.3-astra ",
                "gpt-6.3-astra\n",
                "GPT-6.3-astra",
                "gpt-6.3-Astra",
                "default",
                "codex",
                "opus",
                "sonnet",
                "claude-opus-4-6",
                "gpt",
                "gpt-",
                "gpt-astra",
                "gpt-foo-6",
                "gpt--6.3-astra",
                "gpt-6.3-",
                "gpt-.6.3-astra",
                "gpt-6..3-astra",
                "gpt-6.3-astra[1m]",
                "gpt-6.3-astra;rm -rf /",
                "grok-3",
                "gemini-2.5-pro",
            ] {
                assert!(
                    validate_codex_coordinator_model(invalid).is_err(),
                    "expected {invalid:?} to be rejected"
                );
            }
        }
    }
}

pub use coordinator_driver::{
    CODEX_COORDINATOR_EFFORT_OPTIONS, CODEX_COORDINATOR_MODEL_OPTIONS, COORDINATOR_CODEX_EFFORT_SETTING,
    COORDINATOR_CODEX_MODEL_SETTING, COORDINATOR_DRIVER_CLAUDE, COORDINATOR_DRIVER_CODEX, COORDINATOR_DRIVER_OPTIONS,
    COORDINATOR_DRIVER_SETTING, DEFAULT_COORDINATOR_CODEX_EFFORT, DEFAULT_COORDINATOR_CODEX_MODEL,
    validate_codex_coordinator_model,
};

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

/// Validation rule for a registered string setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringSettingValidation {
    /// Value must match one of [`StringSettingSpec::allowed_values`] verbatim.
    AllowedOptionsOnly,
    /// Value must be an adapter-confirmed Claude alias (`opus`, `sonnet`,
    /// `fable`, `haiku`, optional `[1m]`/`[200k]` suffix) or a versioned full
    /// Claude model id (`claude-<segments>` with `[a-z0-9.-]`, at least two
    /// segments after `claude-`, at least one digit, optional `[1m]`/`[200k]`).
    ClaudeCoordinatorModel,
    /// Value must be a lowercase versioned Codex model id (`gpt-<version>...`).
    CodexCoordinatorModel,
    /// Value must be empty (disabled), `tailscale:<port>`, or `<tailscale-ip>:<port>`.
    ClientApiListen,
}

/// One registered string/selection setting.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct StringSettingSpec {
    pub key: &'static str,
    pub description: &'static str,
    pub default_value: &'static str,
    pub allowed_values: &'static [&'static str],
    pub allows_custom: bool,
    pub validation: StringSettingValidation,
}

impl StringSettingSpec {
    pub fn validate(&self, value: &str) -> Result<()> {
        match self.validation {
            StringSettingValidation::AllowedOptionsOnly => {
                if self.allowed_values.contains(&value) {
                    Ok(())
                } else {
                    anyhow::bail!(
                        "setting {:?} must be one of: {}",
                        self.key,
                        self.allowed_values.join(", ")
                    )
                }
            }
            StringSettingValidation::ClaudeCoordinatorModel => validate_claude_coordinator_model(value)
                .with_context(|| format!("invalid value for setting {:?}", self.key)),
            StringSettingValidation::CodexCoordinatorModel => validate_codex_coordinator_model(value)
                .with_context(|| format!("invalid value for setting {:?}", self.key)),
            StringSettingValidation::ClientApiListen => {
                validate_client_api_listen(value).with_context(|| format!("invalid value for setting {:?}", self.key))
            }
        }
    }
}

/// Snapshot of one registered integer setting's metadata and current value.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct IntSettingSnapshot {
    pub key: String,
    pub description: String,
    pub default_value: i64,
    pub value: i64,
    pub min: i64,
    pub max: i64,
}

/// Snapshot of one registered string setting's metadata and current value.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct StringSettingSnapshot {
    pub key: String,
    pub description: String,
    pub default_value: String,
    pub value: String,
    pub allowed_values: Vec<String>,
    pub allows_custom: bool,
}

pub const COORDINATOR_MODEL_SETTING: &str = "coordinator.model";
pub const COORDINATOR_EFFORT_SETTING: &str = "coordinator.effort";
pub const BG_COORDINATOR_MODEL_SETTING: &str = "bg_coordinator.model";
pub const BG_COORDINATOR_EFFORT_SETTING: &str = "bg_coordinator.effort";
pub const CLIENT_API_LISTEN_SETTING: &str = "client_api.listen";

/// Validate a client API listen address, accepting an empty value to disable it.
pub fn validate_client_api_listen(raw: &str) -> Result<()> {
    if raw.is_empty() {
        return Ok(());
    }
    boss_client_listen::ListenSpec::parse(raw, false).map(|_| ())
}

const CLAUDE_COORDINATOR_MODEL_OPTIONS: &[&str] = &["opus", "sonnet", "fable"];
const CLAUDE_COORDINATOR_ACCEPTED_ALIASES: &[&str] = &["opus", "sonnet", "fable", "haiku"];
const INTERACTIVE_EFFORT_OPTIONS: &[&str] = &["default", "low", "medium", "high", "xhigh", "max"];
const BACKGROUND_EFFORT_OPTIONS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Validate a Claude coordinator model slug strictly.
///
/// Accepts adapter-confirmed aliases (`opus`, `sonnet`, `fable`, `haiku`) and
/// versioned full Claude model IDs (`claude-<segments>` with `[a-z0-9.-]`, at
/// least two hyphen-separated segments after `claude-`, at least one digit),
/// each with an optional `[1m]` or `[200k]` context-window suffix.
///
/// Rejects empty/blank strings, whitespace, uppercase/control/shell characters,
/// `default`, unversioned bogus strings, and non-Claude models.
pub fn validate_claude_coordinator_model(raw: &str) -> Result<()> {
    if raw.is_empty() {
        anyhow::bail!("Claude coordinator model must not be empty");
    }
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        anyhow::bail!("Claude coordinator model must not contain whitespace or control characters: {raw:?}");
    }
    let base = raw
        .strip_suffix("[1m]")
        .or_else(|| raw.strip_suffix("[200k]"))
        .unwrap_or(raw);
    if CLAUDE_COORDINATOR_ACCEPTED_ALIASES.contains(&base) {
        return Ok(());
    }
    if let Some(rest) = base.strip_prefix("claude-") {
        if rest.is_empty()
            || !rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        {
            anyhow::bail!("Claude coordinator model contains invalid characters: {raw:?}");
        }
        if !rest.bytes().any(|b| b.is_ascii_digit()) {
            anyhow::bail!("full Claude model ID must include a version digit: {raw:?}");
        }
        let segments: Vec<&str> = rest.split('-').collect();
        if segments.len() < 2
            || segments
                .iter()
                .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with('.') || seg.contains(".."))
        {
            anyhow::bail!("full Claude model ID must have at least two valid segments after `claude-`: {raw:?}");
        }
        return Ok(());
    }
    anyhow::bail!(
        "unsupported Claude coordinator model {raw:?}; expected one of opus, sonnet, fable, haiku, or a versioned `claude-...` model ID (optional [1m]/[200k] suffix)"
    )
}

/// Static registry of string/selection settings. Read with
/// [`SettingsStore::get_string`]; write with [`SettingsStore::set_string`].
pub const STRING_REGISTRY: &[StringSettingSpec] = &[
    StringSettingSpec {
        key: COORDINATOR_MODEL_SETTING,
        description: "Claude model for the interactive coordinator session (overridden when BOSS_COORDINATOR_MODEL is set).",
        default_value: "opus",
        allowed_values: CLAUDE_COORDINATOR_MODEL_OPTIONS,
        allows_custom: true,
        validation: StringSettingValidation::ClaudeCoordinatorModel,
    },
    StringSettingSpec {
        key: COORDINATOR_EFFORT_SETTING,
        description: "Reasoning effort level for the interactive coordinator session.",
        default_value: "default",
        allowed_values: INTERACTIVE_EFFORT_OPTIONS,
        allows_custom: false,
        validation: StringSettingValidation::AllowedOptionsOnly,
    },
    StringSettingSpec {
        key: BG_COORDINATOR_MODEL_SETTING,
        description: "Claude model for the unattended background coordinator session.",
        default_value: "opus",
        allowed_values: CLAUDE_COORDINATOR_MODEL_OPTIONS,
        allows_custom: true,
        validation: StringSettingValidation::ClaudeCoordinatorModel,
    },
    StringSettingSpec {
        key: BG_COORDINATOR_EFFORT_SETTING,
        description: "Reasoning effort level for the unattended background coordinator session.",
        default_value: "medium",
        allowed_values: BACKGROUND_EFFORT_OPTIONS,
        allows_custom: false,
        validation: StringSettingValidation::AllowedOptionsOnly,
    },
    StringSettingSpec {
        key: COORDINATOR_DRIVER_SETTING,
        description: "Driver for the interactive coordinator session (claude default; codex requires coordinator_native_chat).",
        default_value: COORDINATOR_DRIVER_CLAUDE,
        allowed_values: COORDINATOR_DRIVER_OPTIONS,
        allows_custom: false,
        validation: StringSettingValidation::AllowedOptionsOnly,
    },
    StringSettingSpec {
        key: COORDINATOR_CODEX_MODEL_SETTING,
        description: "Codex model for the interactive coordinator session when the Codex driver is selected.",
        default_value: DEFAULT_COORDINATOR_CODEX_MODEL,
        allowed_values: CODEX_COORDINATOR_MODEL_OPTIONS,
        allows_custom: true,
        validation: StringSettingValidation::CodexCoordinatorModel,
    },
    StringSettingSpec {
        key: COORDINATOR_CODEX_EFFORT_SETTING,
        description: "Reasoning effort level for the interactive coordinator session when the Codex driver is selected.",
        default_value: DEFAULT_COORDINATOR_CODEX_EFFORT,
        allowed_values: CODEX_COORDINATOR_EFFORT_OPTIONS,
        allows_custom: false,
        validation: StringSettingValidation::AllowedOptionsOnly,
    },
    StringSettingSpec {
        key: CLIENT_API_LISTEN_SETTING,
        description: "Tailscale gRPC client API listen address (`tailscale:<port>` or `<tailscale-ip>:<port>`; empty disables the network listener). Overridden by BOSS_CLIENT_LISTEN.",
        default_value: "",
        allowed_values: &[],
        allows_custom: true,
        validation: StringSettingValidation::ClientApiListen,
    },
];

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
        description: "Coordinator files Boss bugs/features as chores against the Boss product instead of GitHub issues. Also allows the background coordinator to file and autostart up to five evidenced Boss bugs per UTC day. Use on a machine where you develop Boss with Boss.",
        default_enabled: false,
    },
    SettingSpec {
        key: COORDINATOR_AUTO_UPGRADE_WHEN_IDLE_SETTING,
        description: "Automatically upgrade the coordinator chat session while idle when a newer Claude Code or ACP adapter is installed.",
        default_enabled: true,
    },
];

/// Kiro plan credits per billing period. The engine normally takes the plan
/// total from `kiro-cli`'s own usage report; this setting overrides it, and
/// supplies it where no report can be read. `0` means not set.
/// `kiro-cli` reports the plan's reset date but not when the period began,
/// so the length of the window engine-recorded credits are summed over is a
/// setting too.
pub const KIRO_CREDIT_ALLOWANCE_SETTING: &str = "kiro.credit_allowance";
pub const KIRO_BILLING_PERIOD_DAYS_SETTING: &str = "kiro.billing_period_days";
/// Age, in hours, past which a PR's CI base is brought up to date before the
/// PR is submitted to GitHub's merge queue.
pub const MERGE_FRESHNESS_MAX_BASE_AGE_HOURS_SETTING: &str = "merge.freshness_max_base_age_hours";
/// Coordinator thread lifecycle: hours without conversation or background
/// agent activity before a thread expires, and days of chat history kept
/// (`0` keeps it forever). The lifecycle sweep reads both on every pass.
pub const COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING: &str = "coordinator.thread_inactivity_hours";
pub const COORDINATOR_HISTORY_RETENTION_DAYS_SETTING: &str = "coordinator.history_retention_days";

/// Integer settings. Read with [`SettingsStore::get_int`]. [`SettingsStore::set_int`]
/// updates the in-memory value immediately and persists it; a hand edit of
/// `settings.toml` is picked up on the next engine start. Whether a runtime
/// change takes effect live depends on when the consumer reads the key:
///
/// - Startup-only: `host_load.sample_interval_seconds` and
///   `host_load.retention_days` are read once when the sampler starts.
/// - Live: `coordinator.thread_inactivity_hours` and
///   `coordinator.history_retention_days` on each lifecycle sweep;
///   `kiro.credit_allowance` and `kiro.billing_period_days` on each quota
///   calibration; `merge.freshness_max_base_age_hours` on each freshness
///   check.
///
/// In `settings.toml` write the key quoted, as the store itself does
/// (`"host_load.retention_days" = 14`); the nested-table form
/// (`[host_load]` / `retention_days = 14`) is accepted too.
pub const INT_REGISTRY: &[IntSettingSpec] = &[
    IntSettingSpec {
        key: KIRO_CREDIT_ALLOWANCE_SETTING,
        description: "Kiro plan credits per billing period, overriding the plan total kiro-cli reports. 0 means not set: the reported total is used, and the share reads \"allowance not set\" when there is none.",
        default: 0,
        min: 0,
        max: 1_000_000_000,
    },
    IntSettingSpec {
        key: KIRO_BILLING_PERIOD_DAYS_SETTING,
        description: "Length in days of the trailing window over which engine-recorded Kiro credits are summed and compared with the plan allowance.",
        default: 30,
        min: 1,
        max: 366,
    },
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
    IntSettingSpec {
        key: MERGE_FRESHNESS_MAX_BASE_AGE_HOURS_SETTING,
        description: "Oldest base, in hours, that a PR's passing CI may have run against and still be submitted to GitHub's merge queue without first being brought up to date. Used by the merge_base_freshness_update feature.",
        default: 6,
        min: 1,
        max: 720,
    },
    IntSettingSpec {
        key: COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING,
        description: "Hours without conversation or background agent activity before a coordinator thread expires. Expired threads stay searchable under Closed with their full history.",
        default: 72,
        min: 1,
        max: 720,
    },
    IntSettingSpec {
        key: COORDINATOR_HISTORY_RETENTION_DAYS_SETTING,
        description: "Days of coordinator chat history kept. 0 keeps it forever. Any other value permanently deletes older turns and their images.",
        default: 0,
        min: 0,
        max: 3650,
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

#[derive(Debug, Default, Clone)]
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

#[cfg(test)]
type BeforeWriteHook = std::sync::Arc<dyn Fn(&SettingsState) -> Result<()> + Send + Sync>;

/// Thread-safe store. In-memory overrides keyed by setting key;
/// falls back to registry default for any key not in the map.
pub struct SettingsStore {
    path: PathBuf,
    state: Mutex<SettingsState>,
    /// Serializes disk writes (and `load()`) across candidate construction,
    /// temp-file write, atomic rename, and state publication. Lock order:
    /// always acquire `write_lock` before `state`.
    write_lock: Mutex<()>,
    #[cfg(test)]
    before_write_hook: Mutex<Option<BeforeWriteHook>>,
}

impl SettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(SettingsState::default()),
            write_lock: Mutex::new(()),
            #[cfg(test)]
            before_write_hook: Mutex::new(None),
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
        let _write_guard = self.write_lock.lock().expect("settings write lock poisoned");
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
        for spec in STRING_REGISTRY {
            if let Some(value) = lookup_nested(&parsed.settings, spec.key) {
                let value = value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("setting {:?} must be a string, got {value}", spec.key))?;
                if let Err(err) = spec.validate(value) {
                    tracing::warn!(
                        key = spec.key,
                        value,
                        default = spec.default_value,
                        error = %err,
                        "settings: ignoring invalid string value on load; using default"
                    );
                    continue;
                }
                next.strings.insert(spec.key.to_owned(), value.to_owned());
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

    pub fn is_bool_setting(key: &str) -> bool {
        REGISTRY.iter().any(|spec| spec.key == key)
    }

    pub fn is_int_setting(key: &str) -> bool {
        INT_REGISTRY.iter().any(|spec| spec.key == key)
    }

    pub fn is_string_setting(key: &str) -> bool {
        STRING_REGISTRY.iter().any(|spec| spec.key == key)
    }

    /// Set a registered integer setting and atomically persist. Validates
    /// against `[spec.min, spec.max]` before writing and publishes to
    /// in-memory state only after the atomic rename succeeds.
    pub fn set_int(&self, key: &str, value: i64) -> Result<()> {
        let spec = INT_REGISTRY
            .iter()
            .find(|spec| spec.key == key)
            .ok_or_else(|| anyhow::anyhow!("unknown integer setting: {key}"))?;
        if value < spec.min || value > spec.max {
            anyhow::bail!(
                "setting {key:?} must be between {} and {}, got {value}",
                spec.min,
                spec.max
            );
        }
        self.update_and_persist(|candidate| {
            candidate.integers.insert(key.to_owned(), value);
            Ok(())
        })
    }

    /// Snapshot of every registered integer setting in registry order.
    pub fn snapshot_int_settings(&self) -> Vec<IntSettingSnapshot> {
        let guard = self.state.lock().expect("settings lock poisoned");
        INT_REGISTRY
            .iter()
            .map(|spec| IntSettingSnapshot {
                key: spec.key.to_owned(),
                description: spec.description.to_owned(),
                default_value: spec.default,
                value: guard.integers.get(spec.key).copied().unwrap_or(spec.default),
                min: spec.min,
                max: spec.max,
            })
            .collect()
    }

    pub fn get_string(&self, key: &str) -> Option<String> {
        let spec = STRING_REGISTRY.iter().find(|spec| spec.key == key)?;
        let guard = self.state.lock().expect("settings lock poisoned");
        Some(
            guard
                .strings
                .get(key)
                .cloned()
                .unwrap_or_else(|| spec.default_value.to_owned()),
        )
    }

    /// Return the explicitly persisted override for a registered string
    /// setting, or `None` when the setting is using its built-in default.
    pub fn get_string_override(&self, key: &str) -> Option<String> {
        if !Self::is_string_setting(key) {
            return None;
        }
        let guard = self.state.lock().expect("settings lock poisoned");
        guard.strings.get(key).cloned()
    }

    /// Set a registered string setting and atomically persist. Validates before
    /// writing and publishes to in-memory state only after the atomic rename
    /// succeeds.
    pub fn set_string(&self, key: &str, value: &str) -> Result<()> {
        let spec = STRING_REGISTRY
            .iter()
            .find(|spec| spec.key == key)
            .ok_or_else(|| anyhow::anyhow!("unknown string setting: {key}"))?;
        spec.validate(value)?;
        self.update_and_persist(|candidate| {
            candidate.strings.insert(key.to_owned(), value.to_owned());
            Ok(())
        })
    }

    /// Snapshot of every registered string setting in registry order.
    pub fn snapshot_string_settings(&self) -> Vec<StringSettingSnapshot> {
        let guard = self.state.lock().expect("settings lock poisoned");
        STRING_REGISTRY
            .iter()
            .map(|spec| StringSettingSnapshot {
                key: spec.key.to_owned(),
                description: spec.description.to_owned(),
                default_value: spec.default_value.to_owned(),
                value: guard
                    .strings
                    .get(spec.key)
                    .cloned()
                    .unwrap_or_else(|| spec.default_value.to_owned()),
                allowed_values: spec.allowed_values.iter().map(|v| (*v).to_owned()).collect(),
                allows_custom: spec.allows_custom,
            })
            .collect()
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
        self.update_and_persist(|candidate| {
            candidate.booleans.insert(key.to_owned(), enabled);
            Ok(())
        })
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

        self.update_and_persist(|candidate| {
            let mut backup = candidate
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

            candidate.backup = Some(backup);
            Ok(())
        })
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

    fn update_and_persist<F>(&self, mutate: F) -> Result<()>
    where
        F: FnOnce(&mut SettingsState) -> Result<()>,
    {
        let _write_guard = self.write_lock.lock().expect("settings write lock poisoned");
        let mut candidate = self.state.lock().expect("settings lock poisoned").clone();
        mutate(&mut candidate)?;
        self.write_state_to_disk(&candidate)?;
        let mut guard = self.state.lock().expect("settings lock poisoned");
        *guard = candidate;
        Ok(())
    }

    fn write_state_to_disk(&self, candidate: &SettingsState) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = self
            .before_write_hook
            .lock()
            .expect("settings hook lock poisoned")
            .clone()
        {
            hook(candidate)?;
        }

        let mut settings = candidate
            .booleans
            .iter()
            .map(|(key, value)| (key.clone(), toml::Value::Boolean(*value)))
            .chain(
                candidate
                    .integers
                    .iter()
                    .map(|(key, value)| (key.clone(), toml::Value::Integer(*value))),
            )
            .chain(
                candidate
                    .strings
                    .iter()
                    .map(|(key, value)| (key.clone(), toml::Value::String(value.clone()))),
            )
            .collect::<HashMap<_, _>>();
        if let Some(backup) = &candidate.backup {
            settings.insert(BACKUP_TABLE_KEY.to_owned(), backup.clone());
        }
        let shape = FileShape { settings };
        let serialized = toml::to_string_pretty(&shape).context("serialize settings to TOML")?;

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
        store.load().unwrap();
        assert_eq!(store.get_string("bg_coordinator.effort").as_deref(), Some("medium"));
        assert!(store.set_string("bg_coordinator.effort", "unbounded").is_err());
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
    fn int_settings_set_validate_snapshot_and_preserve_siblings() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();

        assert!(SettingsStore::is_int_setting(
            COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING
        ));
        assert!(SettingsStore::is_int_setting(
            COORDINATOR_HISTORY_RETENTION_DAYS_SETTING
        ));
        assert!(!SettingsStore::is_int_setting("default_pr_draft_mode"));
        assert!(!SettingsStore::is_int_setting(COORDINATOR_MODEL_SETTING));
        assert!(!SettingsStore::is_int_setting("not_a_real_setting"));

        let snap = store.snapshot_int_settings();
        assert_eq!(snap.len(), INT_REGISTRY.len());
        let inactivity_spec = INT_REGISTRY
            .iter()
            .find(|spec| spec.key == COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING)
            .expect("inactivity spec");
        let inactivity = snap
            .iter()
            .find(|s| s.key == COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING)
            .unwrap();
        assert_eq!(inactivity.default_value, inactivity_spec.default);
        assert_eq!(inactivity.value, inactivity_spec.default);
        assert_eq!(inactivity.min, inactivity_spec.min);
        assert_eq!(inactivity.max, inactivity_spec.max);
        let retention_spec = INT_REGISTRY
            .iter()
            .find(|spec| spec.key == COORDINATOR_HISTORY_RETENTION_DAYS_SETTING)
            .expect("retention spec");
        let retention = snap
            .iter()
            .find(|s| s.key == COORDINATOR_HISTORY_RETENTION_DAYS_SETTING)
            .unwrap();
        assert_eq!(retention.default_value, retention_spec.default);
        assert_eq!(retention.value, retention_spec.default);
        assert_eq!(retention.min, retention_spec.min);
        assert_eq!(retention.max, retention_spec.max);

        store.set("default_pr_draft_mode", true).unwrap();
        store.set_string(COORDINATOR_MODEL_SETTING, "sonnet").unwrap();
        store.set_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING, 24).unwrap();
        store.set_int(COORDINATOR_HISTORY_RETENTION_DAYS_SETTING, 90).unwrap();

        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert_eq!(reloaded.get_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING), Some(24));
        assert_eq!(reloaded.get_int(COORDINATOR_HISTORY_RETENTION_DAYS_SETTING), Some(90));
        assert!(reloaded.is_enabled("default_pr_draft_mode"));
        assert_eq!(
            reloaded.get_string(COORDINATOR_MODEL_SETTING).as_deref(),
            Some("sonnet")
        );

        // Out-of-range and unknown writes fail without mutating memory or disk.
        assert!(
            reloaded
                .set_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING, inactivity_spec.min - 1)
                .is_err()
        );
        assert!(
            reloaded
                .set_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING, inactivity_spec.max + 1)
                .is_err()
        );
        assert!(
            reloaded
                .set_int(COORDINATOR_HISTORY_RETENTION_DAYS_SETTING, retention_spec.min - 1)
                .is_err()
        );
        assert!(
            reloaded
                .set_int(COORDINATOR_HISTORY_RETENTION_DAYS_SETTING, retention_spec.max + 1)
                .is_err()
        );
        assert!(reloaded.set_int("unknown.int", 5).is_err());

        assert_eq!(reloaded.get_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING), Some(24));
        assert_eq!(reloaded.get_int(COORDINATOR_HISTORY_RETENTION_DAYS_SETTING), Some(90));

        let reloaded2 = make_store(&tmp);
        reloaded2.load().unwrap();
        assert_eq!(reloaded2.get_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING), Some(24));
        assert_eq!(reloaded2.get_int(COORDINATOR_HISTORY_RETENTION_DAYS_SETTING), Some(90));
    }

    #[test]
    fn set_int_rolls_back_in_memory_state_on_write_error() {
        let tmp = TempDir::new().unwrap();
        let dir_path = tmp.path().join("settings.toml");
        std::fs::create_dir(&dir_path).unwrap();
        let store = SettingsStore::new(dir_path);
        assert_eq!(store.get_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING), Some(72));
        assert!(store.set_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING, 48).is_err());
        assert_eq!(
            store.get_int(COORDINATOR_THREAD_INACTIVITY_HOURS_SETTING),
            Some(72),
            "failed disk write must leave in-memory integer value untouched"
        );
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

    #[test]
    fn claude_coordinator_model_validation_accepts_valid_and_rejects_invalid() {
        for valid in [
            "opus",
            "sonnet",
            "fable",
            "haiku",
            "opus[1m]",
            "sonnet[1m]",
            "fable[1m]",
            "haiku[200k]",
            "opus[200k]",
            "claude-opus-4-6",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5",
            "claude-3-5-sonnet-20241022",
            "claude-3.5-sonnet",
            "claude-opus-4-6[1m]",
            "claude-sonnet-4-6[200k]",
        ] {
            validate_claude_coordinator_model(valid)
                .unwrap_or_else(|e| panic!("expected {valid:?} to be valid: {e:#}"));
        }

        for invalid in [
            "",
            "   ",
            " opus",
            "opus ",
            "opus\n",
            "opus\t",
            "Opus",
            "SONNET",
            "default",
            "claude",
            "claude-",
            "claude-opus",
            "claude-foo-bar",
            "claude-4",
            "claude--4-6",
            "claude-opus-4-",
            "claude-.4-6",
            "claude-4..6-opus",
            "opus[999k]",
            "opus[1m][1m]",
            "opus;rm -rf /",
            "opus$(whoami)",
            "gpt-5",
            "codex",
            "grok-3",
            "gemini-2.5-pro",
        ] {
            assert!(
                validate_claude_coordinator_model(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn string_settings_set_load_snapshot_and_nested_tables() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();

        let snap = store.snapshot_string_settings();
        assert_eq!(snap.len(), STRING_REGISTRY.len());
        assert_eq!(snap[0].key, COORDINATOR_MODEL_SETTING);
        assert_eq!(snap[0].default_value, "opus");
        assert_eq!(snap[0].value, "opus");
        assert!(snap[0].allows_custom);
        assert_eq!(snap[1].key, COORDINATOR_EFFORT_SETTING);
        assert_eq!(snap[1].default_value, "default");
        assert!(!snap[1].allows_custom);
        assert_eq!(snap[2].key, BG_COORDINATOR_MODEL_SETTING);
        assert_eq!(snap[2].default_value, "opus");
        assert!(snap[2].allows_custom);
        assert_eq!(snap[3].key, BG_COORDINATOR_EFFORT_SETTING);
        assert_eq!(snap[3].default_value, "medium");
        assert!(!snap[3].allows_custom);

        store
            .set_string(COORDINATOR_MODEL_SETTING, "claude-opus-4-6[1m]")
            .unwrap();
        store.set_string(COORDINATOR_EFFORT_SETTING, "high").unwrap();
        store.set_string(BG_COORDINATOR_MODEL_SETTING, "sonnet").unwrap();
        store.set_string(BG_COORDINATOR_EFFORT_SETTING, "max").unwrap();

        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert_eq!(
            reloaded.get_string(COORDINATOR_MODEL_SETTING).as_deref(),
            Some("claude-opus-4-6[1m]")
        );
        assert_eq!(reloaded.get_string(COORDINATOR_EFFORT_SETTING).as_deref(), Some("high"));
        assert_eq!(
            reloaded.get_string(BG_COORDINATOR_MODEL_SETTING).as_deref(),
            Some("sonnet")
        );
        assert_eq!(
            reloaded.get_string(BG_COORDINATOR_EFFORT_SETTING).as_deref(),
            Some("max")
        );

        // Invalid values are rejected without mutating memory or disk.
        assert!(reloaded.set_string(COORDINATOR_MODEL_SETTING, "gpt-5").is_err());
        assert!(reloaded.set_string(BG_COORDINATOR_EFFORT_SETTING, "default").is_err());
        assert!(reloaded.set_string("unknown.key", "opus").is_err());
        assert_eq!(
            reloaded.get_string(COORDINATOR_MODEL_SETTING).as_deref(),
            Some("claude-opus-4-6[1m]")
        );
        assert_eq!(
            reloaded.get_string(BG_COORDINATOR_EFFORT_SETTING).as_deref(),
            Some("max")
        );

        // Nested [coordinator] and [bg_coordinator] tables load cleanly.
        std::fs::write(
            store.path(),
            "[coordinator]\nmodel = 'fable'\neffort = 'xhigh'\n[bg_coordinator]\nmodel = 'haiku'\neffort = 'low'\n",
        )
        .unwrap();
        store.load().unwrap();
        assert_eq!(store.get_string(COORDINATOR_MODEL_SETTING).as_deref(), Some("fable"));
        assert_eq!(store.get_string(COORDINATOR_EFFORT_SETTING).as_deref(), Some("xhigh"));
        assert_eq!(store.get_string(BG_COORDINATOR_MODEL_SETTING).as_deref(), Some("haiku"));
        assert_eq!(store.get_string(BG_COORDINATOR_EFFORT_SETTING).as_deref(), Some("low"));
    }

    #[test]
    fn set_string_rolls_back_in_memory_state_on_write_error() {
        let tmp = TempDir::new().unwrap();
        // Point settings path at a directory so atomic rename fails.
        let dir_path = tmp.path().join("settings.toml");
        std::fs::create_dir(&dir_path).unwrap();
        let store = SettingsStore::new(dir_path);
        assert_eq!(store.get_string(COORDINATOR_MODEL_SETTING).as_deref(), Some("opus"));
        assert!(store.set_string(COORDINATOR_MODEL_SETTING, "sonnet").is_err());
        assert_eq!(
            store.get_string(COORDINATOR_MODEL_SETTING).as_deref(),
            Some("opus"),
            "failed disk write must leave in-memory value untouched"
        );
    }

    #[test]
    fn invalid_legacy_string_setting_falls_back_to_default_and_preserves_other_settings() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        std::fs::write(
            store.path(),
            concat!(
                "default_pr_draft_mode = true\n",
                "\"host_load.retention_days\" = 14\n",
                "[coordinator]\n",
                "model = \"Opus\"\n",
                "effort = \"high\"\n",
                "[bg_coordinator]\n",
                "model = \"default\"\n",
                "effort = \"low\"\n",
                "[backup.offsite]\n",
                "enabled = true\n",
                "destination = \"/mnt/sync\"\n",
            ),
        )
        .unwrap();

        // Invalid legacy string values fall back to defaults per key without
        // failing the load or dropping sibling settings.
        store.load().unwrap();
        assert_eq!(store.get_string(COORDINATOR_MODEL_SETTING).as_deref(), Some("opus"));
        assert_eq!(store.get_string(COORDINATOR_EFFORT_SETTING).as_deref(), Some("high"));
        assert_eq!(store.get_string(BG_COORDINATOR_MODEL_SETTING).as_deref(), Some("opus"));
        assert_eq!(store.get_string(BG_COORDINATOR_EFFORT_SETTING).as_deref(), Some("low"));
        assert!(store.is_enabled("default_pr_draft_mode"));
        assert_eq!(store.get_int("host_load.retention_days"), Some(14));
        let offsite = store.offsite_config().unwrap();
        assert!(offsite.enabled);
        assert_eq!(offsite.destination, Some(PathBuf::from("/mnt/sync")));

        // Strict validation still applies on write.
        assert!(store.set_string(BG_COORDINATOR_MODEL_SETTING, "default").is_err());
        assert!(store.set_string(COORDINATOR_MODEL_SETTING, "Opus").is_err());

        // A later valid write preserves all loaded non-default settings on disk.
        store.set("coordinator.direct_developer_mode", true).unwrap();
        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert!(reloaded.is_enabled("default_pr_draft_mode"));
        assert!(reloaded.is_enabled("coordinator.direct_developer_mode"));
        assert_eq!(reloaded.get_int("host_load.retention_days"), Some(14));
        assert_eq!(reloaded.get_string(COORDINATOR_EFFORT_SETTING).as_deref(), Some("high"));
        assert_eq!(
            reloaded.get_string(BG_COORDINATOR_EFFORT_SETTING).as_deref(),
            Some("low")
        );
        let reloaded_offsite = reloaded.offsite_config().unwrap();
        assert!(reloaded_offsite.enabled);
        assert_eq!(reloaded_offsite.destination, Some(PathBuf::from("/mnt/sync")));
    }

    #[test]
    fn coordinator_driver_and_codex_settings_default_validate_and_load_independently() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();

        assert_eq!(
            store.get_string(COORDINATOR_DRIVER_SETTING).as_deref(),
            Some(COORDINATOR_DRIVER_CLAUDE)
        );
        assert_eq!(
            store.get_string(COORDINATOR_CODEX_MODEL_SETTING).as_deref(),
            Some(DEFAULT_COORDINATOR_CODEX_MODEL)
        );
        assert_eq!(
            store.get_string(COORDINATOR_CODEX_EFFORT_SETTING).as_deref(),
            Some(DEFAULT_COORDINATOR_CODEX_EFFORT)
        );

        // Changing Codex settings does not disturb Claude settings and vice versa.
        store
            .set_string(COORDINATOR_DRIVER_SETTING, COORDINATOR_DRIVER_CODEX)
            .unwrap();
        store
            .set_string(COORDINATOR_CODEX_MODEL_SETTING, "gpt-6.2-sol")
            .unwrap();
        store.set_string(COORDINATOR_CODEX_EFFORT_SETTING, "high").unwrap();
        store.set_string(COORDINATOR_MODEL_SETTING, "sonnet").unwrap();

        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert_eq!(
            reloaded.get_string(COORDINATOR_DRIVER_SETTING).as_deref(),
            Some(COORDINATOR_DRIVER_CODEX)
        );
        assert_eq!(
            reloaded.get_string(COORDINATOR_CODEX_MODEL_SETTING).as_deref(),
            Some("gpt-6.2-sol")
        );
        assert_eq!(
            reloaded.get_string(COORDINATOR_CODEX_EFFORT_SETTING).as_deref(),
            Some("high")
        );
        assert_eq!(
            reloaded.get_string(COORDINATOR_MODEL_SETTING).as_deref(),
            Some("sonnet")
        );

        // Invalid values are rejected without mutating memory or disk.
        assert!(reloaded.set_string(COORDINATOR_DRIVER_SETTING, "grok").is_err());
        assert!(reloaded.set_string(COORDINATOR_CODEX_MODEL_SETTING, "opus").is_err());
        assert!(reloaded.set_string(COORDINATOR_CODEX_EFFORT_SETTING, "turbo").is_err());
        assert_eq!(
            reloaded.get_string(COORDINATOR_DRIVER_SETTING).as_deref(),
            Some(COORDINATOR_DRIVER_CODEX)
        );
        assert_eq!(
            reloaded.get_string(COORDINATOR_CODEX_MODEL_SETTING).as_deref(),
            Some("gpt-6.2-sol")
        );

        // Nested [coordinator] TOML with an invalid codex_model falls back per-key.
        std::fs::write(
            store.path(),
            "[coordinator]\ndriver = 'codex'\ncodex_model = 'opus'\ncodex_effort = 'xhigh'\nmodel = 'fable'\n",
        )
        .unwrap();
        store.load().unwrap();
        assert_eq!(
            store.get_string(COORDINATOR_DRIVER_SETTING).as_deref(),
            Some(COORDINATOR_DRIVER_CODEX)
        );
        assert_eq!(
            store.get_string(COORDINATOR_CODEX_MODEL_SETTING).as_deref(),
            Some(DEFAULT_COORDINATOR_CODEX_MODEL)
        );
        assert_eq!(
            store.get_string(COORDINATOR_CODEX_EFFORT_SETTING).as_deref(),
            Some("xhigh")
        );
        assert_eq!(store.get_string(COORDINATOR_MODEL_SETTING).as_deref(), Some("fable"));
    }

    #[test]
    fn concurrent_settings_writes_serialize_and_failed_write_does_not_corrupt_acknowledged_state() {
        use std::sync::{Arc, mpsc};

        let tmp = TempDir::new().unwrap();
        let store = Arc::new(make_store(&tmp));
        store.load().unwrap();

        // Phase 1: Writer A enters write_state_to_disk and pauses before failing.
        // Readers must not see Writer A's uncommitted value, and Writer B must
        // wait on write_lock instead of racing on settings.toml.tmp, then succeed.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let entered_tx = Mutex::new(Some(entered_tx));
        *store.before_write_hook.lock().unwrap() = Some(Arc::new(move |candidate: &SettingsState| {
            if candidate.strings.get(COORDINATOR_MODEL_SETTING).map(String::as_str) == Some("sonnet") {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = release_rx.lock().unwrap().recv();
                anyhow::bail!("simulated disk write failure for writer A");
            }
            Ok(())
        }));

        let store_a = Arc::clone(&store);
        let writer_a = std::thread::spawn(move || store_a.set_string(COORDINATOR_MODEL_SETTING, "sonnet"));

        entered_rx.recv().unwrap();
        // While Writer A is mid-write, readers must still observe the prior committed value.
        assert_eq!(store.get_string(COORDINATOR_MODEL_SETTING).as_deref(), Some("opus"));

        // Start Writer B while Writer A holds write_lock.
        let store_b = Arc::clone(&store);
        let writer_b = std::thread::spawn(move || store_b.set_string(BG_COORDINATOR_MODEL_SETTING, "haiku"));

        // Let Writer A fail; Writer B should then proceed and commit cleanly.
        release_tx.send(()).unwrap();
        assert!(writer_a.join().unwrap().is_err());
        writer_b.join().unwrap().unwrap();

        assert_eq!(store.get_string(COORDINATOR_MODEL_SETTING).as_deref(), Some("opus"));
        assert_eq!(store.get_string(BG_COORDINATOR_MODEL_SETTING).as_deref(), Some("haiku"));

        // Phase 2: Writer C commits "sonnet" while Writer D overlaps and fails
        // on the same key. Writer D's failure must not overwrite Writer C's
        // already-acknowledged value.
        let (c_entered_tx, c_entered_rx) = mpsc::channel();
        let (c_release_tx, c_release_rx) = mpsc::channel();
        let c_release_rx = Mutex::new(c_release_rx);
        let c_entered_tx = Mutex::new(Some(c_entered_tx));
        *store.before_write_hook.lock().unwrap() = Some(Arc::new(move |candidate: &SettingsState| {
            match candidate.strings.get(COORDINATOR_MODEL_SETTING).map(String::as_str) {
                Some("sonnet") => {
                    if let Some(tx) = c_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = c_release_rx.lock().unwrap().recv();
                    Ok(())
                }
                Some("fable") => anyhow::bail!("simulated disk write failure for writer D"),
                _ => Ok(()),
            }
        }));

        let store_c = Arc::clone(&store);
        let writer_c = std::thread::spawn(move || store_c.set_string(COORDINATOR_MODEL_SETTING, "sonnet"));
        c_entered_rx.recv().unwrap();

        let store_d = Arc::clone(&store);
        let writer_d = std::thread::spawn(move || store_d.set_string(COORDINATOR_MODEL_SETTING, "fable"));

        c_release_tx.send(()).unwrap();
        writer_c.join().unwrap().unwrap();
        assert!(writer_d.join().unwrap().is_err());

        assert_eq!(store.get_string(COORDINATOR_MODEL_SETTING).as_deref(), Some("sonnet"));
        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert_eq!(
            reloaded.get_string(COORDINATOR_MODEL_SETTING).as_deref(),
            Some("sonnet")
        );
        assert_eq!(
            reloaded.get_string(BG_COORDINATOR_MODEL_SETTING).as_deref(),
            Some("haiku")
        );
    }

    #[test]
    fn client_api_listen_validation_accepts_tailscale_and_rejects_other_addresses() {
        for valid in [
            "",
            "tailscale:1",
            "tailscale:9443",
            "tailscale:65535",
            "100.64.0.1:9443",
            "100.127.255.254:443",
            "[fd7a:115c:a1e0::1]:9443",
            "[fd7a:115c:a1e0:ab12::34]:8443",
        ] {
            validate_client_api_listen(valid).unwrap_or_else(|err| panic!("expected {valid:?} to be valid: {err:#}"));
        }

        for invalid in [
            "   ",
            " tailscale:9443",
            "tailscale:9443 ",
            "tailscale:9443\n",
            "tailscale:",
            "tailscale:0",
            "tailscale:65536",
            "tailscale:+9443",
            "tailscale:abc",
            "0.0.0.0:9443",
            "127.0.0.1:9443",
            "127.0.0.1:0",
            "192.168.1.10:9443",
            "100.63.255.255:9443",
            "100.128.0.0:9443",
            "100.64.0.1:0",
            "8.8.8.8:9443",
            "[::]:9443",
            "[::1]:9443",
            "[fd7a:115c:a1e1::1]:9443",
            "example.com:9443",
            "9443",
        ] {
            assert!(
                validate_client_api_listen(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }

    #[test]
    fn client_api_listen_setting_defaults_empty_and_round_trips_flat_and_nested() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert_eq!(store.get_string(CLIENT_API_LISTEN_SETTING).as_deref(), Some(""));
        assert_eq!(store.get_string_override(CLIENT_API_LISTEN_SETTING), None);

        store.set_string(CLIENT_API_LISTEN_SETTING, "tailscale:9443").unwrap();
        let reloaded = make_store(&tmp);
        reloaded.load().unwrap();
        assert_eq!(
            reloaded.get_string(CLIENT_API_LISTEN_SETTING).as_deref(),
            Some("tailscale:9443")
        );

        // Nested [client_api] table loads cleanly.
        std::fs::write(store.path(), "[client_api]\nlisten = \"100.64.1.2:9443\"\n").unwrap();
        store.load().unwrap();
        assert_eq!(
            store.get_string(CLIENT_API_LISTEN_SETTING).as_deref(),
            Some("100.64.1.2:9443")
        );

        // Invalid value rejected on write without clobbering prior state.
        assert!(store.set_string(CLIENT_API_LISTEN_SETTING, "0.0.0.0:9443").is_err());
        assert_eq!(
            store.get_string(CLIENT_API_LISTEN_SETTING).as_deref(),
            Some("100.64.1.2:9443")
        );

        // Invalid value on load falls back to default (disabled).
        std::fs::write(store.path(), "[client_api]\nlisten = \"0.0.0.0:9443\"\n").unwrap();
        store.load().unwrap();
        assert_eq!(store.get_string(CLIENT_API_LISTEN_SETTING).as_deref(), Some(""));

        // Can explicitly disable again via empty string.
        store.set_string(CLIENT_API_LISTEN_SETTING, "tailscale:9443").unwrap();
        store.set_string(CLIENT_API_LISTEN_SETTING, "").unwrap();
        assert_eq!(store.get_string(CLIENT_API_LISTEN_SETTING).as_deref(), Some(""));
    }
}
