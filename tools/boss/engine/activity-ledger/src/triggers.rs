//! Events recorded from a row change, whichever writer makes it.

use rusqlite::Connection;

use crate::event::{BACKGROUND_ANSWERERS, CONTEXT_ACTOR, Event, NOW, enabled};
use crate::{ACTIVITY_BASIS, OWNER_QUESTION_PROPERTY, REQUIRED_CI_FAILURE_PROPERTY};

const TRIGGERS: [&str; 6] = [
    "activity_question_raised",
    "activity_question_opened",
    "activity_question_answered",
    "activity_question_renamed",
    "activity_question_closed",
    "activity_required_ci_failed",
];

pub(crate) fn drop_all(conn: &Connection) -> rusqlite::Result<()> {
    for name in TRIGGERS {
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};"))?;
    }
    Ok(())
}

pub(crate) fn install(conn: &Connection) -> rusqlite::Result<()> {
    drop_all(conn)?;
    let enabled = enabled();
    let [raised, opened, answered, renamed, closed, ci_failed] = TRIGGERS;

    // Keep generation zero's shipped key for backfill compatibility. Each new
    // ask increments the generation, including after a withdrawal.
    let asks = format!(
        "(SELECT COUNT(*) FROM task_status_audit WHERE basis = '{ACTIVITY_BASIS}'
          AND work_item_id = NEW.work_item_id
          AND property = '{OWNER_QUESTION_PROPERTY}' AND new_value = 'needed'
          AND json_extract(detail, '$.question_id') = NEW.id)"
    );
    let needed_key = format!("'question_needed:' || NEW.id || CASE WHEN {asks} = 0 THEN '' ELSE ':' || {asks} END");
    let closing_key =
        |kind| format!("'question_{kind}:' || NEW.id || CASE WHEN {asks} <= 1 THEN '' ELSE ':' || ({asks} - 1) END");
    // `open` is a card the owner can see; `pending_gatekeeper` is being handled
    // in the background and records nothing.
    let needed = Event::builder()
        .property(OWNER_QUESTION_PROPERTY)
        .reason("owner_answer_needed")
        .work_item_id("NEW.work_item_id")
        .new_value("'needed'")
        .actor(CONTEXT_ACTOR)
        .changed_at(NOW)
        .once(&needed_key)
        .detail(", 'question_id', NEW.id")
        .source("WHERE 1")
        .build()
        .insert_sql();
    conn.execute_batch(&format!(
        "CREATE TRIGGER {raised}
         AFTER INSERT ON operator_questions
         WHEN NEW.status = 'open' AND {enabled}
         BEGIN {needed} END;
         CREATE TRIGGER {opened}
         AFTER UPDATE OF status ON operator_questions
         WHEN NEW.status = 'open' AND OLD.status IS NOT 'open' AND {enabled}
         BEGIN {needed} END;"
    ))?;

    // Only an answer to a card that was showing is the owner's.
    let answer = Event::builder()
        .property(OWNER_QUESTION_PROPERTY)
        .reason("owner_answered")
        .work_item_id("NEW.work_item_id")
        .new_value("'answered'")
        .actor("COALESCE(NULLIF(NEW.answered_by, ''), 'engine')")
        .changed_at("COALESCE(NEW.answered_at, strftime('%s','now'))")
        .once(&closing_key("answered"))
        .detail(", 'question_id', NEW.id")
        .source("WHERE 1")
        .build()
        .insert_sql();
    conn.execute_batch(&format!(
        "CREATE TRIGGER {answered}
         AFTER UPDATE OF status ON operator_questions
         WHEN NEW.status = 'answered' AND OLD.status = 'open'
              AND COALESCE(NEW.answered_by, '') NOT IN {BACKGROUND_ANSWERERS}
              AND {enabled}
         BEGIN {answer} END;"
    ))?;

    let closure = Event::builder()
        .property(OWNER_QUESTION_PROPERTY)
        .reason("owner_question_closed")
        .work_item_id("NEW.work_item_id")
        .new_value("'closed'")
        .actor(CONTEXT_ACTOR)
        .changed_at(NOW)
        .once(&closing_key("closed"))
        .detail(", 'question_id', NEW.id, 'status', NEW.status, 'withdrawn_reason', NEW.withdrawn_reason, 'answered_by', NEW.answered_by")
        .source("WHERE 1")
        .build()
        .insert_sql();
    conn.execute_batch(&format!(
        "CREATE TRIGGER {closed}
         AFTER UPDATE OF status ON operator_questions
         WHEN OLD.status = 'open' AND NEW.status <> 'open'
              AND (NEW.status <> 'answered' OR COALESCE(NEW.answered_by, '') IN {BACKGROUND_ANSWERERS})
              AND {enabled}
         BEGIN {closure} END;"
    ))?;

    // Some writers prefix the question id after inserting the row.
    conn.execute_batch(&format!(
        "CREATE TRIGGER {renamed}
         AFTER UPDATE OF id ON operator_questions
         WHEN OLD.id IS NOT NEW.id
         BEGIN
            UPDATE task_status_audit
            SET detail = json_set(detail, '$.once', 'question_' || new_value || ':' || NEW.id ||
                substr(json_extract(detail, '$.once'), length('question_' || new_value || ':' || OLD.id) + 1),
                '$.question_id', NEW.id)
            WHERE basis = '{ACTIVITY_BASIS}'
              AND property = '{OWNER_QUESTION_PROPERTY}'
              AND json_extract(detail, '$.question_id') = OLD.id;
         END;"
    ))?;

    // `ci_observed_head_sha` ties the verdict to the head, so a `fail` carried
    // over to a newly pushed head records nothing.
    let failure = Event::builder()
        .property(REQUIRED_CI_FAILURE_PROPERTY)
        .reason("required_ci_failed")
        .work_item_id("NEW.id")
        .new_value("NEW.pr_head_sha")
        .actor(CONTEXT_ACTOR)
        .changed_at(NOW)
        .once("'ci_failed:' || NEW.pr_url || ':' || NEW.pr_head_sha")
        .detail(", 'pr_url', NEW.pr_url, 'head_sha', NEW.pr_head_sha")
        .source("WHERE 1")
        .build()
        .insert_sql();
    conn.execute_batch(&format!(
        "CREATE TRIGGER {ci_failed}
         AFTER UPDATE OF ci_required_state, pr_head_sha, ci_observed_head_sha, status ON tasks
         WHEN NEW.ci_required_state = 'fail'
              AND NEW.ci_observed_head_sha = NEW.pr_head_sha
              AND NEW.pr_head_sha <> ''
              AND NEW.pr_url IS NOT NULL
              AND NEW.deleted_at IS NULL
              AND NEW.status IN ('in_review', 'blocked')
              AND {enabled}
         BEGIN {failure} END;"
    ))?;
    Ok(())
}
