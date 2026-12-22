//! Durable metadata for the singleton coordinator tmux session.
//!
//! Unlike worker tmux sessions, the coordinator has no execution/run row to
//! carry its durable identity. These metadata keys are therefore updated
//! together in one SQLite transaction before tmux receives `new-session`.

use anyhow::{Result, bail};
use boss_protocol::CoordinatorBackend;
use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::WorkDb;

const SESSION_NAME_KEY: &str = "coordinator.tmux_session_name";
const HANDOFF_AUTHORIZATION_KEY: &str = "coordinator.handoff_authorization";
/// Spawn token of the coordinator session whose main inbox (or session-start
/// brief) is known to have received the handoff write credential. Empty when
/// the live session has not: a session that outlived the authorization deploy
/// or an engine restart is re-briefed from this marker, never by guessing.
const HANDOFF_AUTHORIZATION_DELIVERED_KEY: &str = "coordinator.handoff_authorization_delivered_to";
const SPAWN_TOKEN_KEY: &str = "coordinator.tmux_spawn_token";
const SPAWN_STATE_KEY: &str = "coordinator.tmux_spawn_state";
const MODEL_KEY: &str = "coordinator.tmux_model";
const EFFORT_KEY: &str = "coordinator.tmux_effort";
const EFFORT_SOURCE_KEY: &str = "coordinator.tmux_effort_source";
const CLAUDE_VERSION_KEY: &str = "coordinator.tmux_claude_version";
const DRIVER_KEY: &str = "coordinator.driver";
const RUNTIME_VERSION_KEY: &str = "coordinator.runtime_version";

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
/// Unix epoch seconds at which the spawn intent for the current record was
/// committed — i.e. when this coordinator session was started. Read back by
/// the session-handoff brief (`crate::coordinator_handoff`) so an incoming
/// session can be told when the session it replaces began, and whether that
/// session ever wrote a handoff after starting.
const SPAWNED_AT_KEY: &str = "coordinator.tmux_spawned_at";
/// Stable tmux pane id assigned when the current session was created. Unlike
/// a pane index, this remains useful after the session has disappeared.
const PANE_ID_KEY: &str = "coordinator.tmux_pane_id";
/// Epoch seconds of the last completed healthy liveness observation for the
/// current spawn token. Bound to that token so a new session cannot inherit
/// stale evidence about the one it replaced.
const LIVENESS_PASSED_AT_KEY: &str = "coordinator.tmux_liveness_passed_at";
/// Canonical experiment arm set in force when this session's spawn intent
/// was committed (`boss_feature_flags::ExperimentArmSet::encode`). Empty
/// when the spawn did not record arms; [`WorkDb::coordinator_tmux_record`]
/// maps absent and empty values to `None` so pre-existing records stay
/// indistinguishable from "not recorded".
const EXPERIMENT_ARMS_KEY: &str = "coordinator.tmux_experiment_arms";
/// Which backend owns the coordinator pane (`"terminal"` or `"chat"`). Absent
/// on pre-chat records, which read back as [`CoordinatorBackend::Terminal`].
const BACKEND_KEY: &str = "coordinator.backend";
/// Generation directory id under `<state_root>/coordinator-chat` for a
/// chat-backed coordinator session. Empty for terminal sessions.
const CHAT_GENERATION_ID_KEY: &str = "coordinator.chat_generation_id";
/// Spawn token of the last coordinator that actually ran, carried across
/// unstarted (`intended`) intents so a preflight-failure retry still names
/// the real predecessor in the session-start brief.
const PREVIOUS_SPAWN_TOKEN_KEY: &str = "coordinator.tmux_previous_spawn_token";
/// `spawned_at` of that predecessor, stored as epoch seconds.
const PREVIOUS_SPAWNED_AT_KEY: &str = "coordinator.tmux_previous_spawned_at";
/// Start-reason audit label of the in-flight launch, kept across unstarted
/// intents so a supervisor retry does not rewrite FirstCreation as
/// SessionMissing (or a confirmed reset as a missing session).
const PENDING_START_REASON_KEY: &str = "coordinator.tmux_pending_start_reason";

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
    /// `spawn_state == "intended"`.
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

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn coordinator_handoff_authorization(&self) -> Result<Option<String>> {
        self.get_metadata(HANDOFF_AUTHORIZATION_KEY)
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
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live_token: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [SPAWN_TOKEN_KEY], |row| {
                row.get(0)
            })
            .optional()?;
        anyhow::ensure!(
            live_token.as_deref() == Some(spawn_token),
            "coordinator spawn token does not match the live record"
        );
        let existing: Option<String> = tx
            .query_row(
                "SELECT value FROM metadata WHERE key = ?1",
                [HANDOFF_AUTHORIZATION_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(existing) = existing.filter(|value| !value.is_empty()) {
            tx.commit()?;
            return Ok(existing);
        }
        let authorization = (self.token_generator)();
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![HANDOFF_AUTHORIZATION_KEY, authorization.as_str()],
        )?;
        tx.commit()?;
        Ok(authorization)
    }

    /// Whether the live coordinator session identified by `spawn_token` is
    /// known to hold its handoff write credential (delivered in its brief or
    /// confirmed into its main inbox).
    pub fn coordinator_handoff_authorization_delivered_to(&self, spawn_token: &str) -> Result<bool> {
        Ok(self
            .get_metadata(HANDOFF_AUTHORIZATION_DELIVERED_KEY)?
            .is_some_and(|delivered_to| !delivered_to.is_empty() && delivered_to == spawn_token))
    }

    /// Record that the credential reached the session identified by
    /// `spawn_token`. Refused (returns `false`) when that token is no longer
    /// the live record, so a confirmation that lands after a replacement
    /// cannot mark the new session as briefed.
    pub fn record_coordinator_handoff_authorization_delivered(&self, spawn_token: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live_token: Option<String> = tx
            .query_row("SELECT value FROM metadata WHERE key = ?1", [SPAWN_TOKEN_KEY], |row| {
                row.get(0)
            })
            .optional()?;
        if live_token.as_deref() != Some(spawn_token) {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![HANDOFF_AUTHORIZATION_DELIVERED_KEY, spawn_token],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn coordinator_tmux_record(&self) -> Result<Option<CoordinatorTmuxRecord>> {
        let conn = self.connect()?;
        let value_for = |key: &str| {
            conn.query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                row.get::<_, String>(0)
            })
            .optional()
        };
        let (Some(session_name), Some(spawn_token), Some(spawn_state)) = (
            value_for(SESSION_NAME_KEY)?,
            value_for(SPAWN_TOKEN_KEY)?,
            value_for(SPAWN_STATE_KEY)?,
        ) else {
            return Ok(None);
        };
        // A pre-release engine never wrote this key. Treat that record as the
        // currently configured model rather than destructively recreating a
        // still-live coordinator merely because the representation evolved.
        let model = value_for(MODEL_KEY)?.unwrap_or_default();
        let effort = value_for(EFFORT_KEY)?
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty() && v != "default");
        let effort_source = value_for(EFFORT_SOURCE_KEY)?
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        // Same compat posture as `model`: a record predating this field (or
        // written when the version probe failed) has no opinion, not an
        // empty string — the update-available check must treat that as
        // "can't tell", never "no update".
        let launched_claude_version = value_for(CLAUDE_VERSION_KEY)?.filter(|v| !v.is_empty());
        let driver = match value_for(DRIVER_KEY)?.as_deref() {
            None | Some("" | "claude") => CoordinatorDriver::Claude,
            Some("codex") => CoordinatorDriver::Codex,
            Some(raw) => bail!("unknown coordinator driver metadata value: {raw:?}"),
        };
        let runtime_version = value_for(RUNTIME_VERSION_KEY)?.filter(|v| !v.is_empty());
        // Same posture again: a record from before this key was written has
        // no start time, and an unparseable value is treated the same way
        // rather than surfacing a bogus epoch.
        let spawned_at = value_for(SPAWNED_AT_KEY)?.and_then(|v| v.trim().parse::<i64>().ok());
        let pane_id = value_for(PANE_ID_KEY)?.filter(|v| !v.is_empty());
        let liveness_passed_at = value_for(LIVENESS_PASSED_AT_KEY)?.and_then(|v| v.trim().parse::<i64>().ok());
        // Same compat posture: a record from before this key was written, or
        // an empty value from a spawn that did not record arms, has no
        // opinion. `"{}"` is a recorded empty set and is kept.
        let experiment_arms = value_for(EXPERIMENT_ARMS_KEY)?.filter(|v| !v.is_empty());
        let backend = match value_for(BACKEND_KEY)?.as_deref() {
            None | Some("") => CoordinatorBackend::Terminal,
            Some(raw) => match CoordinatorBackend::parse(raw) {
                Some(backend) => backend,
                None => bail!("unknown coordinator backend metadata value: {raw:?}"),
            },
        };
        let chat_generation_id = value_for(CHAT_GENERATION_ID_KEY)?.filter(|v| !v.is_empty());
        let previous_spawn_token = value_for(PREVIOUS_SPAWN_TOKEN_KEY)?.filter(|v| !v.is_empty());
        let previous_spawned_at = value_for(PREVIOUS_SPAWNED_AT_KEY)?.and_then(|v| v.trim().parse::<i64>().ok());
        let pending_start_reason = value_for(PENDING_START_REASON_KEY)?.filter(|v| !v.is_empty());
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
            let value_for = |key: &str| -> Result<Option<String>> {
                Ok(tx
                    .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()?)
            };
            let current_state = value_for(SPAWN_STATE_KEY)?;
            let current_token = value_for(SPAWN_TOKEN_KEY)?;
            let current_spawned_at = value_for(SPAWNED_AT_KEY)?;
            let stored_prev_token = value_for(PREVIOUS_SPAWN_TOKEN_KEY)?;
            let stored_prev_at = value_for(PREVIOUS_SPAWNED_AT_KEY)?;
            let stored_reason = value_for(PENDING_START_REASON_KEY)?;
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
        for (key, value) in [
            (SESSION_NAME_KEY, session_name),
            (HANDOFF_AUTHORIZATION_KEY, authorization.as_str()),
            (HANDOFF_AUTHORIZATION_DELIVERED_KEY, ""),
            (SPAWN_TOKEN_KEY, spawn_token),
            (SPAWN_STATE_KEY, "intended"),
            (MODEL_KEY, model),
            (EFFORT_KEY, effort_value),
            (EFFORT_SOURCE_KEY, effort_source),
            (CLAUDE_VERSION_KEY, claude_version.unwrap_or_default()),
            (DRIVER_KEY, driver.as_str()),
            (RUNTIME_VERSION_KEY, runtime_version.unwrap_or_default()),
            (SPAWNED_AT_KEY, spawned_at.as_str()),
            (PANE_ID_KEY, ""),
            (LIVENESS_PASSED_AT_KEY, ""),
            (EXPERIMENT_ARMS_KEY, experiment_arms.unwrap_or_default()),
            (BACKEND_KEY, backend.as_str()),
            (CHAT_GENERATION_ID_KEY, chat_generation_id.unwrap_or_default()),
            (PREVIOUS_SPAWN_TOKEN_KEY, prev_token.as_str()),
            (PREVIOUS_SPAWNED_AT_KEY, prev_at.as_str()),
            (PENDING_START_REASON_KEY, start_reason.as_str()),
        ] {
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
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE metadata SET value = 'created'
             WHERE key = ?1
               AND EXISTS (
                   SELECT 1 FROM metadata
                   WHERE key = ?2 AND value = ?3
               )",
            params![SPAWN_STATE_KEY, SPAWN_TOKEN_KEY, spawn_token],
        )?;
        Ok(changed == 1)
    }

    /// Complete a newly-created coordinator record with its stable pane
    /// identity and the creation-time liveness observation. Keeping these in
    /// the same update means a later missing-session recreate can identify
    /// the vanished pane and say when it was last known healthy.
    pub fn record_coordinator_tmux_session_created_with_pane(&self, spawn_token: &str, pane_id: &str) -> Result<bool> {
        self.write_pane_observation(spawn_token, pane_id, true)
    }

    /// Persist a successful liveness observation only if it still belongs to
    /// the current coordinator. The caller supplies the pane id it just
    /// observed, so a later session-loss record retains the real old pane.
    pub fn record_coordinator_tmux_liveness_pass(&self, spawn_token: &str, pane_id: &str) -> Result<bool> {
        self.write_pane_observation(spawn_token, pane_id, false)
    }

    fn write_pane_observation(&self, spawn_token: &str, pane_id: &str, mark_created: bool) -> Result<bool> {
        let mut conn = self.connect()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let matches_token = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1 AND value = ?2)",
            params![SPAWN_TOKEN_KEY, spawn_token],
            |row| row.get::<_, bool>(0),
        )?;
        if !matches_token {
            return Ok(false);
        }
        if mark_created {
            tx.execute(
                "UPDATE metadata SET value = 'created' WHERE key = ?1",
                params![SPAWN_STATE_KEY],
            )?;
        }
        for (key, value) in [(PANE_ID_KEY, pane_id), (LIVENESS_PASSED_AT_KEY, now.as_str())] {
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
        let conn = self.connect()?;
        let exists = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key = ?1)",
            params![CLAUDE_VERSION_KEY],
            |row| row.get::<_, bool>(0),
        )?;
        Ok(!exists)
    }

    /// Record an adopted session's current Claude version only if no prior
    /// engine ever persisted a baseline. The launch version is unknowable for
    /// an adopted pre-feature session, so callers seed from a current probe
    /// rather than fabricating historical evidence.
    pub fn seed_coordinator_tmux_claude_version_if_absent(&self, claude_version: Option<&str>) -> Result<bool> {
        let conn = self.connect()?;
        let inserted = conn.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
            params![CLAUDE_VERSION_KEY, claude_version.unwrap_or_default()],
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
}
