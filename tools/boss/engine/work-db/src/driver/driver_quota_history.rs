//! DB operations for the `driver_quota_snapshots` series.
//!
//! One row per probe outcome (app-driven or background). Multiple drivers
//! can land in the same second, so the primary key is a surrogate id rather
//! than `(driver, observed_at)`. Failures are stored as failures: a missing
//! percentage is `NULL`, never zero. Writes are one small `INSERT` per
//! outcome and one indexed range `DELETE` per pruning pass.

use std::collections::HashMap;
use std::time::Duration;

use boss_engine_storage_values::QuotaSampleRow;
use boss_protocol::{
    DriverQuotaEntry, DriverQuotaFailureKind, DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaReading,
    DriverQuotaWindow,
};

use crate::*;

/// Ledger id of the migration that creates `driver_quota_snapshots`.
pub(crate) const MIGRATION_ID: &str = "20261127_2052_driver_quota_snapshots";

/// Ledger id of the migration that creates `driver_quota_snapshot_windows`.
pub(crate) const WINDOWS_MIGRATION_ID: &str = "20261210_0240_driver_quota_snapshot_windows";

/// Ledger id of the migration that records the provider-selected summary
/// window on each stored allowance.
pub(crate) const SUMMARY_MIGRATION_ID: &str = "20261212_0236_driver_quota_window_summary";

/// How long retained snapshots are kept. The background sampler prunes
/// older rows on every tick, including when the sample flag is off, so
/// app-driven probes cannot grow the table without bound.
pub const DRIVER_QUOTA_RETENTION_DAYS: i64 = 30;

/// Cadence of the background quota sampler: fine enough to capture movement
/// in 5-hour session windows while keeping provider probe frequency low, and
/// decoupled from the Preferences cache TTL so retuning cache freshness does
/// not alter history granularity or request rate.
pub const DRIVER_QUOTA_SAMPLE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Idempotent: a database restored from a backup that already carries the
/// table replays this step safely.
pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS driver_quota_snapshots (
             id                   INTEGER PRIMARY KEY AUTOINCREMENT,
             driver               TEXT    NOT NULL,
             observed_at_epoch_s  INTEGER NOT NULL,
             state                TEXT    NOT NULL,
             used_percent         REAL,
             window_kind          TEXT,
             window_minutes       INTEGER,
             resets_at_epoch_s    INTEGER,
             resets_at_text       TEXT,
             source               TEXT,
             failure_kind         TEXT,
             failure_reason       TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_driver_quota_snapshots_observed_driver
             ON driver_quota_snapshots (observed_at_epoch_s, driver);
         CREATE INDEX IF NOT EXISTS idx_driver_quota_snapshots_driver_id
             ON driver_quota_snapshots (driver, id);",
    )?;
    Ok(())
}

/// Idempotent: creates the per-allowance child table keyed by snapshot id.
pub(crate) fn migrate_windows(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS driver_quota_snapshot_windows (
             sample_id           INTEGER NOT NULL REFERENCES driver_quota_snapshots(id) ON DELETE CASCADE,
             ordinal             INTEGER NOT NULL,
             limit_id            TEXT    NOT NULL,
             label               TEXT    NOT NULL,
             model_group         TEXT,
             applies_to_dispatch INTEGER NOT NULL,
             used_percent        REAL    NOT NULL,
             window_kind         TEXT    NOT NULL,
             window_minutes      INTEGER,
             resets_at_epoch_s   INTEGER,
             resets_at_text      TEXT,
             source              TEXT    NOT NULL,
             PRIMARY KEY (sample_id, ordinal)
         ) WITHOUT ROWID;",
    )?;
    Ok(())
}

