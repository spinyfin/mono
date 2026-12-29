CREATE TABLE operator_question_links (
            id TEXT PRIMARY KEY,
            canonical_question_id TEXT NOT NULL REFERENCES operator_questions(id),
            work_item_id TEXT NOT NULL REFERENCES tasks(id),
            execution_id TEXT NOT NULL,
            proposal_id TEXT NOT NULL,
            question_json TEXT,
            status TEXT NOT NULL CHECK (status IN ('open', 'answered', 'withdrawn')),
            created_at TEXT NOT NULL,
            resolved_at TEXT,
            withdrawn_reason TEXT
        );

CREATE UNIQUE INDEX operator_question_links_one_open_per_item
            ON operator_question_links(work_item_id) WHERE status = 'open';

CREATE INDEX operator_question_links_by_canonical
            ON operator_question_links(canonical_question_id, status);

CREATE TRIGGER operator_question_links_task_override
        AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
        WHEN NEW.deleted_at IS NOT OLD.deleted_at
          OR NEW.status IS NOT OLD.status
          OR NEW.blocked_reason IS NOT OLD.blocked_reason
        BEGIN
            UPDATE operator_question_links
            SET status = 'withdrawn', withdrawn_reason = CASE
                WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                WHEN NEW.status != 'blocked' THEN 'status_edited'
                ELSE 'reason_edited' END
            WHERE work_item_id = NEW.id AND status = 'open'
              AND (NEW.deleted_at IS NOT NULL
                OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                    AND NEW.blocked_reason IS NOT 'awaiting_operator_answer'));
        END;

CREATE TABLE ci_repair_outcomes (
            attempt_id        TEXT PRIMARY KEY,
            work_item_id      TEXT NOT NULL,
            revision_task_id  TEXT,
            attempt_kind      TEXT NOT NULL,
            exclusion         TEXT,
            original_head     TEXT,
            repair_head       TEXT,
            ci_result         TEXT,
            ci_in_flight      INTEGER NOT NULL DEFAULT 0,
            bandaid           TEXT NOT NULL,
            elapsed_ms        INTEGER,
            created_at        TEXT NOT NULL,
            updated_at        TEXT NOT NULL
         );

CREATE INDEX ci_repair_outcomes_item_head
            ON ci_repair_outcomes (work_item_id, repair_head);

CREATE TABLE ci_head_first_observations (
            work_item_id      TEXT NOT NULL,
            head_sha          TEXT NOT NULL,
            ci_result         TEXT,
            ci_in_flight      INTEGER NOT NULL DEFAULT 0,
            updated_at        TEXT NOT NULL,
            PRIMARY KEY (work_item_id, head_sha)
         );

CREATE TABLE question_promotion_notifications (work_item_id TEXT PRIMARY KEY);

CREATE TRIGGER question_link_repoint AFTER UPDATE OF canonical_question_id ON operator_question_links
         WHEN NEW.canonical_question_id IS NOT OLD.canonical_question_id AND NEW.status = 'open'
         BEGIN
             INSERT OR IGNORE INTO question_promotion_notifications VALUES (NEW.work_item_id);
         END;

CREATE TABLE worker_launch_evidence (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            run_id TEXT,
            driver TEXT NOT NULL,
            model TEXT NOT NULL,
            transport TEXT NOT NULL,
            created_at TEXT NOT NULL,
            prompt TEXT,
            prompt_bytes INTEGER NOT NULL,
            arms TEXT,
            applications TEXT NOT NULL,
            prompt_pruned_at TEXT,
            instruction_payload TEXT,
            instruction_payloads TEXT,
            experiment_directives TEXT,
            launch_options TEXT
        );

CREATE INDEX worker_launch_evidence_execution ON worker_launch_evidence(execution_id, id);

CREATE TRIGGER tasks_pr_head_observation_generation
                    AFTER UPDATE OF pr_head_sha, ci_required_state, pr_status_observed_at ON tasks
                    BEGIN
                        UPDATE tasks SET pr_head_observation_generation = pr_head_observation_generation + 1
                        WHERE id = NEW.id;
                    END;

CREATE TABLE merge_intent_review_attempts (
        intent_id TEXT NOT NULL, head_sha TEXT NOT NULL, attempts INTEGER NOT NULL,
        last_attempt INTEGER NOT NULL, error_class TEXT, detail TEXT,
        PRIMARY KEY(intent_id, head_sha));

CREATE TABLE run_provider_credits (
    run_id      TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
    session_id  TEXT NOT NULL CHECK (session_id <> ''),
    turn_id     TEXT NOT NULL DEFAULT '',
    portion     TEXT NOT NULL CHECK (portion IN ('main', 'auxiliary', 'delegated')),
    amount      REAL NOT NULL CHECK (amount >= 0),
    unit        TEXT NOT NULL,
    source      TEXT NOT NULL,
    cli_version TEXT,
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (run_id, session_id, turn_id, portion)
) WITHOUT ROWID;

CREATE TABLE merge_intent_audit_cursor (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            audit_id INTEGER NOT NULL
         );

CREATE INDEX merge_intent_audit_pending ON task_status_audit(id)
            WHERE property = 'merge_intent';

CREATE TABLE gatekeeper_events (
    id                       TEXT PRIMARY KEY,
    work_item_id             TEXT NOT NULL,
    product_id               TEXT NOT NULL,
    execution_id             TEXT NOT NULL,
    proposal_id              TEXT,
    operator_question_id     TEXT,
    trigger_kind             TEXT NOT NULL,
    original_payload_json    TEXT NOT NULL,
    task_snapshot_updated_at TEXT NOT NULL,
    task_description_sha256  TEXT NOT NULL,
    state                    TEXT NOT NULL CHECK (state IN ('queued', 'evaluating', 'resolved', 'passthrough')),
    disposition              TEXT,
    decision_summary         TEXT,
    result_question_id       TEXT,
    coordinator_spawn_token  TEXT,
    created_at               TEXT NOT NULL,
    started_at               TEXT,
    resolved_at              TEXT
, evaluation_attempts INTEGER NOT NULL DEFAULT 0);

CREATE UNIQUE INDEX gatekeeper_events_one_active_per_item
    ON gatekeeper_events(work_item_id) WHERE state IN ('queued', 'evaluating');

CREATE INDEX gatekeeper_events_by_product_time
    ON gatekeeper_events(product_id, created_at DESC);

CREATE TABLE gatekeeper_actions (
    id                  TEXT PRIMARY KEY,
    gatekeeper_event_id TEXT NOT NULL REFERENCES gatekeeper_events(id),
    action_kind         TEXT NOT NULL,
    target_id           TEXT NOT NULL,
    detail_json         TEXT NOT NULL,
    created_at          TEXT NOT NULL
);

CREATE INDEX gatekeeper_actions_by_event
    ON gatekeeper_actions(gatekeeper_event_id, created_at);

CREATE TABLE "operator_questions" (
            id TEXT PRIMARY KEY,
            work_item_id TEXT NOT NULL,
            execution_id TEXT,
            proposal_id TEXT,
            question_json TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('pending_gatekeeper', 'open', 'answered', 'withdrawn')),
            answer_json TEXT,
            answered_by TEXT,
            answered_at TEXT,
            withdrawn_reason TEXT,
            created_at TEXT NOT NULL,
            stuck_classification TEXT NOT NULL DEFAULT 'unknown_legacy',
            conflict_resolution_id TEXT,
            dismissal_json TEXT,
            supersede_close_json TEXT,
            original_question_json TEXT,
            gatekeeper_event_id TEXT REFERENCES gatekeeper_events(id),
            complete_item_on_yes INTEGER NOT NULL DEFAULT 0
        , question_kind TEXT NOT NULL DEFAULT 'worker', withdrawn_at TEXT, ci_rerun_json TEXT);

CREATE INDEX operator_questions_by_item
            ON operator_questions(work_item_id, created_at);

CREATE TRIGGER question_promotion_insert AFTER INSERT ON operator_questions
         WHEN NEW.id LIKE 'oq_prom_%'
         BEGIN
             INSERT OR IGNORE INTO question_promotion_notifications VALUES (NEW.work_item_id);
         END;

CREATE TABLE gatekeeper_mutation_context (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            event_id TEXT NOT NULL REFERENCES gatekeeper_events(id)
        );

CREATE TABLE gatekeeper_event_operator_edits (
            gatekeeper_event_id TEXT NOT NULL REFERENCES gatekeeper_events(id),
            work_item_id TEXT NOT NULL,
            PRIMARY KEY (gatekeeper_event_id, work_item_id)
        );

CREATE TRIGGER gatekeeper_operator_question_edit
         AFTER UPDATE OF status ON operator_questions
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND OLD.status IS NOT NEW.status
           AND (
             NEW.answered_by IN ('human', 'boss')
             OR (NEW.status = 'withdrawn' AND NEW.withdrawn_reason = 'dismissed')
             OR EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
           )
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (
               work_item_id = NEW.work_item_id
               OR (NEW.gatekeeper_event_id IS NOT NULL AND id = NEW.gatekeeper_event_id)
               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.work_item_id)
             );
         END;

CREATE TRIGGER gatekeeper_operator_dep_delete
         AFTER DELETE ON work_item_dependencies
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (
               work_item_id IN (OLD.dependent_id, OLD.prerequisite_id)
               OR id IN (
                 SELECT gatekeeper_event_id FROM gatekeeper_actions
                 WHERE target_id IN (OLD.dependent_id, OLD.prerequisite_id)
               )
             );
         END;

CREATE TRIGGER gatekeeper_superseded_pending_question
         AFTER UPDATE OF disposition ON gatekeeper_events
         WHEN NEW.disposition = 'superseded_by_operator' AND OLD.disposition IS NOT NEW.disposition
         BEGIN
           UPDATE operator_questions SET status = 'open'
           WHERE gatekeeper_event_id = NEW.id AND status = 'pending_gatekeeper'
             AND EXISTS (SELECT 1 FROM tasks WHERE id = NEW.work_item_id AND status = 'blocked'
                         AND blocked_reason = 'awaiting_gatekeeper' AND deleted_at IS NULL);
           UPDATE tasks SET blocked_reason = CASE
             WHEN EXISTS (SELECT 1 FROM operator_questions WHERE gatekeeper_event_id = NEW.id AND status = 'open')
             THEN 'awaiting_operator_answer' ELSE 'worker_failed' END
           WHERE id = NEW.work_item_id AND status = 'blocked' AND blocked_reason = 'awaiting_gatekeeper'
             AND deleted_at IS NULL;
         END;

CREATE TABLE execution_declared_waits (
            id TEXT PRIMARY KEY NOT NULL,
            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            generation INTEGER NOT NULL CHECK (generation >= 1),
            proposal_id TEXT,
            reason TEXT NOT NULL,
            waiting_on TEXT,
            declared_at INTEGER NOT NULL,
            expires_at INTEGER NOT NULL,
            granted_secs INTEGER NOT NULL CHECK (granted_secs > 0),
            declared_after_seq INTEGER,
            state TEXT NOT NULL CHECK (state IN ('active', 'renewed', 'cancelled', 'expired')),
            superseded_by_generation INTEGER,
            ended_at INTEGER,
            observed_expired_at INTEGER,
            end_reason TEXT,
            UNIQUE (execution_id, generation)
        );

CREATE UNIQUE INDEX execution_declared_waits_one_active_per_exec_idx
            ON execution_declared_waits(execution_id)
            WHERE state = 'active';

CREATE INDEX execution_declared_waits_active_expiry_idx
            ON execution_declared_waits(state, expires_at)
            WHERE state = 'active';

CREATE INDEX execution_declared_waits_execution_state_idx
            ON execution_declared_waits(execution_id, state, generation);

CREATE TABLE execution_guardrail_events (
            id TEXT PRIMARY KEY NOT NULL,
            event_key TEXT NOT NULL UNIQUE,
            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            event_kind TEXT NOT NULL CHECK (event_kind IN ('stale_reap', 'stale_reap_cleanup_failed', 'wait_expired')),
            occurred_at INTEGER NOT NULL,
            observed_at INTEGER NOT NULL,
            wait_id TEXT REFERENCES execution_declared_waits(id) ON DELETE SET NULL,
            wait_generation INTEGER,
            reap_path TEXT,
            cleanup_stage TEXT,
            detail TEXT,
            details_json TEXT
        );

CREATE INDEX execution_guardrail_events_execution_kind_idx
            ON execution_guardrail_events(execution_id, event_kind);

CREATE INDEX execution_guardrail_events_kind_occurred_idx
            ON execution_guardrail_events(event_kind, occurred_at);

CREATE INDEX gatekeeper_events_by_generation_state
        ON gatekeeper_events(coordinator_spawn_token, state) WHERE coordinator_spawn_token IS NOT NULL;

CREATE TABLE finding_decision_explanations (
            question_id TEXT PRIMARY KEY REFERENCES operator_questions(id) ON DELETE CASCADE,
            finished INTEGER NOT NULL DEFAULT 0,
            enqueued_at INTEGER NOT NULL
        );

CREATE INDEX pr_review_finding_identity_idx
         ON pr_review_finding_dispositions(pr_url, finding_id, finding_snapshot);

CREATE TABLE engine_host_sessions (
            id TEXT PRIMARY KEY NOT NULL,
            host_id TEXT NOT NULL,
            session_seq INTEGER NOT NULL DEFAULT 0,
            boot_id TEXT NOT NULL,
            machine_id TEXT,
            clock_pair TEXT NOT NULL,
            units TEXT NOT NULL DEFAULT 'ns',
            started_at_wall_unix_ms INTEGER NOT NULL,
            last_observed_wall_unix_ms INTEGER NOT NULL,
            last_observed_continuous_ns INTEGER NOT NULL,
            last_observed_awake_ns INTEGER NOT NULL,
            last_observed_read_uncertainty_ns INTEGER NOT NULL,
            shutdown_wall_unix_ms INTEGER,
            shutdown_continuous_ns INTEGER,
            shutdown_awake_ns INTEGER,
            shutdown_read_uncertainty_ns INTEGER,
            exit_kind TEXT NOT NULL CHECK (exit_kind IN ('live', 'orderly_shutdown', 'uncertain_exit'))
        );

CREATE UNIQUE INDEX engine_host_sessions_one_live_per_host_idx
            ON engine_host_sessions(host_id)
            WHERE exit_kind = 'live';

CREATE INDEX engine_host_sessions_host_started_idx
            ON engine_host_sessions(host_id, started_at_wall_unix_ms);

CREATE INDEX engine_host_sessions_host_seq_idx
            ON engine_host_sessions(host_id, session_seq DESC);

CREATE TABLE host_clock_samples (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES engine_host_sessions(id) ON DELETE CASCADE,
            host_id TEXT NOT NULL,
            boot_id TEXT NOT NULL,
            machine_id TEXT,
            clock_pair TEXT NOT NULL,
            units TEXT NOT NULL DEFAULT 'ns',
            wall_unix_ms INTEGER NOT NULL,
            continuous_ns INTEGER NOT NULL,
            awake_ns INTEGER NOT NULL,
            read_uncertainty_ns INTEGER NOT NULL,
            trigger TEXT NOT NULL CHECK (trigger IN (
                'startup', 'periodic', 'shutdown', 'execution_start', 'execution_end',
                'recovery', 'execution_recovery', 'execution_uncertain'
            )),
            execution_id TEXT
        );

