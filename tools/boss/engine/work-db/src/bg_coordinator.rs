//! Durable identity and bounded queue reads for the unattended coordinator.
use super::*;
use crate::gatekeeper::{GATEKEEPER_EVENT_SELECT, map_gatekeeper_event};
use boss_protocol::GatekeeperEvent;

const RECORD: &str = "bg_coordinator.session";
pub(crate) const AVAILABLE: &str = "bg_coordinator.available";
pub(super) const MIGRATION_ID: &str = "20261204_1824_background_coordinator_session_index";

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS gatekeeper_events_by_generation_state
        ON gatekeeper_events(coordinator_spawn_token, state) WHERE coordinator_spawn_token IS NOT NULL;",
    )?;
    Ok(())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct BgCoordinatorRecord {
    pub spawn_token: String,
    pub generation_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_source: Option<String>,
    pub pane_id: Option<String>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_at: Option<i64>,
    #[serde(default)]
    #[builder(default)]
    pub start_brief_delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_brief_intent_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivered_handoff_write_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivered_handoff_intent_id: Option<u64>,
}

impl BgCoordinatorRecord {
    /// True while this generation is owned by the engine (`retire` has not
    /// revoked it). Legacy records written without `retired_at` deserialize as
    /// `None` and remain active across an upgrade.
    pub fn is_active(&self) -> bool {
        self.retired_at.is_none()
    }
}

/// Durable ownership status of a tmux `BOSS_SPAWN_TOKEN` against the
/// background coordinator record (`metadata["bg_coordinator.session"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BgCoordinatorTokenOwnership {
    /// Matches the active, unretired [`BgCoordinatorRecord`] in `WorkDb`.
    OwnedActive,
    /// Matches the stored [`BgCoordinatorRecord`], which has been retired and
    /// is no longer owned by the engine.
    Retired,
    /// Does not match the stored [`BgCoordinatorRecord`] (or none exists).
    NotBgCoordinator,
}

/// One durable gatekeeper event resolved by a background coordinator generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BgResolvedGatekeeperEvent {
    pub event_id: String,
    pub spawn_token: String,
    pub resolved_at_epoch_s: i64,
}

fn parse_gatekeeper_timestamp(value: Option<&str>) -> Option<i64> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .parse::<i64>()
        .ok()
        .or_else(|| boss_engine_utils::iso8601::parse_iso8601_lenient(trimmed))
}

#[work_db_boundary::instrument]
impl WorkDb {
    pub fn bg_coordinator_record(&self) -> Result<Option<BgCoordinatorRecord>> {
        self.get_metadata(RECORD)?
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }

    pub fn save_bg_coordinator_record(&self, record: &BgCoordinatorRecord) -> Result<()> {
        self.set_metadata(RECORD, &serde_json::to_string(record)?)
    }

