//! Durable metadata for the singleton coordinator tmux session.
//!
//! Unlike worker tmux sessions, the coordinator has no execution/run row to
//! carry its durable identity. These metadata keys are therefore updated
//! together in one SQLite transaction before tmux receives `new-session`.

use anyhow::{Result, bail};
use boss_protocol::CoordinatorBackend;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::WorkDb;

pub use boss_protocol::MAIN_COORDINATOR_INSTANCE_ID;

/// Metadata key prefix for secondary remote coordinator instances
/// (`coordinator.instance.<instance_id>.<suffix>`).
const SECONDARY_METADATA_PREFIX: &str = "coordinator.instance.";

const SESSION_NAME_SUFFIX: &str = "tmux_session_name";
const HANDOFF_AUTHORIZATION_SUFFIX: &str = "handoff_authorization";
/// Spawn token of the coordinator session whose main inbox (or session-start
/// brief) is known to have received the handoff write credential. Empty when
/// the live session has not: a session that outlived the authorization deploy
/// or an engine restart is re-briefed from this marker, never by guessing.
const HANDOFF_AUTHORIZATION_DELIVERED_SUFFIX: &str = "handoff_authorization_delivered_to";
const HANDOFF_LAST_DELIVERED_SUFFIX: &str = "handoff_last_delivered";
/// JSON-encoded [`crate::CoordinatorHandoff`] written by an idle-reap of this
/// instance. For `main` this is the global `coordinator.handoff` key.
const HANDOFF_BODY_SUFFIX: &str = "handoff";
const SPAWN_TOKEN_SUFFIX: &str = "tmux_spawn_token";
const SPAWN_STATE_SUFFIX: &str = "tmux_spawn_state";
const MODEL_SUFFIX: &str = "tmux_model";
const EFFORT_SUFFIX: &str = "tmux_effort";
const EFFORT_SOURCE_SUFFIX: &str = "tmux_effort_source";
const CLAUDE_VERSION_SUFFIX: &str = "tmux_claude_version";
const DRIVER_SUFFIX: &str = "driver";
const RUNTIME_VERSION_SUFFIX: &str = "runtime_version";
/// Unix epoch seconds at which the spawn intent for the current record was
/// committed — i.e. when this coordinator session was started. Read back by
/// the session-handoff brief (`crate::coordinator_handoff`) so an incoming
/// session can be told when the session it replaces began, and whether that
/// session ever wrote a handoff after starting.
const SPAWNED_AT_SUFFIX: &str = "tmux_spawned_at";
/// Stable tmux pane id assigned when the current session was created. Unlike
/// a pane index, this remains useful after the session has disappeared.
const PANE_ID_SUFFIX: &str = "tmux_pane_id";
/// Epoch seconds of the last completed healthy liveness observation for the
/// current spawn token. Bound to that token so a new session cannot inherit
/// stale evidence about the one it replaced.
const LIVENESS_PASSED_AT_SUFFIX: &str = "tmux_liveness_passed_at";
/// Canonical experiment arm set in force when this session's spawn intent
/// was committed (`boss_feature_flags::ExperimentArmSet::encode`). Empty
/// when the spawn did not record arms; [`WorkDb::coordinator_tmux_record`]
/// maps absent and empty values to `None` so pre-existing records stay
/// indistinguishable from "not recorded".
const EXPERIMENT_ARMS_SUFFIX: &str = "tmux_experiment_arms";
/// Which backend owns the coordinator pane (`"terminal"` or `"chat"`). Absent
/// on pre-chat records, which read back as [`CoordinatorBackend::Terminal`].
const BACKEND_SUFFIX: &str = "backend";
/// Generation directory id under `<state_root>/coordinator-chat` for a
/// chat-backed coordinator session. Empty for terminal sessions.
const CHAT_GENERATION_ID_SUFFIX: &str = "chat_generation_id";
/// Spawn token of the last coordinator that actually ran, carried across
/// unstarted (`intended`) intents so a preflight-failure retry still names
/// the real predecessor in the session-start brief.
const PREVIOUS_SPAWN_TOKEN_SUFFIX: &str = "tmux_previous_spawn_token";
/// `spawned_at` of that predecessor, stored as epoch seconds.
const PREVIOUS_SPAWNED_AT_SUFFIX: &str = "tmux_previous_spawned_at";
/// Start-reason audit label of the in-flight launch, kept across unstarted
/// intents so a supervisor retry does not rewrite FirstCreation as
/// SessionMissing (or a confirmed reset as a missing session).
const PENDING_START_REASON_SUFFIX: &str = "tmux_pending_start_reason";

pub(crate) fn instance_metadata_key(instance_id: &str, suffix: &str) -> String {
    if instance_id == MAIN_COORDINATOR_INSTANCE_ID {
        format!("coordinator.{suffix}")
    } else {
        format!("{SECONDARY_METADATA_PREFIX}{instance_id}.{suffix}")
    }
}

pub(crate) fn handoff_last_delivered_key(instance_id: &str) -> String {
    instance_metadata_key(instance_id, HANDOFF_LAST_DELIVERED_SUFFIX)
}

pub(crate) fn handoff_seen_global_key(instance_id: &str) -> String {
    instance_metadata_key(instance_id, "handoff_seen_global")
}

pub(crate) fn last_delivered_for(raw: &str, spawn_token: &str) -> Option<String> {
    last_delivered_record_for(raw, spawn_token).map(|delivered| delivered.write_id)
}

pub(crate) fn last_delivered_record_for(raw: &str, spawn_token: &str) -> Option<DeliveredHandoff> {
    let parsed = serde_json::from_str::<LastDeliveredHandoff>(raw).ok()?;
    (parsed.spawn_token == spawn_token).then_some(DeliveredHandoff {
        write_id: parsed.write_id,
        body: parsed.body,
        notified_write_id: parsed.notified_write_id,
        notified_body: parsed.notified_body,
    })
}

pub(crate) fn instance_handoff_key(instance_id: &str) -> String {
    instance_metadata_key(instance_id, HANDOFF_BODY_SUFFIX)
}

/// The last `coordinator.handoff` version delivered to a coordinator spawn,
/// including its body when recorded so subsequent sibling notices can diff
/// against what that session actually received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveredHandoff {
    pub write_id: String,
    pub body: Option<String>,
    /// Last confirmed notice, which may have omitted the actual changes.
    pub notified_write_id: Option<String>,
    /// Body of `notified_write_id` when recorded so subsequent notices diff
    /// only against what changed since the last notice (even after a summary
    /// or undiffable notice) without advancing the CAS cursor.
    pub notified_body: Option<String>,
}