CREATE INDEX host_clock_samples_host_wall_idx
            ON host_clock_samples(host_id, wall_unix_ms);

CREATE INDEX host_clock_samples_session_wall_idx
            ON host_clock_samples(session_id, wall_unix_ms);

CREATE TABLE host_suspension_brackets (
            id TEXT PRIMARY KEY NOT NULL,
            session_id TEXT NOT NULL REFERENCES engine_host_sessions(id) ON DELETE CASCADE,
            host_id TEXT NOT NULL,
            start_sample_id TEXT REFERENCES host_clock_samples(id) ON DELETE SET NULL,
            end_sample_id TEXT REFERENCES host_clock_samples(id) ON DELETE SET NULL,
            start_wall_unix_ms INTEGER NOT NULL,
            end_wall_unix_ms INTEGER NOT NULL,
            window_start_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN start_wall_unix_ms <= end_wall_unix_ms THEN start_wall_unix_ms
                    ELSE end_wall_unix_ms
                END
            ) STORED,
            window_end_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN start_wall_unix_ms >= end_wall_unix_ms THEN start_wall_unix_ms
                    ELSE end_wall_unix_ms
                END
            ) STORED,
            outcome TEXT NOT NULL CHECK (outcome IN ('measured', 'discontinuity')),
            clock_pair TEXT,
            units TEXT NOT NULL DEFAULT 'ns',
            continuous_delta_ns INTEGER,
            awake_delta_ns INTEGER,
            suspended_ns INTEGER,
            suspended_min_ns INTEGER,
            suspended_max_ns INTEGER,
            read_uncertainty_ns INTEGER,
            epoch_discontinuity INTEGER NOT NULL DEFAULT 0 CHECK (epoch_discontinuity IN (0, 1)),
            epoch_wall_delta_ms INTEGER,
            epoch_continuous_delta_ms INTEGER,
            epoch_skew_ms INTEGER,
            discontinuity_kind TEXT
        );

CREATE INDEX host_suspension_brackets_host_window_idx
            ON host_suspension_brackets(host_id, window_start_wall_unix_ms, window_end_wall_unix_ms);

CREATE TABLE engine_availability_intervals (
            id TEXT PRIMARY KEY NOT NULL,
            host_id TEXT NOT NULL,
            previous_session_id TEXT REFERENCES engine_host_sessions(id) ON DELETE SET NULL,
            next_session_id TEXT REFERENCES engine_host_sessions(id) ON DELETE SET NULL,
            kind TEXT NOT NULL CHECK (kind IN ('orderly_unavailable', 'uncertain_exit')),
            lower_bound_wall_unix_ms INTEGER NOT NULL,
            upper_bound_wall_unix_ms INTEGER NOT NULL,
            window_start_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN lower_bound_wall_unix_ms <= upper_bound_wall_unix_ms THEN lower_bound_wall_unix_ms
                    ELSE upper_bound_wall_unix_ms
                END
            ) STORED,
            window_end_wall_unix_ms INTEGER GENERATED ALWAYS AS (
                CASE
                    WHEN lower_bound_wall_unix_ms >= upper_bound_wall_unix_ms THEN lower_bound_wall_unix_ms
                    ELSE upper_bound_wall_unix_ms
                END
            ) STORED,
            confirmed INTEGER NOT NULL CHECK (confirmed IN (0, 1)),
            recovery_bracket_id TEXT REFERENCES host_suspension_brackets(id) ON DELETE SET NULL
        );

CREATE UNIQUE INDEX engine_availability_intervals_previous_session_idx
            ON engine_availability_intervals(previous_session_id)
            WHERE previous_session_id IS NOT NULL;

CREATE INDEX engine_availability_intervals_host_window_idx
            ON engine_availability_intervals(host_id, window_start_wall_unix_ms, window_end_wall_unix_ms);

CREATE INDEX work_executions_duration_window_idx ON work_executions(CAST(COALESCE(started_at, created_at) AS INTEGER));

CREATE TABLE ci_failure_classifications (
            id                  TEXT PRIMARY KEY,
            product_id          TEXT NOT NULL,
            work_item_id        TEXT NOT NULL,
            pr_url              TEXT NOT NULL,
            head_sha            TEXT NOT NULL,
            check_name          TEXT NOT NULL,
            build_id            TEXT,
            job_id              TEXT NOT NULL,
            host                TEXT,
            verdict             TEXT NOT NULL,
            decision            TEXT NOT NULL,
            matched_signature   TEXT,
            signal_label        TEXT,
            log_excerpt         TEXT,
            retry_job_id        TEXT,
            retry_source_job_id TEXT,
            prior_host          TEXT,
            retry_host          TEXT,
            retry_requested     INTEGER NOT NULL DEFAULT 0,
            same_host_retry     INTEGER NOT NULL DEFAULT 0,
            refunded_attempt_id TEXT,
            provider_url        TEXT,
            created_at          TEXT NOT NULL,
            UNIQUE (work_item_id, head_sha, job_id)
        );

CREATE INDEX idx_ci_failure_classifications_work_item
            ON ci_failure_classifications (work_item_id, created_at DESC, id DESC);

CREATE INDEX idx_ci_failure_classifications_job_id
            ON ci_failure_classifications (work_item_id, job_id);

CREATE TABLE work_item_file_count_allowances (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             work_item_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             files INTEGER NOT NULL,
             file_limit INTEGER NOT NULL,
             execution_id TEXT NOT NULL,
             recorded_at TEXT NOT NULL
         );

CREATE INDEX idx_work_item_file_count_allowances_work_item_id_id
             ON work_item_file_count_allowances (work_item_id, id DESC);

CREATE TRIGGER gatekeeper_question_withdrawn
         AFTER UPDATE OF status, gatekeeper_event_id ON operator_questions
         WHEN NEW.status = 'withdrawn'
           AND NEW.withdrawn_reason IS NOT 'gatekeeper_replaced'
           AND NEW.withdrawn_reason IS NOT 'dismissed'
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'question_withdrawn',
               decision_summary = 'question withdrawn: ' || COALESCE(NEW.withdrawn_reason, 'unknown reason'),
               resolved_at = strftime('%s', 'now')
           WHERE operator_question_id = NEW.id
             AND state IN ('queued', 'evaluating');
         END;

CREATE TRIGGER gatekeeper_operator_dep_insert
         AFTER INSERT ON work_item_dependencies
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (
               work_item_id IN (NEW.dependent_id, NEW.prerequisite_id)
               OR id IN (
                 SELECT gatekeeper_event_id FROM gatekeeper_actions
                 WHERE target_id IN (NEW.dependent_id, NEW.prerequisite_id)
               )
             )
             AND NOT EXISTS (
               SELECT 1 FROM operator_questions q
               WHERE q.id = gatekeeper_events.operator_question_id
                 AND q.work_item_id = NEW.dependent_id
                 AND q.status = 'pending_gatekeeper' AND NEW.relation = 'blocks'
                 AND json_extract(q.question_json, '$.answer_type.kind') = 'link_prerequisite_task'
                 AND json_extract(q.question_json, '$.answer_type.work_item_id') = NEW.prerequisite_id
             );
         END;

CREATE TABLE ci_coordinator_extra_attempts (
            id                  TEXT PRIMARY KEY,
            product_id          TEXT NOT NULL,
            work_item_id        TEXT NOT NULL,
            pr_url              TEXT NOT NULL,
            head_sha            TEXT NOT NULL,
            gatekeeper_event_id TEXT NOT NULL,
            granted             INTEGER NOT NULL,
            focus               TEXT,
            reason              TEXT NOT NULL,
            consumed_attempt_id TEXT,
            created_at          TEXT NOT NULL,
            UNIQUE (work_item_id, pr_url, head_sha)
        );

CREATE UNIQUE INDEX idx_ci_coordinator_one_granted_per_pr
            ON ci_coordinator_extra_attempts (work_item_id, pr_url)
            WHERE granted = 1;

CREATE TABLE auto_merge_decisions (
    id                      TEXT PRIMARY KEY,
    work_item_id            TEXT NOT NULL,
    pr_url                  TEXT NOT NULL,
    head_sha                TEXT NOT NULL,
    base_sha                TEXT,
    diff_digest             TEXT,
    policy_version          TEXT NOT NULL,
    policy_digest           TEXT NOT NULL,
    policy_bytes            TEXT NOT NULL,
    criterion_results_json  TEXT NOT NULL,
    verdict                 TEXT NOT NULL CHECK (verdict IN ('propose', 'decline', 'abstain')),
    category                TEXT,
    reason                  TEXT,
    evidence_refs_json      TEXT,
    evaluator_session_id    TEXT,
    evaluator_model         TEXT,
    prompt_version          TEXT,
    assessed_at             TEXT NOT NULL,
    mode                    TEXT NOT NULL CHECK (mode IN ('observe', 'enforce')),
    evidence_generation     INTEGER NOT NULL,
    created_at              TEXT NOT NULL
);

CREATE INDEX auto_merge_decisions_by_item
    ON auto_merge_decisions(work_item_id, assessed_at);

CREATE INDEX auto_merge_decisions_by_pr
    ON auto_merge_decisions(pr_url, assessed_at);

CREATE UNIQUE INDEX auto_merge_decisions_dedup
    ON auto_merge_decisions(pr_url, head_sha, policy_digest, evidence_generation);

CREATE TABLE auto_merge_decision_lifecycle (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    decision_id  TEXT NOT NULL REFERENCES auto_merge_decisions(id),
    event        TEXT NOT NULL,
    at           TEXT NOT NULL,
    reason       TEXT,
    intent_id    TEXT,
    detail       TEXT
);

CREATE INDEX auto_merge_lifecycle_by_decision
    ON auto_merge_decision_lifecycle(decision_id, id);

CREATE TABLE auto_merge_current (
    pr_url               TEXT PRIMARY KEY,
    decision_id          TEXT NOT NULL REFERENCES auto_merge_decisions(id),
    work_item_id         TEXT NOT NULL,
    status               TEXT NOT NULL,
    evidence_generation  INTEGER NOT NULL,
    policy_digest        TEXT NOT NULL,
    head_sha             TEXT NOT NULL,
    intent_id            TEXT,
    updated_at           TEXT NOT NULL
);

CREATE INDEX auto_merge_current_active
    ON auto_merge_current(work_item_id, evidence_generation)
    WHERE status IN ('proposed', 'accepted', 'armed');

CREATE INDEX auto_merge_current_by_decision
    ON auto_merge_current(decision_id);

CREATE TABLE auto_merge_controls (
    id          TEXT PRIMARY KEY,
    scope_kind  TEXT NOT NULL CHECK (scope_kind IN ('pr_veto', 'repo_incident_hold')),
    scope_key   TEXT NOT NULL,
    generation  INTEGER NOT NULL,
    active      INTEGER NOT NULL DEFAULT 1,
    actor       TEXT NOT NULL,
    reason      TEXT,
    created_at  TEXT NOT NULL,
    cleared_at  TEXT,
    cleared_by  TEXT
);

CREATE UNIQUE INDEX auto_merge_controls_active_scope
    ON auto_merge_controls(scope_kind, scope_key) WHERE active = 1;

CREATE INDEX auto_merge_controls_by_scope
    ON auto_merge_controls(scope_kind, scope_key, generation);

CREATE TABLE auto_merge_control_epoch (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    epoch     INTEGER NOT NULL
);

CREATE INDEX merge_intents_automatic_active_idx
            ON merge_intents(work_item_id, pr_url)
            WHERE status = 'active' AND origin = 'automatic';

CREATE INDEX merge_intents_by_decision
            ON merge_intents(decision_id)
            WHERE decision_id IS NOT NULL;

CREATE TRIGGER merge_intents_end_automatic_on_head_move
         AFTER UPDATE OF pr_head_sha ON tasks
         WHEN NEW.pr_head_sha IS NOT OLD.pr_head_sha
         BEGIN
            UPDATE merge_intents SET
                status = 'invalidated',
                reason = 'changed_outside_remediation',
                detail = 'Automatic merge ended: the PR head changed. The new head must qualify again.',
                decided_head_sha = NEW.pr_head_sha,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.id
              AND status = 'active'
              AND origin = 'automatic';
         END;

CREATE TRIGGER auto_merge_intent_lifecycle
         AFTER UPDATE OF status ON merge_intents
         WHEN OLD.status = 'active'
          AND NEW.origin = 'automatic'
          AND NEW.decision_id IS NOT NULL
          AND NEW.status IS NOT OLD.status
          AND EXISTS (
              SELECT 1 FROM auto_merge_current
              WHERE decision_id = NEW.decision_id
                AND status IN ('proposed', 'accepted', 'armed')
          )
         BEGIN
            INSERT INTO auto_merge_decision_lifecycle
                (decision_id, event, at, reason, intent_id, detail)
            VALUES (
                NEW.decision_id,
                CASE NEW.status
                    WHEN 'merged' THEN 'merged'
                    WHEN 'superseded' THEN 'revoked'
                    ELSE 'invalidated'
                END,
                strftime('%s', 'now'),
                NEW.reason,
                NEW.id,
                NEW.detail
            );
            UPDATE auto_merge_current SET
                status = CASE NEW.status
                    WHEN 'merged' THEN 'merged'
                    WHEN 'superseded' THEN 'revoked'
                    ELSE 'invalidated'
                END,
                intent_id = CASE WHEN NEW.status = 'merged' THEN NEW.id ELSE intent_id END,
                updated_at = strftime('%s', 'now')
            WHERE decision_id = NEW.decision_id
              AND status IN ('proposed', 'accepted', 'armed');
         END;

CREATE TRIGGER auto_merge_decision_guard_task
         AFTER UPDATE OF status, blocked_reason, pr_url, parked_at, deleted_at, review_required_state, pr_head_sha ON tasks
         WHEN NEW.status != 'in_review' OR NEW.pr_url IS NOT OLD.pr_url OR NEW.parked_at IS NOT NULL OR NEW.deleted_at IS NOT NULL OR NEW.review_required_state = 'changes_requested' OR NEW.pr_head_sha IS NOT OLD.pr_head_sha
         BEGIN
            INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
            SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'task_changed', intent_id,
                   'Automatic merge ended: the task or PR changed. It must qualify again.'
            FROM auto_merge_current WHERE work_item_id = NEW.id AND status = 'proposed';
            UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
            WHERE work_item_id = NEW.id AND status = 'proposed';
            UPDATE merge_intents SET status = 'invalidated', reason = 'blocked',
                detail = 'Automatic merge ended: this item became blocked. It must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL
            WHERE work_item_id = NEW.id AND status = 'active' AND origin = 'automatic'
              AND NEW.status = 'blocked'
              AND COALESCE(NEW.blocked_reason, '') IN ('merge_conflict', 'ci_failure', 'ci_failure_exhausted')
              AND NEW.deleted_at IS NULL
              AND NEW.pr_url IS OLD.pr_url
              AND NEW.pr_head_sha IS OLD.pr_head_sha
              AND NEW.parked_at IS NULL
              AND COALESCE(NEW.review_required_state, '') != 'changes_requested';
         END;

CREATE TRIGGER auto_merge_decision_guard_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
         BEGIN
            INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
            SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'non_remediation_revision', intent_id, 'Automatic merge ended: a revision started. The new head must qualify again.'
            FROM auto_merge_current WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';
            UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
            WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';
         END;

