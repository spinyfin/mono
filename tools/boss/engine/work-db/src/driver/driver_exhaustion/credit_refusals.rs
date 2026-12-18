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

/// Persist launch context separately from replaceable provider observations.
pub(crate) fn remember_execution(conn: &Connection, execution: &str, driver: &str, now: i64) -> Result<()> {
    if supported(driver) {
        let credits = available(conn, driver, now)?;
        conn.execute(
            "INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![context_key(execution, driver), credits.to_string()],
        )?;
    }
    Ok(())
}

pub(crate) fn execution_had_credits(conn: &Connection, execution: &str, driver: &str) -> Result<bool> {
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
    // Keep Antigravity's previous launch-only policy when recovery is off.
    // Usage-credit providers must still record evidence for a later re-enable.
    if context.is_some() && crate::agy_credits::is_agy(driver) && !enabled(conn)? {
        return Ok(false);
    }
    // Credits may become available during a run. Also conservatively cover
    // workers launched before context tracking, even if the sample has expired.
    if crate::agy_credits::is_agy(driver) {
        crate::agy_credits::observed_usable(conn, driver)
    } else {
        super::credits::observed_usable(conn, driver)
    }
}
