WITH RECURSIVE walk(task_id, current_id, kind, parent_task_id, depth) AS (
    SELECT t.id, t.id, t.kind, t.parent_task_id, 0
    FROM tasks t
    UNION ALL
    SELECT walk.task_id, parent.id, parent.kind, parent.parent_task_id, walk.depth + 1
    FROM walk
    JOIN tasks parent ON parent.id = walk.parent_task_id
    WHERE walk.kind = 'revision' AND walk.depth < 63
),
roots AS (
    SELECT w.task_id, w.current_id AS cycle_root_id
    FROM walk w
    WHERE w.depth = (
        SELECT MAX(w2.depth) FROM walk w2 WHERE w2.task_id = w.task_id
    )
),
resets AS (
    SELECT
        COALESCE(r.cycle_root_id, e.work_item_id) AS cycle_root_id,
        CAST(e.finished_at AS INTEGER) AS ts
    FROM work_executions e
    LEFT JOIN roots r ON r.task_id = e.work_item_id
    WHERE e.status = 'completed'
      AND (
          e.run_done_outcome = 'delivered'
          OR (e.run_done_outcome IS NULL AND e.pr_url IS NOT NULL AND e.pr_url != '')
      )
      AND e.finished_at IS NOT NULL
    UNION ALL
    SELECT
        COALESCE(r.cycle_root_id, a.work_item_id) AS cycle_root_id,
        CAST(a.changed_at AS INTEGER) AS ts
    FROM task_status_audit a
    LEFT JOIN roots r ON r.task_id = a.work_item_id
    WHERE a.property = 'status'
      AND a.new_value = 'done'
),
rounds AS (
    SELECT
        COALESCE(r.cycle_root_id, q.work_item_id) AS cycle_root_id,
        CAST(q.created_at AS INTEGER) AS ts
    FROM operator_questions q
    LEFT JOIN roots r ON r.task_id = q.work_item_id
    WHERE q.status IN ('open', 'answered', 'pending_gatekeeper')
),
bucketed AS (
    SELECT
        rd.cycle_root_id,
        (
            SELECT COUNT(*)
            FROM resets rs
            WHERE rs.cycle_root_id = rd.cycle_root_id
              AND rs.ts < rd.ts
        ) AS delivery_epoch
    FROM rounds rd
)
SELECT COALESCE(MAX(n), 0)
FROM (
    SELECT COUNT(*) AS n
    FROM bucketed
    GROUP BY cycle_root_id, delivery_epoch
);