CREATE TRIGGER auto_merge_decision_guard_revision_state
             AFTER UPDATE OF status ON tasks WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL AND NEW.status IS NOT OLD.status
             BEGIN
                INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
                SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'non_remediation_revision', intent_id, 'Automatic merge ended: a revision started. The new head must qualify again.'
                FROM auto_merge_current WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';
                UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
                WHERE work_item_id = NEW.parent_task_id AND status = 'proposed';
                UPDATE merge_intents SET status = 'invalidated', reason = 'non_remediation_revision',
                    detail = 'Automatic merge ended: a revision started. The new head must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL
                WHERE work_item_id = NEW.parent_task_id AND status = 'active' AND origin = 'automatic';
             END;

CREATE TRIGGER auto_merge_decision_guard_writer_state
             AFTER UPDATE OF status, finished_at, pr_head_after ON work_executions WHEN NEW.kind NOT IN ('pr_review', 'pr_review_guide', 'progression') AND (NEW.status IS NOT OLD.status OR NEW.finished_at IS NOT OLD.finished_at OR NEW.pr_head_after IS NOT OLD.pr_head_after)
             BEGIN
                INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
                SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'changed_outside_remediation', intent_id, 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.'
                FROM auto_merge_current WHERE work_item_id = NEW.work_item_id AND status = 'proposed';
                UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
                WHERE work_item_id = NEW.work_item_id AND status = 'proposed';
                UPDATE merge_intents SET status = 'invalidated', reason = 'changed_outside_remediation',
                    detail = 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL
                WHERE work_item_id = NEW.work_item_id AND status = 'active' AND origin = 'automatic';
             END;

CREATE TRIGGER auto_merge_decision_guard_writer
             AFTER INSERT ON work_executions WHEN NEW.kind NOT IN ('pr_review', 'pr_review_guide', 'progression')
             BEGIN
                INSERT INTO auto_merge_decision_lifecycle (decision_id, event, at, reason, intent_id, detail)
                SELECT decision_id, 'invalidated', strftime('%s', 'now'), 'changed_outside_remediation', intent_id, 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.'
                FROM auto_merge_current WHERE work_item_id = NEW.work_item_id AND status = 'proposed';
                UPDATE auto_merge_current SET status = 'invalidated', updated_at = strftime('%s', 'now')
                WHERE work_item_id = NEW.work_item_id AND status = 'proposed';
                UPDATE merge_intents SET status = 'invalidated', reason = 'changed_outside_remediation',
                    detail = 'Automatic merge ended: a branch-writing execution changed. The new head must qualify again.', ended_at = strftime('%s', 'now'), fix_owed_since = NULL
                WHERE work_item_id = NEW.work_item_id AND status = 'active' AND origin = 'automatic';
             END;

CREATE TRIGGER merge_lifecycle_accepted AFTER INSERT ON merge_intents
         WHEN 1 BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'accepted', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', NEW.approved_head_sha, 'surface', 'engine_internal',
                        'origin', NEW.origin, 'decision_id', NEW.decision_id,
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'record_merge_intent_in_tx'), NEW.status, CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);
         END;

CREATE TRIGGER merge_lifecycle_ended AFTER UPDATE ON merge_intents
         WHEN NEW.status IS NOT OLD.status AND NEW.status != 'active' BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'cleared' END, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', COALESCE(NEW.decided_head_sha, (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.approved_head_sha), 'surface', 'engine_internal',
                        'origin', NEW.origin, 'decision_id', NEW.decision_id,
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), CASE WHEN NEW.reason = 'new_request' THEN 'record_merge_intent_in_tx' WHEN NEW.reason = 'non_remediation_revision' THEN 'merge_intents_end_on_revision' WHEN NEW.reason IN ('task_deleted', 'pr_rebound', 'task_finished', 'moved_out_of_review', 'parked', 'changes_requested', 'blocked') THEN 'merge_intents_follow_task' ELSE 'end_merge_intent' END), COALESCE(NEW.reason, NEW.status), CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);
         END;

CREATE TRIGGER merge_lifecycle_waiting AFTER UPDATE ON merge_intents
         WHEN NEW.status = 'active' AND NEW.reason = 'waiting_for_checks' AND NEW.reason IS NOT OLD.reason BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'deferred', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', NEW.approved_head_sha, 'surface', 'engine_internal',
                        'origin', NEW.origin, 'decision_id', NEW.decision_id,
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'record_waiting_merge_intent'), NEW.reason, CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);
         END;

CREATE TRIGGER merge_lifecycle_dequeued AFTER UPDATE ON merge_intents
         WHEN NEW.last_dequeue_at IS NOT OLD.last_dequeue_at BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'dequeued', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',
                        'origin', NEW.origin, 'decision_id', NEW.decision_id,
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = NEW.decision_id)),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'note_merge_intent_left_queue'), NEW.last_dequeue_reason, CASE WHEN NEW.reason = 'new_request' THEN 'A newer merge request replaced this request.' ELSE NEW.detail END);
         END;

CREATE TRIGGER merge_lifecycle_github_submitted AFTER INSERT ON github_merge_intents
         WHEN 1 BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'enqueued', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', NEW.head_sha, 'surface', 'engine_internal',
                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'record_github_merge_intent_in_tx'), 'github_accepted', NULL);
         END;

CREATE TRIGGER merge_lifecycle_github_outcome AFTER UPDATE ON github_merge_intents
         WHEN NEW.status IS NOT OLD.status BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', CASE WHEN NEW.status = 'merged' THEN 'merged' WHEN NEW.status = 'dequeued' THEN 'dequeued' ELSE 'attempt_ended' END, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', COALESCE((SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), NEW.head_sha), 'surface', 'engine_internal',
                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'github_merge_intents.status'), NEW.status, NULL);
         END;

CREATE TRIGGER merge_lifecycle_trunk_recorded AFTER INSERT ON trunk_merge_intents
         WHEN 1 BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'attempt_recorded', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',
                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'insert_trunk_merge_intent'), COALESCE(NEW.last_trunk_state, 'trunk_submission_pending'), NULL);
         END;

CREATE TRIGGER merge_lifecycle_trunk_resubmitted AFTER UPDATE ON trunk_merge_intents
         WHEN NEW.submit_count > OLD.submit_count BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'enqueued', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',
                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'record_trunk_merge_intent_resubmit'), 'trunk_resubmitted', NULL);
         END;

CREATE TRIGGER merge_lifecycle_trunk_state AFTER UPDATE ON trunk_merge_intents
         WHEN NEW.last_trunk_state IS NOT OLD.last_trunk_state BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', 'queue_state', 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',
                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'record_trunk_merge_intent_state'), NEW.last_trunk_state, NULL);
         END;

CREATE TRIGGER merge_lifecycle_trunk_outcome AFTER UPDATE ON trunk_merge_intents
         WHEN NEW.status IS NOT OLD.status BEGIN
         INSERT INTO task_status_audit
            (work_item_id, property, new_value, actor, changed_at, basis, reason_code, detail)
         VALUES (NEW.work_item_id, 'merge_intent', json_object('event', CASE WHEN NEW.status = 'merged' THEN 'merged' ELSE 'attempt_ended' END, 'intent_id', NEW.id, 'pr_url', NEW.pr_url,
                        'head_sha', (SELECT pr_head_sha FROM tasks WHERE id = NEW.work_item_id), 'surface', 'engine_internal',
                        'origin', (SELECT origin FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1), 'decision_id', (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1),
                        'policy_digest', (SELECT policy_digest FROM auto_merge_decisions WHERE id = (SELECT decision_id FROM merge_intents WHERE work_item_id = NEW.work_item_id AND pr_url = NEW.pr_url ORDER BY (status = 'active') DESC, CAST(created_at AS INTEGER) DESC, rowid DESC LIMIT 1))),
            COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
            strftime('%s', 'now'),
            COALESCE((SELECT basis FROM task_status_audit_context), 'retire_trunk_merge_intent'), NEW.status, NULL);
         END;

CREATE TABLE followup_materializations (
            attention_id TEXT PRIMARY KEY NOT NULL REFERENCES attentions(id),
            task_id TEXT NOT NULL REFERENCES tasks(id),
            question_id TEXT UNIQUE REFERENCES operator_questions(id)
         );

CREATE TABLE progression_question_prior_state (
        execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
        state_json TEXT NOT NULL
    );

CREATE TABLE run_turn_timing_captures (
            run_id               TEXT PRIMARY KEY NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
            subagents_incomplete INTEGER NOT NULL DEFAULT 0 CHECK (subagents_incomplete IN (0, 1)),
            recorded_at          TEXT NOT NULL
        ) WITHOUT ROWID;

CREATE TABLE run_turn_timings (
            run_id              TEXT NOT NULL REFERENCES work_runs(id) ON DELETE CASCADE,
            transcript_scope    TEXT NOT NULL DEFAULT '',
            turn_id             TEXT NOT NULL CHECK (turn_id <> ''),
            provider            TEXT NOT NULL CHECK (provider IN ('claude', 'codex')),
            parent_turn_id      TEXT,
            is_nested           INTEGER NOT NULL DEFAULT 0 CHECK (is_nested IN (0, 1)),
            status              TEXT NOT NULL CHECK (status IN ('open', 'closed_measured', 'closed_untimed')),
            duration_ms         INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
            duration_source     TEXT NOT NULL CHECK (duration_source IN ('native', 'boundary_fallback', 'none')),
            start_wall_unix_ms  INTEGER,
            end_wall_unix_ms    INTEGER,
            recorded_at         TEXT NOT NULL,
            PRIMARY KEY (run_id, transcript_scope, turn_id)
        ) WITHOUT ROWID;

CREATE TABLE driver_quota_snapshot_windows (
             sample_id           INTEGER NOT NULL REFERENCES driver_quota_snapshots(id) ON DELETE CASCADE,
             ordinal             INTEGER NOT NULL,
             limit_id            TEXT    NOT NULL,
             label               TEXT    NOT NULL,
             model_group         TEXT,
             applies_to_dispatch INTEGER NOT NULL,
             used_percent        REAL    NOT NULL,
             window_kind         TEXT    NOT NULL,
             window_minutes      INTEGER,
             resets_at_epoch_s   INTEGER,
             resets_at_text      TEXT,
             source              TEXT    NOT NULL, is_summary INTEGER NOT NULL DEFAULT 0, covers_all_models INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (sample_id, ordinal)
         ) WITHOUT ROWID;

CREATE INDEX work_runs_usage_updated_at_idx
             ON work_runs(usage_updated_at)
             WHERE usage_updated_at IS NOT NULL;

CREATE INDEX tasks_source_automation_idx
             ON tasks(source_automation_id, status) WHERE source_automation_id IS NOT NULL;

CREATE INDEX idx_tasks_board_doc_pointer ON tasks(product_id, id)
                     WHERE doc_path IS NOT NULL;

CREATE TABLE candidate_tasks (
            id TEXT PRIMARY KEY,
            product_id TEXT NOT NULL REFERENCES products(id),
            project_id TEXT REFERENCES projects(id),
            name TEXT NOT NULL,
            description TEXT NOT NULL,
            rationale TEXT NOT NULL CHECK(length(trim(rationale)) > 0),
            effort TEXT,
            work_kind TEXT,
            state TEXT NOT NULL DEFAULT 'unreviewed'
                CHECK(state IN ('unreviewed', 'kept', 'rejected', 'accepted')),
            rejection_reason TEXT,
            accepted_task_id TEXT REFERENCES tasks(id),
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            rejected_at TEXT, closure_reason TEXT
                 CHECK(closure_reason IN ('duplicate_task', 'origins_deleted', 'product_archived')), duplicate_task_id TEXT REFERENCES tasks(id), owner_final INTEGER NOT NULL DEFAULT 0 CHECK (owner_final IN (0, 1)),
            CHECK((state = 'accepted') = (accepted_task_id IS NOT NULL))
        );

CREATE INDEX candidate_tasks_product_state ON candidate_tasks(product_id, state, rejected_at);

CREATE TABLE candidate_origins (
            candidate_id TEXT NOT NULL REFERENCES candidate_tasks(id),
            source_key TEXT NOT NULL UNIQUE,
            work_item_id TEXT NOT NULL,
            chain_root_id TEXT NOT NULL,
            pr_url TEXT,
            rationale TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY(candidate_id, source_key)
        );

CREATE INDEX candidate_origins_work_item ON candidate_origins(work_item_id);

CREATE TRIGGER candidate_origin_deleted
         AFTER UPDATE OF deleted_at ON tasks
         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL BEGIN
             UPDATE candidate_tasks SET closure_reason = 'origins_deleted', updated_at = NEW.updated_at
             WHERE state IN ('unreviewed', 'kept') AND closure_reason IS NULL
             AND id IN (SELECT candidate_id FROM candidate_origins WHERE work_item_id = NEW.id)
             AND NOT EXISTS (
                 SELECT 1 FROM candidate_origins o JOIN tasks t ON t.id = o.work_item_id
                 WHERE o.candidate_id = candidate_tasks.id AND t.deleted_at IS NULL
             );
         END;

CREATE TRIGGER candidate_product_archived
         AFTER UPDATE OF status ON products WHEN NEW.status = 'archived' BEGIN
             UPDATE candidate_tasks SET closure_reason = 'product_archived', updated_at = NEW.updated_at
             WHERE product_id = NEW.id AND state IN ('unreviewed', 'kept') AND closure_reason IS NULL;
         END;

CREATE TABLE deferred_scope_reviews (
            task_id TEXT PRIMARY KEY REFERENCES tasks(id),
            origin_id TEXT NOT NULL REFERENCES tasks(id),
            marker TEXT NOT NULL,
            event_id TEXT UNIQUE REFERENCES gatekeeper_events(id),
            verdict TEXT CHECK (verdict IN ('START', 'KEEP', 'REJECT', 'RAISE')),
            reason TEXT,
            decided_at TEXT
         , attempts INTEGER NOT NULL DEFAULT 0, owner_decision TEXT CHECK (owner_decision IN ('YES', 'NO')));

CREATE INDEX deferred_scope_reviews_pending ON deferred_scope_reviews(task_id) WHERE verdict IS NULL;

CREATE INDEX gatekeeper_deferred_scope_active ON gatekeeper_events(state) WHERE trigger_kind = 'deferred_scope';

CREATE TRIGGER deferred_scope_task_hold BEFORE UPDATE OF autostart, status ON tasks
          WHEN (NEW.autostart = 1 OR NEW.status = 'active')
            AND EXISTS (SELECT 1 FROM deferred_scope_reviews r WHERE r.task_id = NEW.id
              AND (r.verdict IS NULL OR r.verdict = 'REJECT'
                OR (r.verdict = 'RAISE' AND (r.owner_decision IS NULL OR r.owner_decision = 'NO'))))
          BEGIN SELECT RAISE(ABORT, 'Deferred scope requires a coordinator verdict and any owner answer before starting'); END;

CREATE TRIGGER deferred_scope_execution_hold BEFORE INSERT ON work_executions
          WHEN EXISTS (SELECT 1 FROM deferred_scope_reviews r WHERE r.task_id = NEW.work_item_id
            AND (r.verdict IS NULL OR r.verdict = 'REJECT'
              OR (r.verdict = 'RAISE' AND (r.owner_decision IS NULL OR r.owner_decision = 'NO'))))
         BEGIN SELECT RAISE(ABORT, 'Deferred scope has not been released for execution'); END;