impl DeliveredHandoff {
    /// Whether the CAS cursor (`write_id`) is caught up with the last
    /// confirmed notice. False after a summary or undiffable notice left
    /// unseen content between the CAS cursor and the latest notification.
    pub fn cas_cursor_is_current(&self) -> bool {
        self.notified_write_id
            .as_deref()
            .is_none_or(|notified| notified == self.write_id)
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LastDeliveredHandoff {
    spawn_token: String,
    write_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notified_write_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notified_body: Option<String>,
}

pub(crate) fn encode_last_delivered_handoff(spawn_token: &str, write_id: &str, body: Option<&str>) -> Result<String> {
    Ok(serde_json::to_string(&LastDeliveredHandoff {
        spawn_token: spawn_token.to_owned(),
        write_id: write_id.to_owned(),
        body: body.map(str::to_owned),
        notified_write_id: None,
        notified_body: None,
    })?)
}

const HANDOFF_AUTHORIZATION_KEY: &str = "coordinator.handoff_authorization";
const HANDOFF_AUTHORIZATION_DELIVERED_KEY: &str = "coordinator.handoff_authorization_delivered_to";
const SPAWN_TOKEN_KEY: &str = "coordinator.tmux_spawn_token";
#[cfg(test)]
const EXPERIMENT_ARMS_KEY: &str = "coordinator.tmux_experiment_arms";
#[cfg(test)]
const BACKEND_KEY: &str = "coordinator.backend";
#[cfg(test)]
const CHAT_GENERATION_ID_KEY: &str = "coordinator.chat_generation_id";

/// Runtime identity is independent of the chat/terminal transport.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CoordinatorDriver {
    #[default]
    Claude,
    Codex,
}

impl CoordinatorDriver {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn instructions_filename(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE.md",
            Self::Codex => "AGENTS.md",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorTmuxRecord {
    #[builder(default)]
    pub driver: CoordinatorDriver,
    pub runtime_version: Option<String>,
    pub session_name: String,
    pub spawn_token: String,
    pub spawn_state: String,
    pub model: String,
    /// Non-default reasoning effort level this session launched with, when set.
    /// `None` for `"default"` or pre-effort records.
    pub effort: Option<String>,
    /// Where the session's effort level came from (`"coordinator_setting"`,
    /// `"coordinator_default"`, or `"driver_default"`). `None` for records
    /// written before effort provenance was tracked.
    pub effort_source: Option<String>,
    /// The `claude --version` output this session actually launched with,
    /// probed once at creation time. `None` for a record predating this
    /// field, or when the probe failed — never a guess.
    pub launched_claude_version: Option<String>,
    /// When this session's spawn intent was committed (epoch seconds).
    /// `None` for a record predating this field — never a guess.
    pub spawned_at: Option<i64>,
    /// The last pane id observed for this spawn token. Missing only for a
    /// session created before pane identity became durable.
    pub pane_id: Option<String>,
    /// The last time the liveness checks passed for this spawn token.
    pub liveness_passed_at: Option<i64>,
    /// Canonical experiment arm set this session launched under.
    /// `None` for a record predating this field, or a spawn that did not
    /// record arms — never a guess. Empty encoding `"{}"` means recorded
    /// and nothing was running.
    pub experiment_arms: Option<String>,
    /// Which backend runs inside the coordinator pane.
    #[builder(default)]
    pub backend: CoordinatorBackend,
    /// Generation id in the engine's chat store when `backend == Chat`.
    pub chat_generation_id: Option<String>,
    /// Spawn token of the last coordinator that actually ran. Set when a new
    /// intent overwrites a created record; preserved when the current record
    /// is still `intended`. Empty when this is the first launch.
    pub previous_spawn_token: Option<String>,
    /// `spawned_at` of [`Self::previous_spawn_token`], when known.
    pub previous_spawned_at: Option<i64>,
    /// Audit label of the in-flight start reason, present while
    /// `spawn_state == "intended"`, or `"reaped"` after an idle reap.
    pub pending_start_reason: Option<String>,
}

impl CoordinatorTmuxRecord {
    /// Resolved `(effort_value, effort_source)` to persist on coordinator usage
    /// slices and capture state. Returns `(Some("default"), Some("driver_default"))`
    /// when Boss omitted the effort flag on a driver-default launch, and
    /// `(None, None)` for pre-effort records.
    pub fn resolved_effort(&self) -> (Option<String>, Option<String>) {
        let source = self
            .effort_source
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let value = self
            .effort
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .or_else(|| (source.as_deref() == Some("driver_default")).then(|| "default".to_owned()));
        (value, source)
    }
}

/// Which launch a spawn intent records: the instance, its tmux session and the
/// spawn token that identifies this launch of it.
#[derive(Debug, Clone, Copy)]
pub struct CoordinatorSpawnTarget<'a> {
    pub instance_id: &'a str,
    pub session_name: &'a str,
    pub spawn_token: &'a str,
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn coordinator_handoff_authorization(&self) -> Result<Option<String>> {
        self.coordinator_handoff_authorization_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub fn coordinator_handoff_authorization_for_instance(&self, instance_id: &str) -> Result<Option<String>> {
        self.get_metadata(&instance_metadata_key(instance_id, HANDOFF_AUTHORIZATION_SUFFIX))
    }

    /// Last `coordinator.handoff` write id delivered to `(instance_id, spawn_token)`
    /// (in its start brief, a `[Boss handoff update]` delta, or its own write).
    /// Returns `None` when no record exists for that spawn token.
    pub fn coordinator_last_delivered_handoff_write_id(
        &self,
        instance_id: &str,
        spawn_token: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .coordinator_last_delivered_handoff(instance_id, spawn_token)?
            .map(|delivered| delivered.write_id))
    }

    /// Last `coordinator.handoff` write id and optional baseline body delivered
    /// to `(instance_id, spawn_token)`. Returns `None` when no record exists
    /// for that spawn token.
    pub fn coordinator_last_delivered_handoff(
        &self,
        instance_id: &str,
        spawn_token: &str,
    ) -> Result<Option<DeliveredHandoff>> {
        let Some(raw) = self.get_metadata(&handoff_last_delivered_key(instance_id))? else {
            return Ok(None);
        };
        Ok(last_delivered_record_for(&raw, spawn_token))
    }

    /// Record the latest `coordinator.handoff` write id and optional baseline
    /// body delivered to `(instance_id, spawn_token)`. Returns `false` if
    /// `spawn_token` is no longer the live record for `instance_id`.
    pub fn record_coordinator_handoff_delivered_for_instance(
        &self,
        instance_id: &str,
        spawn_token: &str,
        write_id: &str,
        body: Option<&str>,
    ) -> Result<bool> {
        let spawn_token_key = instance_metadata_key(instance_id, SPAWN_TOKEN_SUFFIX);
        let delivered_key = handoff_last_delivered_key(instance_id);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live_token: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [spawn_token_key], |row| {
                row.get(0)
            })
            .optional()?;
        if live_token.as_deref() != Some(spawn_token) {
            return Ok(false);
        }
        let encoded = encode_last_delivered_handoff(spawn_token, write_id, body)?;
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![delivered_key, encoded],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Confirm a notice only if the spawn, CAS cursor, and notification baseline
    /// still match preparation. Always advances the notification baseline
    /// (`notified_write_id`, `notified_body`) so subsequent notices diff only
    /// what changed since this notice; advances the CAS cursor (`write_id`,
    /// `body`) only when `body` is `Some`, so a summary or undiffable notice
    /// never grants permission to overwrite unseen content.
    #[allow(clippy::too_many_arguments)]
    pub fn confirm_coordinator_handoff_notice(
        &self,
        instance_id: &str,
        spawn_token: &str,
        baseline_write_id: Option<&str>,
        baseline_notified_write_id: Option<&str>,
        write_id: &str,
        body: Option<&str>,
        notified_body: &str,
    ) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live_token: Option<String> = tx
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                [instance_metadata_key(instance_id, SPAWN_TOKEN_SUFFIX)],
                |row| row.get(0),
            )
            .optional()?;
        if live_token.as_deref() != Some(spawn_token) {
            return Ok(false);
        }
        let key = handoff_last_delivered_key(instance_id);
        let raw: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [&key], |row| row.get(0))
            .optional()?;
        let last = raw
            .as_deref()
            .and_then(|raw| last_delivered_record_for(raw, spawn_token));
        let current_cas = last.as_ref().map(|last| last.write_id.as_str());
        let current_notified = last.as_ref().and_then(|last| last.notified_write_id.as_deref());
        if current_cas != baseline_write_id || current_notified != baseline_notified_write_id {
            return Ok(false);
        }
        let (received_id, received_body) = match body {
            Some(body) => (write_id, Some(body)),
            None => (
                last.as_ref().map_or("", |last| last.write_id.as_str()),
                last.as_ref().and_then(|last| last.body.as_deref()),
            ),
        };
        let encoded = serde_json::to_string(&LastDeliveredHandoff {
            spawn_token: spawn_token.to_owned(),
            write_id: received_id.to_owned(),
            body: received_body.map(str::to_owned),
            notified_write_id: Some(write_id.to_owned()),
            notified_body: Some(notified_body.to_owned()),
        })?;
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, encoded],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// List every coordinator instance id with durable tmux metadata (`"main"`
    /// first when present, followed by sorted secondary instance ids).
    pub fn list_coordinator_instance_ids(&self) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut ids = Vec::new();
        let has_main: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
            [SPAWN_TOKEN_KEY],
            |row| row.get(0),
        )?;
        if has_main {
            ids.push(MAIN_COORDINATOR_INSTANCE_ID.to_owned());
        }
        let pattern = format!("{SECONDARY_METADATA_PREFIX}%.{SPAWN_TOKEN_SUFFIX}");
        let suffix = format!(".{SPAWN_TOKEN_SUFFIX}");
        let mut stmt = conn.prepare("SELECT key FROM metadata WHERE key LIKE ?1 ORDER BY key ASC")?;
        let rows = stmt.query_map([pattern], |row| row.get::<_, String>(0))?;
        for row in rows {
            let key = row?;
            if let Some(rest) = key.strip_prefix(SECONDARY_METADATA_PREFIX)
                && let Some(instance_id) = rest.strip_suffix(&suffix)
                && !instance_id.is_empty()
            {
                ids.push(instance_id.to_owned());
            }
        }
        Ok(ids)
    }

    /// Delete every `coordinator.instance.<instance_id>.*` metadata key.
    /// Refused for `main`, whose keys live under `coordinator.*`.
    pub fn clear_coordinator_instance_metadata(&self, instance_id: &str) -> Result<()> {
        anyhow::ensure!(
            instance_id != MAIN_COORDINATOR_INSTANCE_ID,
            "refusing to clear main coordinator metadata"
        );
        let prefix = format!("{SECONDARY_METADATA_PREFIX}{instance_id}.");
        let conn = self.connect()?;
        // An exact prefix comparison: LIKE would treat `_` / `%` in the id as
        // wildcards and match ASCII case-insensitively.
        conn.execute("DELETE FROM metadata WHERE substr(key, 1, length(?1)) = ?1", [prefix])?;
        Ok(())
    }

    /// Record that the engine stopped this instance's session for sitting
    /// idle, so a later ensure is briefed as an idle stop rather than an
    /// unexpected session loss. The `reaped` spawn state makes the marker
    /// one-shot: the next spawn intent overwrites it.
    pub fn mark_coordinator_idle_reaped_for_instance(&self, instance_id: &str) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (suffix, value) in [
            (SPAWN_STATE_SUFFIX, "reaped"),
            (PENDING_START_REASON_SUFFIX, "idle_reap"),
        ] {
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![instance_metadata_key(instance_id, suffix), value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Return the live coordinator's handoff write credential, minting one
    /// when a pre-authorization session is still running.
    ///
    /// The insert is a no-op when a non-empty credential already exists, and
    /// is refused when `spawn_token` is not the live record — a replacement's
    /// [`Self::record_coordinator_tmux_spawn_intent`] already minted its own.
    /// Callers hold `coordinator_tmux_lock` so a concurrent spawn cannot
    /// race this with a new generation; the token check is the belt that
    /// still applies if that lock is dropped.
    pub fn ensure_coordinator_handoff_authorization(&self, spawn_token: &str) -> Result<String> {
        self.ensure_coordinator_handoff_authorization_for_instance(MAIN_COORDINATOR_INSTANCE_ID, spawn_token)
    }

    pub fn ensure_coordinator_handoff_authorization_for_instance(
        &self,
        instance_id: &str,
        spawn_token: &str,
    ) -> Result<String> {
        let spawn_token_key = instance_metadata_key(instance_id, SPAWN_TOKEN_SUFFIX);
        let auth_key = instance_metadata_key(instance_id, HANDOFF_AUTHORIZATION_SUFFIX);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live_token: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [spawn_token_key], |row| {
                row.get(0)
            })
            .optional()?;
        anyhow::ensure!(
            live_token.as_deref() == Some(spawn_token),
            "coordinator spawn token does not match the live record"
        );
        let existing: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [&auth_key], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(existing) = existing.filter(|value| !value.is_empty()) {
            tx.commit()?;
            return Ok(existing);
        }
        let authorization = (self.token_generator)();
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![auth_key, authorization.as_str()],
        )?;
        tx.commit()?;
        Ok(authorization)
    }

    /// Whether the live coordinator session identified by `spawn_token` is
    /// known to hold its handoff write credential (delivered in its brief or
    /// confirmed into its main inbox).
    pub fn coordinator_handoff_authorization_delivered_to(&self, spawn_token: &str) -> Result<bool> {
        self.coordinator_handoff_authorization_delivered_to_for_instance(MAIN_COORDINATOR_INSTANCE_ID, spawn_token)
    }

    pub fn coordinator_handoff_authorization_delivered_to_for_instance(
        &self,
        instance_id: &str,
        spawn_token: &str,
    ) -> Result<bool> {
        let key = instance_metadata_key(instance_id, HANDOFF_AUTHORIZATION_DELIVERED_SUFFIX);
        Ok(self
            .get_metadata(&key)?
            .is_some_and(|delivered_to| !delivered_to.is_empty() && delivered_to == spawn_token))
    }

    /// Record that the credential reached the session identified by
    /// `spawn_token`. Refused (returns `false`) when that token is no longer
    /// the live record, so a confirmation that lands after a replacement
    /// cannot mark the new session as briefed.
    pub fn record_coordinator_handoff_authorization_delivered(&self, spawn_token: &str) -> Result<bool> {
        self.record_coordinator_handoff_authorization_delivered_for_instance(MAIN_COORDINATOR_INSTANCE_ID, spawn_token)
    }

    pub fn record_coordinator_handoff_authorization_delivered_for_instance(
        &self,
        instance_id: &str,
        spawn_token: &str,
    ) -> Result<bool> {
        let spawn_token_key = instance_metadata_key(instance_id, SPAWN_TOKEN_SUFFIX);
        let delivered_key = instance_metadata_key(instance_id, HANDOFF_AUTHORIZATION_DELIVERED_SUFFIX);
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live_token: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [spawn_token_key], |row| {
                row.get(0)
            })
            .optional()?;
        if live_token.as_deref() != Some(spawn_token) {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![delivered_key, spawn_token],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn coordinator_tmux_record(&self) -> Result<Option<CoordinatorTmuxRecord>> {
        self.coordinator_tmux_record_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub fn coordinator_tmux_record_for_instance(&self, instance_id: &str) -> Result<Option<CoordinatorTmuxRecord>> {
        let conn = self.connect()?;
        let value_for = |suffix: &str| {
            let key = instance_metadata_key(instance_id, suffix);
            conn.query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                row.get::<_, String>(0)
            })
            .optional()
        };
        let (Some(session_name), Some(spawn_token), Some(spawn_state)) = (
            value_for(SESSION_NAME_SUFFIX)?,
            value_for(SPAWN_TOKEN_SUFFIX)?,
            value_for(SPAWN_STATE_SUFFIX)?,
        ) else {
            return Ok(None);
        };
        // A pre-release engine never wrote this key. Treat that record as the
        // currently configured model rather than destructively recreating a
        // still-live coordinator merely because the representation evolved.
        let model = value_for(MODEL_SUFFIX)?.unwrap_or_default();
        let effort = value_for(EFFORT_SUFFIX)?
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty() && v != "default");
        let effort_source = value_for(EFFORT_SOURCE_SUFFIX)?
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        // Same compat posture as `model`: a record predating this field (or
        // written when the version probe failed) has no opinion, not an
        // empty string — the update-available check must treat that as
        // "can't tell", never "no update".
        let launched_claude_version = value_for(CLAUDE_VERSION_SUFFIX)?.filter(|v| !v.is_empty());
        let driver = match value_for(DRIVER_SUFFIX)?.as_deref() {
            None | Some("" | "claude") => CoordinatorDriver::Claude,
            Some("codex") => CoordinatorDriver::Codex,
            Some(raw) => bail!("unknown coordinator driver metadata value: {raw:?}"),
        };
        let runtime_version = value_for(RUNTIME_VERSION_SUFFIX)?.filter(|v| !v.is_empty());
        // Same posture again: a record from before this key was written has
        // no start time, and an unparseable value is treated the same way
        // rather than surfacing a bogus epoch.
        let spawned_at = value_for(SPAWNED_AT_SUFFIX)?.and_then(|v| v.trim().parse::<i64>().ok());
        let pane_id = value_for(PANE_ID_SUFFIX)?.filter(|v| !v.is_empty());
        let liveness_passed_at = value_for(LIVENESS_PASSED_AT_SUFFIX)?.and_then(|v| v.trim().parse::<i64>().ok());
        // Same compat posture: a record from before this key was written, or
        // an empty value from a spawn that did not record arms, has no
        // opinion. `"{}"` is a recorded empty set and is kept.
        let experiment_arms = value_for(EXPERIMENT_ARMS_SUFFIX)?.filter(|v| !v.is_empty());
        let backend = match value_for(BACKEND_SUFFIX)?.as_deref() {
            None | Some("") => CoordinatorBackend::Terminal,
            Some(raw) => match CoordinatorBackend::parse(raw) {
                Some(backend) => backend,
                None => bail!("unknown coordinator backend metadata value: {raw:?}"),
            },
        };
        let chat_generation_id = value_for(CHAT_GENERATION_ID_SUFFIX)?.filter(|v| !v.is_empty());
        let previous_spawn_token = value_for(PREVIOUS_SPAWN_TOKEN_SUFFIX)?.filter(|v| !v.is_empty());
        let previous_spawned_at = value_for(PREVIOUS_SPAWNED_AT_SUFFIX)?.and_then(|v| v.trim().parse::<i64>().ok());
        let pending_start_reason = value_for(PENDING_START_REASON_SUFFIX)?.filter(|v| !v.is_empty());
        Ok(Some(CoordinatorTmuxRecord {
            driver,
            runtime_version,
            session_name,
            spawn_token,
            spawn_state,
            model,
            effort,
            effort_source,
            launched_claude_version,
            spawned_at,
            pane_id,
            liveness_passed_at,
            experiment_arms,
            backend,
            chat_generation_id,
            previous_spawn_token,
            previous_spawned_at,
            pending_start_reason,
        }))
    }

    /// Persist the coordinator's complete `intended` record atomically before
    /// creating its tmux session, defaulting to [`CoordinatorBackend::Terminal`].
    pub fn record_coordinator_tmux_spawn_intent(
        &self,
        session_name: &str,
        spawn_token: &str,
        model: &str,
        claude_version: Option<&str>,
    ) -> Result<()> {
        self.record_coordinator_tmux_spawn_intent_with_backend(
            session_name,
            spawn_token,
            model,
            claude_version,
            CoordinatorBackend::Terminal,
            (None, None, None),
        )
    }

    /// Persist the coordinator's complete `intended` record atomically,
    /// including the experiment arm set in force at spawn.
    ///
    /// `experiment_arms` is the canonical encoding. `None` or empty leaves
    /// the field unrecorded so a pre-existing record reads back as `None`.
    /// `"{}"` is a recorded empty set and is kept.
    pub fn record_coordinator_tmux_spawn_intent_with_experiment_arms(
        &self,
        session_name: &str,
        spawn_token: &str,
        model: &str,
        claude_version: Option<&str>,
        experiment_arms: Option<&str>,
    ) -> Result<()> {
        self.record_coordinator_tmux_spawn_intent_with_backend(
            session_name,
            spawn_token,
            model,
            claude_version,
            CoordinatorBackend::Terminal,
            (None, experiment_arms, None),
        )
    }

    /// Persist the coordinator's complete `intended` record atomically before
    /// creating its tmux session. The order mirrors worker spawn exactly.
    /// `claude_version` is best-effort (the probe that produced it never
    /// fails session creation) and stored as an empty string when absent;
    /// [`Self::coordinator_tmux_record`] maps that back to `None`.
    /// `chat` is `(generation_id, experiment_arms, pending_start_reason)`.
    pub fn record_coordinator_tmux_spawn_intent_with_backend(
        &self,
        session_name: &str,
        spawn_token: &str,
        model: &str,
        claude_version: Option<&str>,
        backend: CoordinatorBackend,
        chat: (Option<&str>, Option<&str>, Option<&str>),
    ) -> Result<()> {
        self.record_coordinator_tmux_spawn_intent_with_backend_and_effort(
            session_name,
            spawn_token,
            (model, None),
            claude_version,
            backend,
            chat,
        )
    }

    pub fn record_coordinator_tmux_spawn_intent_with_backend_and_effort(
        &self,
        session_name: &str,
        spawn_token: &str,
        model_and_effort: (&str, Option<&str>),
        claude_version: Option<&str>,
        backend: CoordinatorBackend,
        chat: (Option<&str>, Option<&str>, Option<&str>),
    ) -> Result<()> {
        self.record_coordinator_tmux_spawn_intent_with_driver(
            session_name,
            spawn_token,
            model_and_effort,
            (CoordinatorDriver::Claude, claude_version),
            backend,
            chat,
        )
    }

    /// Atomically bind the driver and runtime version to this spawn token.
    pub fn record_coordinator_tmux_spawn_intent_with_driver(
        &self,
        session_name: &str,
        spawn_token: &str,
        model_and_effort: (&str, Option<&str>),
        runtime: (CoordinatorDriver, Option<&str>),
        backend: CoordinatorBackend,
        chat: (Option<&str>, Option<&str>, Option<&str>),
    ) -> Result<()> {
        self.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            CoordinatorSpawnTarget {
                instance_id: MAIN_COORDINATOR_INSTANCE_ID,
                session_name,
                spawn_token,
            },
            model_and_effort,
            runtime,
            backend,
            chat,
        )
    }

    /// Atomically bind the driver and runtime version to this spawn token for
    /// `instance_id`.
    pub fn record_coordinator_tmux_spawn_intent_with_driver_for_instance(
        &self,
        target: CoordinatorSpawnTarget<'_>,
        model_and_effort: (&str, Option<&str>),
        runtime: (CoordinatorDriver, Option<&str>),
        backend: CoordinatorBackend,
        chat: (Option<&str>, Option<&str>, Option<&str>),
    ) -> Result<()> {
        let CoordinatorSpawnTarget {
            instance_id,
            session_name,
            spawn_token,
        } = target;
        let (driver, runtime_version) = runtime;
        anyhow::ensure!(
            driver != CoordinatorDriver::Codex || backend == CoordinatorBackend::Chat,
            "Codex coordinator requires the chat backend"
        );
        let claude_version = (driver == CoordinatorDriver::Claude)
            .then_some(runtime_version)
            .flatten();
        let (model, effort) = model_and_effort;
        let (chat_generation_id, experiment_arms, pending_start_reason) = chat;
        let effort_value = effort
            .map(str::trim)
            .filter(|v| !v.is_empty() && *v != "default")
            .unwrap_or_default();
        let effort_source = if effort_value.is_empty() {
            "driver_default"
        } else {
            "coordinator_setting"
        };
        let mut conn = self.connect()?;
        let spawned_at = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
        let authorization = (self.token_generator)();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (prev_token, prev_at, start_reason) = {
            let value_for = |suffix: &str| -> Result<Option<String>> {
                let key = instance_metadata_key(instance_id, suffix);
                Ok(tx
                    .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()?)
            };
            let current_state = value_for(SPAWN_STATE_SUFFIX)?;
            let current_token = value_for(SPAWN_TOKEN_SUFFIX)?;
            let current_spawned_at = value_for(SPAWNED_AT_SUFFIX)?;
            let stored_prev_token = value_for(PREVIOUS_SPAWN_TOKEN_SUFFIX)?;
            let stored_prev_at = value_for(PREVIOUS_SPAWNED_AT_SUFFIX)?;
            let stored_reason = value_for(PENDING_START_REASON_SUFFIX)?;
            if current_state.as_deref() == Some("intended") {
                (
                    stored_prev_token.unwrap_or_default(),
                    stored_prev_at.unwrap_or_default(),
                    stored_reason
                        .filter(|value| !value.is_empty())
                        .unwrap_or_else(|| pending_start_reason.unwrap_or_default().to_owned()),
                )
            } else if let Some(token) = current_token.filter(|token| !token.is_empty()) {
                (
                    token,
                    current_spawned_at.unwrap_or_default(),
                    pending_start_reason.unwrap_or_default().to_owned(),
                )
            } else {
                (
                    String::new(),
                    String::new(),
                    pending_start_reason.unwrap_or_default().to_owned(),
                )
            }
        };
        for (suffix, value) in [
            (SESSION_NAME_SUFFIX, session_name),
            (HANDOFF_AUTHORIZATION_SUFFIX, authorization.as_str()),
            (HANDOFF_AUTHORIZATION_DELIVERED_SUFFIX, ""),
            (HANDOFF_LAST_DELIVERED_SUFFIX, ""),
            (SPAWN_TOKEN_SUFFIX, spawn_token),
            (SPAWN_STATE_SUFFIX, "intended"),
            (MODEL_SUFFIX, model),
            (EFFORT_SUFFIX, effort_value),
            (EFFORT_SOURCE_SUFFIX, effort_source),
            (CLAUDE_VERSION_SUFFIX, claude_version.unwrap_or_default()),
            (DRIVER_SUFFIX, driver.as_str()),
            (RUNTIME_VERSION_SUFFIX, runtime_version.unwrap_or_default()),
            (SPAWNED_AT_SUFFIX, spawned_at.as_str()),
            (PANE_ID_SUFFIX, ""),
            (LIVENESS_PASSED_AT_SUFFIX, ""),
            (EXPERIMENT_ARMS_SUFFIX, experiment_arms.unwrap_or_default()),
            (BACKEND_SUFFIX, backend.as_str()),
            (CHAT_GENERATION_ID_SUFFIX, chat_generation_id.unwrap_or_default()),
            (PREVIOUS_SPAWN_TOKEN_SUFFIX, prev_token.as_str()),
            (PREVIOUS_SPAWNED_AT_SUFFIX, prev_at.as_str()),
            (PENDING_START_REASON_SUFFIX, start_reason.as_str()),
        ] {
            let key = instance_metadata_key(instance_id, suffix);
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Advance an `intended` coordinator record only when its token still
    /// matches the session this engine created. A stale confirmation must not
    /// overwrite a newer recreate's identity.
    pub fn record_coordinator_tmux_session_created(&self, spawn_token: &str) -> Result<bool> {
        self.record_coordinator_tmux_session_created_for_instance(MAIN_COORDINATOR_INSTANCE_ID, spawn_token)
    }

    pub fn record_coordinator_tmux_session_created_for_instance(
        &self,
        instance_id: &str,
        spawn_token: &str,
    ) -> Result<bool> {
        let state_key = instance_metadata_key(instance_id, SPAWN_STATE_SUFFIX);
        let token_key = instance_metadata_key(instance_id, SPAWN_TOKEN_SUFFIX);
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE metadata SET value = 'created'
             WHERE key = ?1
               AND EXISTS (
                   SELECT 1 FROM metadata
                   WHERE key = ?2 AND value = ?3
               )",
            params![state_key, token_key, spawn_token],
        )?;
        Ok(changed == 1)
    }

    /// Complete a newly-created coordinator record with its stable pane
    /// identity and the creation-time liveness observation. Keeping these in
    /// the same update means a later missing-session recreate can identify
    /// the vanished pane and say when it was last known healthy.
    pub fn record_coordinator_tmux_session_created_with_pane(&self, spawn_token: &str, pane_id: &str) -> Result<bool> {
        self.record_coordinator_tmux_session_created_with_pane_for_instance(
            MAIN_COORDINATOR_INSTANCE_ID,
            spawn_token,
            pane_id,
        )
    }

    pub fn record_coordinator_tmux_session_created_with_pane_for_instance(
        &self,
        instance_id: &str,
        spawn_token: &str,
        pane_id: &str,
    ) -> Result<bool> {
        self.write_pane_observation(instance_id, spawn_token, pane_id, true)
    }

    /// Persist a successful liveness observation only if it still belongs to
    /// the current coordinator. The caller supplies the pane id it just
    /// observed, so a later session-loss record retains the real old pane.
    pub fn record_coordinator_tmux_liveness_pass(&self, spawn_token: &str, pane_id: &str) -> Result<bool> {
        self.record_coordinator_tmux_liveness_pass_for_instance(MAIN_COORDINATOR_INSTANCE_ID, spawn_token, pane_id)
    }

    pub fn record_coordinator_tmux_liveness_pass_for_instance(
        &self,
        instance_id: &str,
        spawn_token: &str,
        pane_id: &str,
    ) -> Result<bool> {
        self.write_pane_observation(instance_id, spawn_token, pane_id, false)
    }

    fn write_pane_observation(
        &self,
        instance_id: &str,
        spawn_token: &str,
        pane_id: &str,
        mark_created: bool,
    ) -> Result<bool> {
        let token_key = instance_metadata_key(instance_id, SPAWN_TOKEN_SUFFIX);
        let state_key = instance_metadata_key(instance_id, SPAWN_STATE_SUFFIX);
        let pane_key = instance_metadata_key(instance_id, PANE_ID_SUFFIX);
        let liveness_key = instance_metadata_key(instance_id, LIVENESS_PASSED_AT_SUFFIX);
        let mut conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let matches_token = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1 AND value = ?2)",
            params![token_key, spawn_token],
            |row| row.get::<_, bool>(0),
        )?;
        if !matches_token {
            return Ok(false);
        }
        if mark_created {
            tx.execute(
                "UPDATE metadata SET value = 'created' WHERE key = ?1",
                params![state_key],
            )?;
        }
        for (key, value) in [(pane_key, pane_id), (liveness_key, now.as_str())] {
            tx.execute(
                "INSERT INTO metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Whether a live coordinator record predates the durable Claude-version
    /// baseline. An empty value is intentionally *not* missing: it records a
    /// previous probe failure and must retain the update check's fail-closed
    /// semantics.
    pub fn coordinator_tmux_claude_version_is_missing(&self) -> Result<bool> {
        self.coordinator_tmux_claude_version_is_missing_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
    }

    pub fn coordinator_tmux_claude_version_is_missing_for_instance(&self, instance_id: &str) -> Result<bool> {
        let key = instance_metadata_key(instance_id, CLAUDE_VERSION_SUFFIX);
        let conn = self.connect()?;
        let exists = conn.query_row("SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)", [key], |row| {
            row.get::<_, bool>(0)
        })?;
        Ok(!exists)
    }

    /// Record an adopted session's current Claude version only if no prior
    /// engine ever persisted a baseline. The launch version is unknowable for
    /// an adopted pre-feature session, so callers seed from a current probe
    /// rather than fabricating historical evidence.
    pub fn seed_coordinator_tmux_claude_version_if_absent(&self, claude_version: Option<&str>) -> Result<bool> {
        self.seed_coordinator_tmux_claude_version_if_absent_for_instance(MAIN_COORDINATOR_INSTANCE_ID, claude_version)
    }

    pub fn seed_coordinator_tmux_claude_version_if_absent_for_instance(
        &self,
        instance_id: &str,
        claude_version: Option<&str>,
    ) -> Result<bool> {
        let key = instance_metadata_key(instance_id, CLAUDE_VERSION_SUFFIX);
        let conn = self.connect()?;
        let inserted = conn.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
            params![key, claude_version.unwrap_or_default()],
        )?;
        Ok(inserted == 1)
    }
}

