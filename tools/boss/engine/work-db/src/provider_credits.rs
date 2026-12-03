//! Writes and reads of provider credits, a usage unit stored beside token
//! classes and dollars and never inside them (see `schema_provider_credits`).
//!
//! Recording replaces by identity: the same run, session, turn and portion is
//! one row, so a replay or a cumulative update overwrites instead of adding.
//! Amounts are never compared to decide whether two records are the same
//! charge. Nothing here reads or writes a token column, and nothing converts a
//! credit into tokens or dollars.

use std::collections::BTreeMap;

use boss_engine_storage_values::provider_credits::{
    ProviderCreditAmount, ProviderCreditBasis, ProviderCreditPortion, ProviderCreditRecord, ProviderCreditSource,
    ProviderCreditUnit, RunProviderCredits, StoredProviderCredit,
};

use super::*;
use crate::run_rows::resolve_run_id_for_execution_hooks;

/// `run_provider_credits.turn_id` for a session's cumulative figure.
const SESSION_SCOPE: &str = "";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record `record` against the execution's hook-target run row, replacing
    /// whatever is stored for the same session, turn and portion, and refresh
    /// the run's headline credit columns in the same transaction. Returns
    /// `false`, writing nothing, when the execution has no run row yet.
    ///
    /// A run holds credits in one unit; a record in another unit is an error
    /// rather than a sum across units.
    pub fn record_provider_credits(&self, execution_id: &str, record: &ProviderCreditRecord) -> Result<bool> {
        record.validate()?;
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&tx, execution_id)? else {
            return Ok(false);
        };
        let other_unit: Option<String> = tx
            .query_row(
                "SELECT unit FROM run_provider_credits WHERE run_id = ?1 AND unit <> ?2 LIMIT 1",
                params![run_id, record.unit.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(other_unit) = other_unit {
            bail!(
                "run {run_id} already holds credits in {other_unit}; refusing to mix {} into it",
                record.unit.as_str()
            );
        }
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO run_provider_credits
                     (run_id, session_id, turn_id, portion, amount, unit, source, cli_version, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (run_id, session_id, turn_id, portion) DO UPDATE SET
                     amount = excluded.amount,
                     unit = excluded.unit,
                     source = excluded.source,
                     cli_version = excluded.cli_version,
                     recorded_at = excluded.recorded_at",
            )?;
            let now = now_string();
            for entry in &record.amounts {
                upsert.execute(params![
                    run_id,
                    record.session_id,
                    record.turn_id.as_deref().unwrap_or(SESSION_SCOPE),
                    entry.portion.as_str(),
                    entry.amount,
                    record.unit.as_str(),
                    entry.source.as_str(),
                    record.cli_version,
                    now,
                ])?;
            }
        }
        refresh_run_credit_columns(&tx, &run_id)?;
        tx.commit()?;
        Ok(true)
    }

    /// The credits stored for run row `run_id`, or `None` when none were ever
    /// recorded (unknown, not zero).
    pub fn run_provider_credits(&self, run_id: &str) -> Result<Option<RunProviderCredits>> {
        let conn = self.connect()?;
        summarize_run_credits(&conn, run_id)
    }

    /// Every stored credit row of run row `run_id`, in session, turn and
    /// portion order.
    pub fn provider_credit_rows(&self, run_id: &str) -> Result<Vec<StoredProviderCredit>> {
        let conn = self.connect()?;
        stored_rows(&conn, run_id)
    }
}

fn stored_rows(conn: &Connection, run_id: &str) -> Result<Vec<StoredProviderCredit>> {
    let mut stmt = conn.prepare_cached(
        "SELECT session_id, turn_id, portion, amount, unit, source, cli_version
         FROM run_provider_credits WHERE run_id = ?1
         ORDER BY session_id, turn_id, portion",
    )?;
    let rows = stmt.query_map([run_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, f64>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, Option<String>>(6)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (session_id, turn_id, portion, amount, unit, source, cli_version) = row?;
        out.push(StoredProviderCredit {
            session_id,
            turn_id: (turn_id != SESSION_SCOPE).then_some(turn_id),
            unit: ProviderCreditUnit::parse(&unit).with_context(|| format!("unknown credit unit {unit}"))?,
            entry: ProviderCreditAmount {
                portion: ProviderCreditPortion::parse(&portion)
                    .with_context(|| format!("unknown credit portion {portion}"))?,
                amount,
                source: ProviderCreditSource::parse(&source)
                    .with_context(|| format!("unknown credit source {source}"))?,
            },
            cli_version,
        });
    }
    Ok(out)
}

/// Per portion and session, a cumulative figure replaces the turn amounts
/// beneath it (they describe the same charge); with no cumulative figure the
/// turns are summed. Sessions then add up, since they are distinct charges.
fn summarize_run_credits(conn: &Connection, run_id: &str) -> Result<Option<RunProviderCredits>> {
    #[derive(Default)]
    struct SessionPortion {
        cumulative: Option<f64>,
        turn_sum: f64,
    }
    let rows = stored_rows(conn, run_id)?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let unit = first.unit;
    let mut portions: BTreeMap<ProviderCreditPortion, BTreeMap<&str, SessionPortion>> = BTreeMap::new();
    for row in &rows {
        let cell = portions
            .entry(row.entry.portion)
            .or_default()
            .entry(row.session_id.as_str())
            .or_default();
        match row.turn_id {
            None => cell.cumulative = Some(row.entry.amount),
            Some(_) => cell.turn_sum += row.entry.amount,
        }
    }
    let total = |portion| {
        portions.get(&portion).map(|sessions| {
            sessions
                .values()
                .map(|s| s.cumulative.unwrap_or(s.turn_sum))
                .sum::<f64>()
        })
    };
    let basis = portions.get(&ProviderCreditPortion::Main).map(|sessions| {
        let cumulative = sessions.values().filter(|s| s.cumulative.is_some()).count();
        if cumulative == sessions.len() {
            ProviderCreditBasis::SessionCumulative
        } else if cumulative == 0 {
            ProviderCreditBasis::TurnSum
        } else {
            ProviderCreditBasis::Mixed
        }
    });
    Ok(Some(RunProviderCredits {
        unit,
        main: total(ProviderCreditPortion::Main),
        auxiliary: total(ProviderCreditPortion::Auxiliary),
        delegated: total(ProviderCreditPortion::Delegated),
        basis,
    }))
}

/// The run's headline credit amount is its main portion, with the unit and how
/// it was assembled. With no main amount recorded all three stay NULL: an
/// auxiliary-only run has no headline figure, not a zero one. The token
/// columns are not touched.
fn refresh_run_credit_columns(conn: &Connection, run_id: &str) -> Result<()> {
    let summary = summarize_run_credits(conn, run_id)?;
    let headline = summary.as_ref().and_then(|s| Some((s.main?, s.unit, s.basis?)));
    conn.execute(
        "UPDATE work_runs
         SET provider_credits = ?2, provider_credit_unit = ?3, provider_credit_provenance = ?4
         WHERE id = ?1",
        params![
            run_id,
            headline.map(|(main, ..)| main),
            headline.map(|(_, unit, _)| unit.as_str()),
            headline.map(|(.., basis)| basis.as_str()),
        ],
    )?;
    Ok(())
}
