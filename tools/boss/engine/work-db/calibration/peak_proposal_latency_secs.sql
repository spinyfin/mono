SELECT COALESCE(MAX(CAST(decided_at AS INTEGER) - CAST(created_at AS INTEGER)), 0)
FROM worker_proposals
WHERE kind IN ('blocked', 'effort_escalation')
  AND decided_at IS NOT NULL
  AND CAST(decided_at AS INTEGER) >= CAST(created_at AS INTEGER);