    /// Keep journal-accounted sessions out of transcript accounting even after
    /// generation retention removes their journals. Mixing facts would double bill.
    pub fn bg_coordinator_journal_sessions(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.connect()?;
        let mut query = conn.prepare(
            "SELECT DISTINCT session_id FROM coordinator_usage_slices
             WHERE kind = 'bg_coordinator' AND source = 'acp_model_usage'",
        )?;
        Ok(query
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Marks the stored background coordinator record as retired so the engine
    /// no longer claims ownership of its `spawn_token`, while retaining the
    /// record's token for verified tmux teardown and retry.
    pub fn retire_bg_coordinator_record(&self, retired_at: i64) -> Result<Option<BgCoordinatorRecord>> {
        let Some(mut record) = self.bg_coordinator_record()? else {
            return Ok(None);
        };
        if record.retired_at.is_none() {
            record.retired_at = Some(retired_at);
            self.save_bg_coordinator_record(&record)?;
        }
        Ok(Some(record))
    }

    /// Resolve whether `spawn_token` belongs to the engine's currently owned
    /// background coordinator generation, a retired generation, or neither.
    pub fn bg_coordinator_spawn_token_ownership(&self, spawn_token: &str) -> Result<BgCoordinatorTokenOwnership> {
        if spawn_token.is_empty() {
            return Ok(BgCoordinatorTokenOwnership::NotBgCoordinator);
        }
        let Some(record) = self.bg_coordinator_record()? else {
            return Ok(BgCoordinatorTokenOwnership::NotBgCoordinator);
        };
        if record.spawn_token != spawn_token {
            return Ok(BgCoordinatorTokenOwnership::NotBgCoordinator);
        }
        if record.is_active() {
            Ok(BgCoordinatorTokenOwnership::OwnedActive)
        } else {
            Ok(BgCoordinatorTokenOwnership::Retired)
        }
    }

    /// Persist handoff sync progress for `generation_id` without overwriting a
    /// newer generation that replaced it concurrently or a retired generation.
    pub fn record_bg_coordinator_handoff_sync(
        &self,
        generation_id: &str,
        start_brief_delivered: bool,
        start_brief_intent_id: Option<u64>,
        last_delivered_handoff_write_id: Option<&str>,
        last_delivered_handoff_intent_id: Option<u64>,
    ) -> Result<bool> {
        let Some(mut record) = self.bg_coordinator_record()? else {
            return Ok(false);
        };
        if record.generation_id != generation_id || !record.is_active() {
            return Ok(false);
        }
        record.start_brief_delivered = start_brief_delivered;
        record.start_brief_intent_id = start_brief_intent_id;
        record.last_delivered_handoff_write_id = last_delivered_handoff_write_id.map(str::to_owned);
        record.last_delivered_handoff_intent_id = last_delivered_handoff_intent_id;
        self.save_bg_coordinator_record(&record)?;
        Ok(true)
    }

    /// Written before ingress starts and whenever hosting health changes.
    /// Ingress reads this in its own transaction, including completion paths.
    pub fn set_bg_coordinator_available(&self, available: bool) -> Result<()> {
        self.set_metadata(AVAILABLE, if available { "true" } else { "false" })
    }

    /// Active events in claim order: live worker and CI events first, then
    /// follow-up proposals, deferred-scope reviews, and stored-candidate reviews
    /// (backlog sweeps can enqueue these in bulk), each group oldest first. A
    /// backlog therefore never delays a live event by more than the evaluation
    /// already in flight.
    pub fn active_bg_coordinator_events(&self) -> Result<Vec<GatekeeperEvent>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(&format!(
            "{GATEKEEPER_EVENT_SELECT} WHERE state IN ('queued', 'evaluating')
             ORDER BY (trigger_kind IN ('followup_proposals', 'deferred_scope', 'candidate_review')), created_at, id"
        ))?;
        let mut events = collect_rows(stmt.query_map([], map_gatekeeper_event)?)?;
        drop(stmt);
        drop(conn);
        events.extend(self.active_fleet_review_events()?);
        Ok(events)
    }

    pub fn bg_coordinator_finished_count(&self, spawn_token: &str) -> Result<u64> {
        Ok(self.connect()?.query_row(
            "SELECT (SELECT COUNT(*) FROM gatekeeper_events WHERE coordinator_spawn_token = ?1 AND state IN ('resolved', 'passthrough'))
                + (SELECT COUNT(*) FROM fleet_episodes WHERE coordinator_spawn_token = ?1 AND review_state = 'reviewed')",
            [spawn_token],
            |row| row.get(0),
        )?)
    }

    pub fn bg_coordinator_peak_context(&self, spawn_token: &str) -> Result<u64> {
        Ok(self.connect()?.query_row(
            "SELECT COALESCE(MAX(peak_context_tokens), 0) FROM coordinator_usage_slices WHERE spawn_token = ?1",
            [spawn_token],
            |row| row.get(0),
        )?)
    }

    /// Durable gatekeeper events resolved by the background coordinator for the
    /// given spawn tokens.
    ///
    /// Excludes active (`queued`, `evaluating`), fail-open `passthrough`
    /// (timed-out, unavailable, loop-cap, rate-limit), and cancelled/superseded
    /// (`superseded_by_operator`, `superseded_by_newer_event`) rows so only
    /// questions genuinely resolved by the background coordinator are counted.
    pub fn bg_coordinator_resolved_events_for_tokens(
        &self,
        spawn_tokens: &[String],
    ) -> Result<Vec<BgResolvedGatekeeperEvent>> {
        if spawn_tokens.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, resolved_at, started_at, created_at
             FROM gatekeeper_events
             WHERE coordinator_spawn_token = ?1
               AND state = 'resolved'
               AND (disposition IS NULL
                    OR disposition NOT IN ('superseded_by_operator', 'superseded_by_newer_event'))
             ORDER BY id",
        )?;
        let mut events = Vec::new();
        for token in spawn_tokens {
            if token.is_empty() {
                continue;
            }
            let rows = stmt.query_map([token], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            for row in rows {
                let (event_id, resolved_at, started_at, created_at) = row?;
                let Some(ts) = parse_gatekeeper_timestamp(resolved_at.as_deref())
                    .or_else(|| parse_gatekeeper_timestamp(started_at.as_deref()))
                    .or_else(|| parse_gatekeeper_timestamp(Some(created_at.as_str())))
                else {
                    continue;
                };
                events.push(BgResolvedGatekeeperEvent {
                    event_id,
                    spawn_token: token.clone(),
                    resolved_at_epoch_s: ts,
                });
            }
        }
        Ok(events)
    }

    /// Known `session_id -> spawn_token` mappings already persisted for
    /// background coordinator sessions, so completed sessions keep joining
    /// their durable gatekeeper outcomes across rotations and restarts.
    pub fn bg_coordinator_session_spawn_tokens(&self) -> Result<std::collections::HashMap<String, String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT session_id, spawn_token
             FROM coordinator_usage_capture_state
             WHERE kind = ?1 AND spawn_token IS NOT NULL AND spawn_token != ''
             UNION
             SELECT DISTINCT session_id, spawn_token
             FROM coordinator_usage_slices
             WHERE kind = ?1 AND spawn_token IS NOT NULL AND spawn_token != ''",
        )?;
        let rows = stmt.query_map([boss_protocol::BG_COORDINATOR_USAGE_KIND], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (session_id, spawn_token) = row?;
            map.insert(session_id, spawn_token);
        }
        Ok(map)
    }
}