/// Idempotent: existing snapshots gain the column with every stored window
/// left unmarked; only readings taken after this migration carry the
/// provider-selected summary window.
pub(crate) fn migrate_window_summary(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "driver_quota_snapshot_windows", "is_summary")? {
        conn.execute_batch(
            "ALTER TABLE driver_quota_snapshot_windows
             ADD COLUMN is_summary INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

/// Older snapshots remain unmarked rather than guessing scope from the summary.
pub(crate) fn migrate_window_model_scope(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "driver_quota_snapshot_windows", "covers_all_models")? {
        conn.execute_batch(
            "ALTER TABLE driver_quota_snapshot_windows ADD COLUMN covers_all_models INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    Ok(())
}

/// Independent upgrade: old readings retain unknown credit state.
pub(crate) const CREDITS_MIGRATION_ID: &str = "20261215_1827_driver_quota_credit_state";

pub(crate) fn migrate_credits(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "driver_quota_snapshots", "credit_state")? {
        conn.execute_batch("ALTER TABLE driver_quota_snapshots ADD COLUMN credit_state TEXT")?;
    }
    Ok(())
}

/// Independent upgrade: old window rows retain unknown plan amounts.
pub(crate) const WINDOW_AMOUNTS_MIGRATION_ID: &str = "20261222_1319_driver_quota_window_amounts";

pub(crate) fn migrate_window_amounts(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "driver_quota_snapshot_windows", "used_amount")? {
        conn.execute_batch("ALTER TABLE driver_quota_snapshot_windows ADD COLUMN used_amount REAL")?;
    }
    if !crate::schema_init::table_has_column(conn, "driver_quota_snapshot_windows", "limit_amount")? {
        conn.execute_batch("ALTER TABLE driver_quota_snapshot_windows ADD COLUMN limit_amount REAL")?;
    }
    Ok(())
}

const COLUMNS: &str = "driver, observed_at_epoch_s, state, used_percent, window_kind, \
     window_minutes, resets_at_epoch_s, resets_at_text, source, failure_kind, failure_reason, credit_state";

fn window_columns(window: DriverQuotaWindow) -> (Option<&'static str>, Option<i64>) {
    match window {
        DriverQuotaWindow::Weekly => (Some("weekly"), None),
        DriverQuotaWindow::Other { minutes } => (Some("other"), Some(i64::from(minutes))),
    }
}

fn window_from_row(kind: Option<&str>, minutes: Option<i64>) -> DriverQuotaWindow {
    match (kind, minutes) {
        (Some("weekly"), _) => DriverQuotaWindow::Weekly,
        (Some("other"), Some(minutes)) => DriverQuotaWindow::Other {
            minutes: u32::try_from(minutes).unwrap_or(0),
        },
        (Some("other"), None) => DriverQuotaWindow::Other { minutes: 0 },
        (_, Some(minutes)) => DriverQuotaWindow::from_minutes(u32::try_from(minutes).unwrap_or(0)),
        _ => DriverQuotaWindow::Other { minutes: 0 },
    }
}

fn map_sample_row(row: &Row<'_>) -> rusqlite::Result<QuotaSampleRow> {
    let sample_id: i64 = row.get(0)?;
    let driver: String = row.get(1)?;
    let observed_at_epoch_s: i64 = row.get(2)?;
    let state: String = row.get(3)?;
    let used_percent: Option<f64> = row.get(4)?;
    let window_kind: Option<String> = row.get(5)?;
    let window_minutes: Option<i64> = row.get(6)?;
    let resets_at_epoch_s: Option<i64> = row.get(7)?;
    let resets_at_text: Option<String> = row.get(8)?;
    let source: Option<String> = row.get(9)?;
    let failure_kind: Option<String> = row.get(10)?;
    let failure_reason: Option<String> = row.get(11)?;
    let credit_json: Option<String> = row.get(12)?;
    let credits = credit_json.and_then(|json| match serde_json::from_str(&json) {
        Ok(credits) => Some(credits),
        Err(_) => {
            tracing::warn!("stored driver credit observation malformed; retaining unknown state");
            None
        }
    });
    let outcome = if state == "reading" {
        match used_percent {
            Some(used_percent) => DriverQuotaOutcome::Reading(DriverQuotaReading {
                windows: Vec::new(),
                display_only_reason: None,
                credits,
                used_percent,
                window: window_from_row(window_kind.as_deref(), window_minutes),
                resets_at_epoch_s,
                resets_at_text,
                source: source.unwrap_or_default(),
            }),
            None => DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Unparseable,
                reason: "stored reading had no used_percent".to_owned(),
            },
        }
    } else {
        DriverQuotaOutcome::Unavailable {
            kind: failure_kind
                .as_deref()
                .and_then(DriverQuotaFailureKind::from_slug)
                .unwrap_or(DriverQuotaFailureKind::ProbeFailed),
            reason: failure_reason.unwrap_or_else(|| "quota probe failed".to_owned()),
        }
    };
    Ok(QuotaSampleRow {
        sample_id,
        entry: DriverQuotaEntry {
            driver,
            observed_at_epoch_s,
            outcome,
        },
    })
}