CREATE TABLE project_plan_proposals (
             design_task_id TEXT PRIMARY KEY NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
             proposal_id TEXT NOT NULL,
             submitted_execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
             pr_url TEXT,
             pr_head_sha TEXT,
             plan_json TEXT NOT NULL,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         , review_status TEXT NOT NULL DEFAULT 'pending', review_round INTEGER NOT NULL DEFAULT 0, review_event_id TEXT, review_verdict TEXT, review_findings_json TEXT NOT NULL DEFAULT '[]', review_summary TEXT, reviewed_at TEXT, reviewed_by TEXT, escalation_question_id TEXT, review_history_json TEXT NOT NULL DEFAULT '[]', review_attempts INTEGER NOT NULL DEFAULT 0, review_last_attempt_at TEXT);

CREATE INDEX project_plan_proposals_pr_head_idx
             ON project_plan_proposals(pr_url, pr_head_sha);

CREATE TABLE candidate_reviews (
            candidate_id TEXT PRIMARY KEY REFERENCES candidate_tasks(id),
            event_id TEXT UNIQUE REFERENCES gatekeeper_events(id),
            verdict TEXT CHECK (verdict IN ('KEEP', 'REJECT', 'RAISE')),
            reason TEXT,
            decided_at TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            owner_decision TEXT CHECK (owner_decision IN ('YES', 'NO', 'DISMISSED')),
            stalled_at TEXT
         );

CREATE INDEX candidate_reviews_pending
             ON candidate_reviews(candidate_id) WHERE verdict IS NULL;

CREATE INDEX gatekeeper_candidate_review_active
             ON gatekeeper_events(state) WHERE trigger_kind = 'candidate_review';

CREATE TRIGGER candidate_raise_origin_deleted
         AFTER UPDATE OF deleted_at ON tasks
         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL
         BEGIN
             UPDATE operator_questions
             SET work_item_id = (
                 SELECT t.id
                 FROM candidate_reviews r
                 JOIN candidate_origins o ON o.candidate_id = r.candidate_id
                 JOIN tasks t ON t.id = o.work_item_id
                 WHERE r.event_id = operator_questions.gatekeeper_event_id
                   AND t.deleted_at IS NULL
                   AND t.id != NEW.id
                   AND NOT EXISTS (
                       SELECT 1 FROM operator_questions other
                       WHERE other.work_item_id = t.id
                         AND other.status = 'open'
                         AND COALESCE(other.question_kind, 'worker') = 'candidate_review'
                   )
                 ORDER BY o.created_at, o.source_key
                 LIMIT 1
             )
             WHERE work_item_id = NEW.id
               AND status IN ('open', 'pending_gatekeeper')
               AND COALESCE(question_kind, 'worker') = 'candidate_review'
               AND EXISTS (
                   SELECT 1
                   FROM candidate_reviews r
                   JOIN candidate_origins o ON o.candidate_id = r.candidate_id
                   JOIN tasks t ON t.id = o.work_item_id
                   WHERE r.event_id = operator_questions.gatekeeper_event_id
                     AND t.deleted_at IS NULL
                     AND t.id != NEW.id
                     AND NOT EXISTS (
                         SELECT 1 FROM operator_questions other
                         WHERE other.work_item_id = t.id
                           AND other.status = 'open'
                           AND COALESCE(other.question_kind, 'worker') = 'candidate_review'
                     )
               );
             UPDATE candidate_reviews
             SET verdict = NULL, reason = NULL, decided_at = NULL, owner_decision = NULL
             WHERE verdict = 'RAISE'
               AND owner_decision IS NULL
               AND event_id IN (
                   SELECT q.gatekeeper_event_id FROM operator_questions q
                   WHERE q.work_item_id = NEW.id
                     AND COALESCE(q.question_kind, 'worker') = 'candidate_review'
                     AND q.status IN ('open', 'pending_gatekeeper')
                     AND q.gatekeeper_event_id IS NOT NULL
               );
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'
             WHERE work_item_id = NEW.id
               AND status IN ('open', 'pending_gatekeeper')
               AND COALESCE(question_kind, 'worker') = 'candidate_review';
         END;

CREATE INDEX gatekeeper_project_plan_review_active
             ON gatekeeper_events(state) WHERE trigger_kind = 'project_plan_review';

CREATE TABLE deferred_scope_owner_decisions (
            question_id TEXT PRIMARY KEY REFERENCES operator_questions(id) ON DELETE CASCADE,
            proposal_id TEXT NOT NULL,
            execution_id TEXT NOT NULL,
            source_task_id TEXT NOT NULL REFERENCES tasks(id),
            origin_task_id TEXT NOT NULL REFERENCES tasks(id),
            marker_line TEXT NOT NULL,
            summary TEXT NOT NULL,
            reason TEXT NOT NULL,
            deferred_count INTEGER,
            target_count INTEGER,
            requirement_revised INTEGER NOT NULL DEFAULT 0,
            owner_choice TEXT,
            followup_task_id TEXT REFERENCES tasks(id),
            extra_scopes_json TEXT NOT NULL DEFAULT '[]',
            decided_at TEXT,
            created_at TEXT NOT NULL
        );

CREATE INDEX deferred_scope_owner_decisions_by_origin
            ON deferred_scope_owner_decisions(origin_task_id, owner_choice);

CREATE TABLE origin_gaps (
            id TEXT PRIMARY KEY,
            source_key TEXT NOT NULL UNIQUE,
            product_id TEXT NOT NULL,
            origin_task_id TEXT NOT NULL,
            chain_root_id TEXT NOT NULL,
            blocker_kind TEXT NOT NULL CHECK (
                blocker_kind IN ('access', 'credentials', 'hardware_environment', 'owner_decision', 'other')
            ),
            summary TEXT NOT NULL,
            reason TEXT NOT NULL,
            unblock_condition TEXT NOT NULL,
            execution_id TEXT,
            proposal_id TEXT,
            review_finding_id TEXT,
            state TEXT NOT NULL CHECK (state IN ('pending', 'open', 'answered', 'dismissed', 'closed')),
            question_id TEXT,
            question_json TEXT,
            decision TEXT,
            decision_json TEXT,
            decision_note TEXT,
            decided_by TEXT,
            decided_at TEXT,
            closure_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
         );

CREATE INDEX origin_gaps_origin
             ON origin_gaps(origin_task_id, state, created_at);

CREATE INDEX origin_gaps_chain_root
             ON origin_gaps(chain_root_id, state);

CREATE INDEX origin_gaps_product_kind
             ON origin_gaps(product_id, blocker_kind, state);

CREATE INDEX origin_gaps_question
             ON origin_gaps(question_id) WHERE question_id IS NOT NULL;

CREATE TRIGGER operator_questions_task_override
         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND (NEW.deleted_at IS NOT OLD.deleted_at
             OR NEW.status IS NOT OLD.status
             OR NEW.blocked_reason IS NOT OLD.blocked_reason)
         BEGIN
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = CASE
                 WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                 WHEN NEW.status != 'blocked' THEN 'status_edited'
                 ELSE 'reason_edited' END
             WHERE work_item_id = NEW.id
               AND status IN ('open', 'pending_gatekeeper')
               AND (COALESCE(question_kind, 'worker') NOT IN ('candidate_review', 'origin_gap'))
               AND (status = 'open'
                 OR NEW.deleted_at IS NOT NULL
                 OR COALESCE((SELECT actor FROM task_status_audit_context), 'engine') != 'engine')
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND ((status = 'open' AND NEW.blocked_reason IS NOT 'awaiting_operator_answer')
                       OR (status = 'pending_gatekeeper' AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'))));
         END;

CREATE UNIQUE INDEX operator_questions_one_open_per_item_kind
             ON operator_questions(work_item_id, question_kind) WHERE status = 'open';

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
             '_forward_enabled', COALESCE((SELECT value FROM metadata WHERE key = 'forwarded_question_rewrites'), 'true') != 'false',
             '_forward_resolution', json((SELECT json_extract(a.detail_json, '$.resolution')
                 FROM gatekeeper_actions a
                 WHERE a.gatekeeper_event_id = json_extract(legacy.view_json, '$.provenance.gatekeeper_event_id')
                   AND json_extract(a.detail_json, '$.resolution.outcome') = 'forward'
                 ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1))
         )) AS view_json FROM legacy;

CREATE TRIGGER operator_question_links_canonical_withdrawn
AFTER UPDATE OF status ON operator_questions
WHEN OLD.status = 'open'
  AND NEW.status = 'withdrawn'
  AND COALESCE(NEW.withdrawn_reason, '') != 'dismissed'
