# Manual checks for the Bedrock OpenCode trial

The route trial has no automated readout, sample-ratio check, or auto-pause.
The owner reviews these queries and the linked run artifacts before applying
the [graduation gates](driver-traffic-and-api-key-settings.md#graduation-gates-before-retiring-codexproviderbedrock).
If evidence is missing, the gate is unproven. Disable enrolment with
`bossctl flags set bedrock_opencode_trial_5pct false` when a gate fails.

Run the following SQL in one SQLite session against an owner-provided database
snapshot, opened read-only. All views are temporary. Allocation is not proof of
launch: `model` is recorded on successful spawn, so queued decisions are excluded.
Treatment includes overflow and held-candidate fallback; compare outcomes by
assigned arm, and inspect actual Bedrock exposure separately. The snapshot is
mutable until launch and is not a durable enrolment ledger.

```sql
CREATE TEMP VIEW trial_roots AS
WITH RECURSIVE walk(task_id, root_id, kind, parent_id, depth) AS (
  SELECT id, id, kind, parent_task_id, 0 FROM tasks
  UNION ALL
  SELECT w.task_id, p.id, p.kind, p.parent_task_id, w.depth + 1
  FROM walk w JOIN tasks p ON p.id = w.parent_id
  WHERE w.kind = 'revision' AND w.depth < 63
)
SELECT task_id, root_id FROM walk w
WHERE depth = (SELECT MAX(depth) FROM walk w2 WHERE w2.task_id = w.task_id);

CREATE TEMP VIEW trial_launches AS
SELECT e.*, roots.root_id,
       json_extract(d.split_at_decision, '$.trial_arm') AS arm
FROM execution_driver_decisions d
JOIN work_executions e ON e.id = d.execution_id
JOIN trial_roots roots ON roots.task_id = e.work_item_id
WHERE json_extract(d.split_at_decision, '$.trial_key') = 'bedrock_opencode_trial_5pct'
  AND e.model IS NOT NULL AND e.model != '';

CREATE TEMP VIEW trial_families AS
SELECT root_id, MIN(arm) AS arm, COUNT(DISTINCT arm) AS arm_count,
       MIN(CAST(COALESCE(started_at, created_at) AS INTEGER)) AS enrolled_at,
       MAX(driver = 'bedrock') AS reached_bedrock
FROM trial_launches GROUP BY root_id;

-- Sample ratio: each family once, including overflow in its assigned arm.
-- Expected treatment fraction is 0.05, not 0.5. Investigate mixed stamps.
SELECT arm, COUNT(*) AS families, SUM(arm_count != 1) AS mixed_stamps,
       SUM(reached_bedrock) AS actual_bedrock_families,
       1.0 * COUNT(*) / (SELECT COUNT(*) FROM trial_families) AS observed_share
FROM trial_families GROUP BY arm;

-- Gate 1: every launched Bedrock run, including failed attempts/retries.
-- Inspect error_text and throttle-events.jsonl to classify actual aborts;
-- a recovered 429 is not an abort. Missing run rows are missing evidence.
SELECT e.arm, e.id AS execution_id, r.id AS run_id, r.status, r.error_text,
       r.transcript_path,
       json_extract(e.driver_runtime_state, '$.journal_path') AS journal_path
FROM trial_launches e LEFT JOIN work_runs r ON r.execution_id = e.id
WHERE e.driver = 'bedrock';

-- Gate 2: family outcomes, first-head CI, and revisions per merged PR.
-- Mid-life enrolments cannot use this ledger's pre-enrolment first CI.
CREATE TEMP VIEW trial_quality AS
SELECT f.*, t.status AS root_status, t.pr_url,
       o.work_item_id IS NOT NULL AS has_outcome_ledger,
       CAST(o.opened_at AS INTEGER) < f.enrolled_at AS midlife_enrolment,
       o.first_ci, o.merged_at,
       (SELECT COUNT(*) FROM tasks rev JOIN trial_roots roots ON roots.task_id = rev.id
        WHERE roots.root_id = f.root_id AND rev.kind = 'revision'
          AND CAST(rev.created_at AS INTEGER) >= f.enrolled_at
          AND CAST(rev.created_at AS INTEGER) <= CAST(o.merged_at AS INTEGER)
       ) AS revisions_to_merge
FROM trial_families f JOIN tasks t ON t.id = f.root_id
LEFT JOIN pr_family_outcomes o ON o.work_item_id = f.root_id;

SELECT * FROM trial_quality ORDER BY arm, enrolled_at;
SELECT arm, COUNT(*) AS launched_families,
       SUM(root_status = 'done') AS completed_families,
       SUM(root_status = 'done' AND reached_bedrock) AS completed_bedrock_families,
       SUM(NOT has_outcome_ledger) AS missing_ledger,
       SUM(midlife_enrolment) AS midlife_families,
       SUM(first_ci IS NULL) AS unknown_first_ci,
       100.0 * SUM(merged_at IS NOT NULL) / COUNT(*) AS merge_percent,
       100.0 * SUM(first_ci = 'success') / NULLIF(COUNT(first_ci), 0) AS first_ci_percent,
       AVG(CASE WHEN merged_at IS NOT NULL THEN revisions_to_merge END) AS revisions_per_merge
FROM trial_quality WHERE arm_count = 1 AND midlife_enrolment = 0
GROUP BY arm;

-- Gate 3: completed Bedrock runs must have all four token classes.
-- NULL is unmeasured, never zero. USD below uses the qualified Ergo rates
-- (per million: input 1, output 3, cache write 1.25, cache read 0.03).
SELECT e.arm, r.id AS run_id, r.model, r.input_tokens, r.output_tokens,
       r.cache_creation_tokens, r.cache_read_tokens, r.usage_unavailable,
       CASE WHEN r.model = 'global.amazon.ergo-1.0' THEN
         (r.input_tokens + 3.0*r.output_tokens + 1.25*r.cache_creation_tokens
          + 0.03*r.cache_read_tokens) / 1000000.0 END AS estimated_usd
FROM trial_launches e JOIN work_runs r ON r.execution_id = e.id
WHERE e.driver = 'bedrock' AND r.finished_at IS NOT NULL;

-- Aggregate prompt-cache share for multi-turn runs; check missing counts
-- above first, because SUM ignores NULL. Reconcile USD with Token Usage.
SELECT 100.0 * SUM(r.cache_read_tokens) /
       NULLIF(SUM(r.input_tokens + r.cache_creation_tokens + r.cache_read_tokens), 0)
         AS multi_turn_cache_read_percent
FROM trial_launches e JOIN work_runs r ON r.execution_id = e.id
WHERE e.driver = 'bedrock' AND r.finished_at IS NOT NULL AND r.rounds > 1;

-- Gate 4: enumerate root and subagent transcript evidence for manual audit.
SELECT e.id AS execution_id, r.id AS run_id, r.transcript_path,
       json_extract(e.driver_runtime_state, '$.journal_path') AS journal_path,
       json_extract(e.driver_runtime_state, '$.opencode_home') AS opencode_home
FROM trial_launches e JOIN work_runs r ON r.execution_id = e.id
WHERE e.driver = 'bedrock';
```

Review the raw quality rows as well as aggregates. Report missing ledgers,
unknown CI, mixed arms, mid-life enrolments and still-open families separately;
do not call their exclusion a passing result. Compare cohorts with similar
observation time and work type. At least 20 completed families that actually
reached Bedrock and 15 mature controls are required; 40 total enrolments is an
inspection point, not enough evidence for graduation at a 5% treatment share.
Merge rate must be at least 85% and within 5 percentage points of control;
first-head CI must reach 80%. Compare revisions per merge with the standing
experiment guardrail policy before making a decision.

For accounting, require every completed run's four counts and USD estimate to
be present, reconcile them with Token Usage, and require at least 90% aggregate
cache-read share on multi-turn runs. Missing telemetry prevents graduation.

SQL cannot prove that a secret never leaked or that every tool was guarded.
Use the final query to inspect ACP journals and the corresponding OpenCode
root and task-subagent transcripts, tool outcomes, and provisioned guard policy.
Check attempted protected reads were denied and tool environments lacked the
bearer token; never paste credentials into queries, logs, or review evidence.
Missing transcripts or unobserved guard coverage leave this gate unproven.
The packaged acceptance test exercises these boundaries with a fake token;
its passing result does not certify production history.
