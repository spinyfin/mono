SELECT COALESCE(MAX(n), 0)
FROM (
    SELECT COUNT(*) AS n
    FROM worker_proposals
    WHERE kind IN ('blocked', 'effort_escalation')
    GROUP BY execution_id
);
