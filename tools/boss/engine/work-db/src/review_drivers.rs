//! Persisted two-driver pre-merge reviewer pair and the `agy_reviewer` role
//! CHECK migration.
//!
//! Dispatch reads this pair when minting a new pre-merge batch. Batches that
//! are already collecting keep the members written at dispatch. Missing
//! metadata yields claude+codex without writing it; present but invalid JSON
//! or an ineligible pair fails closed.

use anyhow::{Result, bail};
use boss_protocol::ReviewDrivers;
use rusqlite::{Connection, OptionalExtension, params};

use super::WorkDb;

/// Drivers that may occupy a newly dispatched pre-merge leaf slot. Grok
/// remains a historical leaf role for persisted batches but is not eligible
/// for a new pair. Sorted for the RPC `eligible` list.
const ELIGIBLE_REVIEW_DRIVERS: [&str; 3] = ["agy", "claude", "codex"];

pub(crate) const AGY_REVIEWER_ROLE_MIGRATION_ID: &str = "20261130_1800_agy_reviewer_role";

const METADATA_KEY_REVIEW_DRIVERS: &str = "review_drivers";

const OLD_MEMBER_ROLE_CHECK: &str =
    "role IN ('claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor', 'post_merge_reviewer')";
const NEW_MEMBER_ROLE_CHECK: &str = "role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor', 'post_merge_reviewer')";

/// Rebuild `pr_review_batch_members` so its role CHECK accepts `agy_reviewer`
/// while preserving rows, `pr_review_batch_members_batch_idx`, and the
/// `board_changes_pr_review_batch_members_*` triggers.
pub(crate) fn migrate_agy_reviewer_role(conn: &Connection) -> Result<()> {
    let schema: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'pr_review_batch_members'",
        [],
        |row| row.get(0),
    )?;
    if !schema.contains(NEW_MEMBER_ROLE_CHECK) {
        if !schema.contains(OLD_MEMBER_ROLE_CHECK) {
            bail!("pr_review_batch_members role CHECK is not the expected constraint: {schema}");
        }
        let indexes = conn
            .prepare(
                "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = 'pr_review_batch_members' AND sql IS NOT NULL",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // SQLite stores the name quoted once the table has been through an
        // `ALTER TABLE ... RENAME`, so accept both spellings.
        let renamed = [
            "CREATE TABLE pr_review_batch_members",
            "CREATE TABLE \"pr_review_batch_members\"",
        ]
        .iter()
        .find_map(|head| {
            schema
                .starts_with(head)
                .then(|| schema.replacen(head, "CREATE TABLE pr_review_batch_members_new", 1))
        })
        .ok_or_else(|| anyhow::anyhow!("pr_review_batch_members has an unexpected CREATE statement: {schema}"))?;
        let new_schema = renamed.replace(OLD_MEMBER_ROLE_CHECK, NEW_MEMBER_ROLE_CHECK);
        conn.execute_batch(&new_schema)?;
        conn.execute_batch(
            "INSERT INTO pr_review_batch_members_new SELECT * FROM pr_review_batch_members;
             DROP TABLE pr_review_batch_members;
             ALTER TABLE pr_review_batch_members_new RENAME TO pr_review_batch_members;",
        )?;
        for index in indexes {
            conn.execute_batch(&index)?;
        }
    }
    super::board_projection_schema::migrate(conn)?;
    Ok(())
}

pub fn eligible_review_drivers() -> Vec<String> {
    ELIGIBLE_REVIEW_DRIVERS.iter().map(|slug| (*slug).to_owned()).collect()
}

fn validate_review_drivers(pair: &ReviewDrivers) -> Result<()> {
    let [first, second] = &pair.drivers;
    if first == second {
        bail!("review_drivers: pair must be two distinct drivers, got {first:?} twice");
    }
    let registry = boss_engine_driver::DriverRegistry::default();
    for slug in [first.as_str(), second.as_str()] {
        if !ELIGIBLE_REVIEW_DRIVERS.contains(&slug) {
            bail!(
                "review_drivers: {slug:?} is not an eligible review driver; choose two of {}",
                ELIGIBLE_REVIEW_DRIVERS.join(", ")
            );
        }
        let Some(driver) = registry.get(slug) else {
            bail!("review_drivers: {slug:?} is not a registered driver");
        };
        if !driver.launch_implemented() {
            bail!("review_drivers: {slug:?} cannot launch review work");
        }
    }
    Ok(())
}

pub(crate) fn load_review_drivers_conn(conn: &Connection) -> Result<ReviewDrivers> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            params![METADATA_KEY_REVIEW_DRIVERS],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(ReviewDrivers::default());
    };
    let pair: ReviewDrivers = serde_json::from_str(&raw)
        .map_err(|err| anyhow::anyhow!("review_drivers: persisted pair is unparseable: {err}"))?;
    validate_review_drivers(&pair)
        .map_err(|err| anyhow::anyhow!("review_drivers: persisted pair is invalid: {err}"))?;
    Ok(pair)
}

fn store_review_drivers_conn(conn: &Connection, pair: ReviewDrivers) -> Result<ReviewDrivers> {
    validate_review_drivers(&pair)?;
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![METADATA_KEY_REVIEW_DRIVERS, serde_json::to_string(&pair)?],
    )?;
    Ok(pair)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Current pre-merge reviewer pair. Missing metadata yields the default
    /// claude+codex pair without writing it. Present but invalid data fails
    /// closed so dispatch never silently substitutes a pair other than the
    /// stored one.
    pub fn get_review_drivers(&self) -> Result<ReviewDrivers> {
        let conn = self.connect()?;
        load_review_drivers_conn(&conn)
    }

    /// Persist `pair` after validating it is exactly two distinct eligible
    /// review drivers. Newly dispatched batches use the stored pair; batches
    /// already collecting keep the members written at dispatch.
    pub fn set_review_drivers(&self, pair: ReviewDrivers) -> Result<ReviewDrivers> {
        let conn = self.connect()?;
        store_review_drivers_conn(&conn, pair)
    }
}
