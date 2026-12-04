WITH latencies AS (
    SELECT CAST(answered_at AS INTEGER) - CAST(created_at AS INTEGER) AS secs
    FROM operator_questions
    WHERE status = 'answered'
      AND answered_at IS NOT NULL
      AND CAST(answered_at AS INTEGER) >= CAST(created_at AS INTEGER)
    UNION ALL
    SELECT (
        SELECT MIN(CAST(clr.changed_at AS INTEGER)) - CAST(blk.changed_at AS INTEGER)
        FROM task_status_audit clr
        WHERE clr.work_item_id = blk.work_item_id
          AND clr.property = 'blocked_reason'
          AND clr.id > blk.id
          AND clr.old_value = 'awaiting_operator_answer'
          AND COALESCE(clr.new_value, '') != 'awaiting_operator_answer'
          AND CAST(clr.changed_at AS INTEGER) >= CAST(blk.changed_at AS INTEGER)
    ) AS secs
    FROM task_status_audit blk
    WHERE blk.property = 'blocked_reason'
      AND blk.new_value = 'awaiting_operator_answer'
)
SELECT COALESCE(MAX(secs), 0)
FROM latencies
WHERE secs IS NOT NULL;
