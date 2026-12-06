WITH signals AS (
    SELECT
        work_item_id,
        CAST(created_at AS INTEGER) AS ts
    FROM operator_questions
    UNION ALL
    SELECT
        COALESCE(p.work_item_id, e.work_item_id) AS work_item_id,
        CAST(p.created_at AS INTEGER) AS ts
    FROM worker_proposals p
    LEFT JOIN work_executions e ON e.id = p.execution_id
    WHERE COALESCE(p.work_item_id, e.work_item_id) IS NOT NULL
      AND (
          p.kind IN ('blocked', 'effort_escalation')
          OR (
              p.kind = 'run_done'
              AND json_extract(p.payload_json, '$.outcome') = 'blocked'
              AND json_extract(p.payload_json, '$.question') IS NULL
          )
      )
)
SELECT COALESCE(MAX(window_count), 0)
FROM (
    SELECT (
        SELECT COUNT(*)
        FROM signals b
        WHERE b.work_item_id = a.work_item_id
          AND b.ts > a.ts - 3600
          AND b.ts <= a.ts
    ) AS window_count
    FROM signals a
);
