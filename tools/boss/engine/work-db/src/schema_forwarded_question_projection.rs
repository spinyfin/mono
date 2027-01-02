//! Preserve coordinator rewrites without consulting retired runtime metadata.
use crate::{Connection, Result};

pub(crate) const MIGRATION_ID: &str = "20270102_0136_forwarded_question_projection";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(r#"DROP VIEW open_operator_questions;
CREATE VIEW open_operator_questions AS
         WITH legacy AS (SELECT
        oq.work_item_id,
        json_patch(
            oq.question_json,
            json_object(
                'id', oq.id,
                'question_kind', COALESCE(oq.question_kind, 'worker'),
                'asked_at', oq.created_at,
                'execution_id', COALESCE(oq.execution_id, ''),
                'run_summary', (
                    SELECT json_extract(wp.payload_json, '$.summary')
                    FROM worker_proposals wp
                    WHERE wp.id = oq.proposal_id
                ),
                'provenance', CASE
                    WHEN oq.gatekeeper_event_id IS NULL THEN NULL
                    ELSE (
                        SELECT json_object(
                            'gatekeeper_event_id', ge.id,
                            'origin', CASE ge.disposition
                                WHEN 'forwarded' THEN 'rewritten'
                                WHEN 'raised_card' THEN 'raised_by_coordinator'
                                WHEN 'superseded_by_newer_event' THEN 'superseded_by_newer_event'
                                WHEN 'passthrough_unavailable' THEN 'passthrough_unavailable'
                                WHEN 'passthrough_timeout' THEN 'passthrough_timeout'
                                WHEN 'passthrough_loop_cap' THEN 'passthrough_loop_cap'
                                WHEN 'passthrough_rate_limit' THEN 'passthrough_rate_limit'
                                ELSE 'passthrough_unavailable'
                            END,
                            'decision_summary', ge.decision_summary,
                            'original_question', CASE
                                WHEN oq.original_question_json IS NULL THEN NULL
                                ELSE json_object(
                                    'text', COALESCE(json_extract(oq.original_question_json, '$.text'), ''),
                                    'explanation', COALESCE(json_extract(oq.original_question_json, '$.explanation'), ''),
                                    'run_summary', (
                                        SELECT json_extract(wp2.payload_json, '$.summary')
                                        FROM worker_proposals wp2
                                        WHERE wp2.id = oq.proposal_id
                                    )
                                )
                            END
                        )
                        FROM gatekeeper_events ge
                        WHERE ge.id = oq.gatekeeper_event_id
                    )
                END
            )
        ) AS view_json
    FROM operator_questions oq
    WHERE oq.status = 'open'
               AND oq.id = COALESCE((SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'worker'), (SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'candidate_review'), (SELECT id FROM operator_questions WHERE work_item_id = oq.work_item_id AND status = 'open' AND question_kind = 'origin_gap')))
         SELECT legacy.work_item_id, json_patch(legacy.view_json, json_object(
             '_forward_resolution', json((SELECT json_extract(a.detail_json, '$.resolution')
                 FROM gatekeeper_actions a
                 WHERE a.gatekeeper_event_id = json_extract(legacy.view_json, '$.provenance.gatekeeper_event_id')
                   AND json_extract(a.detail_json, '$.resolution.outcome') = 'forward'
                 ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1))
         )) AS view_json FROM legacy;"#)?;
    // Retained board snapshots must also observe the permanent projection.
    conn.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
    Ok(())
}
