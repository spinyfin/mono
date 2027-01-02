/// Grows the seeded rows to production payload sizes and adds the history
/// tables the board fixture leaves empty.
pub(super) const PAYLOAD_SQL: &str = r#"
CREATE TEMP TABLE fill AS SELECT printf('%.1000c', 'x') AS k1;
INSERT INTO worker_proposals(id, execution_id, work_item_id, kind, payload_json, idempotency_key, state, created_at,
                             decided_at)
SELECT 'prop_' || e.id, e.id, e.work_item_id,
       CASE WHEN e.kind = 'pr_review' THEN 'review_verdict' ELSE 'run_done' END,
       CASE WHEN e.kind = 'pr_review' THEN '{"findings":"' || k1 || k1 || k1 || k1 || k1 || k1 || '"}'
            ELSE '{"summary":"' || k1 || '"}' END,
       'idem_' || e.id, 'applied', e.created_at, e.created_at
FROM work_executions e, fill;
UPDATE worker_proposals SET state = 'proposed', decided_at = NULL
WHERE kind = 'review_verdict' AND rowid % 2000 = 7;
UPDATE work_executions SET driver_runtime_state = '{"session":"' || substr((SELECT k1 FROM fill), 1, 280) || '"}';
UPDATE work_executions SET pr_body_before = (SELECT k1 || k1 || k1 FROM fill) WHERE kind LIKE '%implementation';
UPDATE work_runs SET result_summary = (SELECT substr(k1, 1, 800) FROM fill),
                     tmux_pane_observation = (SELECT substr(k1, 1, 500) FROM fill);
UPDATE tasks SET description = description || (SELECT k1 || k1 || k1 || k1 || k1 || k1 FROM fill) WHERE rowid % 3 = 0;
UPDATE work_runs SET host_id = 'anaplian', remote_pid = 1000 + rowid
WHERE execution_id IN (SELECT id FROM work_executions WHERE status IN ('completed', 'failed'));
UPDATE work_runs SET host_id = 'anaplian', remote_pid = 2000 + rowid
WHERE execution_id IN (SELECT id FROM work_executions WHERE status = 'running');
UPDATE work_executions SET cube_lease_id = 'lease_' || id
WHERE id IN (
    SELECT id FROM work_executions
    WHERE status = 'completed' AND id IN (SELECT execution_id FROM work_runs WHERE host_id = 'anaplian')
    LIMIT 3
);
UPDATE work_runs SET persona_lease_active = 1, persona = 'Data' || rowid
WHERE execution_id IN (SELECT id FROM work_executions WHERE cube_lease_id IS NOT NULL);
WITH RECURSIVE s(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM s WHERE n < 1999)
INSERT INTO work_comments(id, artifact_kind, artifact_id, doc_version, anchor_json, body, author, status,
                          plain_text_projection_version, created_at, updated_at)
SELECT printf('cmt_%05d', n), 'pr_doc', 'doc' || (n % 300), 'v1', '{}', (SELECT k1 FROM fill), 'human', 'resolved', 1,
       '1760000000', '1760000000' FROM s;
WITH RECURSIVE g(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM g WHERE n < 499)
INSERT INTO pr_review_guide_source_series(id, root_task_id, canonical_pr_url, created_at, updated_at)
SELECT printf('gser_%04d', n), printf('task_g_%04d', n), printf('https://github.com/o/r/pull/%d', n + 1),
       '1760000000', '1760000000' FROM g;
WITH RECURSIVE g(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM g WHERE n < 499)
INSERT INTO pr_review_guide_source_comparisons(id, series_id, observation_sequence, observed_base_sha, merge_base_sha,
                                               head_sha, trigger, packet_hash, complete, captured_at)
SELECT printf('gcmp_%04d', n), printf('gser_%04d', n), 1, 'base', 'base', printf('%040x', n), 'manual', 'hash', 1,
       CASE WHEN n % 5 = 0 THEN '1700000000' ELSE '1900000000' END FROM g;
WITH RECURSIVE g(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM g WHERE n < 499)
INSERT INTO pr_review_guide_attempts(id, series_id, comparison_id, request_epoch, ordinal, status, prompt_version, created_at)
SELECT printf('gatt_%04d', n), printf('gser_%04d', n), printf('gcmp_%04d', n), 1, 1, 'succeeded', 'v1',
       CASE WHEN n % 5 = 0 THEN '1700000000' ELSE '1900000000' END FROM g;
