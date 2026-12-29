//! Writes and reads of provider credits, a usage unit stored beside token
//! classes and dollars and never inside them (see `schema_provider_credits`).
//!
//! Recording replaces by identity: the same run, session, turn and portion is
//! one row, so a replay or a cumulative update overwrites instead of adding.
//! Amounts are never compared to decide whether two records are the same
//! charge. Nothing here reads or writes a token column, and nothing converts a
//! credit into tokens or dollars.

use std::collections::{BTreeMap, HashMap};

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
        self.sync_provider_credits(execution_id, std::slice::from_ref(record), false)
    }

    /// Persist a batch of credit records for `execution_id` in one write
    /// transaction. When `full_replacement` is `true` (e.g. after transcript
    /// truncation or generation reset), clears prior `run_provider_credits`
    /// rows for that run before inserting `records` and refreshing headline
    /// columns so stale credits do not survive.
    pub fn sync_provider_credits(
        &self,
        execution_id: &str,
        records: &[ProviderCreditRecord],
        full_replacement: bool,
    ) -> Result<bool> {
        for record in records {
            record.validate()?;
        }
        if records.is_empty() && !full_replacement {
            return Ok(false);
        }
        if let Some(first) = records.first() {
            for record in &records[1..] {
                if record.unit != first.unit {
                    bail!(
                        "refusing to mix {} and {} credits in one run",
                        first.unit.as_str(),
                        record.unit.as_str()
                    );
                }
            }
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(run_id) = resolve_run_id_for_execution_hooks(&tx, execution_id)? else {
            return Ok(false);
        };
        if !full_replacement && let Some(first) = records.first() {
            let other_unit: Option<String> = tx
                .query_row(
                    "SELECT unit FROM run_provider_credits WHERE run_id = ?1 AND unit <> ?2 LIMIT 1",
                    params![run_id, first.unit.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(other_unit) = other_unit {
                bail!(
                    "run {run_id} already holds credits in {other_unit}; refusing to mix {} into it",
                    first.unit.as_str()
                );
            }
        }
        let before = summarize_run_credits(&tx, &run_id)?;
        let deleted = if full_replacement {
            tx.execute("DELETE FROM run_provider_credits WHERE run_id = ?1", [&run_id])?
        } else {
            0
        };
        if records.is_empty() && deleted == 0 {
            return Ok(false);
        }
        if !records.is_empty() {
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
            for record in records {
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
        }
        refresh_run_credit_columns(&tx, &run_id)?;
        let changed = before != summarize_run_credits(&tx, &run_id)?;
        tx.commit()?;
        if changed {
            self.note_usage_changed();
        }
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

pub(crate) fn attach_cost_record_credits(
    conn: &Connection,
    records: &mut [boss_engine_storage_values::CostRunRecord],
) -> Result<()> {
    let ids: Vec<&str> = records.iter().map(|record| record.run_id.as_str()).collect();
    let credits = provider_credits_for_runs(conn, &ids)?;
    if credits.is_empty() {
        return Ok(());
    }
    for record in records {
        record.provider_credits = credits.get(&record.run_id).cloned();
    }
    Ok(())
}

pub(crate) fn attach_family_record_credits(
    conn: &Connection,
    records: &mut [boss_engine_storage_values::FamilyOutcomeRecord],
    events: &mut [boss_engine_storage_values::ExperimentEventRecord],
) -> Result<()> {
    // Only Kiro (and driver-unresolved) runs can carry provider credits; skip
    // the lookup entirely for other drivers so large token-only reads pay
    // nothing for this table.
    let ids: Vec<&str> = records
        .iter()
        .flat_map(|family| family.runs.iter().chain(family.post_merge_runs.iter()))
        .chain(events.iter().map(|event| &event.run))
        .filter(|run| {
            run.driver
                .as_deref()
                .is_none_or(|driver| driver == boss_protocol::DRIVER_SLUG_KIRO)
        })
        .map(|run| run.run_id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let credits = provider_credits_for_runs(conn, &ids)?;
    if credits.is_empty() {
        return Ok(());
    }
    for run in records
        .iter_mut()
        .flat_map(|family| family.runs.iter_mut().chain(family.post_merge_runs.iter_mut()))
        .chain(events.iter_mut().map(|event| &mut event.run))
    {
        if let Some(credits) = credits.get(&run.run_id) {
            run.provider_credits = Some(credits.clone());
        }
    }
    Ok(())
}

pub(crate) fn attach_usage_record_credits(
    conn: &Connection,
    records: &mut [boss_usage_report::UsageRunRecord],
) -> Result<()> {
    let ids: Vec<&str> = records.iter().map(|record| record.run_id.as_str()).collect();
    let credits = provider_credits_for_runs(conn, &ids)?;
    if credits.is_empty() {
        return Ok(());
    }
    for record in records {
        record.provider_credits = credits.get(&record.run_id).map(to_wire_credits);
    }
    Ok(())
}

fn to_wire_credits(credits: &RunProviderCredits) -> boss_protocol::RunProviderCredits {
    boss_protocol::RunProviderCredits {
        unit: credits.unit.as_str().to_owned(),
        main: credits.main,
        auxiliary: credits.auxiliary,
        delegated: credits.delegated,
        basis: credits.basis.map(|basis| basis.as_str().to_owned()),
    }
}

fn provider_credits_for_runs(conn: &Connection, run_ids: &[&str]) -> Result<HashMap<String, RunProviderCredits>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare_cached(
        "SELECT run_id, session_id, turn_id, portion, amount, unit, source, cli_version
         FROM run_provider_credits
         WHERE run_id IN (SELECT value FROM json_each(?1))
         ORDER BY run_id, session_id, turn_id, portion",
    )?;
    let rows = stmt.query_map([query_ensure::id_array(run_ids)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, f64>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut by_run: HashMap<String, Vec<StoredProviderCredit>> = HashMap::new();
    for row in rows {
        let (run_id, session_id, turn_id, portion, amount, unit, source, cli_version) = row?;
        by_run.entry(run_id).or_default().push(StoredProviderCredit {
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
    Ok(by_run
        .into_iter()
        .filter_map(|(run_id, rows)| summarize_stored_rows(&rows).map(|summary| (run_id, summary)))
        .collect())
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
    let rows = stored_rows(conn, run_id)?;
    Ok(summarize_stored_rows(&rows))
}

fn summarize_stored_rows(rows: &[StoredProviderCredit]) -> Option<RunProviderCredits> {
    #[derive(Default)]
    struct SessionPortion {
        cumulative: Option<f64>,
        turn_sum: f64,
    }
    let first = rows.first()?;
    let unit = first.unit;
    let mut portions: BTreeMap<ProviderCreditPortion, BTreeMap<&str, SessionPortion>> = BTreeMap::new();
    for row in rows {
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
    Some(RunProviderCredits {
        unit,
        main: total(ProviderCreditPortion::Main),
        auxiliary: total(ProviderCreditPortion::Auxiliary),
        delegated: total(ProviderCreditPortion::Delegated),
        basis,
    })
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