BEGIN
    UPDATE operator_question_links
    SET status = 'withdrawn',
        withdrawn_reason = 'canonical_withdrawn',
        resolved_at = strftime('%s', 'now')
    WHERE canonical_question_id = NEW.id
      AND status = 'open'
      AND NOT EXISTS (
          SELECT 1 FROM tasks t
          WHERE t.id = operator_question_links.work_item_id
            AND t.deleted_at IS NULL
            AND t.status NOT IN ('done', 'archived')
      );

    INSERT INTO operator_questions
        (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
    SELECT
        'oq_prom_' || l.id,
        l.work_item_id,
        l.execution_id,
        l.proposal_id,
        COALESCE(l.question_json, NEW.question_json),
        'open',
        NULL,
        l.created_at,
        NEW.stuck_classification
    FROM operator_question_links l
    WHERE l.canonical_question_id = NEW.id
      AND l.status = 'open'
      AND NOT EXISTS (
          SELECT 1 FROM operator_questions q2
          WHERE q2.work_item_id = l.work_item_id
            AND q2.status = 'open' AND COALESCE(q2.question_kind, 'worker') = 'worker'
      )
    ORDER BY l.created_at ASC, l.id ASC
    LIMIT 1;

    UPDATE operator_question_links
    SET status = 'withdrawn',
        withdrawn_reason = 'promoted_to_canonical',
        resolved_at = strftime('%s', 'now')
    WHERE canonical_question_id = NEW.id
      AND status = 'open'
      AND EXISTS (
          SELECT 1 FROM operator_questions q
          WHERE q.id = 'oq_prom_' || operator_question_links.id
      );

    UPDATE operator_question_links
    SET canonical_question_id = (
        SELECT q.id FROM operator_questions q
        JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id
        WHERE pl.canonical_question_id = NEW.id
          AND pl.withdrawn_reason = 'promoted_to_canonical'
          AND q.status = 'open'
        ORDER BY pl.created_at ASC, pl.id ASC
        LIMIT 1
    )
    WHERE canonical_question_id = NEW.id
      AND status = 'open'
      AND EXISTS (
          SELECT 1 FROM operator_questions q
          JOIN operator_question_links pl ON q.id = 'oq_prom_' || pl.id
          WHERE pl.canonical_question_id = NEW.id
            AND pl.withdrawn_reason = 'promoted_to_canonical'
            AND q.status = 'open'
      );

    UPDATE tasks
    SET blocked_detail = (
        SELECT json_extract(q.question_json, '$.text')
        FROM operator_questions q
        WHERE q.work_item_id = tasks.id AND q.status = 'open'
        ORDER BY q.created_at DESC, q.id DESC
        LIMIT 1
    )
    WHERE status = 'blocked'
      AND blocked_reason = 'awaiting_operator_answer'
      AND id IN (
          SELECT pl.work_item_id FROM operator_question_links pl
          WHERE pl.canonical_question_id = NEW.id
            AND pl.withdrawn_reason = 'promoted_to_canonical'
      );

    UPDATE tasks
    SET blocked_detail = (
        SELECT 'Waiting on shared question on "' || COALESCE(NULLIF(TRIM(ct.name), ''), 'another item') || '": ' || json_extract(q.question_json, '$.text')
        FROM operator_question_links l
        JOIN operator_questions q ON q.id = l.canonical_question_id
        JOIN tasks ct ON ct.id = q.work_item_id
        WHERE l.work_item_id = tasks.id AND l.status = 'open' AND q.status = 'open'
        ORDER BY l.created_at DESC, l.id DESC
        LIMIT 1
    )
    WHERE status = 'blocked'
      AND blocked_reason = 'awaiting_operator_answer'
      AND id IN (
          SELECT l.work_item_id FROM operator_question_links l
          JOIN operator_question_links pl ON l.canonical_question_id = 'oq_prom_' || pl.id
          WHERE pl.canonical_question_id = NEW.id
            AND pl.withdrawn_reason = 'promoted_to_canonical'
            AND l.status = 'open'
      );

    -- If no linked item could take an immediate `open` slot (for example,
    -- every remaining linked item already holds its own open card), queue
    -- those links as `pending_gatekeeper` behind the occupying card so they
    -- promote onto the Kanban surface once that card is resolved.
    INSERT INTO operator_questions
        (id, work_item_id, execution_id, proposal_id, question_json, status, withdrawn_reason, created_at, stuck_classification)
    SELECT
        'oq_prom_' || l.id,
        l.work_item_id,
        l.execution_id,
        l.proposal_id,
        COALESCE(l.question_json, NEW.question_json),
        'pending_gatekeeper',
        NULL,
        l.created_at,
        NEW.stuck_classification
    FROM operator_question_links l
    WHERE l.canonical_question_id = NEW.id
      AND l.status = 'open'
      AND EXISTS (
          SELECT 1 FROM operator_questions q2
          WHERE q2.work_item_id = l.work_item_id
            AND q2.status = 'open' AND COALESCE(q2.question_kind, 'worker') = 'worker'
      );

    UPDATE operator_question_links
    SET status = 'withdrawn',
        withdrawn_reason = 'promoted_to_canonical',
        resolved_at = strftime('%s', 'now')
    WHERE canonical_question_id = NEW.id
      AND status = 'open'
      AND EXISTS (
          SELECT 1 FROM operator_questions q
          WHERE q.id = 'oq_prom_' || operator_question_links.id
      );

    UPDATE operator_question_links
    SET status = 'withdrawn',
        withdrawn_reason = 'canonical_withdrawn',
        resolved_at = strftime('%s', 'now')
    WHERE canonical_question_id = NEW.id
      AND status = 'open';
END;

CREATE TRIGGER gatekeeper_events_task_override
         AFTER UPDATE OF status, blocked_reason, deleted_at ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND (NEW.deleted_at IS NOT OLD.deleted_at
             OR NEW.status IS NOT OLD.status
             OR NEW.blocked_reason IS NOT OLD.blocked_reason)
         BEGIN
             UPDATE gatekeeper_events
             SET state = 'resolved',
                 disposition = 'superseded_by_operator',
                 resolved_at = strftime('%s', 'now')
             WHERE work_item_id = NEW.id
               AND state IN ('queued', 'evaluating')
               AND trigger_kind != 'unparkable_question'
               AND (NEW.deleted_at IS NOT NULL OR trigger_kind != 'candidate_review')
               AND (NEW.deleted_at IS NOT NULL
                 OR (1
                   AND COALESCE((SELECT actor FROM task_status_audit_context), 'engine') != 'engine'))
               AND (NEW.deleted_at IS NOT NULL
                 OR (NEW.status IS NOT OLD.status AND NEW.status != 'blocked')
                 OR (NEW.blocked_reason IS NOT OLD.blocked_reason
                     AND NEW.blocked_reason IS NOT 'awaiting_gatekeeper'));
         END;

CREATE TRIGGER gatekeeper_operator_edit
         AFTER UPDATE ON tasks
         WHEN NOT EXISTS (SELECT 1 FROM gatekeeper_mutation_context)
           AND EXISTS (SELECT 1 FROM task_status_audit_context WHERE actor IN ('human', 'boss'))
         BEGIN
           INSERT OR IGNORE INTO gatekeeper_event_operator_edits (gatekeeper_event_id, work_item_id)
           SELECT id, NEW.id FROM gatekeeper_events WHERE state IN ('queued', 'evaluating');
           UPDATE gatekeeper_events
           SET state = 'resolved', disposition = 'superseded_by_operator', resolved_at = strftime('%s', 'now')
           WHERE state IN ('queued', 'evaluating')
             AND (1)
             AND (NEW.deleted_at IS NOT NULL OR trigger_kind != 'candidate_review')
             AND (
               work_item_id = NEW.id
               OR id IN (SELECT gatekeeper_event_id FROM gatekeeper_actions WHERE target_id = NEW.id)
             );
         END;

CREATE TRIGGER origin_gaps_origin_deleted
         AFTER UPDATE OF deleted_at ON tasks
         WHEN NEW.deleted_at IS NOT NULL AND OLD.deleted_at IS NULL
         BEGIN
             -- Move a deleted revision's gaps to its live chain root. Move the
             -- open question only when the root has no open origin-gap card.
             UPDATE operator_questions
             SET work_item_id = (
                 SELECT g.chain_root_id FROM origin_gaps g
                 WHERE g.question_id = operator_questions.id
             )
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND work_item_id = NEW.id
               AND id IN (
                   SELECT g.question_id FROM origin_gaps g
                   WHERE g.origin_task_id = NEW.id
                     AND g.state = 'open'
                     AND g.chain_root_id != NEW.id
                     AND EXISTS (
                         SELECT 1 FROM tasks root
                         WHERE root.id = g.chain_root_id AND root.deleted_at IS NULL
                     )
                     AND NOT EXISTS (
                         SELECT 1 FROM operator_questions other
                         WHERE other.work_item_id = g.chain_root_id
                           AND other.status = 'open'
                           AND COALESCE(other.question_kind, 'worker') = 'origin_gap'
                     )
               );

             -- If the root already has an origin-gap card, this gap waits as
             -- pending instead of overwriting the unrelated open question.
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'origin_deleted'
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND work_item_id = NEW.id
               AND id IN (
                   SELECT g.question_id FROM origin_gaps g
                   WHERE g.origin_task_id = NEW.id
                     AND g.state = 'open'
                     AND g.chain_root_id != NEW.id
                     AND EXISTS (
                         SELECT 1 FROM tasks root
                         WHERE root.id = g.chain_root_id AND root.deleted_at IS NULL
                     )
                     AND EXISTS (
                         SELECT 1 FROM operator_questions other
                         WHERE other.work_item_id = g.chain_root_id
                           AND other.status = 'open'
                           AND COALESCE(other.question_kind, 'worker') = 'origin_gap'
                     )
               );
             UPDATE origin_gaps
             SET state = 'pending', question_id = NULL, updated_at = strftime('%s', 'now')
             WHERE origin_task_id = NEW.id
               AND state = 'open'
               AND question_id IN (
                   SELECT id FROM operator_questions
                   WHERE status = 'withdrawn' AND withdrawn_reason = 'origin_deleted'
                     AND work_item_id = NEW.id
               );

             UPDATE origin_gaps
             SET origin_task_id = chain_root_id, updated_at = strftime('%s', 'now')
             WHERE origin_task_id = NEW.id
               AND state IN ('pending', 'open')
               AND chain_root_id != NEW.id
               AND EXISTS (
                   SELECT 1 FROM tasks root
                   WHERE root.id = origin_gaps.chain_root_id AND root.deleted_at IS NULL
               );

             -- No live chain root remains: close the gap but keep its durable
             -- record, and close its open card without an answer.
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND work_item_id = NEW.id
               AND id IN (
                   SELECT question_id FROM origin_gaps
                   WHERE origin_task_id = NEW.id AND state IN ('open', 'pending')
               );
             UPDATE origin_gaps
             SET state = 'closed', closure_reason = 'origin_deleted',
                 updated_at = strftime('%s', 'now')
             WHERE origin_task_id = NEW.id AND state IN ('open', 'pending');

             -- A root can be deleted while a live revision still carries the
             -- gap. Keep the revision as the live origin and chain root.
             UPDATE origin_gaps
             SET chain_root_id = origin_task_id, updated_at = strftime('%s', 'now')
             WHERE chain_root_id = NEW.id
               AND origin_task_id != NEW.id
               AND state IN ('open', 'pending')
               AND EXISTS (
                   SELECT 1 FROM tasks t
                   WHERE t.id = origin_gaps.origin_task_id AND t.deleted_at IS NULL
               );
             UPDATE operator_questions
             SET status = 'withdrawn', withdrawn_reason = 'task_deleted'
             WHERE status = 'open'
               AND COALESCE(question_kind, 'worker') = 'origin_gap'
               AND id IN (
                   SELECT question_id FROM origin_gaps
                   WHERE chain_root_id = NEW.id AND state IN ('open', 'pending')
               );
             UPDATE origin_gaps
             SET state = 'closed', closure_reason = 'origin_deleted',
                 updated_at = strftime('%s', 'now')
             WHERE chain_root_id = NEW.id AND state IN ('open', 'pending');
         END;

CREATE TRIGGER merge_intents_end_on_revision
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.parent_task_id IS NOT NULL
         BEGIN
            UPDATE merge_intents SET
                status = 'invalidated',
                reason = 'non_remediation_revision',
                detail = CASE
                    WHEN origin = 'automatic' THEN 'Automatic merge ended: a revision started. The new head must qualify again.'
                    WHEN NEW.created_via LIKE 'pr_review:%'
                        THEN 'Merge request ended: the automatic review asked for changes after the merge was requested. The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'
                    ELSE 'Merge request ended: a revision started that is not an automatic CI or conflict fix. The revision that ended this request was “' || NEW.name || '”. Review the result, then merge again.'
                END,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.parent_task_id AND status = 'active'
              AND (
                    origin = 'automatic'
                    OR (
                        NEW.created_via NOT LIKE 'ci-fix:%'
                        AND NEW.created_via NOT LIKE 'merge-conflict:%'
             AND NOT (
                 NEW.created_via LIKE 'pr_review:%'
                 AND NEW.created_via NOT LIKE 'pr_review:scope%'
                 AND NEW.created_via NOT LIKE 'pr_review:post_merge:%'
                 AND COALESCE(reason, '') IN ('waiting_for_review_fix', 'awaiting_delta_review')
             )
                    )
                  );
         END;

CREATE TABLE merge_github_retries (
        intent_id TEXT PRIMARY KEY REFERENCES merge_intents(id) ON DELETE CASCADE,
        failures INTEGER NOT NULL, next_retry_at INTEGER NOT NULL
    );

CREATE INDEX work_executions_experiment_arms_window_idx
        ON work_executions(CAST(COALESCE(started_at, created_at) AS INTEGER), kind, experiment_arms)
        WHERE experiment_arms IS NOT NULL;

CREATE INDEX work_executions_null_arms_work_item_idx
        ON work_executions(work_item_id, CAST(COALESCE(started_at, created_at) AS INTEGER))
        WHERE experiment_arms IS NULL;

CREATE INDEX work_executions_null_arms_owner_task_idx
        ON work_executions(owner_task_id, CAST(COALESCE(started_at, created_at) AS INTEGER))
        WHERE experiment_arms IS NULL AND owner_task_id IS NOT NULL;

CREATE INDEX work_runs_duration_covering_idx
        ON work_runs(execution_id, id, agent_active_ms, host_id, experiment_matches);

CREATE INDEX ci_remediations_revision_task_idx
             ON ci_remediations(revision_task_id);

CREATE INDEX work_executions_live_work_item_idx
        ON work_executions(work_item_id, created_at, id)
        WHERE kind != 'progression' AND status IN ('running', 'waiting_human');

CREATE INDEX work_runs_execution_latest_idx
        ON work_runs(execution_id, created_at, id, status);

CREATE TABLE route_decisions (
             id               INTEGER PRIMARY KEY AUTOINCREMENT,
             execution_id     TEXT    NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
             decided_at       INTEGER NOT NULL,
             mode             TEXT    NOT NULL,
             policy_digest    TEXT    NOT NULL,
             work_class       TEXT    NOT NULL,
             band             TEXT    NOT NULL,
             tier             TEXT    NOT NULL,
             chosen_driver    TEXT,
             chosen_model     TEXT,
             chosen_effort    TEXT,
             basis            TEXT    NOT NULL,
             legacy_driver    TEXT,
             wait_reason      TEXT,
             next_eligible_at INTEGER,
             launch_outcome   TEXT,
             trial_key        TEXT,
             trial_arm        TEXT,
             snapshot_json    TEXT
         );

CREATE INDEX idx_route_decisions_execution_id
             ON route_decisions (execution_id, id);

CREATE INDEX idx_route_decisions_decided_at
             ON route_decisions (decided_at DESC, id DESC);

CREATE INDEX idx_route_decisions_snapshot_retention
             ON route_decisions (decided_at)
             WHERE snapshot_json IS NOT NULL;

CREATE TABLE ci_main_red_waits (
            id                      TEXT PRIMARY KEY,
            work_item_id            TEXT NOT NULL,
            parent_work_item_id     TEXT NOT NULL,
            revision_task_id        TEXT,
            remediation_attempt_id  TEXT,
            repo_slug               TEXT NOT NULL,
            check_name              TEXT NOT NULL,
            claimed_main_sha        TEXT NOT NULL,
            failing_main_sha        TEXT NOT NULL,
            failing_main_build_url  TEXT,
            status                  TEXT NOT NULL DEFAULT 'waiting',
            created_at              TEXT NOT NULL,
            updated_at              TEXT NOT NULL,
            resolved_at             TEXT,
            resolved_main_sha       TEXT,
            resolved_main_build_url TEXT,
            resume_execution_id     TEXT,
            probe_error_count       INTEGER NOT NULL DEFAULT 0,
            unreadable_since        TEXT
         );

CREATE INDEX idx_ci_main_red_waits_active_check
             ON ci_main_red_waits(status, repo_slug, check_name);

CREATE INDEX idx_ci_main_red_waits_work_item
             ON ci_main_red_waits(work_item_id, status);

CREATE INDEX idx_ci_main_red_waits_parent
             ON ci_main_red_waits(parent_work_item_id, status);

CREATE TRIGGER merge_intents_clear_dequeue_on_end
         AFTER UPDATE OF status ON merge_intents
         WHEN OLD.status = 'active' AND NEW.status != 'active'
         BEGIN
             UPDATE tasks
             SET github_dequeue_reason = NULL,
                 github_dequeue_pr_url = NULL,
                 github_dequeue_at = NULL, github_dequeue_head_sha = NULL
             WHERE id = NEW.work_item_id
               AND github_dequeue_reason = 'merge_conflict'
               AND COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'merge_intent_end_reconciliation'), 1)
               AND (github_dequeue_pr_url IS NULL OR github_dequeue_pr_url = NEW.pr_url);
         END;

CREATE INDEX tasks_progression_created_via_idx
        ON tasks(created_via)
        WHERE created_via LIKE 'progression:%';

CREATE INDEX operator_question_links_execution_idx
        ON operator_question_links(execution_id);

CREATE TABLE execution_excluded_workspaces (
                        execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
                        workspace_id TEXT NOT NULL,
                        created_at TEXT NOT NULL,
                        PRIMARY KEY (execution_id, workspace_id)
                    );

CREATE TRIGGER task_status_audit_update_pr_url
         AFTER UPDATE OF pr_url ON tasks
         WHEN OLD.pr_url IS NOT NEW.pr_url
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)
            VALUES (NEW.id, 'pr_url', OLD.pr_url, NEW.pr_url,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));
         END;

CREATE TRIGGER task_status_audit_insert_pr_url
         AFTER INSERT ON tasks
         WHEN NEW.pr_url IS NOT NULL
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)
            VALUES (NEW.id, 'pr_url', NULL, NEW.pr_url,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));
         END;

CREATE TRIGGER task_status_audit_update_pr_head_sha
         AFTER UPDATE OF pr_head_sha ON tasks
         WHEN OLD.pr_head_sha IS NOT NEW.pr_head_sha
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)
            VALUES (NEW.id, 'pr_head_sha', OLD.pr_head_sha, NEW.pr_head_sha,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));
         END;

CREATE TRIGGER task_status_audit_insert_pr_head_sha
         AFTER INSERT ON tasks
         WHEN NEW.pr_head_sha IS NOT NULL
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)
            VALUES (NEW.id, 'pr_head_sha', NULL, NEW.pr_head_sha,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));
         END;

CREATE TRIGGER task_status_audit_update_deleted_at
         AFTER UPDATE OF deleted_at ON tasks
         WHEN OLD.deleted_at IS NOT NEW.deleted_at
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)
            VALUES (NEW.id, 'deleted_at', OLD.deleted_at, NEW.deleted_at,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));
         END;

CREATE TRIGGER task_status_audit_insert_deleted_at
         AFTER INSERT ON tasks
         WHEN NEW.deleted_at IS NOT NULL
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code)
            VALUES (NEW.id, 'deleted_at', NULL, NEW.deleted_at,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))));
         END;

CREATE TABLE work_item_creation_provenance (
             work_item_id              TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE ON UPDATE CASCADE,
             creator_actor             TEXT NOT NULL,
             created_via               TEXT NOT NULL,
             source_kind               TEXT,
             source_work_item_id       TEXT,
             source_execution_id       TEXT,
             source_pr_url             TEXT,
             source_pr_number          INTEGER,
             gatekeeper_event_id       TEXT,
             handled_work_item_id      TEXT,
             coordinator_session_id    TEXT,
             coordinator_generation_id TEXT,
             coordinator_message_id    TEXT,
             coordinator_sent_at       TEXT,
             coordinator_transport     TEXT,
             reason                    TEXT,
             recorded_at               TEXT NOT NULL
         );

CREATE INDEX idx_gatekeeper_actions_target_id
                 ON gatekeeper_actions (target_id, action_kind);

CREATE INDEX idx_pr_review_batches_provenance_final_verdict_proposal_id ON pr_review_batches (final_verdict_proposal_id);

CREATE INDEX idx_pr_review_verdicts_provenance_revision_task_id ON pr_review_verdicts (revision_task_id);

CREATE INDEX idx_followup_materializations_provenance_task_id ON followup_materializations (task_id);

CREATE INDEX idx_task_status_audit_creation_provenance
             ON task_status_audit (work_item_id, property, old_value, age_is_lower_bound, basis, id, actor)
             WHERE property = 'status' AND old_value IS NULL
               AND age_is_lower_bound = 0 AND basis != 'unknown_legacy';

CREATE TRIGGER board_changes_tasks_INSERT AFTER INSERT ON tasks BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.id, 'tasks' WHERE NEW.id IS NOT NULL;INSERT INTO board_changes(item_id, source) SELECT NEW.parent_task_id, 'tasks' WHERE NEW.parent_task_id IS NOT NULL; END;

