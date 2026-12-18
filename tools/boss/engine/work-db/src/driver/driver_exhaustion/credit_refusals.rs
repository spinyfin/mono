//! Launch credit context shared by providers; observations can expire mid-run.
use super::*;

pub(super) const FLAG: &str = "usage_credit_refusal_recovery";

pub(super) fn enabled(conn: &Connection) -> Result<bool> {
    let flag: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key=?1", [FLAG], |row| row.get(0))
        .optional()?;
    Ok(flag.as_deref() != Some("false"))
}

fn supported(driver: &str) -> bool {
    crate::agy_credits::is_agy(driver) || super::credits::provider(driver).is_some()
}

fn context_key(execution: &str, driver: &str) -> String {
    // Preserve existing Antigravity launch context across upgrades.
    let prefix = if crate::agy_credits::is_agy(driver) {
        "agy"
    } else {
        "usage"
    };
    format!("{prefix}_execution_credits:{execution}:{driver}")
}

fn available(conn: &Connection, driver: &str, now: i64) -> Result<bool> {
    if crate::agy_credits::is_agy(driver) {
        Ok(crate::agy_credits::available(conn, now)?
            .get(driver)
            .copied()
            .unwrap_or(false))
    } else {
        super::credits::available(conn, driver, now)
    }
}

// A generation advances only for fresh, flag-enabled usable observations. The
// launch baseline distinguishes new evidence even within the same clock second.
fn generation(conn: &Connection, driver: &str) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM metadata WHERE key=?1",
            [format!("credit_evidence_generation:{driver}")],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

pub(crate) fn record_usable(conn: &Connection, driver: &str, now: i64) -> Result<()> {
    if available(conn, driver, now)? {
        conn.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![
                format!("credit_evidence_generation:{driver}"),
                (generation(conn, driver)? + 1).to_string()
            ],
        )?;
    }
    Ok(())
}

/// Persist launch context separately from replaceable provider observations.
pub(crate) fn remember_execution(conn: &Connection, execution: &str, driver: &str, now: i64) -> Result<()> {
    if supported(driver) {
        let credits = available(conn, driver, now)?;
        if !crate::agy_credits::is_agy(driver) || crate::agy_credits::credit_aware(conn)? {
            conn.execute(
                "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![
                    format!("{}_baseline", context_key(execution, driver)),
                    generation(conn, driver)?.to_string()
                ],
            )?;
        }
        conn.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![context_key(execution, driver), credits.to_string()],
        )?;
    }
    Ok(())
}

pub(crate) fn execution_had_credits(conn: &Connection, execution: &str, driver: &str, now: i64) -> Result<bool> {
    if !supported(driver) {
        return Ok(false);
    }
    let context: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key=?1",
            [context_key(execution, driver)],
            |row| row.get(0),
        )
        .optional()?;
    if context.as_deref() == Some("true") {
        return Ok(true);
    }
    if context.as_deref() == Some("false") {
        if crate::agy_credits::is_agy(driver) && (!enabled(conn)? || !crate::agy_credits::credit_aware(conn)?) {
            return Ok(false);
        }
        let baseline: Option<i64> = conn
            .query_row(
                "SELECT CAST(value AS INTEGER) FROM metadata WHERE key=?1",
                [format!("{}_baseline", context_key(execution, driver))],
                |row| row.get(0),
            )
            .optional()?;
        return match baseline {
            Some(baseline) => Ok(generation(conn, driver)? > baseline),
            // Contexts persisted before generation tracking still require fresh,
            // enabled evidence. Antigravity's spawn preference is fixed.
            None if crate::agy_credits::is_agy(driver) => Ok(false),
            None => available(conn, driver, now),
        };
    }
    // Credits may become available during a run. Also conservatively cover
    // workers launched before context tracking, even if the sample has expired.
    if crate::agy_credits::is_agy(driver) {
        crate::agy_credits::observed_usable(conn, driver)
    } else {
        super::credits::observed_usable(conn, driver)
    }
}