#[doc(hidden)]
mod test_support {
    use super::*;

    #[work_db_boundary::instrument]
    impl WorkDb {
        #[doc(hidden)]
        pub fn clear_coordinator_handoff_authorization(&self) -> Result<()> {
            let conn = self.connect()?;
            conn.execute(
                "DELETE FROM metadata WHERE key IN (?1, ?2)",
                params![HANDOFF_AUTHORIZATION_KEY, HANDOFF_AUTHORIZATION_DELIVERED_KEY],
            )?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn ensure_handoff_authorization_mints_when_missing_and_is_spawn_token_scoped() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "token-a", "opus", None)
            .unwrap();
        let original = db.coordinator_handoff_authorization().unwrap().unwrap();
        assert_eq!(
            db.ensure_coordinator_handoff_authorization("token-a").unwrap(),
            original,
            "an existing credential must not rotate"
        );

        db.clear_coordinator_handoff_authorization().unwrap();
        assert!(db.coordinator_handoff_authorization().unwrap().is_none());
        let minted = db.ensure_coordinator_handoff_authorization("token-a").unwrap();
        assert_eq!(minted.len(), 64);
        assert_eq!(
            db.coordinator_handoff_authorization().unwrap().as_deref(),
            Some(minted.as_str())
        );
        assert_eq!(db.ensure_coordinator_handoff_authorization("token-a").unwrap(), minted);