CREATE TRIGGER board_changes_tasks_UPDATE AFTER UPDATE ON tasks BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.id, 'tasks' WHERE OLD.id IS NOT NULL AND OLD.id IS NOT NEW.id;INSERT INTO board_changes(item_id, source) SELECT OLD.parent_task_id, 'tasks' WHERE OLD.parent_task_id IS NOT NULL AND OLD.parent_task_id IS NOT NEW.parent_task_id;INSERT INTO board_changes(item_id, source) SELECT NEW.id, 'tasks' WHERE NEW.id IS NOT NULL;INSERT INTO board_changes(item_id, source) SELECT NEW.parent_task_id, 'tasks' WHERE NEW.parent_task_id IS NOT NULL; END;

CREATE TRIGGER board_changes_tasks_DELETE AFTER DELETE ON tasks BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.id, 'tasks' WHERE OLD.id IS NOT NULL;INSERT INTO board_changes(item_id, source) SELECT OLD.parent_task_id, 'tasks' WHERE OLD.parent_task_id IS NOT NULL; END;

CREATE TRIGGER board_changes_board_runtime_epoch_INSERT AFTER INSERT ON board_runtime_epoch BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'board_runtime_epoch' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_board_runtime_epoch_UPDATE AFTER UPDATE ON board_runtime_epoch BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'board_runtime_epoch' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'board_runtime_epoch' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_board_runtime_epoch_DELETE AFTER DELETE ON board_runtime_epoch BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'board_runtime_epoch' WHERE OLD.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_work_attachments_INSERT AFTER INSERT ON work_attachments BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'work_attachments' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_work_attachments_UPDATE AFTER UPDATE ON work_attachments BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'work_attachments' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'work_attachments' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_work_attachments_DELETE AFTER DELETE ON work_attachments BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'work_attachments' WHERE OLD.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_worker_proposals_INSERT AFTER INSERT ON worker_proposals BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'worker_proposals' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_worker_proposals_UPDATE AFTER UPDATE ON worker_proposals BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'worker_proposals' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'worker_proposals' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_worker_proposals_DELETE AFTER DELETE ON worker_proposals BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'worker_proposals' WHERE OLD.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_verdicts_INSERT AFTER INSERT ON pr_review_verdicts BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'pr_review_verdicts' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_verdicts_UPDATE AFTER UPDATE ON pr_review_verdicts BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'pr_review_verdicts' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'pr_review_verdicts' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_verdicts_DELETE AFTER DELETE ON pr_review_verdicts BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'pr_review_verdicts' WHERE OLD.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_operator_questions_INSERT AFTER INSERT ON operator_questions BEGIN INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'operator_questions' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_operator_questions_UPDATE AFTER UPDATE ON operator_questions BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'operator_questions' WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id;INSERT INTO board_changes(item_id, source) SELECT NEW.work_item_id, 'operator_questions' WHERE NEW.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_operator_questions_DELETE AFTER DELETE ON operator_questions BEGIN INSERT INTO board_changes(item_id, source) SELECT OLD.work_item_id, 'operator_questions' WHERE OLD.work_item_id IS NOT NULL; END;

CREATE TRIGGER board_changes_products_INSERT AFTER INSERT ON products BEGIN INSERT INTO board_changes(source) VALUES ('products'); END;

CREATE TRIGGER board_changes_products_UPDATE AFTER UPDATE ON products BEGIN INSERT INTO board_changes(source) VALUES ('products'); END;

CREATE TRIGGER board_changes_products_DELETE AFTER DELETE ON products BEGIN INSERT INTO board_changes(source) VALUES ('products'); END;

CREATE TRIGGER board_changes_projects_INSERT AFTER INSERT ON projects BEGIN INSERT INTO board_changes(source) VALUES ('projects'); END;

CREATE TRIGGER board_changes_projects_UPDATE AFTER UPDATE ON projects BEGIN INSERT INTO board_changes(source) VALUES ('projects'); END;

CREATE TRIGGER board_changes_projects_DELETE AFTER DELETE ON projects BEGIN INSERT INTO board_changes(source) VALUES ('projects'); END;

CREATE TRIGGER board_changes_ideas_INSERT AFTER INSERT ON ideas BEGIN INSERT INTO board_changes(source) VALUES ('ideas'); END;

CREATE TRIGGER board_changes_ideas_UPDATE AFTER UPDATE ON ideas BEGIN INSERT INTO board_changes(source) VALUES ('ideas'); END;

CREATE TRIGGER board_changes_ideas_DELETE AFTER DELETE ON ideas BEGIN INSERT INTO board_changes(source) VALUES ('ideas'); END;

CREATE TRIGGER board_changes_work_item_dependencies_INSERT AFTER INSERT ON work_item_dependencies BEGIN INSERT INTO board_changes(source) VALUES ('work_item_dependencies'); END;

CREATE TRIGGER board_changes_work_item_dependencies_UPDATE AFTER UPDATE ON work_item_dependencies BEGIN INSERT INTO board_changes(source) VALUES ('work_item_dependencies'); END;

CREATE TRIGGER board_changes_work_item_dependencies_DELETE AFTER DELETE ON work_item_dependencies BEGIN INSERT INTO board_changes(source) VALUES ('work_item_dependencies'); END;

CREATE TRIGGER board_changes_work_attention_items_INSERT AFTER INSERT ON work_attention_items BEGIN INSERT INTO board_changes(source) VALUES ('work_attention_items'); END;

CREATE TRIGGER board_changes_work_attention_items_UPDATE AFTER UPDATE ON work_attention_items BEGIN INSERT INTO board_changes(source) VALUES ('work_attention_items'); END;

CREATE TRIGGER board_changes_work_attention_items_DELETE AFTER DELETE ON work_attention_items BEGIN INSERT INTO board_changes(source) VALUES ('work_attention_items'); END;

CREATE TRIGGER board_changes_attention_groups_INSERT AFTER INSERT ON attention_groups BEGIN INSERT INTO board_changes(source) VALUES ('attention_groups'); END;

CREATE TRIGGER board_changes_attention_groups_UPDATE AFTER UPDATE ON attention_groups BEGIN INSERT INTO board_changes(source) VALUES ('attention_groups'); END;

CREATE TRIGGER board_changes_attention_groups_DELETE AFTER DELETE ON attention_groups BEGIN INSERT INTO board_changes(source) VALUES ('attention_groups'); END;

CREATE TRIGGER board_changes_attentions_INSERT AFTER INSERT ON attentions BEGIN INSERT INTO board_changes(source) VALUES ('attentions'); END;

CREATE TRIGGER board_changes_attentions_UPDATE AFTER UPDATE ON attentions BEGIN INSERT INTO board_changes(source) VALUES ('attentions'); END;

CREATE TRIGGER board_changes_attentions_DELETE AFTER DELETE ON attentions BEGIN INSERT INTO board_changes(source) VALUES ('attentions'); END;

CREATE TRIGGER board_changes_planner_runs_INSERT AFTER INSERT ON planner_runs BEGIN INSERT INTO board_changes(source) VALUES ('planner_runs'); END;

CREATE TRIGGER board_changes_planner_runs_UPDATE AFTER UPDATE ON planner_runs BEGIN INSERT INTO board_changes(source) VALUES ('planner_runs'); END;

CREATE TRIGGER board_changes_planner_runs_DELETE AFTER DELETE ON planner_runs BEGIN INSERT INTO board_changes(source) VALUES ('planner_runs'); END;

CREATE TRIGGER board_changes_pr_review_batches_INSERT AFTER INSERT ON pr_review_batches BEGIN INSERT INTO board_changes(source) VALUES ('pr_review_batches'); END;

CREATE TRIGGER board_changes_pr_review_batches_UPDATE AFTER UPDATE ON pr_review_batches BEGIN INSERT INTO board_changes(source) VALUES ('pr_review_batches'); END;

CREATE TRIGGER board_changes_pr_review_batches_DELETE AFTER DELETE ON pr_review_batches BEGIN INSERT INTO board_changes(source) VALUES ('pr_review_batches'); END;

