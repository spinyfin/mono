//! Trigger SQL and detail text for automatic merge decisions and merge-intent
//! origin.
use boss_protocol::{
    CREATED_VIA_CI_FIX_PREFIX, CREATED_VIA_MERGE_CONFLICT_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, MERGE_INTENT_ACTIVE,
    MERGE_INTENT_INVALIDATED, MERGE_INTENT_REASON_NON_REMEDIATION_REVISION,
};

pub(crate) fn revision_hold_trigger() -> String {
    let trigger = origin_aware_revision_trigger().replace(
        "Review the result, then merge again.'",
        "The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'",
    );
    let hold = format!("AND NEW.created_via NOT LIKE '{CREATED_VIA_MERGE_CONFLICT_PREFIX}%'");
    trigger.replace(
        &hold,
        &format!(
            "{hold}
             AND NOT (
                 NEW.created_via LIKE '{CREATED_VIA_PR_REVIEW_PREFIX}%'
                 AND NEW.created_via NOT LIKE 'pr_review:scope%'
                 AND NEW.created_via NOT LIKE '{post_merge}%'
                 AND COALESCE(reason, '') = '{waiting}'
             )",
            post_merge = boss_protocol::CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX,
            waiting = boss_protocol::MERGE_INTENT_REASON_WAITING_FOR_REVIEW_FIX,
        ),
    )
}

pub(crate) const HEAD_MOVE_DETAIL: &str =
    "Automatic merge ended: the PR head changed. The new head must qualify again.";
pub(crate) const ACTIVE_STATUSES_SQL: &str = "'proposed', 'accepted', 'armed'";
pub(crate) const REVISION_DETAIL: &str = "Automatic merge ended: a revision started. The new head must qualify again.";
#[cfg(test)]
pub(crate) const WRITER_DETAIL: &str =
    "Automatic merge ended: a branch-writing execution changed. The new head must qualify again.";

fn origin_aware_revision_trigger() -> String {
    format!(
        "CREATE TRIGGER IF NOT EXISTS merge_intents_end_on_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
         BEGIN
            UPDATE merge_intents SET
                status = '{MERGE_INTENT_INVALIDATED}',
                reason = '{MERGE_INTENT_REASON_NON_REMEDIATION_REVISION}',
                detail = CASE
                    WHEN origin = 'automatic' THEN '{REVISION_DETAIL}'
                    WHEN NEW.created_via LIKE '{CREATED_VIA_PR_REVIEW_PREFIX}%'
                        THEN 'Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again.'
                    ELSE 'Merge request ended: a revision started that is not an automatic CI or conflict fix. Review the result, then merge again.'
                END,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.parent_task_id AND status = '{MERGE_INTENT_ACTIVE}'
              AND (
                    origin = 'automatic'
                    OR (
                        NEW.created_via NOT LIKE '{CREATED_VIA_CI_FIX_PREFIX}%'
                        AND NEW.created_via NOT LIKE '{CREATED_VIA_MERGE_CONFLICT_PREFIX}%'
                    )
                  );
         END;"
    )
}