        db.set_metadata("coordinator.handoff_authorization", "").unwrap();
        let from_empty = db.ensure_coordinator_handoff_authorization("token-a").unwrap();
        assert_ne!(from_empty, minted);
        assert!(!from_empty.is_empty());

        db.clear_coordinator_handoff_authorization().unwrap();
        let err = db.ensure_coordinator_handoff_authorization("token-other").unwrap_err();
        assert!(err.to_string().contains("does not match the live record"), "{err:#}");
        assert!(
            db.coordinator_handoff_authorization().unwrap().is_none(),
            "a mismatched spawn token must not mint"
        );
    }

    #[test]
    fn coordinator_intent_is_atomic_and_confirmation_is_token_bound() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "token-a", "opus", Some("2.1.0"))
            .unwrap();
        let mut record = db.coordinator_tmux_record().unwrap().unwrap();
        let spawned_at = record.spawned_at.take().expect("spawn intent must stamp a start time");
        assert!(spawned_at > 0, "start time must be a real epoch, got {spawned_at}");
        assert_eq!(
            record,
            CoordinatorTmuxRecord {
                driver: CoordinatorDriver::Claude,
                runtime_version: Some("2.1.0".to_owned()),
                session_name: "boss-coordinator".to_owned(),
                spawn_token: "token-a".to_owned(),
                spawn_state: "intended".to_owned(),
                model: "opus".to_owned(),
                effort: None,
                effort_source: Some("driver_default".to_owned()),
                launched_claude_version: Some("2.1.0".to_owned()),
                spawned_at: None,
                pane_id: None,
                liveness_passed_at: None,
                experiment_arms: None,
                backend: CoordinatorBackend::Terminal,
                chat_generation_id: None,
                previous_spawn_token: None,
                previous_spawned_at: None,
                pending_start_reason: None,
            }
        );
        assert!(!db.record_coordinator_tmux_session_created("token-b").unwrap());
        assert!(db.record_coordinator_tmux_session_created("token-a").unwrap());
        assert_eq!(db.coordinator_tmux_record().unwrap().unwrap().spawn_state, "created");
    }

    #[test]
    fn absent_claude_version_round_trips_as_none_not_empty_string() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "token-a", "opus", None)
            .unwrap();
        assert_eq!(
            db.coordinator_tmux_record().unwrap().unwrap().launched_claude_version,
            None,
            "a failed/skipped version probe must read back as None, never Some(\"\")"
        );
    }

    #[test]
    fn pane_observations_are_token_bound_and_round_trip() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "token-a", "opus", None)
            .unwrap();

        assert!(!db.record_coordinator_tmux_liveness_pass("token-b", "%stale").unwrap());
        assert!(
            !db.record_coordinator_tmux_session_created_with_pane("token-b", "%stale")
                .unwrap()
        );
        assert!(db.record_coordinator_tmux_liveness_pass("token-a", "%live").unwrap());
        let record = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(record.pane_id.as_deref(), Some("%live"));
        assert!(record.liveness_passed_at.is_some());
        assert_eq!(record.spawn_state, "intended");

        assert!(
            db.record_coordinator_tmux_session_created_with_pane("token-a", "%created")
                .unwrap()
        );
        let record = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(record.pane_id.as_deref(), Some("%created"));
        assert!(record.liveness_passed_at.is_some());
        assert_eq!(record.spawn_state, "created");
    }

    #[test]
    fn experiment_arms_round_trip_and_absent_or_empty_read_as_none() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "token-a", "opus", None)
            .unwrap();
        assert_eq!(
            db.coordinator_tmux_record().unwrap().unwrap().experiment_arms,
            None,
            "the four-argument writer leaves arms unrecorded"
        );

        db.connect()
            .unwrap()
            .execute("DELETE FROM metadata WHERE key = ?1", [EXPERIMENT_ARMS_KEY])
            .unwrap();
        assert_eq!(
            db.coordinator_tmux_record().unwrap().unwrap().experiment_arms,
            None,
            "a pre-existing record with no key reads as None"
        );

        db.record_coordinator_tmux_spawn_intent_with_experiment_arms(
            "boss-coordinator",
            "token-a",
            "opus",
            None,
            Some(""),
        )
        .unwrap();
        assert_eq!(
            db.coordinator_tmux_record().unwrap().unwrap().experiment_arms,
            None,
            "an empty value maps to None"
        );

        let encoded = r#"{"coord_alpha":"treatment"}"#;
        db.record_coordinator_tmux_spawn_intent_with_experiment_arms(
            "boss-coordinator",
            "token-a",
            "opus",
            Some("2.1.0"),
            Some(encoded),
        )
        .unwrap();
        let record = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(record.experiment_arms.as_deref(), Some(encoded));
        assert_eq!(record.spawn_token, "token-a");
        assert_eq!(record.launched_claude_version.as_deref(), Some("2.1.0"));

        db.record_coordinator_tmux_spawn_intent_with_experiment_arms(
            "boss-coordinator",
            "token-a",
            "opus",
            None,
            Some("{}"),
        )
        .unwrap();
        assert_eq!(
            db.coordinator_tmux_record()
                .unwrap()
                .unwrap()
                .experiment_arms
                .as_deref(),
            Some("{}"),
            "a recorded empty set is kept, not mapped to None"
        );

        assert!(
            db.record_coordinator_tmux_session_created_with_pane("token-a", "%p")
                .unwrap()
        );
        assert_eq!(
            db.coordinator_tmux_record()
                .unwrap()
                .unwrap()
                .experiment_arms
                .as_deref(),
            Some("{}"),
            "pane confirmation must not rewrite launch-time arms"
        );
    }

    #[test]
    fn chat_backend_and_generation_id_round_trip_and_absent_backend_defaults_to_terminal() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            "token-chat",
            "opus",
            Some("2.1.10"),
            CoordinatorBackend::Chat,
            (Some("20261130T150000Z-abcd"), None, Some("first_creation")),
        )
        .unwrap();
        let record = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(record.backend, CoordinatorBackend::Chat);
        assert_eq!(record.chat_generation_id.as_deref(), Some("20261130T150000Z-abcd"));

        // Simulate a record written before `coordinator.backend` existed.
        db.connect()
            .unwrap()
            .execute(
                "DELETE FROM metadata WHERE key IN (?1, ?2)",
                params![BACKEND_KEY, CHAT_GENERATION_ID_KEY],
            )
            .unwrap();
        let legacy = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(legacy.backend, CoordinatorBackend::Terminal);
        assert_eq!(legacy.chat_generation_id, None);

        // An unrecognised backend value must fail loudly rather than silently
        // attaching a terminal viewer to an unknown backend.
        db.set_metadata(BACKEND_KEY, "future_backend").unwrap();
        let err = db.coordinator_tmux_record().unwrap_err();
        assert!(err.to_string().contains("unknown coordinator backend"), "{err:#}");
    }

    #[test]
    fn pending_intent_preserves_predecessor_identity_and_start_reason() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            "token-a",
            "opus",
            None,
            CoordinatorBackend::Chat,
            (Some("gen-a"), None, Some("first_creation")),
        )
        .unwrap();
        assert!(db.record_coordinator_tmux_session_created("token-a").unwrap());
        let created = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(created.previous_spawn_token, None);
        assert_eq!(created.pending_start_reason.as_deref(), Some("first_creation"));

        db.record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            "token-b",
            "opus",
            None,
            CoordinatorBackend::Chat,
            (None, None, Some("recreate_operator_reset")),
        )
        .unwrap();
        let pending = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(pending.spawn_token, "token-b");
        assert_eq!(pending.spawn_state, "intended");
        assert_eq!(pending.previous_spawn_token.as_deref(), Some("token-a"));
        assert_eq!(pending.previous_spawned_at, created.spawned_at);
        assert_eq!(pending.pending_start_reason.as_deref(), Some("recreate_operator_reset"));

        db.record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            "token-c",
            "opus",
            None,
            CoordinatorBackend::Chat,
            (None, None, Some("session_missing")),
        )
        .unwrap();
        let retried = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(retried.spawn_token, "token-c");
        assert_eq!(retried.previous_spawn_token.as_deref(), Some("token-a"));
        assert_eq!(retried.previous_spawned_at, created.spawned_at);
        assert_eq!(
            retried.pending_start_reason.as_deref(),
            Some("recreate_operator_reset"),
            "a retry of an unstarted intent must keep the original start reason"
        );
    }

    #[test]
    fn idle_reap_marker_keeps_the_spawn_token() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_backend(
            "boss-coordinator",
            "token-a",
            "opus",
            None,
            CoordinatorBackend::Chat,
            (Some("gen-a"), None, Some("first_creation")),
        )
        .unwrap();
        assert!(db.record_coordinator_tmux_session_created("token-a").unwrap());
        db.mark_coordinator_idle_reaped_for_instance("main").unwrap();
        let record = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(record.spawn_state, "reaped");
        assert_eq!(record.spawn_token, "token-a");
        assert_eq!(record.pending_start_reason.as_deref(), Some("idle_reap"));
    }

    #[test]
    fn effort_metadata_round_trips_and_default_or_absent_reads_as_none() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_backend_and_effort(
            "boss-coordinator",
            "token-high",
            ("sonnet", Some("high")),
            None,
            CoordinatorBackend::Chat,
            (Some("gen-1"), None, Some("first_creation")),
        )
        .unwrap();
        let rec = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(rec.model, "sonnet");
        assert_eq!(rec.effort.as_deref(), Some("high"));
        assert_eq!(rec.effort_source.as_deref(), Some("coordinator_setting"));

        db.record_coordinator_tmux_spawn_intent_with_backend_and_effort(
            "boss-coordinator",
            "token-default",
            ("opus", Some("default")),
            None,
            CoordinatorBackend::Terminal,
            (None, None, None),
        )
        .unwrap();
        let rec = db.coordinator_tmux_record().unwrap().unwrap();
        assert_eq!(rec.effort, None);
    }

    #[test]
    fn clearing_an_instance_leaves_look_alike_instance_ids_alone() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        // Each neighbor matches `device:a_b` under a LIKE prefix pattern.
        let neighbors = ["device:aXb", "device:A_B"];
        for (index, instance_id) in ["device:a_b"].into_iter().chain(neighbors).enumerate() {
            db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
                CoordinatorSpawnTarget {
                    instance_id,
                    session_name: "session",
                    spawn_token: &format!("tok-{index}"),
                },
                ("opus", None),
                (CoordinatorDriver::Claude, None),
                CoordinatorBackend::Chat,
                (None, None, None),
            )
            .unwrap();
        }

        db.clear_coordinator_instance_metadata("device:a_b").unwrap();

        assert!(db.coordinator_tmux_record_for_instance("device:a_b").unwrap().is_none());
        for instance_id in neighbors {
            assert!(
                db.coordinator_tmux_record_for_instance(instance_id).unwrap().is_some(),
                "{instance_id} must survive"
            );
        }
    }

    #[test]
    fn secondary_instance_metadata_is_isolated_from_main() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            CoordinatorSpawnTarget {
                instance_id: MAIN_COORDINATOR_INSTANCE_ID,
                session_name: "boss-coordinator",
                spawn_token: "tok-main",
            },
            ("opus", None),
            (CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (Some("gen-main"), None, Some("first_creation")),
        )
        .unwrap();
        db.record_coordinator_tmux_spawn_intent_with_driver_for_instance(
            CoordinatorSpawnTarget {
                instance_id: "device:iphone-1",
                session_name: "boss-coordinator-dev_abc",
                spawn_token: "tok-phone",
            },
            ("sonnet", Some("high")),
            (CoordinatorDriver::Claude, None),
            CoordinatorBackend::Chat,
            (Some("gen-phone"), None, Some("first_creation")),
        )
        .unwrap();
        let main_rec = db.coordinator_tmux_record().unwrap().unwrap();
        let phone_rec = db
            .coordinator_tmux_record_for_instance("device:iphone-1")
            .unwrap()
            .unwrap();
        assert_eq!(main_rec.spawn_token, "tok-main");
        assert_eq!(main_rec.session_name, "boss-coordinator");
        assert_eq!(phone_rec.spawn_token, "tok-phone");
        assert_eq!(phone_rec.session_name, "boss-coordinator-dev_abc");
        assert_eq!(phone_rec.effort.as_deref(), Some("high"));

        let main_auth = db
            .coordinator_handoff_authorization_for_instance(MAIN_COORDINATOR_INSTANCE_ID)
            .unwrap()
            .unwrap();
        let phone_auth = db
            .coordinator_handoff_authorization_for_instance("device:iphone-1")
            .unwrap()
            .unwrap();
        assert_ne!(main_auth, phone_auth);

        assert!(
            db.record_coordinator_tmux_session_created_with_pane_for_instance("device:iphone-1", "tok-phone", "%p2")
                .unwrap()
        );
        assert_eq!(
            db.coordinator_tmux_record().unwrap().unwrap().spawn_state,
            "intended",
            "secondary confirmation must not mutate main"
        );
        assert_eq!(
            db.coordinator_tmux_record_for_instance("device:iphone-1")
                .unwrap()
                .unwrap()
                .spawn_state,
            "created"
        );

        assert!(
            db.record_coordinator_handoff_delivered_for_instance("device:iphone-1", "tok-phone", "w-1", Some("body"))
                .unwrap()
        );
        assert_eq!(
            db.coordinator_last_delivered_handoff_write_id("device:iphone-1", "tok-phone")
                .unwrap()
                .as_deref(),
            Some("w-1")
        );
        assert_eq!(
            db.coordinator_last_delivered_handoff_write_id("main", "tok-main")
                .unwrap(),
            None
        );
        assert_eq!(
            db.list_coordinator_instance_ids().unwrap(),
            vec!["main".to_owned(), "device:iphone-1".to_owned()]
        );

        db.clear_coordinator_instance_metadata("device:iphone-1").unwrap();
        assert_eq!(db.list_coordinator_instance_ids().unwrap(), vec!["main".to_owned()]);
        assert!(
            db.coordinator_tmux_record_for_instance("device:iphone-1")
                .unwrap()
                .is_none()
        );
        assert!(
            db.clear_coordinator_instance_metadata("main").is_err(),
            "clearing main metadata must be refused"
        );
    }
}