pub(crate) fn unavailable(conn: &Connection) -> Result<bool> {
    // An absent marker preserves the standalone DB API's routing semantics.
    // Engine startup explicitly closes ingress until preflight/adoption succeeds.
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value FROM metadata WHERE key = ?1), 'true') <> 'true'",
        [AVAILABLE],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_index_is_installed_on_upgrade() {
        let (dir, db) = crate::test_support::open_db();
        db.connect()
            .unwrap()
            .execute_batch("DROP INDEX gatekeeper_events_by_generation_state")
            .unwrap();
        db.connect()
            .unwrap()
            .execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])
            .unwrap();
        drop(db);
        let db = crate::test_support::open_with_cached_schema(dir.path().join("state.db")).unwrap();
        let plan: String = db.connect().unwrap().query_row(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM gatekeeper_events WHERE coordinator_spawn_token = 'generation' AND state IN ('resolved', 'passthrough')",
            [], |row| row.get(3)).unwrap();
        assert!(plan.contains("gatekeeper_events_by_generation_state"), "{plan}");
    }

    #[test]
    fn background_identity_does_not_overwrite_interactive_identity() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        db.record_coordinator_tmux_spawn_intent("boss-coordinator", "interactive", "opus", None)
            .unwrap();
        db.save_bg_coordinator_record(
            &BgCoordinatorRecord::builder()
                .spawn_token("background")
                .generation_id("generation")
                .model("opus")
                .started_at(1)
                .build(),
        )
        .unwrap();
        assert_eq!(db.bg_coordinator_record().unwrap().unwrap().spawn_token, "background");
        assert_eq!(
            db.coordinator_tmux_record().unwrap().unwrap().spawn_token,
            "interactive"
        );
        assert_eq!(db.bg_coordinator_peak_context("background").unwrap(), 0);
        assert_eq!(db.bg_coordinator_finished_count("background").unwrap(), 0);
        let product = crate::test_support::create_product(&db);
        for (idx, state) in ["evaluating", "resolved", "passthrough"].into_iter().enumerate() {
            let task = crate::test_support::create_active_chore(&db, &product, &format!("item-{idx}"));
            let exec = crate::test_support::create_execution_started_now(&db, &task);
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, created_at,
                     original_payload_json, state, task_description_sha256, task_snapshot_updated_at,
                     trigger_kind, coordinator_spawn_token)
                     VALUES (?1, ?2, ?3, ?4, '100', '{}', ?5, 'sha', '100', 'live_blocked', 'background')",
                    params![format!("ev-{idx}"), task, product, exec, state],
                )
                .unwrap();
        }
        assert_eq!(db.bg_coordinator_finished_count("background").unwrap(), 2);
        for available in [false, true] {
            db.set_bg_coordinator_available(available).unwrap();
            assert_eq!(unavailable(&db.connect().unwrap()).unwrap(), !available);
        }
    }

    #[test]
    fn resolved_events_for_tokens_counts_only_coordinator_resolutions() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        let product = crate::test_support::create_product(&db);
        let cases = [
            ("ev-queued", "queued", None, None, "tok-a"),
            ("ev-eval", "evaluating", None, None, "tok-a"),
            ("ev-ans", "resolved", Some("answered"), Some("1795601100"), "tok-a"),
            ("ev-fwd", "resolved", Some("forwarded"), Some("1795601200"), "tok-a"),
            ("ev-push", "resolved", Some("pushed_back"), Some("1795604500"), "tok-a"),
            (
                "ev-rebrief",
                "resolved",
                Some("re_briefed"),
                Some("1795604600"),
                "tok-a",
            ),
            ("ev-card", "resolved", Some("raised_card"), Some("1795604700"), "tok-a"),
            (
                "ev-op-cancel",
                "resolved",
                Some("superseded_by_operator"),
                Some("1795601300"),
                "tok-a",
            ),
            (
                "ev-newer-cancel",
                "resolved",
                Some("superseded_by_newer_event"),
                Some("1795601400"),
                "tok-a",
            ),
            (
                "ev-timeout",
                "passthrough",
                Some("passthrough_timeout"),
                Some("1795601500"),
                "tok-a",
            ),
            (
                "ev-unavail",
                "passthrough",
                Some("passthrough_unavailable"),
                Some("1795601600"),
                "tok-a",
            ),
            (
                "ev-other-tok",
                "resolved",
                Some("answered"),
                Some("1795601700"),
                "tok-b",
            ),
        ];
        for (idx, (id, state, disposition, resolved_at, token)) in cases.into_iter().enumerate() {
            let task = crate::test_support::create_active_chore(&db, &product, &format!("item-{idx}"));
            let exec = crate::test_support::create_execution_started_now(&db, &task);
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, created_at,
                     original_payload_json, state, disposition, resolved_at, task_description_sha256,
                     task_snapshot_updated_at, trigger_kind, coordinator_spawn_token)
                     VALUES (?1, ?2, ?3, ?4, '1795601000', '{}', ?5, ?6, ?7, 'sha', '1795601000', 'operator_question', ?8)",
                    params![id, task, product, exec, state, disposition, resolved_at, token],
                )
                .unwrap();
        }

        let resolved = db
            .bg_coordinator_resolved_events_for_tokens(&["tok-a".to_owned()])
            .unwrap();
        let ids: Vec<&str> = resolved.iter().map(|ev| ev.event_id.as_str()).collect();
        assert_eq!(ids, vec!["ev-ans", "ev-card", "ev-fwd", "ev-push", "ev-rebrief"]);
        assert_eq!(resolved[0].resolved_at_epoch_s, 1_795_601_100);

        let plan: String = db
            .connect()
            .unwrap()
            .query_row(
                "EXPLAIN QUERY PLAN SELECT id, resolved_at, started_at, created_at
                 FROM gatekeeper_events
                 WHERE coordinator_spawn_token = 'tok-a' AND state = 'resolved'",
                [],
                |row| row.get(3),
            )
            .unwrap();
        assert!(plan.contains("gatekeeper_events_by_generation_state"), "{plan}");
    }

    #[test]
    fn spawn_token_ownership_distinguishes_active_retired_and_stale_tokens() {
        let db = crate::test_support::open_with_cached_schema(PathBuf::from(":memory:")).unwrap();
        assert_eq!(
            db.bg_coordinator_spawn_token_ownership("any").unwrap(),
            BgCoordinatorTokenOwnership::NotBgCoordinator
        );
        assert_eq!(
            db.bg_coordinator_spawn_token_ownership("").unwrap(),
            BgCoordinatorTokenOwnership::NotBgCoordinator
        );

        // Legacy serialized record without `retired_at` deserializes as active.
        db.set_metadata(
            RECORD,
            r#"{"spawn_token":"tok-legacy","generation_id":"gen-1","model":"opus","pane_id":"%1","started_at":100}"#,
        )
        .unwrap();
        let legacy = db.bg_coordinator_record().unwrap().unwrap();
        assert!(legacy.is_active());
        assert_eq!(
            db.bg_coordinator_spawn_token_ownership("tok-legacy").unwrap(),
            BgCoordinatorTokenOwnership::OwnedActive
        );
        assert_eq!(
            db.bg_coordinator_spawn_token_ownership("tok-stale").unwrap(),
            BgCoordinatorTokenOwnership::NotBgCoordinator
        );

        let retired = db.retire_bg_coordinator_record(250).unwrap().unwrap();
        assert_eq!(retired.retired_at, Some(250));
        assert!(!retired.is_active());
        assert_eq!(
            db.bg_coordinator_spawn_token_ownership("tok-legacy").unwrap(),
            BgCoordinatorTokenOwnership::Retired
        );
        assert!(
            !db.record_bg_coordinator_handoff_sync("gen-1", true, Some(1), None, None)
                .unwrap()
        );

        // Launching a replacement generation makes the new token active and the prior token stale.
        db.save_bg_coordinator_record(
            &BgCoordinatorRecord::builder()
                .spawn_token("tok-next")
                .generation_id("gen-2")
                .model("opus")
                .started_at(300)
                .build(),
        )
        .unwrap();
        assert_eq!(
            db.bg_coordinator_spawn_token_ownership("tok-next").unwrap(),
            BgCoordinatorTokenOwnership::OwnedActive
        );
        assert_eq!(
            db.bg_coordinator_spawn_token_ownership("tok-legacy").unwrap(),
            BgCoordinatorTokenOwnership::NotBgCoordinator
        );
    }
}