/// Snapshots in `[since_epoch_s, until_epoch_s]`, oldest first. Callers that
/// already hold a transaction pass that connection so the read stays in one
/// snapshot.
pub(crate) fn load_quota_samples(
    conn: &Connection,
    since_epoch_s: i64,
    until_epoch_s: i64,
) -> Result<Vec<QuotaSampleRow>> {
    let mut rows = {
        let mut stmt = conn.prepare(&format!(
            "SELECT id, {COLUMNS} FROM driver_quota_snapshots
             WHERE observed_at_epoch_s >= ?1 AND observed_at_epoch_s <= ?2
             ORDER BY observed_at_epoch_s ASC, id ASC"
        ))?;
        stmt.query_map(params![since_epoch_s, until_epoch_s], map_sample_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if rows.is_empty() {
        return Ok(rows);
    }
    let mut windows_by_sample: HashMap<i64, Vec<DriverQuotaLimit>> = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT w.sample_id, w.limit_id, w.label, w.model_group, w.applies_to_dispatch,
                w.used_percent, w.window_kind, w.window_minutes,
                w.resets_at_epoch_s, w.resets_at_text, w.source, w.is_summary, w.covers_all_models,
                w.used_amount, w.limit_amount
         FROM driver_quota_snapshots s
         JOIN driver_quota_snapshot_windows w ON w.sample_id = s.id
         WHERE s.observed_at_epoch_s >= ?1 AND s.observed_at_epoch_s <= ?2
         ORDER BY w.sample_id ASC, w.ordinal ASC",
    )?;
    let window_rows = stmt.query_map(params![since_epoch_s, until_epoch_s], |row| {
        let sample_id: i64 = row.get(0)?;
        let kind: Option<String> = row.get(6)?;
        let minutes: Option<i64> = row.get(7)?;
        Ok((
            sample_id,
            DriverQuotaLimit {
                id: row.get(1)?,
                label: row.get(2)?,
                model_group: row.get(3)?,
                applies_to_dispatch: row.get::<_, i64>(4)? != 0,
                used_percent: row.get(5)?,
                window: window_from_row(kind.as_deref(), minutes),
                resets_at_epoch_s: row.get(8)?,
                resets_at_text: row.get(9)?,
                source: row.get(10)?,
                is_summary: row.get::<_, i64>(11)? != 0,
                covers_all_models: row.get::<_, i64>(12)? != 0,
                used_amount: row.get(13)?,
                limit_amount: row.get(14)?,
            },
        ))
    })?;
    for row in window_rows {
        let (sample_id, limit) = row?;
        windows_by_sample.entry(sample_id).or_default().push(limit);
    }
    for row in &mut rows {
        if let DriverQuotaOutcome::Reading(reading) = &mut row.entry.outcome
            && let Some(windows) = windows_by_sample.remove(&row.sample_id)
        {
            reading.windows = windows;
        }
    }
    Ok(rows)
}

impl WorkDb {
    /// Append one probe outcome. Failures are stored as failures without
    /// capturing run counters; readings record sparse counter observations for
    /// unfinished or newly-changed runs of this driver.
    pub fn driver_quota_insert(&self, entry: &DriverQuotaEntry) -> Result<()> {
        let capture_rows = match &entry.outcome {
            DriverQuotaOutcome::Reading(_) => {
                Some(self.quota_capture_candidates(&entry.driver, entry.observed_at_epoch_s)?)
            }
            DriverQuotaOutcome::Unavailable { .. } => None,
        };
        let mut conn = self.connect()?;
        let conn = conn.transaction()?;
        let (
            state,
            used_percent,
            window_kind,
            window_minutes,
            resets_at_epoch_s,
            resets_at_text,
            source,
            failure_kind,
            failure_reason,
        ) = match &entry.outcome {
            DriverQuotaOutcome::Reading(reading) => {
                let (kind, minutes) = window_columns(reading.window);
                (
                    "reading",
                    Some(reading.used_percent),
                    kind,
                    minutes,
                    reading.resets_at_epoch_s,
                    reading.resets_at_text.as_deref(),
                    Some(reading.source.as_str()),
                    None,
                    None,
                )
            }
            DriverQuotaOutcome::Unavailable { kind, reason } => (
                "unavailable",
                None,
                None,
                None,
                None,
                None,
                None,
                Some(kind.as_str()),
                Some(reason.as_str()),
            ),
        };
        let credits = match &entry.outcome {
            DriverQuotaOutcome::Reading(reading) => reading.credits.as_ref().map(serde_json::to_string).transpose()?,
            DriverQuotaOutcome::Unavailable { .. } => None,
        };
        conn.execute(
            &format!(
                "INSERT INTO driver_quota_snapshots ({COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
            ),
            params![
                entry.driver,
                entry.observed_at_epoch_s,
                state,
                used_percent,
                window_kind,
                window_minutes,
                resets_at_epoch_s,
                resets_at_text,
                source,
                failure_kind,
                failure_reason,
                credits,
            ],
        )?;
        let sample_id = conn.last_insert_rowid();
        if let DriverQuotaOutcome::Reading(reading) = &entry.outcome
            && !reading.windows.is_empty()
        {
            let mut stmt = conn.prepare_cached(
                "INSERT INTO driver_quota_snapshot_windows (
                     sample_id, ordinal, limit_id, label, model_group, applies_to_dispatch,
                     used_percent, window_kind, window_minutes, resets_at_epoch_s, resets_at_text, source,
                     is_summary, covers_all_models, used_amount, limit_amount
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            )?;
            for (ordinal, limit) in reading.windows.iter().enumerate() {
                let (kind, minutes) = window_columns(limit.window);
                stmt.execute(params![
                    sample_id,
                    i64::try_from(ordinal).unwrap_or(i64::MAX),
                    limit.id,
                    limit.label,
                    limit.model_group,
                    i64::from(limit.applies_to_dispatch),
                    limit.used_percent,
                    kind.unwrap_or("other"),
                    minutes,
                    limit.resets_at_epoch_s,
                    limit.resets_at_text,
                    limit.source,
                    i64::from(limit.is_summary),
                    i64::from(limit.covers_all_models),
                    limit.used_amount,
                    limit.limit_amount,
                ])?;
            }
        }
        if let Some(rows) = capture_rows {
            quota_token_captures::insert_capture(&conn, sample_id, &rows)?;
        }
        conn.commit()?;
        Ok(())
    }

    /// Delete snapshots strictly older than `older_than_epoch_s`; returns
    /// how many went. A single indexed range delete.
    pub fn driver_quota_prune(&self, older_than_epoch_s: i64) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        quota_token_captures::prune_captures(&tx, older_than_epoch_s)?;
        tx.execute(
            "DELETE FROM driver_quota_snapshot_windows
             WHERE sample_id IN (SELECT id FROM driver_quota_snapshots WHERE observed_at_epoch_s < ?1)",
            [older_than_epoch_s],
        )?;
        let deleted = tx.execute(
            "DELETE FROM driver_quota_snapshots WHERE observed_at_epoch_s < ?1",
            [older_than_epoch_s],
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Snapshots in `[since_epoch_s, until_epoch_s]`, oldest first, paired
    /// with their surrogate row id.
    pub fn driver_quota_samples_with_ids_in_range(
        &self,
        since_epoch_s: i64,
        until_epoch_s: i64,
    ) -> Result<Vec<QuotaSampleRow>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
        let rows = load_quota_samples(&tx, since_epoch_s, until_epoch_s)?;
        tx.commit()?;
        Ok(rows)
    }

    /// Snapshots in `[since_epoch_s, until_epoch_s]`, oldest first.
    pub fn driver_quota_samples_in_range(
        &self,
        since_epoch_s: i64,
        until_epoch_s: i64,
    ) -> Result<Vec<DriverQuotaEntry>> {
        Ok(self
            .driver_quota_samples_with_ids_in_range(since_epoch_s, until_epoch_s)?
            .into_iter()
            .map(|row| row.entry)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(driver: &str, at: i64, percent: f64) -> DriverQuotaEntry {
        DriverQuotaEntry {
            driver: driver.to_owned(),
            observed_at_epoch_s: at,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading {
                windows: Vec::new(),
                display_only_reason: None,
                credits: None,
                used_percent: percent,
                window: DriverQuotaWindow::Weekly,
                resets_at_epoch_s: Some(at + 3_600),
                resets_at_text: None,
                source: "test".to_owned(),
            }),
        }
    }

    fn unavailable(driver: &str, at: i64) -> DriverQuotaEntry {
        DriverQuotaEntry {
            driver: driver.to_owned(),
            observed_at_epoch_s: at,
            outcome: DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Timeout,
                reason: "no answer within 25s".to_owned(),
            },
        }
    }

    #[test]
    fn model_scope_upgrade_preserves_existing_summary_without_guessing_scope() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        migrate_windows(&conn).unwrap();
        migrate_window_summary(&conn).unwrap();
        conn.execute_batch("INSERT INTO driver_quota_snapshots (id, driver, observed_at_epoch_s, state) VALUES (1, 'codex', 0, 'reading');
            INSERT INTO driver_quota_snapshot_windows
            (sample_id, ordinal, limit_id, label, applies_to_dispatch, used_percent, window_kind, source, is_summary)
            VALUES (1, 0, 'codex:primary', 'primary', 1, 5, 'other', 'test', 1)").unwrap();
        migrate_window_model_scope(&conn).unwrap();
        migrate_window_model_scope(&conn).unwrap();
        let flags: (bool, bool) = conn
            .query_row(
                "SELECT is_summary, covers_all_models FROM driver_quota_snapshot_windows",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(flags, (true, false));
    }

    #[test]
    fn migrate_is_idempotent() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO driver_quota_snapshots (driver, observed_at_epoch_s, state)
             VALUES ('claude', 1, 'reading')",
            [],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM driver_quota_snapshots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1, "a replayed migration must keep existing snapshots");
    }

    #[test]
    fn credit_upgrade_preserves_old_readings_and_roundtrips_unknowns_and_zero() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        conn.execute_batch("INSERT INTO driver_quota_snapshots (driver, observed_at_epoch_s, state, used_percent) VALUES ('agy', 1, 'reading', 12)").unwrap();
        migrate_credits(&conn).unwrap();
        migrate_credits(&conn).unwrap();
        let legacy = conn
            .query_row(
                &format!("SELECT id, {COLUMNS} FROM driver_quota_snapshots"),
                [],
                map_sample_row,
            )
            .unwrap();
        let DriverQuotaOutcome::Reading(legacy) = legacy.entry.outcome else {
            panic!("reading")
        };
        assert_eq!(legacy.credits, None);
        assert_eq!(legacy.used_percent, 12.0);

        let db = WorkDb::open_in_memory().unwrap();
        for driver in ["agy", "agy-3p"] {
            for enabled in [None, Some(false), Some(true)] {
                for remaining_credits in [None, Some(0), Some(20_000), Some(u64::MAX)] {
                    let mut entry = reading(driver, 1_000, 12.0);
                    let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome else {
                        unreachable!()
                    };
                    reading.credits = Some(boss_protocol::DriverCreditState {
                        codex: None,
                        claude: None,
                        enabled,
                        remaining_credits,
                    });
                    db.driver_quota_insert(&entry).unwrap();
                    assert_eq!(
                        db.driver_quota_samples_in_range(1_000, 1_000).unwrap().last(),
                        Some(&entry)
                    );
                }
            }
        }
        db.connect()
            .unwrap()
            .execute_batch("UPDATE driver_quota_snapshots SET credit_state = '{bad'")
            .unwrap();
        for entry in db.driver_quota_samples_in_range(1_000, 1_000).unwrap() {
            let DriverQuotaOutcome::Reading(reading) = entry.outcome else {
                panic!("reading")
            };
            assert_eq!(reading.credits, None);
        }
    }

    #[test]
    fn amount_upgrade_preserves_old_windows_and_roundtrips_kiro_plan_amounts() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        migrate_windows(&conn).unwrap();
        migrate_window_summary(&conn).unwrap();
        migrate_window_model_scope(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO driver_quota_snapshots (id, driver, observed_at_epoch_s, state, used_percent)
             VALUES (1, 'kiro', 1, 'reading', 0.2);
             INSERT INTO driver_quota_snapshot_windows
             (sample_id, ordinal, limit_id, label, applies_to_dispatch, used_percent, window_kind, source, is_summary, covers_all_models)
             VALUES (1, 0, 'plan-credits', 'Plan credits (20.07 of 9326)', 0, 0.2, 'other', 'test', 1, 0)",
        )
        .unwrap();
        migrate_window_amounts(&conn).unwrap();
        migrate_window_amounts(&conn).unwrap();
        let legacy: (Option<f64>, Option<f64>) = conn
            .query_row(
                "SELECT used_amount, limit_amount FROM driver_quota_snapshot_windows",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            legacy,
            (None, None),
            "pre-migration rows stay unknown, never parsed from the label"
        );

        let db = WorkDb::open_in_memory().unwrap();
        let first = kiro_plan("kiro", 1_000, 20.07, 9326.0, 0.2, "2027-01-01");
        let later = kiro_plan("kiro", 1_001, 2597.52, 9326.0, 27.9, "2027-02-01");
        let missing = DriverQuotaEntry {
            driver: "kiro".to_owned(),
            observed_at_epoch_s: 1_002,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                vec![
                    DriverQuotaLimit::builder()
                        .id("plan-credits")
                        .label("Plan credits")
                        .applies_to_dispatch(false)
                        .used_percent(0.0)
                        .window(DriverQuotaWindow::Other { minutes: 0 })
                        .resets_at_text("2027-02-01")
                        .source("test")
                        .build(),
                ],
                0,
            )),
        };
        db.driver_quota_insert(&first).unwrap();
        db.driver_quota_insert(&later).unwrap();
        db.driver_quota_insert(&missing).unwrap();
        let rows = db.driver_quota_samples_in_range(1_000, 1_002).unwrap();
        assert_eq!(rows, vec![first, later, missing]);
        let DriverQuotaOutcome::Reading(first_reading) = &rows[0].outcome else {
            panic!("reading")
        };
        assert_eq!(first_reading.windows[0].used_amount, Some(20.07));
        assert_eq!(first_reading.windows[0].limit_amount, Some(9326.0));
        assert_eq!(first_reading.windows[0].resets_at_text.as_deref(), Some("2027-01-01"));
        let DriverQuotaOutcome::Reading(later_reading) = &rows[1].outcome else {
            panic!("reading")
        };
        assert_eq!(later_reading.windows[0].used_amount, Some(2597.52));
        assert_eq!(later_reading.windows[0].resets_at_text.as_deref(), Some("2027-02-01"));
        let DriverQuotaOutcome::Reading(missing_reading) = &rows[2].outcome else {
            panic!("reading")
        };
        assert_eq!(missing_reading.windows[0].used_amount, None);
        assert_eq!(missing_reading.windows[0].limit_amount, None);
    }

    fn kiro_plan(driver: &str, at: i64, used: f64, total: f64, percent: f64, reset: &str) -> DriverQuotaEntry {
        DriverQuotaEntry {
            driver: driver.to_owned(),
            observed_at_epoch_s: at,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(
                vec![
                    DriverQuotaLimit::builder()
                        .id("plan-credits")
                        .label(format!("Plan credits ({used} of {total})"))
                        .applies_to_dispatch(false)
                        .used_percent(percent)
                        .window(DriverQuotaWindow::Other { minutes: 0 })
                        .resets_at_text(reset)
                        .source("test")
                        .used_amount(used)
                        .limit_amount(total)
                        .build(),
                ],
                0,
            )),
        }
    }

    #[test]
    fn round_trips_a_reading_and_a_failure() {
        let db = WorkDb::open_in_memory().unwrap();
        let ok = reading("claude", 1_000, 3.5);
        let failed = unavailable("codex", 1_001);
        db.driver_quota_insert(&ok).unwrap();
        db.driver_quota_insert(&failed).unwrap();
        let rows = db.driver_quota_samples_in_range(1_000, 1_001).unwrap();
        assert_eq!(rows, vec![ok, failed]);
    }

    #[test]
    fn other_window_is_not_relabelled_weekly() {
        let db = WorkDb::open_in_memory().unwrap();
        let entry = DriverQuotaEntry {
            driver: "codex".to_owned(),
            observed_at_epoch_s: 50,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading {
                windows: Vec::new(),
                display_only_reason: None,
                credits: None,
                used_percent: 40.0,
                window: DriverQuotaWindow::Other { minutes: 300 },
                resets_at_epoch_s: None,
                resets_at_text: Some("in 5h".to_owned()),
                source: "codex".to_owned(),
            }),
        };
        db.driver_quota_insert(&entry).unwrap();
        let back = db.driver_quota_samples_in_range(50, 50).unwrap();
        assert_eq!(back, vec![entry]);
    }

    #[test]
    fn two_drivers_at_the_same_second_are_both_kept() {
        let db = WorkDb::open_in_memory().unwrap();
        db.driver_quota_insert(&reading("claude", 10, 1.0)).unwrap();
        db.driver_quota_insert(&reading("codex", 10, 2.0)).unwrap();
        let rows = db.driver_quota_samples_in_range(10, 10).unwrap();
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn range_is_inclusive_and_ordered() {
        let db = WorkDb::open_in_memory().unwrap();
        db.driver_quota_insert(&reading("claude", 1, 1.0)).unwrap();
        db.driver_quota_insert(&reading("claude", 2, 2.0)).unwrap();
        db.driver_quota_insert(&reading("claude", 3, 3.0)).unwrap();
        let rows = db.driver_quota_samples_in_range(2, 3).unwrap();
        assert_eq!(
            rows.iter().map(|e| e.observed_at_epoch_s).collect::<Vec<_>>(),
            vec![2, 3]
        );
    }

    #[test]
    fn prune_drops_rows_strictly_older_than_the_cutoff() {
        let db = WorkDb::open_in_memory().unwrap();
        db.driver_quota_insert(&reading("claude", 10, 1.0)).unwrap();
        db.driver_quota_insert(&reading("claude", 20, 2.0)).unwrap();
        db.driver_quota_insert(&reading("claude", 30, 3.0)).unwrap();
        assert_eq!(db.driver_quota_prune(20).unwrap(), 1);
        let rows = db.driver_quota_samples_in_range(0, 100).unwrap();
        assert_eq!(
            rows.iter().map(|e| e.observed_at_epoch_s).collect::<Vec<_>>(),
            vec![20, 30]
        );
    }

    #[test]
    fn a_healthy_zero_is_stored_as_a_reading() {
        let db = WorkDb::open_in_memory().unwrap();
        db.driver_quota_insert(&reading("grok", 5, 0.0)).unwrap();
        let rows = db.driver_quota_samples_in_range(5, 5).unwrap();
        match &rows[0].outcome {
            DriverQuotaOutcome::Reading(r) => assert_eq!(r.used_percent, 0.0),
            other => panic!("expected a reading, got {other:?}"),
        }
    }

    #[test]
    fn round_trips_multi_window_reading_and_prunes_child_windows() {
        let db = WorkDb::open_in_memory().unwrap();
        let windows = vec![
            DriverQuotaLimit::builder()
                .id("session")
                .label("Current session")
                .applies_to_dispatch(true)
                .used_percent(14.5)
                .window(DriverQuotaWindow::Other { minutes: 300 })
                .resets_at_epoch_s(1_500)
                .source("claude -p /usage")
                .build(),
            DriverQuotaLimit::builder()
                .id("weekly:all")
                .covers_all_models(true)
                .label("Current week (all models)")
                .applies_to_dispatch(true)
                .used_percent(3.0)
                .window(DriverQuotaWindow::Weekly)
                .resets_at_text("Aug 25 at 7pm (America/Chicago)")
                .source("claude -p /usage")
                .build(),
            DriverQuotaLimit::builder()
                .id("weekly:sonnet")
                .label("Current week (Sonnet)")
                .model_group("Sonnet")
                .applies_to_dispatch(false)
                .used_percent(1.0)
                .window(DriverQuotaWindow::Weekly)
                .source("claude -p /usage")
                .build(),
        ];
        let entry = DriverQuotaEntry {
            driver: "claude".to_owned(),
            observed_at_epoch_s: 1_000,
            outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(windows, 1)),
        };
        db.driver_quota_insert(&entry).unwrap();
        let back = db.driver_quota_samples_in_range(1_000, 1_000).unwrap();
        assert_eq!(back, vec![entry]);
        let DriverQuotaOutcome::Reading(reading) = &back[0].outcome else {
            panic!("expected reading")
        };
        assert_eq!(
            reading
                .windows
                .iter()
                .map(|window| window.is_summary)
                .collect::<Vec<_>>(),
            vec![false, true, false],
            "the provider-selected summary window must survive storage"
        );

        assert_eq!(db.driver_quota_prune(1_001).unwrap(), 1);
        let remaining_windows: i64 = db
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM driver_quota_snapshot_windows", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining_windows, 0, "pruning snapshots must remove child windows");
    }
}
