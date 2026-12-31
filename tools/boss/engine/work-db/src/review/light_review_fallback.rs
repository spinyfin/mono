//! Shared caption SQL for queued/reassigned review batch members.

/// Shared card caption for pending fallback members, including family cards.
/// The caller binds the execution id (or supplies its SQL column expression).
pub(crate) fn queued_label_sql(execution: &str) -> String {
    format!(
        "SELECT summary FROM (SELECT events.summary FROM review_driver_events events
             JOIN pr_review_batch_members member ON member.id=events.member_id
             JOIN pr_review_batches batch ON batch.id=member.batch_id
             WHERE member.execution_id={execution} AND events.kind='reassigned'
               AND batch.quota_parked_reason IS NULL ORDER BY events.id DESC LIMIT 1)
         UNION ALL SELECT 'Light review queued with agy (' || m.resolved_model || '); Claude quota fallback'
             FROM pr_review_batch_members m JOIN pr_review_batches b ON b.id = m.batch_id
             WHERE m.execution_id = {execution} AND b.phase = 'pre_merge' AND b.single_reviewer != 0
               AND m.requested_driver = 'agy' AND b.quota_parked_reason IS NULL LIMIT 1"
    )
}
