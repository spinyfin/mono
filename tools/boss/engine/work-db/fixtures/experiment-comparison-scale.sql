-- Write-seeding fixture: apply after token-usage-seed.sql to an isolated, migrated
-- test database only (it inserts rows and runs ANALYZE; never run it on a snapshot).
-- 5,000 experiment families and 5,000 non-family tasks (each with a CI repair,
-- executions and runs) spread over 365 days: 35,000 executions, 70,000 runs.
-- Sized so the former cross-table fallback-count query takes tens of seconds,
-- the order of a long-lived production database.

BEGIN;
CREATE TEMP TABLE scale_ids AS
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
SELECT i, CAST(1796700000 - (i % 365)*86400 AS TEXT) AS at FROM n;
INSERT INTO tasks(id, product_id, kind, name, status, created_at, updated_at, pr_url)
SELECT 'scale-root-'||i, 'prod_seed_boss', 'chore', 'Scale family', 'done', at, at,
       'https://github.com/example/boss/pull/'||i FROM scale_ids;
INSERT INTO tasks(id, product_id, kind, name, status, created_at, updated_at, parent_task_id, created_via)
SELECT 'scale-rev-'||i, 'prod_seed_boss', 'revision', 'Scale revision', 'done', at, at,
       'scale-root-'||i, 'ci-fix:scale' FROM scale_ids;
INSERT INTO pr_family_outcomes(work_item_id, opened_at, first_driver, merged_at)
SELECT 'scale-root-'||i, at, 'claude', CAST(at+3600 AS TEXT) FROM scale_ids;
INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, started_at,
                            driver, model, experiment_arms, owner_task_id)
SELECT 'scale-exec-'||i||'-'||k, CASE k WHEN 1 THEN 'scale-rev-'||i
           WHEN 3 THEN 'scale-comparison-'||i ELSE 'scale-root-'||i END,
       CASE k WHEN 2 THEN 'pr_review' WHEN 3 THEN 'pr_review_guide' ELSE 'chore_implementation' END,
       'completed', 'https://github.com/example/boss', at, at, 'claude', 'opus',
       json_object('claude_lean_environment_v2', CASE i%2 WHEN 0 THEN 'control' ELSE 'treatment' END,
                   'ci_fix_detailed_brief', 'treatment'),
       CASE k WHEN 3 THEN 'scale-root-'||i END
FROM scale_ids CROSS JOIN (SELECT 0 k UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3);
INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at, finished_at,
                      input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens)
SELECT 'scale-run-'||e.id||'-'||k, e.id, 'scale', 'completed', e.created_at, e.created_at,
       CAST(e.created_at+600 AS TEXT), 1000, 2000, 3000, 4000
FROM work_executions e CROSS JOIN (SELECT 0 k UNION ALL SELECT 1)
WHERE e.id LIKE 'scale-exec-%';
INSERT INTO ci_remediations(id, product_id, work_item_id, pr_url, pr_number, head_branch,
                            head_sha_at_trigger, attempt_kind, consumes_budget, failed_checks,
                            status, created_at, revision_task_id, failure_detail)
SELECT 'scale-ci-'||i, 'prod_seed_boss', 'scale-root-'||i, 'https://github.com/example/boss/pull/'||i,
       i, 'scale', 'head', 'fix', 1, '[]', 'completed', at, 'scale-rev-'||i, '{"ok":false}'
FROM scale_ids;
-- Non-family history: tasks with no experiment arms, each with CI repairs, so
-- queries that scan tasks or repairs pay for the whole database, not the families.
CREATE TEMP TABLE noise_ids AS
WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
SELECT i, CAST(1796700000 - (i % 365)*86400 AS TEXT) AS at FROM n;
INSERT INTO tasks(id, product_id, kind, name, status, created_at, updated_at, pr_url)
SELECT 'noise-task-'||i, 'prod_seed_boss', 'chore', 'Noise task', 'done', at, at,
       'https://github.com/example/boss/pull/'||(100000+i) FROM noise_ids;
INSERT INTO work_executions(id, work_item_id, kind, status, repo_remote_url, created_at, started_at, driver, model)
SELECT 'noise-exec-'||i||'-'||k, 'noise-task-'||i, 'chore_implementation', 'completed',
       'https://github.com/example/boss', at, at, 'claude', 'opus'
FROM noise_ids CROSS JOIN (SELECT 0 k UNION ALL SELECT 1 UNION ALL SELECT 2);
INSERT INTO work_runs(id, execution_id, agent_id, status, created_at, started_at, finished_at,
                      input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens)
SELECT 'noise-run-'||e.id||'-'||k, e.id, 'scale', 'completed', e.created_at, e.created_at,
       CAST(e.created_at+600 AS TEXT), 1000, 2000, 3000, 4000
FROM work_executions e CROSS JOIN (SELECT 0 k UNION ALL SELECT 1)
WHERE e.id LIKE 'noise-exec-%';
INSERT INTO ci_remediations(id, product_id, work_item_id, pr_url, pr_number, head_branch,
                            head_sha_at_trigger, attempt_kind, consumes_budget, failed_checks,
                            status, created_at, revision_task_id, failure_detail)
SELECT 'noise-ci-'||i||'-'||k, 'prod_seed_boss', 'noise-task-'||i, 'https://github.com/example/boss/pull/'||(100000+i),
       100000+i, 'noise', 'head-'||k, 'fix', 1, '[]', 'completed', at, NULL, '{"ok":false}'
FROM noise_ids CROSS JOIN (SELECT 0 k);
COMMIT;
ANALYZE;
