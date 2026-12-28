//! The significant events an Activity feed needs that the task status ledger
//! (`task_status_audit`) did not already carry: a review starting and ending,
//! an owner question being raised and answered, and required CI failing on a
//! pull request in review.
//!
//! Each event is one ledger row with `basis = 'activity_event'` and a
//! `detail.once` key. A unique index on that key makes "written once" a
//! database invariant, so retries, replays and engine restarts cannot repeat
//! an event.
//!
//! Owner questions and CI failures are visible in a single row change, so
//! triggers record them and every writer is covered. A review starting and
//! ending are explicit calls ([`record_review_started`],
//! [`record_review_completed`], [`record_review_failed`]). Everything live is
//! gated on the `activity_events` feature flag.
//!
//! A migration that rebuilds `tasks` or `operator_questions` drops the triggers
//! on that table and must call [`migrate`] again.

mod backfill;
mod event;
mod read;
mod record;
mod triggers;

use rusqlite::Connection;

pub use read::{ActivityTarget, latest_row_id, targets_after};
pub use record::{ReviewFailure, record_review_completed, record_review_failed, record_review_started};

pub const MIGRATION_ID: &str = "20261223_1200_activity_events";

/// `basis` of every row written here.
pub const ACTIVITY_BASIS: &str = "activity_event";
// Declare each property once so stuck-age exclusions cannot drift from writers.
macro_rules! properties {
    ($(#[$first_meta:meta])* $first:ident = $first_value:literal,
     $( $(#[$meta:meta])* $name:ident = $value:literal ),* $(,)?) => {
        $(#[$first_meta])* pub const $first: &str = $first_value;
        $( $(#[$meta])* pub const $name: &str = $value; )*
        /// Activity properties as SQL literals for lists built with `concat!`.
        #[macro_export]
        macro_rules! property_sql_list {
            () => { concat!("'", $first_value, "'", $(",'", $value, "'",)*) };
        }
    };
}

properties! {
    /// `new_value` is `started`, `completed` or `failed`.
    REVIEW_BATCH_PROPERTY = "review_batch",
    /// `new_value` is `needed`, `answered` or `closed`.
    OWNER_QUESTION_PROPERTY = "owner_question",
    /// `new_value` is the pull-request head that failed.
    REQUIRED_CI_FAILURE_PROPERTY = "required_ci_failure",
}

/// Refresh lifecycle triggers on databases that already installed the ledger.
pub fn migrate_question_lifecycle(conn: &Connection) -> rusqlite::Result<()> {
    triggers::install(conn)
}

const ONCE_INDEX: &str = "task_status_audit_activity_once";

/// Install the once-only index and the triggers, and backfill the events whose
/// time was really recorded. Safe to repeat.
pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE UNIQUE INDEX IF NOT EXISTS {ONCE_INDEX}
             ON task_status_audit(json_extract(detail, '$.once'))
             WHERE basis = '{ACTIVITY_BASIS}';"
    ))?;
    backfill::run(conn)?;
    triggers::install(conn)
}

/// Undo [`migrate`] so an upgrade fixture can reshape the tables it watches.
pub fn drop_for_upgrade_test(conn: &Connection) -> rusqlite::Result<()> {
    triggers::drop_all(conn)?;
    conn.execute_batch(&format!("DROP INDEX IF EXISTS {ONCE_INDEX};"))?;
    conn.execute("DELETE FROM schema_migrations WHERE id = ?1", [MIGRATION_ID])?;
    Ok(())
}