CREATE TRIGGER board_changes_pr_review_batch_members_INSERT AFTER INSERT ON pr_review_batch_members BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_batch_members' FROM (WITH affected(value) AS (SELECT work_item_id FROM work_executions WHERE id = NEW.execution_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_batch_members_UPDATE AFTER UPDATE OF execution_id, role ON pr_review_batch_members BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_batch_members' FROM (WITH affected(value) AS (SELECT work_item_id FROM work_executions WHERE id = OLD.execution_id UNION SELECT work_item_id FROM work_executions WHERE id = NEW.execution_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_batch_members_DELETE AFTER DELETE ON pr_review_batch_members BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_batch_members' FROM (WITH affected(value) AS (SELECT work_item_id FROM work_executions WHERE id = OLD.execution_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_source_series_INSERT AFTER INSERT ON pr_review_guide_source_series BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_series' FROM (WITH affected(value) AS (SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_source_series_UPDATE AFTER UPDATE OF id, root_task_id, canonical_pr_url, guide_lifecycle, readable_version_id, selected_comparison_id, latest_observation_sequence, last_capture_error, request_epoch ON pr_review_guide_source_series BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_series' FROM (WITH affected(value) AS (SELECT OLD.root_task_id UNION SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_source_series_DELETE AFTER DELETE ON pr_review_guide_source_series BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_series' FROM (WITH affected(value) AS (SELECT OLD.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_revision_heads_INSERT AFTER INSERT ON pr_review_guide_revision_heads BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_revision_heads' FROM (WITH affected(value) AS (SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_revision_heads_UPDATE AFTER UPDATE OF root_task_id, revision_task_id, observation_sequence, head_sha, pr_url ON pr_review_guide_revision_heads BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_revision_heads' FROM (WITH affected(value) AS (SELECT OLD.root_task_id UNION SELECT NEW.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_revision_heads_DELETE AFTER DELETE ON pr_review_guide_revision_heads BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_revision_heads' FROM (WITH affected(value) AS (SELECT OLD.root_task_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_updates_INSERT AFTER INSERT ON pr_review_guide_updates BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_updates' FROM (WITH affected(value) AS (SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = NEW.attempt_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_updates_UPDATE AFTER UPDATE OF attempt_id ON pr_review_guide_updates BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_updates' FROM (WITH affected(value) AS (SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = OLD.attempt_id UNION SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = NEW.attempt_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_updates_DELETE AFTER DELETE ON pr_review_guide_updates BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_updates' FROM (WITH affected(value) AS (SELECT s.root_task_id FROM pr_review_guide_attempts a JOIN pr_review_guide_source_series s ON s.id = a.series_id WHERE a.id = OLD.attempt_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_source_comparisons_INSERT AFTER INSERT ON pr_review_guide_source_comparisons BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_comparisons' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_source_comparisons_UPDATE AFTER UPDATE OF id, series_id, head_sha ON pr_review_guide_source_comparisons BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_comparisons' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id UNION SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_source_comparisons_DELETE AFTER DELETE ON pr_review_guide_source_comparisons BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_source_comparisons' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_versions_INSERT AFTER INSERT ON pr_review_guide_versions BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_versions' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = NEW.id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_versions_UPDATE AFTER UPDATE OF id, comparison_id ON pr_review_guide_versions BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_versions' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = OLD.id UNION SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = NEW.id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_versions_DELETE AFTER DELETE ON pr_review_guide_versions BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_versions' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE readable_version_id = OLD.id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_attempts_INSERT AFTER INSERT ON pr_review_guide_attempts BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_attempts' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_attempts_UPDATE AFTER UPDATE OF id, series_id, status, error, finished_at, request_epoch, comparison_id, prompt_version ON pr_review_guide_attempts BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_attempts' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id UNION SELECT root_task_id FROM pr_review_guide_source_series WHERE id = NEW.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_pr_review_guide_attempts_DELETE AFTER DELETE ON pr_review_guide_attempts BEGIN INSERT INTO board_changes(item_id, source) SELECT value, 'pr_review_guide_attempts' FROM (WITH affected(value) AS (SELECT root_task_id FROM pr_review_guide_source_series WHERE id = OLD.series_id) SELECT value FROM affected) WHERE value IS NOT NULL; END;

CREATE TRIGGER board_changes_metadata_INSERT AFTER INSERT ON metadata WHEN NEW.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') BEGIN INSERT INTO board_changes(source) VALUES ('metadata'); END;

CREATE TRIGGER board_changes_metadata_UPDATE AFTER UPDATE ON metadata WHEN OLD.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') OR NEW.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') BEGIN INSERT INTO board_changes(source) VALUES ('metadata'); END;

CREATE TRIGGER board_changes_metadata_DELETE AFTER DELETE ON metadata WHEN OLD.key IN ('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', 'dispatch_paused_origin', 'dispatch_paused_scope') BEGIN INSERT INTO board_changes(source) VALUES ('metadata'); END;

CREATE TRIGGER board_changes_pr_merge_evidence_INSERT
             AFTER INSERT ON pr_merge_evidence BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT root_task_id, 'pr_merge_evidence'
             FROM (WITH affected(root_task_id) AS (SELECT NEW.root_task_id) SELECT root_task_id FROM affected);
             END;

CREATE TRIGGER board_changes_pr_merge_evidence_UPDATE
             AFTER UPDATE ON pr_merge_evidence BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT root_task_id, 'pr_merge_evidence'
             FROM (WITH affected(root_task_id) AS (SELECT OLD.root_task_id UNION SELECT NEW.root_task_id) SELECT root_task_id FROM affected);
             END;

CREATE TRIGGER board_changes_pr_merge_evidence_DELETE
             AFTER DELETE ON pr_merge_evidence BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT root_task_id, 'pr_merge_evidence'
             FROM (WITH affected(root_task_id) AS (SELECT OLD.root_task_id) SELECT root_task_id FROM affected);
             END;

CREATE TRIGGER board_changes_merge_intents_INSERT
             AFTER INSERT ON merge_intents BEGIN
             INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'merge_intents');
             END;

CREATE TRIGGER board_changes_merge_intents_UPDATE
             AFTER UPDATE ON merge_intents BEGIN
             INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'merge_intents');
             END;

CREATE TRIGGER board_changes_merge_intents_DELETE
             AFTER DELETE ON merge_intents BEGIN
             INSERT INTO board_changes(item_id, source) VALUES (OLD.work_item_id, 'merge_intents');
             END;

CREATE TRIGGER board_changes_trunk_merge_intents_INSERT
             AFTER INSERT ON trunk_merge_intents BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'trunk_merge_intents' WHERE NEW.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_trunk_merge_intents_UPDATE
             AFTER UPDATE OF work_item_id, pr_url, status, last_trunk_state ON trunk_merge_intents BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'trunk_merge_intents' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;

CREATE TRIGGER board_changes_trunk_merge_intents_DELETE
             AFTER DELETE ON trunk_merge_intents BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'trunk_merge_intents' WHERE OLD.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_conflict_resolutions_INSERT
             AFTER INSERT ON conflict_resolutions BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'conflict_resolutions' WHERE NEW.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_conflict_resolutions_UPDATE
             AFTER UPDATE OF work_item_id, status, revision_task_id ON conflict_resolutions BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'conflict_resolutions' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;

CREATE TRIGGER board_changes_conflict_resolutions_DELETE
             AFTER DELETE ON conflict_resolutions BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'conflict_resolutions' WHERE OLD.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_ci_remediations_INSERT
             AFTER INSERT ON ci_remediations BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'ci_remediations' WHERE NEW.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_ci_remediations_UPDATE
             AFTER UPDATE OF work_item_id, pr_url, head_sha_at_trigger, status, failure_reason ON ci_remediations BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'ci_remediations' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;

CREATE TRIGGER board_changes_ci_remediations_DELETE
             AFTER DELETE ON ci_remediations BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'ci_remediations' WHERE OLD.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_work_item_file_count_allowances_INSERT
             AFTER INSERT ON work_item_file_count_allowances BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'work_item_file_count_allowances' WHERE NEW.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_work_item_file_count_allowances_UPDATE
             AFTER UPDATE OF work_item_id, files, file_limit, execution_id, recorded_at ON work_item_file_count_allowances BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'work_item_file_count_allowances' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;

CREATE TRIGGER board_changes_work_item_file_count_allowances_DELETE
             AFTER DELETE ON work_item_file_count_allowances BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'work_item_file_count_allowances' WHERE OLD.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_project_plan_proposals_INSERT
             AFTER INSERT ON project_plan_proposals BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT NEW.design_task_id, 'project_plan_proposals'
                 WHERE NEW.design_task_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_project_plan_proposals_UPDATE
             AFTER UPDATE ON project_plan_proposals BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT value, 'project_plan_proposals' FROM (
                     WITH affected(value) AS (
                         SELECT OLD.design_task_id UNION SELECT NEW.design_task_id
                     ) SELECT value FROM affected
                 ) WHERE value IS NOT NULL;
             END;

CREATE TRIGGER board_changes_project_plan_proposals_DELETE
             AFTER DELETE ON project_plan_proposals BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT OLD.design_task_id, 'project_plan_proposals'
                 WHERE OLD.design_task_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_work_item_creation_provenance_INSERT
             AFTER INSERT ON work_item_creation_provenance BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.work_item_id, 'work_item_creation_provenance' WHERE NEW.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_work_item_creation_provenance_UPDATE
             AFTER UPDATE ON work_item_creation_provenance BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT value, 'work_item_creation_provenance' FROM (
               WITH affected(value) AS (
                 SELECT OLD.work_item_id UNION SELECT NEW.work_item_id
               ) SELECT value FROM affected
             ) WHERE value IS NOT NULL;
             END;

CREATE TRIGGER board_changes_work_item_creation_provenance_DELETE
             AFTER DELETE ON work_item_creation_provenance BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.work_item_id, 'work_item_creation_provenance' WHERE OLD.work_item_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_gatekeeper_actions_provenance_INSERT
             AFTER INSERT ON gatekeeper_actions
             WHEN NEW.action_kind IN ('file_boss_bug', 'create_followup', 'create_prerequisite', 'create_revision')
             BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT NEW.target_id, 'gatekeeper_actions' WHERE NEW.target_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_gatekeeper_actions_provenance_DELETE
             AFTER DELETE ON gatekeeper_actions
             WHEN OLD.action_kind IN ('file_boss_bug', 'create_followup', 'create_prerequisite', 'create_revision')
             BEGIN
             INSERT INTO board_changes(item_id, source)
             SELECT OLD.target_id, 'gatekeeper_actions' WHERE OLD.target_id IS NOT NULL;
             END;

CREATE TRIGGER board_changes_gatekeeper_events_provenance_INSERT
                 AFTER INSERT ON gatekeeper_events BEGIN
                 INSERT INTO board_changes(item_id, source) SELECT id, 'gatekeeper_events' FROM (SELECT NEW.id AS id);
                 END;

CREATE TRIGGER board_changes_gatekeeper_events_provenance_UPDATE
                 AFTER UPDATE ON gatekeeper_events BEGIN
                 INSERT INTO board_changes(item_id, source) SELECT id, 'gatekeeper_events' FROM (SELECT OLD.id AS id UNION SELECT NEW.id);
                 END;

CREATE TRIGGER board_changes_gatekeeper_events_provenance_DELETE
                 AFTER DELETE ON gatekeeper_events BEGIN
                 INSERT INTO board_changes(item_id, source) SELECT id, 'gatekeeper_events' FROM (SELECT OLD.id AS id);
                 END;

CREATE TRIGGER board_changes_automations_provenance_UPDATE
             AFTER UPDATE OF name ON automations BEGIN
             INSERT INTO board_changes(source) VALUES ('automations');
             END;

CREATE TRIGGER board_changes_automations_provenance_DELETE
             AFTER DELETE ON automations BEGIN
             INSERT INTO board_changes(source) VALUES ('automations');
             END;

CREATE TABLE merge_request_endings (
            intent_id TEXT PRIMARY KEY REFERENCES merge_intents(id),
            explanation TEXT NOT NULL,
            comparison_attempted_at INTEGER
         );

CREATE INDEX merge_repair_owner_questions ON merge_intent_review_attempts(intent_id, head_sha)
            WHERE error_class = 'owner_judgement_required';

CREATE TRIGGER merge_repair_note_clear_on_head
         AFTER UPDATE OF pr_head_sha ON tasks
         WHEN NULLIF(TRIM(NEW.pr_head_sha), '') IS NOT NULL
         BEGIN
            UPDATE merge_intents SET on_card = 0
            WHERE work_item_id = NEW.id AND status = 'needs_review' AND on_card = 1
              AND decided_head_sha != TRIM(NEW.pr_head_sha)
              AND id IN (SELECT intent_id FROM merge_request_endings);
         END;

CREATE TABLE coordinator_history_sessions (
            session_id          TEXT PRIMARY KEY,
            source_kind         TEXT NOT NULL,
            generation_id       TEXT UNIQUE,
            provider_session_id TEXT,
            driver              TEXT NOT NULL,
            spawn_token         TEXT,
            start_reason        TEXT,
            handoff_write_id    TEXT,
            source_key          TEXT NOT NULL UNIQUE,
            started_at          INTEGER NOT NULL,
            ended_at            INTEGER
        );

CREATE TABLE coordinator_history_turns (
            turn_uid                 TEXT PRIMARY KEY,
            session_id               TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
            turn_seq                 INTEGER NOT NULL,
            primary_product_id       TEXT REFERENCES products(id),
            product_source           TEXT NOT NULL,
            compaction_before        INTEGER NOT NULL DEFAULT 0,
            latent_work_items_json   TEXT NOT NULL DEFAULT '[]',
            referenced_entities_json TEXT NOT NULL DEFAULT '[]',
            owner_excerpt            TEXT NOT NULL DEFAULT '',
            reply_excerpt            TEXT NOT NULL DEFAULT '',
            started_at               INTEGER NOT NULL,
            ended_at                 INTEGER NOT NULL
        );

CREATE INDEX idx_coord_hist_turns_time
            ON coordinator_history_turns(started_at DESC, turn_uid DESC);

CREATE INDEX idx_coord_hist_turns_session
            ON coordinator_history_turns(session_id, turn_seq);

CREATE TABLE coordinator_history_turn_products (
            turn_uid    TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
            product_id  TEXT NOT NULL REFERENCES products(id),
            PRIMARY KEY (turn_uid, product_id)
        );

CREATE INDEX idx_coord_hist_turn_products_by_product
            ON coordinator_history_turn_products(product_id, turn_uid);

CREATE TABLE coordinator_history_items (
            item_uid        TEXT PRIMARY KEY,
            session_id      TEXT NOT NULL REFERENCES coordinator_history_sessions(session_id) ON DELETE CASCADE,
            turn_uid        TEXT NOT NULL REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
            item_id         TEXT NOT NULL,
            item_seq        INTEGER NOT NULL,
            created_at      INTEGER NOT NULL,
            item_kind       TEXT NOT NULL,
            item_json       TEXT NOT NULL
        );

CREATE INDEX idx_coord_hist_items_session_seq
            ON coordinator_history_items(session_id, item_seq);

CREATE INDEX idx_coord_hist_items_turn_seq
            ON coordinator_history_items(turn_uid, item_seq);

CREATE INDEX idx_coord_hist_items_created
            ON coordinator_history_items(created_at DESC, item_seq DESC);

CREATE VIRTUAL TABLE coordinator_history_fts USING fts5(
            item_uid UNINDEXED,
            turn_uid UNINDEXED,
            searchable_text
        );

CREATE TRIGGER history_question_withdrawn
         AFTER UPDATE OF status ON operator_questions
         WHEN NEW.status = 'withdrawn' AND OLD.status != 'withdrawn'
         BEGIN
           UPDATE operator_questions SET withdrawn_at = strftime('%s','now') WHERE id = NEW.id;
         END;

CREATE TRIGGER history_question_insert_withdrawn
         AFTER INSERT ON operator_questions
         WHEN NEW.status = 'withdrawn' AND NEW.withdrawn_at IS NULL
         BEGIN
           UPDATE operator_questions SET withdrawn_at = strftime('%s','now') WHERE id = NEW.id;
         END;

CREATE TRIGGER history_revision_delivered
         AFTER UPDATE OF status ON tasks
         WHEN NEW.kind = 'revision' AND NEW.status IN ('in_review', 'done')
           AND OLD.status NOT IN ('in_review', 'done') AND NEW.revision_delivered_at IS NULL
         BEGIN
           UPDATE tasks SET revision_delivered_at = strftime('%s','now') WHERE id = NEW.id;
         END;

CREATE TRIGGER history_revision_insert_delivered
         AFTER INSERT ON tasks
         WHEN NEW.kind = 'revision' AND NEW.status IN ('in_review', 'done')
           AND NEW.revision_delivered_at IS NULL
         BEGIN
           UPDATE tasks SET revision_delivered_at = COALESCE(NEW.completed_at, strftime('%s','now'))
           WHERE id = NEW.id;
         END;

CREATE TRIGGER history_execution_head_observed
         AFTER UPDATE OF pr_head_after, revision_stop_contributed_head ON work_executions
         WHEN NULLIF(COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after), '') IS NOT NULL
           AND COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after)
               IS NOT COALESCE(OLD.revision_stop_contributed_head, OLD.pr_head_after)
         BEGIN
           UPDATE work_executions SET pr_head_recorded_at = strftime('%s','now') WHERE id = NEW.id;
         END;

CREATE TRIGGER history_execution_insert_head
         AFTER INSERT ON work_executions
         WHEN NULLIF(COALESCE(NEW.revision_stop_contributed_head, NEW.pr_head_after), '') IS NOT NULL
           AND NEW.pr_head_recorded_at IS NULL
         BEGIN
           UPDATE work_executions SET pr_head_recorded_at = strftime('%s','now') WHERE id = NEW.id;
         END;

CREATE TABLE coordinator_threads (
            id                  TEXT PRIMARY KEY,
            primary_product_id  TEXT NOT NULL REFERENCES products(id),
            product_source      TEXT NOT NULL,
            title               TEXT NOT NULL,
            title_source        TEXT NOT NULL,
            status_line         TEXT NOT NULL DEFAULT '',
            status              TEXT NOT NULL CHECK (status IN ('active','reported','resolved','closed','expired')),
            creation_trigger    TEXT NOT NULL,
            primary_project_id  TEXT REFERENCES projects(id),
            session_mode        TEXT NOT NULL DEFAULT 'tagged' CHECK (session_mode IN ('tagged','forked')),
            fork_generation_id  TEXT,
            pending_notice_text TEXT,
            created_at          INTEGER NOT NULL,
            updated_at          INTEGER NOT NULL,
            last_activity_at    INTEGER NOT NULL,
            reported_at         INTEGER,
            last_seen_at        INTEGER,
            unrelated_turns_since_report INTEGER NOT NULL DEFAULT 0,
            closed_at           INTEGER,
            close_reason        TEXT
        );

CREATE INDEX idx_coord_threads_primary_project
            ON coordinator_threads(primary_project_id) WHERE primary_project_id IS NOT NULL;

CREATE TABLE coordinator_thread_products (
            thread_id   TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            product_id  TEXT NOT NULL REFERENCES products(id),
            added_at    INTEGER NOT NULL,
            PRIMARY KEY (thread_id, product_id)
        );

CREATE INDEX idx_coord_thread_products_by_product
            ON coordinator_thread_products(product_id, thread_id);

CREATE TABLE coordinator_thread_links (
            thread_id    TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            target_kind  TEXT NOT NULL,
            target_id    TEXT NOT NULL,
            product_id   TEXT,
            created_at   INTEGER NOT NULL,
            PRIMARY KEY (thread_id, target_kind, target_id)
        );

CREATE INDEX idx_coord_thread_links_by_target
            ON coordinator_thread_links(target_kind, target_id);

CREATE TABLE coordinator_thread_items (
            thread_id      TEXT NOT NULL REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            item_uid       TEXT NOT NULL REFERENCES coordinator_history_items(item_uid) ON DELETE CASCADE,
            turn_uid       TEXT REFERENCES coordinator_history_turns(turn_uid) ON DELETE CASCADE,
            tag_source     TEXT NOT NULL,
            created_at     INTEGER NOT NULL,
            PRIMARY KEY (thread_id, item_uid)
        );

CREATE INDEX idx_coord_thread_items_by_item
            ON coordinator_thread_items(item_uid);

CREATE INDEX idx_coord_thread_items_by_turn
            ON coordinator_thread_items(turn_uid);

CREATE INDEX idx_coord_thread_items_by_thread
            ON coordinator_thread_items(thread_id, turn_uid, item_uid);

CREATE UNIQUE INDEX idx_coord_threads_open_project ON coordinator_threads(primary_project_id) WHERE primary_project_id IS NOT NULL AND status IN ('active','reported') AND creation_trigger != 'manual';

CREATE TABLE merge_conflict_owed_fixes (
             merge_intent_id TEXT    PRIMARY KEY NOT NULL REFERENCES merge_intents(id) ON DELETE CASCADE,
             source          TEXT    NOT NULL,
             head_sha        TEXT,
             observed_at     INTEGER NOT NULL,
             declined_reason TEXT
         );

CREATE TRIGGER board_changes_merge_conflict_owed_fixes_INSERT
                 AFTER INSERT ON merge_conflict_owed_fixes BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT work_item_id, 'merge_conflict_owed_fixes' FROM merge_intents
                  WHERE id = NEW.merge_intent_id;
                 END;

CREATE TRIGGER board_changes_merge_conflict_owed_fixes_UPDATE
                 AFTER UPDATE ON merge_conflict_owed_fixes BEGIN
                 INSERT INTO board_changes(item_id, source)
                 SELECT work_item_id, 'merge_conflict_owed_fixes' FROM merge_intents
                  WHERE id = NEW.merge_intent_id;
                 END;

CREATE TABLE utility_call_usage (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            call_id TEXT NOT NULL UNIQUE,
            utility_task TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            recorded_at INTEGER NOT NULL,
            input_tokens INTEGER,
            output_tokens INTEGER,
            cache_read_tokens INTEGER,
            cache_creation_tokens INTEGER,
            cache_creation_5m_tokens INTEGER,
            cache_creation_1h_tokens INTEGER,
            usage_unavailable TEXT,
            owner_task_id TEXT,
            source_execution_id TEXT,
            family_root_id TEXT,
            experiment_arms TEXT
        );

CREATE INDEX idx_utility_call_usage_created_at
            ON utility_call_usage(created_at);

CREATE INDEX idx_utility_call_usage_owner
            ON utility_call_usage(owner_task_id) WHERE owner_task_id IS NOT NULL;

CREATE INDEX idx_utility_call_usage_family
            ON utility_call_usage(family_root_id) WHERE family_root_id IS NOT NULL;

CREATE TABLE fleet_episodes (
            id TEXT PRIMARY KEY,
            condition_kind TEXT NOT NULL,
            scope_json TEXT NOT NULL,
            condition_json TEXT NOT NULL,
            opened_at INTEGER NOT NULL,
            closed_at INTEGER,
            review_state TEXT NOT NULL DEFAULT 'suppressed'
                CHECK (review_state IN ('suppressed', 'queued', 'evaluating', 'reviewed')),
            coordinator_spawn_token TEXT,
            review_started_at INTEGER,
            evaluation_attempts INTEGER NOT NULL DEFAULT 0,
            reviewed_at INTEGER,
            review_decision TEXT CHECK (review_decision IN ('acted', 'waited', 'escalated')),
            decision_summary TEXT
        );

CREATE UNIQUE INDEX fleet_episodes_one_active_scope
            ON fleet_episodes(condition_kind, scope_json) WHERE closed_at IS NULL;

CREATE INDEX fleet_episodes_review_queue ON fleet_episodes(review_state, opened_at)
            WHERE closed_at IS NULL;

CREATE INDEX fleet_episodes_by_reviewer ON fleet_episodes(coordinator_spawn_token, review_state)
            WHERE coordinator_spawn_token IS NOT NULL;

CREATE TABLE fleet_episode_actions (
            id TEXT PRIMARY KEY,
            gatekeeper_event_id TEXT NOT NULL REFERENCES fleet_episodes(id),
            action_kind TEXT NOT NULL,
            target_id TEXT NOT NULL,
            detail_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

CREATE INDEX fleet_episode_actions_by_episode ON fleet_episode_actions(gatekeeper_event_id, created_at);

CREATE TABLE review_driver_events (
           id INTEGER PRIMARY KEY, batch_id TEXT NOT NULL REFERENCES pr_review_batches(id) ON DELETE CASCADE,
           member_id TEXT NOT NULL REFERENCES pr_review_batch_members(id) ON DELETE CASCADE,
           execution_id TEXT, kind TEXT NOT NULL, summary TEXT NOT NULL, diagnostics TEXT NOT NULL,
           created_at TEXT NOT NULL);

CREATE INDEX review_driver_events_batch ON review_driver_events(batch_id, id);

CREATE INDEX review_driver_events_member ON review_driver_events(member_id, id);

CREATE INDEX review_driver_batch_head
           ON pr_review_batches(cycle_root_id, phase, target_sha, generation DESC);

CREATE TRIGGER review_driver_event_epoch AFTER INSERT ON review_driver_events
         BEGIN
           INSERT INTO board_review_epoch(work_item_id, epoch)
             SELECT cycle_root_id, 1 FROM pr_review_batches WHERE id=NEW.batch_id
             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;
         END;

CREATE TRIGGER review_driver_batch_wait_epoch
         AFTER UPDATE OF quota_parked_reason ON pr_review_batches
         WHEN OLD.quota_parked_reason IS NOT NEW.quota_parked_reason
         BEGIN
           INSERT INTO board_review_epoch(work_item_id, epoch) VALUES(NEW.cycle_root_id, 1)
             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;
         END;

CREATE TRIGGER review_driver_execution_wait_epoch
         AFTER UPDATE OF dispatch_wait_reason, dispatch_not_before_source ON work_executions
         WHEN NEW.kind='pr_review' AND (OLD.dispatch_wait_reason IS NOT NEW.dispatch_wait_reason
           OR OLD.dispatch_not_before_source IS NOT NEW.dispatch_not_before_source)
         BEGIN
           INSERT INTO board_review_epoch(work_item_id, epoch) VALUES(NEW.work_item_id, 1)
             ON CONFLICT(work_item_id) DO UPDATE SET epoch=epoch+1;
         END;

CREATE TRIGGER post_start_member_insert AFTER INSERT ON post_start_members BEGIN
             INSERT INTO post_start_items(island, work_item_id, failures)
             VALUES (NEW.island, NEW.work_item_id, 1)
             ON CONFLICT(island, work_item_id) DO UPDATE SET failures = failures + 1;
             UPDATE post_start_islands SET failures = failures + 1,
                 distinct_items = distinct_items + (
                     SELECT failures = 1 FROM post_start_items
                     WHERE island = NEW.island AND work_item_id = NEW.work_item_id),
                 recent_items = (SELECT COUNT(DISTINCT work_item_id) FROM (
                     SELECT work_item_id FROM post_start_members WHERE island = NEW.island
                     ORDER BY sequence DESC LIMIT 5))
             WHERE id = NEW.island;
         END;

CREATE TRIGGER post_start_member_delete AFTER DELETE ON post_start_members BEGIN
             UPDATE post_start_islands SET failures = failures - 1,
                 distinct_items = distinct_items - (
                     SELECT failures = 1 FROM post_start_items
                     WHERE island = OLD.island AND work_item_id = OLD.work_item_id),
                 recent_items = (SELECT COUNT(DISTINCT work_item_id) FROM (
                     SELECT work_item_id FROM post_start_members WHERE island = OLD.island
                     ORDER BY sequence DESC LIMIT 5))
             WHERE id = OLD.island;
             UPDATE post_start_items SET failures = failures - 1
             WHERE island = OLD.island AND work_item_id = OLD.work_item_id;
             DELETE FROM post_start_items WHERE island = OLD.island
                 AND work_item_id = OLD.work_item_id AND failures = 0;
         END;

CREATE TRIGGER post_start_terminal_insert AFTER INSERT ON post_start_terminals BEGIN
             INSERT INTO post_start_islands(driver, worker_kind)
             SELECT TRIM(x.driver), CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END FROM work_executions x
             WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND x.started_at IS NOT NULL
         AND NULLIF(TRIM(x.driver), '') IS NOT NULL
         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))
         
          AND x.status <> 'completed'
               AND NOT EXISTS (SELECT 1 FROM post_start_pairs p
                               WHERE p.driver = TRIM(x.driver) AND p.worker_kind = CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END);
             INSERT OR IGNORE INTO post_start_pairs(driver, worker_kind, island)
             SELECT TRIM(x.driver), CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END, last_insert_rowid() FROM work_executions x
             WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND x.started_at IS NOT NULL
         AND NULLIF(TRIM(x.driver), '') IS NOT NULL
         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))
         
          AND x.status <> 'completed';
             UPDATE post_start_terminals SET island = (
                 SELECT p.island FROM work_executions x JOIN post_start_pairs p
                 ON p.driver = TRIM(x.driver) AND p.worker_kind = CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END
                 WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND x.started_at IS NOT NULL
         AND NULLIF(TRIM(x.driver), '') IS NOT NULL
         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))
         
          AND x.status <> 'completed')
             WHERE sequence = NEW.sequence;
             INSERT INTO post_start_members(execution_id, sequence, island, work_item_id, finish_epoch)
             SELECT x.id, NEW.sequence, t.island, x.work_item_id,
                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER))
             FROM work_executions x CROSS JOIN post_start_terminals t ON t.execution_id = x.id
             WHERE x.id = NEW.execution_id AND t.island IS NOT NULL AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND x.started_at IS NOT NULL
         AND NULLIF(TRIM(x.driver), '') IS NOT NULL
         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))
         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),
                 (SELECT r.error_text FROM work_runs r
                  WHERE r.execution_id = x.id
                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))
         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'
              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites'));
             DELETE FROM post_start_pairs WHERE (driver, worker_kind) IN (
                 SELECT TRIM(x.driver), CASE x.kind WHEN 'answer_agent' THEN 'answer-agent' WHEN 'automation_triage' THEN 'triage' WHEN 'chore_implementation' THEN 'standard' WHEN 'ci_remediation' THEN 'standard' WHEN 'conflict_resolution' THEN 'standard' WHEN 'investigation_implementation' THEN 'standard' WHEN 'pr_review' THEN 'reviewer' WHEN 'pr_review_guide' THEN 'review-guide' WHEN 'product_design' THEN 'standard' WHEN 'project_design' THEN 'standard' WHEN 'progression' THEN 'progression' WHEN 'revision_implementation' THEN 'standard' WHEN 'task_implementation' THEN 'standard' ELSE x.kind END FROM work_executions x
                 WHERE x.id = NEW.execution_id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND x.started_at IS NOT NULL
         AND NULLIF(TRIM(x.driver), '') IS NOT NULL
         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))
         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),
                 (SELECT r.error_text FROM work_runs r
                  WHERE r.execution_id = x.id
                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))
         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'
              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites')) AND x.status = 'completed');
             DELETE FROM post_start_pairs WHERE (driver, worker_kind) IN (
                 SELECT driver, worker_kind FROM post_start_resets WHERE sequence = NEW.sequence);
         END;