WITH RECURSIVE g(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM g WHERE n < 499)
INSERT INTO pr_review_guide_versions(id, series_id, comparison_id, attempt_id, markdown, raw_output, content_hash,
                                     prompt_version, generated_at)
SELECT printf('gver_%04d', n), printf('gser_%04d', n), printf('gcmp_%04d', n), printf('gatt_%04d', n),
       'md', 'raw', 'ch', 'v1', CASE WHEN n % 5 = 0 THEN '1700000000' ELSE '1900000000' END FROM g;
WITH RECURSIVE g(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 499)
INSERT INTO pr_review_guide_updates(attempt_id, previous_version_id)
SELECT printf('gatt_%04d', n), printf('gver_%04d', n - 1) FROM g;
-- Production-size coordinator session: 10,000 facts across 50 hours (200/hr)
-- plus 200 completed historical slices to verify partial-index and
-- bucket-scoped incremental sync stay well within the read budget.
INSERT INTO coordinator_usage_capture_state(
    session_id, gap, legacy_slices, spawn_token, launched_model, source, driver, host_id
) VALUES (
    'coord_sess_live', NULL, NULL, 'tok_live', 'opus', 'claude_transcript', 'claude', 'local'
);
WITH RECURSIVE f(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM f WHERE n < 9999)
INSERT INTO coordinator_usage_facts(
    session_id, fact_id, bucket_start_epoch_s, model_key, model,
    assistant_message_id, first_event_at, last_event_at,
    input_tokens, output_tokens, cache_creation_tokens,
    cache_creation_5m_tokens, cache_creation_1h_tokens,
    cache_read_tokens, rounds, agent_active_ms, usage_unavailable, source_missing
)
SELECT 'coord_sess_live',
       printf('message:m_%05d', n),
       1795600800 + (n / 200) * 3600,
       'claude-opus-4-6',
       'claude-opus-4-6',
       NULL,
       1795600800 + (n / 200) * 3600 + (n % 200),
       1795600800 + (n / 200) * 3600 + (n % 200),
       100, 20, 10, 10, 0, 500, 1, NULL, NULL, 0
FROM f;
WITH RECURSIVE h(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM h WHERE n < 49)
INSERT INTO coordinator_usage_slices(
    id, session_id, spawn_token, source, driver, launched_model, host_id, status,
    bucket_start_epoch_s, first_event_at, last_event_at, model_key, model,
    input_tokens, output_tokens, cache_creation_tokens, cache_creation_5m_tokens,
    cache_creation_1h_tokens, cache_read_tokens, rounds, agent_active_ms,
    usage_unavailable, updated_at
)
SELECT printf('coord_live_h_%02d', n), 'coord_sess_live', 'tok_live', 'claude_transcript', 'claude',
       'opus', 'local', 'active', 1795600800 + n * 3600, 1795600800 + n * 3600,
       1795600800 + n * 3600 + 199, 'claude-opus-4-6', 'claude-opus-4-6',
       20000, 4000, 2000, 2000, 0, 100000, 200, NULL, NULL, 1795800000
FROM h;
WITH RECURSIVE c(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM c WHERE n < 199)
INSERT INTO coordinator_usage_slices(
    id, session_id, spawn_token, source, driver, launched_model, host_id, status,
    bucket_start_epoch_s, first_event_at, last_event_at, model_key, model,
    input_tokens, output_tokens, cache_creation_tokens, cache_creation_5m_tokens,
    cache_creation_1h_tokens, cache_read_tokens, rounds, agent_active_ms,
    usage_unavailable, updated_at
)
SELECT printf('coord_hist_%03d', n), printf('coord_sess_hist_%02d', n / 10), 'tok_old',
       'claude_transcript', 'claude', 'opus', 'local', 'completed',
       1790000000 + n * 3600, 1790000000 + n * 3600, 1790000000 + n * 3600 + 100,
       'claude-opus-4-6', 'claude-opus-4-6', 1000, 100, 0, 0, 0, 5000, 5, NULL, NULL, 1790000000
FROM c;
DROP TABLE fill;
"#;
