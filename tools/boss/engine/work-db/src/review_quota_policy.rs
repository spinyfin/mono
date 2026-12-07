//! Transactional projection of the runtime reviewer quota kill switch.
use super::*;

const KEY: &str = "review_quota_hold";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [KEY], |row| row.get(0))
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the feature flag at boot and on runtime changes. Reconcile in
    /// the same transaction so disabling it releases existing quota holds
    /// without clearing actual driver refusals or changing reviewer identity.
    pub fn set_review_quota_hold(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![KEY, if enabled { "true" } else { "false" }],
        )?;
        let mut pending = PendingEvents::new();
        super::review_batch_quota::reconcile_review_batches_for_quota_in_tx(&tx, self.review_pool_size, &mut pending)?;
        commit_and_publish(tx, pending, self.event_bus())?;
        Ok(())
    }
}