CREATE TRIGGER post_start_execution_insert AFTER INSERT ON work_executions
         WHEN NEW.status IN ('completed', 'failed', 'orphaned', 'abandoned') BEGIN
             INSERT INTO post_start_terminals(execution_id) VALUES (NEW.id);
         END;

CREATE TRIGGER post_start_execution_terminal AFTER UPDATE OF status ON work_executions
         WHEN NEW.status <> OLD.status BEGIN
             DELETE FROM post_start_members WHERE execution_id = NEW.id;
             DELETE FROM post_start_terminals WHERE execution_id = NEW.id;
             INSERT INTO post_start_terminals(execution_id)
             SELECT NEW.id WHERE NEW.status IN ('completed', 'failed', 'orphaned', 'abandoned');
         END;

CREATE TRIGGER post_start_execution_classification
         AFTER UPDATE OF last_error, launch_failed, started_at, terminal_cause, run_done_outcome ON work_executions
         WHEN NEW.status = OLD.status BEGIN
             DELETE FROM post_start_members WHERE execution_id = NEW.id
               AND NOT EXISTS (SELECT 1 FROM work_executions x WHERE x.id = NEW.id AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND x.started_at IS NOT NULL
         AND NULLIF(TRIM(x.driver), '') IS NOT NULL
         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))
         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),
                 (SELECT r.error_text FROM work_runs r
                  WHERE r.execution_id = x.id
                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))
         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'
              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites')));
             INSERT OR IGNORE INTO post_start_members(execution_id, sequence, island, work_item_id, finish_epoch)
             SELECT x.id, t.sequence, t.island, x.work_item_id,
                    COALESCE(CAST(x.finished_at AS INTEGER), CAST(x.created_at AS INTEGER))
             FROM work_executions x CROSS JOIN post_start_terminals t ON t.execution_id = x.id
             WHERE x.id = NEW.id AND t.island IS NOT NULL AND x.status IN ('completed', 'failed', 'orphaned', 'abandoned')
         AND x.started_at IS NOT NULL
         AND NULLIF(TRIM(x.driver), '') IS NOT NULL
         AND NOT ((x.status = 'failed' AND (x.launch_failed = 1 OR x.started_at IS NULL)))
         AND NOT ((x.status IN ('failed','orphaned','abandoned') AND (EXISTS (WITH _env(_env_err) AS MATERIALIZED (SELECT LOWER(COALESCE(NULLIF(TRIM(x.last_error), ''),
                 (SELECT r.error_text FROM work_runs r
                  WHERE r.execution_id = x.id
                  ORDER BY r.created_at DESC, r.id DESC LIMIT 1), ''))) SELECT 1 FROM _env WHERE _env_err LIKE '%enotfound%' OR _env_err LIKE '%getaddrinfo%' OR _env_err LIKE '%econnrefused%' OR _env_err LIKE '%connection refused%' OR _env_err LIKE '%connectionrefused%' OR _env_err LIKE '%enetunreach%' OR _env_err LIKE '%network is unreachable%' OR _env_err LIKE '%ehostunreach%' OR _env_err LIKE '%no route to host%' OR _env_err LIKE '%temporary failure in name resolution%' OR _env_err LIKE '%can''t reach the api%' OR _env_err LIKE '%cannot reach the api%' OR _env_err LIKE '%cant reach the api%' OR _env_err LIKE '%unable to connect to api%'))))
         AND (COALESCE((SELECT value FROM metadata WHERE key = 'post_start_streak_intentional_outcomes'), 'true') = 'false'
              OR (x.terminal_cause IS NULL AND COALESCE(x.run_done_outcome, '') <> 'waiting_prerequisites'));
         END;

CREATE TRIGGER post_start_run_insert AFTER INSERT ON work_runs BEGIN
                 UPDATE work_executions SET last_error = last_error
                 WHERE id = NEW.execution_id AND status IN ('failed', 'orphaned', 'abandoned')
                   AND NULLIF(TRIM(last_error), '') IS NULL;
             END;

CREATE TRIGGER post_start_run_update AFTER UPDATE OF error_text ON work_runs BEGIN
                 UPDATE work_executions SET last_error = last_error
                 WHERE id = NEW.execution_id AND status IN ('failed', 'orphaned', 'abandoned')
                   AND NULLIF(TRIM(last_error), '') IS NULL;
             END;

CREATE TABLE coordinator_thread_rpc_observations (
            generation TEXT NOT NULL, turn_id TEXT NOT NULL, target_id TEXT NOT NULL,
            operation TEXT NOT NULL, started INTEGER NOT NULL,
            PRIMARY KEY(generation,turn_id,target_id,operation)
         );

CREATE TABLE coordinator_thread_work_states (
            target_id TEXT PRIMARY KEY, state TEXT NOT NULL, revision INTEGER NOT NULL
         );

CREATE TABLE coordinator_thread_notices (
            id TEXT PRIMARY KEY, text TEXT NOT NULL, thread_ids TEXT NOT NULL,
            item_uid TEXT, created_at INTEGER NOT NULL
         );

CREATE TABLE coordinator_thread_agent_activity (
            thread_id TEXT PRIMARY KEY REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            status_line TEXT NOT NULL
         );

CREATE INDEX coordinator_thread_notices_pending ON coordinator_thread_notices(created_at)
            WHERE item_uid IS NULL;

CREATE INDEX coordinator_thread_notice_items ON coordinator_history_items(item_id) WHERE item_kind='notice';

CREATE TABLE work_item_creation_triggers (
             work_item_id TEXT PRIMARY KEY,
             kind         TEXT NOT NULL,
             trigger_json TEXT NOT NULL,
             recorded_at  TEXT NOT NULL
         );

CREATE TABLE execution_wait_resumes (
            wait_id TEXT PRIMARY KEY REFERENCES execution_declared_waits(id) ON DELETE CASCADE,
            probe_id TEXT,
            state TEXT NOT NULL CHECK (state IN ('queued', 'writing', 'written', 'resumed', 'failed')),
            observed_at INTEGER NOT NULL,
            detail TEXT NOT NULL
        );

CREATE VIEW card_merge_intents AS
         SELECT work_item_id, json_object(
    'id', id, 'work_item_id', work_item_id, 'pr_url', pr_url, 'status', status,
    'approved_head_sha', approved_head_sha, 'decided_head_sha', decided_head_sha,
    'reason', reason, 'detail', detail, 'automatic_merges', automatic_merges,
    'retry_at', CASE WHEN status = 'active' AND detail LIKE '%; Boss will retry automatically'
         THEN (SELECT next_retry_at FROM merge_github_retries WHERE intent_id = merge_intents.id) END,
         'head_bounce', json(head_bounce), 'requested_at', created_at, 'ended_at', ended_at) AS view_json FROM merge_intents WHERE on_card = 1;

CREATE TABLE work_item_target_repo (
             work_item_id        TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE ON UPDATE CASCADE,
             repo_remote_url     TEXT NOT NULL,
             declared_by         TEXT NOT NULL,
             gatekeeper_event_id TEXT,
             declared_at         TEXT NOT NULL
         );
