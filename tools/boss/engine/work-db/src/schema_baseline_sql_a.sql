-- Captured from boss-v1.0.1550 (1ac2bb0c) by applying the 1.0.707 baseline plus every migration shipped in that release, in sqlite creation order.
CREATE TABLE answer_agent_runs (
             id                 TEXT PRIMARY KEY,
             comment_id         TEXT NOT NULL REFERENCES work_comments(id),
             artifact_kind      TEXT NOT NULL,
             artifact_id        TEXT NOT NULL,
             doc_version        TEXT NOT NULL,
             thread_turn        INTEGER NOT NULL DEFAULT 0,
             status             TEXT NOT NULL,
             workspace_lease_id TEXT,
             reply_body         TEXT,
             error_kind         TEXT,
             created_at         TEXT NOT NULL,
             completed_at       TEXT,
             execution_id       TEXT REFERENCES work_executions(id) ON DELETE SET NULL
         , workspace_positioned INTEGER);

CREATE TABLE attention_group_short_id_sequences (
             product_id  TEXT PRIMARY KEY REFERENCES products(id),
             next_value  INTEGER NOT NULL DEFAULT 1
         );

CREATE TABLE attention_groups (
             id                         TEXT PRIMARY KEY,
             product_id                 TEXT NOT NULL REFERENCES products(id),
             short_id                   INTEGER,
             kind                       TEXT NOT NULL,
             association_project_id     TEXT REFERENCES projects(id),
             association_task_id        TEXT REFERENCES tasks(id),
             source_kind                TEXT NOT NULL,
             source_task_id             TEXT,
             source_run_id              TEXT,
             source_doc_path            TEXT,
             source_doc_repo_remote_url TEXT,
             source_doc_branch          TEXT,
             grouping_key               TEXT NOT NULL,
             generation                 INTEGER NOT NULL DEFAULT 0,
             state                      TEXT NOT NULL DEFAULT 'open',
             produced_artifact_kind     TEXT,
             produced_artifact_ref      TEXT,
             created_at                 TEXT NOT NULL,
             actioned_at                TEXT,
             dismissed_at               TEXT, dismissed_reason TEXT,
             CHECK (
                 (association_project_id IS NOT NULL AND association_task_id IS NULL)
                 OR (association_project_id IS NULL  AND association_task_id IS NOT NULL)
             )
         );

CREATE TABLE attention_merges (
             id                      TEXT PRIMARY KEY,
             canonical_attention_id  TEXT REFERENCES attentions(id),
             canonical_work_item_id  TEXT,
             product_id              TEXT NOT NULL,
             trigger                 TEXT NOT NULL,
             duplicate_attention_id  TEXT,
             candidate_summary       TEXT NOT NULL,
             candidate_source        TEXT,
             model                   TEXT NOT NULL,
             decision_rationale      TEXT,
             edits_applied           TEXT,
             created_at              TEXT NOT NULL
         );

CREATE TABLE attentions (
             id                  TEXT PRIMARY KEY,
             group_id            TEXT NOT NULL
                                     REFERENCES attention_groups(id) ON DELETE CASCADE,
             ordinal             INTEGER NOT NULL,
             source_anchor       TEXT,
             answer_state        TEXT NOT NULL DEFAULT 'open',
             created_at          TEXT NOT NULL,
             answered_at         TEXT,
             question_type       TEXT,
             prompt_text         TEXT,
             choice_options      TEXT,
             answer              TEXT,
             proposed_name       TEXT,
             proposed_description TEXT,
             proposed_effort     TEXT,
             proposed_work_kind  TEXT,
             rationale           TEXT,
             confidence_source   TEXT NOT NULL DEFAULT 'structured'
         , score INTEGER NOT NULL DEFAULT 1, merged_into_attention_id TEXT, linked_work_item_id TEXT, source_proposal_id TEXT, answer_actor TEXT NOT NULL DEFAULT 'human');

CREATE TABLE automation_dedup_suppressions (
             id                 TEXT PRIMARY KEY,
             automation_id      TEXT NOT NULL REFERENCES automations(id),
             surviving_task_id  TEXT NOT NULL REFERENCES tasks(id),
             attempted_name     TEXT NOT NULL,
             matched_on         TEXT NOT NULL,
             match_key          TEXT NOT NULL,
             created_at         TEXT NOT NULL
         );

CREATE TABLE automation_runs (
             id                   TEXT PRIMARY KEY,
             automation_id        TEXT NOT NULL REFERENCES automations(id),
             scheduled_for        TEXT NOT NULL,
             started_at           TEXT NOT NULL,
             finished_at          TEXT,
             triage_execution_id  TEXT,
             outcome              TEXT NOT NULL,
             produced_task_id     TEXT REFERENCES tasks(id),
             detail               TEXT
         , first_attempted_at TEXT);

CREATE TABLE automation_short_id_sequences (
             product_id  TEXT PRIMARY KEY REFERENCES products(id),
             next_value  INTEGER NOT NULL DEFAULT 1
         );

CREATE TABLE automations (
             id                    TEXT PRIMARY KEY,
             short_id              INTEGER,
             product_id            TEXT NOT NULL REFERENCES products(id),
             name                  TEXT NOT NULL,
             repo_remote_url       TEXT,
             trigger_kind          TEXT NOT NULL,
             trigger_config        TEXT NOT NULL,
             standing_instruction  TEXT NOT NULL,
             open_task_limit       INTEGER NOT NULL DEFAULT 1,
             catch_up_window_secs  INTEGER,
             enabled               INTEGER NOT NULL DEFAULT 1,
             created_via           TEXT NOT NULL DEFAULT 'unknown',
             created_at            TEXT NOT NULL,
             updated_at            TEXT NOT NULL,
             last_fired_at         TEXT,
             last_outcome          TEXT,
             next_due_at           TEXT
         );

CREATE TABLE boothby_actions (
             id            TEXT PRIMARY KEY,
             -- NOT NULL per the design: an action is always part of a pass.
             -- ON DELETE CASCADE so the retention prune of old passes takes
             -- their journal detail with them (design §Retention).
             pass_id       TEXT NOT NULL REFERENCES boothby_passes(id) ON DELETE CASCADE,
             -- Ordinal within the pass; `(pass_id, seq)` is the read order.
             seq           INTEGER NOT NULL,
             -- Catalogue slug, e.g. 'close_stale_task'. Supplied by the
             -- executor's verb catalogue (task 2), not inferred here: the
             -- mutation layer sees a column delta, never the intent behind
             -- it, and a guessed verb in an audit trail is worse than none.
             verb          TEXT NOT NULL,
             -- task | project | attention | attention_item | execution |
             -- lease | workspace | file | issue. Unconstrained: the
             -- operational verbs (task 9) target kinds that are not WorkDb
             -- rows at all, and the catalogue is the authority on the set.
             target_kind   TEXT NOT NULL,
             target_id     TEXT NOT NULL,
             -- JSON: the verb's inputs.
             params        TEXT,
             -- Agent-supplied one-liner, required by the design — an
             -- unexplained autonomous mutation is exactly what the journal
             -- exists to prevent.
             rationale     TEXT NOT NULL,
             -- JSON of the mutated fields before / after. Restricted to the
             -- columns the mutation actually touched, so replaying
             -- `pre_image` reverts exactly what Boothby changed and cannot
             -- clobber a column another writer has moved since. `pre_image`
             -- is NULL for I-class (irreversible) actions, which journal
             -- `params` + evidence instead.
             pre_image     TEXT,
             -- Also the undo conflict check: undo compares the row's
             -- current state against this before restoring `pre_image`.
             post_image    TEXT,
             reversibility TEXT NOT NULL
                               CHECK (reversibility IN ('reversible', 'semi', 'irreversible')),
             undo_state    TEXT NOT NULL DEFAULT 'none'
                               CHECK (undo_state IN ('none', 'undoable', 'undone', 'expired', 'conflicted')),
             undone_at     TEXT,
             -- Undo is human-only; the Boothby session has no undo verb, so
             -- it cannot launder its own mistakes.
             undone_by     TEXT,
             created_at    TEXT NOT NULL
         );

CREATE TABLE boothby_cursors (
             -- e.g. 'engine-trace', 'dispatch-events', 'transcript:<session>'.
             source     TEXT PRIMARY KEY,
             -- JSON: segment/offset or timestamp high-water mark.
             position   TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );

CREATE TABLE boothby_findings (
             id                TEXT PRIMARY KEY,
             -- Content-derived dedup key, and the memory that makes 'this
             -- has happened 40 times' legible without a GROUP BY over
             -- history. Also what a human veto suppresses.
             fingerprint       TEXT NOT NULL UNIQUE,
             kind              TEXT NOT NULL
                                   CHECK (kind IN ('error', 'anomaly', 'perf', 'friction', 'taxonomy')),
             -- JSON refs: log span / transcript span / row ids.
             subject           TEXT NOT NULL,
             first_seen        TEXT NOT NULL,
             last_seen         TEXT NOT NULL,
             occurrences       INTEGER NOT NULL DEFAULT 1 CHECK (occurrences >= 1),
             status            TEXT NOT NULL
                                   CHECK (status IN ('open', 'filed', 'resolved', 'suppressed')),
             filed_kind        TEXT CHECK (filed_kind IS NULL OR filed_kind IN ('chore', 'github_issue')),
             -- Task id or issue URL, per `filed_kind`.
             filed_ref         TEXT,
             suppressed_reason TEXT
         );

CREATE TABLE boothby_passes (
             id              TEXT PRIMARY KEY,
             -- 'schedule' | 'event:<name>' | 'manual'. Left unconstrained
             -- past the documented shapes: the event name is open-ended, so
             -- a CHECK here would reject triggers the design allows.
             trigger         TEXT NOT NULL,
             started_at      TEXT NOT NULL,
             -- NULL while the pass is in flight; set with `outcome`.
             finished_at     TEXT,
             outcome         TEXT
                                 CHECK (outcome IS NULL OR outcome IN
                                     ('completed', 'nothing_to_do', 'timed_out', 'failed', 'capped')),
             actions_count   INTEGER NOT NULL DEFAULT 0,
             proposals_count INTEGER NOT NULL DEFAULT 0,
             findings_count  INTEGER NOT NULL DEFAULT 0,
             -- Agent-authored, written by the `pass-summary` verb.
             summary         TEXT,
             session_id      TEXT,
             transcript_path TEXT,
             -- A pass is finished exactly when it has an outcome. Without
             -- this a crashed pass could sit in flight forever holding an
             -- outcome, or report `completed` with no end time.
             CHECK ((outcome IS NULL) = (finished_at IS NULL))
         );

CREATE TABLE ci_failure_suppressions (
             work_item_id  TEXT NOT NULL,
             head_sha      TEXT NOT NULL,
             created_at    TEXT NOT NULL,
             PRIMARY KEY (work_item_id, head_sha)
         );

CREATE TABLE ci_inflight_observations (
             work_item_id        TEXT NOT NULL,
             head_sha            TEXT NOT NULL,
             first_observed_at   TEXT NOT NULL,
             alert_level_emitted TEXT NOT NULL DEFAULT 'none',
             PRIMARY KEY (work_item_id, head_sha)
         );

CREATE TABLE comment_thread_entries (
             id                   TEXT PRIMARY KEY,
             comment_id           TEXT NOT NULL REFERENCES work_comments(id),
             entry_kind           TEXT NOT NULL,
             author               TEXT NOT NULL,
             body                 TEXT NOT NULL,
             revise_task_id       TEXT,
             answer_agent_run_id  TEXT REFERENCES answer_agent_runs(id),
             created_at           TEXT NOT NULL
         , proposed_edit TEXT);

CREATE TABLE "conflict_resolutions" (
             id                  TEXT PRIMARY KEY,
             product_id          TEXT NOT NULL,
             work_item_id        TEXT NOT NULL,
             pr_url              TEXT NOT NULL,
             pr_number           INTEGER NOT NULL,
             head_branch         TEXT NOT NULL,
             base_branch         TEXT NOT NULL,
             base_sha_at_trigger TEXT,
             head_sha_before     TEXT,
             head_sha_after      TEXT,
             status              TEXT NOT NULL,
             failure_reason      TEXT,
             cube_lease_id       TEXT,
             cube_workspace_id   TEXT,
             worker_id           TEXT,
             conflict_diagnosis  TEXT,
             created_at          TEXT NOT NULL,
             started_at          TEXT,
             finished_at         TEXT,
             revision_task_id    TEXT, event_source TEXT NOT NULL DEFAULT 'review_watch', conflict_class TEXT, resolved_by_rung INTEGER, mechanical_rung_in_flight INTEGER, mismatch_evidence_json TEXT, mismatch_exit_barred INTEGER NOT NULL DEFAULT 0, workspace_resumes INTEGER NOT NULL DEFAULT 0, workspace_failure_host TEXT, workspace_resume_context TEXT, workspace_failure_consumed INTEGER NOT NULL DEFAULT 0, rung1_lease_failures INTEGER NOT NULL DEFAULT 0, deferral_arm TEXT, deferral_end_reason TEXT, ladder_outcomes TEXT, ladder_reason TEXT, observed_base_sha TEXT, declared_blocker TEXT,
             UNIQUE (work_item_id, base_sha_at_trigger, head_sha_before)
         );

CREATE TABLE decision_short_id_sequences (
             product_id TEXT PRIMARY KEY,
             next_value INTEGER NOT NULL
         );

CREATE TABLE editorial_actions (
             id           INTEGER PRIMARY KEY,
             product_id   TEXT NOT NULL REFERENCES products(id),
             execution_id TEXT,
             pr_url       TEXT,
             tool_command TEXT NOT NULL,
             action       TEXT NOT NULL CHECK (action IN ('allow', 'rewrite', 'deny')),
             reason       TEXT,
             created_at   TEXT NOT NULL
         );

CREATE TABLE effort_escalations (
             id             TEXT PRIMARY KEY,
             product_id     TEXT NOT NULL,
             work_item_id   TEXT NOT NULL,
             original_level TEXT NOT NULL,
             new_level      TEXT NOT NULL,
             markers        TEXT NOT NULL,
             rule_id        TEXT,
             created_at     TEXT NOT NULL
         );

CREATE TABLE execution_bookmarks (
        execution_id TEXT PRIMARY KEY REFERENCES work_executions(id),
        repo_path TEXT NOT NULL,
        host_id TEXT NOT NULL,
        recovered_from TEXT,
        recovered_work INTEGER
    , base_commit TEXT, reconciliation_note TEXT, retired_at TEXT, retired_reason TEXT, archive_cleanup_pending INTEGER NOT NULL DEFAULT 0);

CREATE TABLE execution_driver_decisions (
             execution_id      TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
             work_item_id      TEXT NOT NULL,
             driver            TEXT,
             reason            TEXT NOT NULL,
             split_at_decision TEXT,
             created_at        TEXT NOT NULL
         , model TEXT);

CREATE TABLE github_api_calls (
             id               INTEGER PRIMARY KEY,
             -- Epoch MILLISECONDS (integer), not a string. See the doc
             -- comment on migrate_github_api_calls_table.
             started_at_ms    INTEGER NOT NULL,
             -- Subsystem that made the call ('merge_poller.sweep',
             -- 'ci_watch', …), or 'unattributed' when no scope was active.
             caller           TEXT NOT NULL,
             -- 'graphql' | 'rest' | 'cli'. GraphQL and REST are metered
             -- against separate hourly buckets and must not be summed.
             api              TEXT NOT NULL,
             verb             TEXT NOT NULL,
             endpoint         TEXT NOT NULL,
             -- 'ok' | 'error' | 'rate_limited'.
             outcome          TEXT NOT NULL,
             duration_ms      INTEGER NOT NULL,
             -- GraphQL points this call cost (REST: 1 request). NULL when
             -- the response carried no reading.
             points_cost      INTEGER,
             points_remaining INTEGER,
             points_limit     INTEGER,
             -- Epoch MILLISECONDS (integer) of the quota-window reset.
             reset_at_ms      INTEGER
         );

CREATE TABLE github_merge_intents (
             id           TEXT PRIMARY KEY,
             work_item_id TEXT NOT NULL,
             pr_url       TEXT NOT NULL,
             head_sha     TEXT NOT NULL,
             status       TEXT NOT NULL,
             created_at   TEXT NOT NULL
         );

CREATE TABLE guide_comment_outcomes (
             comment_id TEXT PRIMARY KEY,
             revise_task_id TEXT NOT NULL,
             disposition TEXT NOT NULL,
             response TEXT NOT NULL,
             request_regeneration INTEGER NOT NULL DEFAULT 0,
             created_at TEXT NOT NULL
         );

CREATE TABLE host_capabilities (
             host_id    TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
             capability TEXT NOT NULL,
             source     TEXT NOT NULL,
             PRIMARY KEY (host_id, capability)
         );

CREATE TABLE hosts (
             id             TEXT PRIMARY KEY,
             ssh_target     TEXT,
             pool_size      INTEGER NOT NULL DEFAULT 1,
             enabled        INTEGER NOT NULL DEFAULT 1,
             last_seen_at   TEXT,
             last_error_text TEXT,
             created_at     TEXT NOT NULL
         , consecutive_failures INTEGER NOT NULL DEFAULT 0);

CREATE TABLE idea_short_id_sequences (
             product_id TEXT PRIMARY KEY,
             next_value INTEGER NOT NULL
         );

CREATE TABLE ideas (
             id                TEXT PRIMARY KEY,
             short_id          INTEGER,
             product_id        TEXT NOT NULL,
             name              TEXT NOT NULL,
             body              TEXT NOT NULL DEFAULT '',
             status            TEXT NOT NULL DEFAULT 'draft',
             graduated_to_id   TEXT,
             created_via       TEXT NOT NULL DEFAULT 'unknown',
             created_at        TEXT NOT NULL,
             updated_at        TEXT NOT NULL
         );

CREATE TABLE magic_wand_dispatches (
             id            TEXT PRIMARY KEY,
             comment_id    TEXT NOT NULL REFERENCES work_comments(id),
             artifact_kind TEXT NOT NULL,
             artifact_id   TEXT NOT NULL,
             doc_version   TEXT NOT NULL,
             status        TEXT NOT NULL,
             input_tokens  INTEGER,
             output_tokens INTEGER,
             result_md     TEXT,
             error_kind    TEXT,
             anchor_warning INTEGER NOT NULL DEFAULT 0,
             created_at    TEXT NOT NULL,
             resolved_at   TEXT
         , chore_id TEXT);

CREATE TABLE metadata (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

CREATE TABLE metrics_counter (
             name           TEXT PRIMARY KEY,
             value          INTEGER NOT NULL,
             updated_at_ms  INTEGER NOT NULL,
             description    TEXT NOT NULL
         );

CREATE TABLE metrics_gauge (
             name             TEXT PRIMARY KEY,
             value            INTEGER NOT NULL,
             observed_at_ms   INTEGER NOT NULL,
             description      TEXT NOT NULL
         );

CREATE TABLE pane_summaries (
                work_item_id TEXT PRIMARY KEY,
                summary TEXT NOT NULL,
                basis_hash TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

CREATE TABLE planner_runs (
             id             TEXT PRIMARY KEY,
             project_id     TEXT NOT NULL,
             product_id     TEXT NOT NULL,
             design_task_id TEXT,
             caller         TEXT NOT NULL,
             doc_ref        TEXT,
             model          TEXT,
             input_summary  TEXT,
             raw_output     TEXT,
             effort_audit   TEXT,
             notes          TEXT,
             outcome        TEXT NOT NULL,
             result_summary TEXT,
             created_at     TEXT NOT NULL,
             updated_at     TEXT NOT NULL
         );

CREATE TABLE "pr_review_batches" (
                 id TEXT PRIMARY KEY,
                 cycle_root_id TEXT NOT NULL,
                 base_sha TEXT NOT NULL,
                 classification_json TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 phase TEXT NOT NULL CHECK (phase IN ('pre_merge', 'post_merge')),
                 pr_number INTEGER NOT NULL,
                 pr_url TEXT NOT NULL,
                 status TEXT NOT NULL CHECK (status IN ('collecting', 'supervising', 'applying', 'completed', 'failed')),
                 target_sha TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 completed_at TEXT,
                 final_verdict_proposal_id TEXT,
                 merge_sha TEXT,
                 generation INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1), explicit INTEGER NOT NULL DEFAULT 0, producing_work_item_id TEXT, single_reviewer INTEGER NOT NULL DEFAULT 0, delta_rereview_arm TEXT, quota_parked_reason TEXT, quota_parked_until INTEGER,
                 CHECK (phase = 'pre_merge' OR generation = 1),
                 UNIQUE (cycle_root_id, phase, target_sha, generation)
             );

CREATE TABLE pr_review_guide_attempts (
            id TEXT PRIMARY KEY,
            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),
            comparison_id TEXT NOT NULL REFERENCES pr_review_guide_source_comparisons(id),
            request_epoch INTEGER NOT NULL,
            ordinal INTEGER NOT NULL,
            execution_id TEXT,
            status TEXT NOT NULL,
            prompt_version TEXT NOT NULL,
            driver TEXT,
            model TEXT,
            effort_value TEXT,
            error TEXT,
            retries INTEGER NOT NULL DEFAULT 0,
            idempotency_token TEXT,
            created_at TEXT NOT NULL,
            started_at TEXT,
            finished_at TEXT
        , provider_usage_json TEXT, failed_pre_start INTEGER NOT NULL DEFAULT 0, failed_by_build TEXT);

CREATE TABLE pr_review_guide_request_tokens (
            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id) ON DELETE CASCADE,
            token TEXT NOT NULL,
            attempt_id TEXT NOT NULL REFERENCES pr_review_guide_attempts(id) ON DELETE CASCADE,
            PRIMARY KEY (series_id, token)
        );

CREATE TABLE pr_review_guide_source_comparisons (
            id TEXT PRIMARY KEY,
            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),
            observation_sequence INTEGER NOT NULL,
            observed_base_sha TEXT NOT NULL,
            merge_base_sha TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            trigger TEXT NOT NULL,
            packet_hash TEXT NOT NULL,
            complete INTEGER NOT NULL CHECK (complete IN (0, 1)),
            omission_count INTEGER NOT NULL DEFAULT 0,
            packet_path TEXT,
            omission_summary_json TEXT,
            captured_at TEXT NOT NULL, probe_base_sha TEXT, attempt_count INTEGER NOT NULL DEFAULT 1, doc_only INTEGER,
            UNIQUE(series_id, observed_base_sha, head_sha)
        );

CREATE TABLE pr_review_guide_source_observation_sequence (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            last_sequence INTEGER NOT NULL
        );

CREATE TABLE pr_review_guide_source_series (
            id TEXT PRIMARY KEY,
            root_task_id TEXT NOT NULL,
            canonical_pr_url TEXT NOT NULL UNIQUE,
            latest_observation_sequence INTEGER NOT NULL DEFAULT 0,
            selected_comparison_id TEXT,
            last_capture_error TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        , guide_lifecycle TEXT NOT NULL DEFAULT 'idle', request_epoch INTEGER NOT NULL DEFAULT 0, readable_version_id TEXT);

CREATE TABLE pr_review_guide_versions (
            id TEXT PRIMARY KEY,
            series_id TEXT NOT NULL REFERENCES pr_review_guide_source_series(id),
            comparison_id TEXT NOT NULL REFERENCES pr_review_guide_source_comparisons(id),
            attempt_id TEXT NOT NULL REFERENCES pr_review_guide_attempts(id),
            markdown TEXT NOT NULL,
            raw_output TEXT NOT NULL,
            content_hash TEXT NOT NULL,
            prompt_version TEXT NOT NULL,
            generated_at TEXT NOT NULL
        );

CREATE TABLE pr_review_verdicts (
             id                  TEXT PRIMARY KEY,
             execution_id        TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
             work_item_id        TEXT NOT NULL,
             head_sha            TEXT,
             findings_count      INTEGER NOT NULL DEFAULT 0,
             revision_warranted  INTEGER NOT NULL DEFAULT 0,
             gate_outcome        TEXT NOT NULL,
             revision_task_id    TEXT,
             created_at          TEXT NOT NULL
         , batch_id TEXT, proposal_id TEXT, held_back_finding_ids_json TEXT NOT NULL DEFAULT '[]');

CREATE TABLE product_decisions (
             id                    TEXT PRIMARY KEY,
             short_id              INTEGER,
             product_id            TEXT NOT NULL,
             kind                  TEXT NOT NULL,
             status                TEXT NOT NULL DEFAULT 'active',
             title                 TEXT NOT NULL,
             body                  TEXT NOT NULL,
             keywords              TEXT,
             related_work_item_id  TEXT,
             superseded_by         TEXT,
             created_by            TEXT NOT NULL,
             created_via           TEXT NOT NULL DEFAULT 'unknown',
             created_at            TEXT NOT NULL,
             updated_at            TEXT NOT NULL
         );

CREATE TABLE products (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                slug TEXT NOT NULL UNIQUE,
                description TEXT NOT NULL DEFAULT '',
                repo_remote_url TEXT,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_status_actor TEXT,
                status_basis TEXT,
                default_model TEXT,
                default_driver TEXT,
                ci_attempt_budget INTEGER NOT NULL DEFAULT 3,
                dispatch_preamble TEXT,
                design_guidance TEXT,
                external_tracker_kind TEXT,
                external_tracker_config TEXT,
                design_repo TEXT,
                worker_branch_prefix TEXT,
                merge_mechanism TEXT
            , auto_pr_maintenance_enabled INTEGER NOT NULL DEFAULT 1, docs_repo TEXT, editorial_rules TEXT);

CREATE TABLE project_property_audit (
                id          TEXT PRIMARY KEY,
                project_id  TEXT NOT NULL,
                property    TEXT NOT NULL,
                old_value   TEXT,
                new_value   TEXT,
                actor       TEXT NOT NULL,
                changed_at  TEXT NOT NULL
            , basis TEXT);

CREATE TABLE "projects" (
    id TEXT PRIMARY KEY,
    product_id TEXT NOT NULL REFERENCES products(id),
    name TEXT NOT NULL,
    slug TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    goal TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL CHECK (status IN ('planned', 'active', 'blocked', 'done', 'archived')),
    priority TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    design_doc_repo_remote_url TEXT,
    design_doc_branch TEXT,
    design_doc_path TEXT,
    last_status_actor TEXT NOT NULL DEFAULT 'human',
    short_id INTEGER
, status_basis TEXT, parked_at TEXT, parked_by TEXT, parked_reason TEXT, parked_via TEXT);

CREATE TABLE short_id_sequences (
             product_id  TEXT PRIMARY KEY REFERENCES products(id),
             next_value  INTEGER NOT NULL DEFAULT 1
         );

CREATE TABLE task_blocked_signals (
             work_item_id  TEXT NOT NULL,
             reason        TEXT NOT NULL,
             attempt_id    TEXT,
             created_at    TEXT NOT NULL,
             cleared_at    TEXT,
             PRIMARY KEY (work_item_id, reason)
         );

CREATE TABLE task_targets (
             id         TEXT PRIMARY KEY,
             task_id    TEXT NOT NULL REFERENCES tasks(id),
             kind       TEXT NOT NULL CHECK (kind IN ('file', 'symbol')),
             value      TEXT NOT NULL,
             created_at TEXT NOT NULL
         );

CREATE TABLE "tasks" (
    id TEXT PRIMARY KEY,
    product_id TEXT NOT NULL REFERENCES products(id),
    project_id TEXT REFERENCES projects(id),
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL CHECK (status IN ('todo', 'active', 'blocked', 'in_review', 'done', 'archived')),
    ordinal INTEGER,
    pr_url TEXT,
    deleted_at TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    autostart INTEGER NOT NULL DEFAULT 1,
    deferred INTEGER NOT NULL DEFAULT 0,
    human_driven INTEGER NOT NULL DEFAULT 0,
    design_reasoning_effort_xhigh INTEGER NOT NULL DEFAULT 0,
    completion_summary TEXT,
    priority TEXT NOT NULL DEFAULT 'medium',
    repo_remote_url TEXT,
    created_via TEXT NOT NULL DEFAULT 'unknown',
    effort_level TEXT,
    model_override TEXT,
    reasoning TEXT,
    driver TEXT,
    ci_attempt_budget INTEGER,
    ci_attempts_used INTEGER NOT NULL DEFAULT 0,
    external_ref_kind TEXT,
    external_ref_canonical_id TEXT,
    external_ref_raw TEXT,
    external_ref_synced_at TEXT,
    external_ref_unbound_at TEXT,
    last_status_actor TEXT NOT NULL DEFAULT 'human',
    blocked_reason TEXT,
    blocked_attempt_id TEXT,
    doc_repo_remote_url TEXT,
    doc_branch TEXT,
    doc_path TEXT,
    short_id INTEGER,
    ci_required_state TEXT,
    review_required_state TEXT,
    ci_required_detail TEXT,
    review_required_detail TEXT,
    pr_state_polled_at TEXT,
    merge_queue_state TEXT,
    pr_mergeable_state TEXT,
    parent_task_id TEXT,
    external_ref_upstream_title TEXT,
    external_ref_upstream_body TEXT,
    external_ref_upstream_checksum TEXT,
    external_ref_boss_checksum TEXT,
    review_cycle INTEGER NOT NULL DEFAULT 0,
    last_reviewed_sha TEXT,
    origin_task_short_id INTEGER,
    origin_pr_number INTEGER,
    completed_at TEXT,
    planner_run_id TEXT,
    archived_by TEXT,
    archived_at TEXT,
    archived_reason TEXT,
    dispatch_failed_reason TEXT,
    dispatch_failed_error TEXT,
    dispatch_failed_at TEXT,
    merge_queue_detail TEXT,
    blocked_detail TEXT,
    effort_matched_rule TEXT,
    effort_reasons TEXT,
    pr_merge_state_status TEXT,
    pr_head_sha TEXT,
    pr_status_observed_at TEXT,
    tags TEXT NOT NULL DEFAULT '[]'
, pr_updated_at TEXT, critical_set_by TEXT, critical_set_at TEXT, parked_at TEXT, parked_by TEXT, parked_reason TEXT, parked_via TEXT, progression_grace_waived_at TEXT, explicitly_launched INTEGER NOT NULL DEFAULT 0, github_dequeue_reason TEXT, github_dequeue_pr_url TEXT, github_dequeue_at INTEGER, pr_head_observation_generation INTEGER NOT NULL DEFAULT 0, github_dequeue_head_sha TEXT, ci_fix_intent INTEGER NOT NULL DEFAULT 0, ci_fix_target_head_sha TEXT, ci_fix_target_attempt_id TEXT, source_automation_id TEXT, ci_observed_head_sha TEXT, revision_delivered_at TEXT);

CREATE TABLE trunk_merge_intents (
             id                   TEXT PRIMARY KEY,
             work_item_id         TEXT NOT NULL,
             pr_url               TEXT NOT NULL,
             pr_number            INTEGER NOT NULL,
             repo                 TEXT NOT NULL,
             target_branch        TEXT NOT NULL,
             status               TEXT NOT NULL,
             last_trunk_state     TEXT,
             last_trunk_state_at  TEXT,
             submit_count         INTEGER NOT NULL DEFAULT 1,
             created_at           TEXT NOT NULL
         , adopted_at_head_sha TEXT, adopted_at_check_completed_at TEXT);

CREATE TABLE work_attachments (
             id             TEXT PRIMARY KEY,
             execution_id   TEXT NOT NULL,
             work_item_id   TEXT NOT NULL,
             caption        TEXT NOT NULL DEFAULT '',
             content_digest TEXT NOT NULL,
             media_type     TEXT NOT NULL,
             pixel_width    INTEGER NOT NULL,
             pixel_height   INTEGER NOT NULL,
             size_bytes     INTEGER NOT NULL,
             source_name    TEXT NOT NULL,
             created_at     TEXT NOT NULL,
             reclaimed_at   TEXT,
             UNIQUE (execution_id, content_digest)
         );

CREATE TABLE work_attention_items (
                id TEXT PRIMARY KEY,
                execution_id TEXT REFERENCES work_executions(id) ON DELETE CASCADE,
                work_item_id TEXT,
                kind TEXT NOT NULL,
                status TEXT NOT NULL,
                title TEXT NOT NULL,
                body_markdown TEXT NOT NULL,
                created_at TEXT NOT NULL,
                resolved_at TEXT,
                converted_task_id TEXT,
                last_raised_at TEXT, bound_pr_url_at_raise TEXT,
                CHECK (
                    (execution_id IS NOT NULL AND work_item_id IS NULL)
                    OR (execution_id IS NULL AND work_item_id IS NOT NULL)
                )
            );

CREATE TABLE work_capability_requirements (
             subject_kind TEXT NOT NULL,
             subject_id   TEXT NOT NULL,
             capability   TEXT NOT NULL,
             PRIMARY KEY (subject_kind, subject_id, capability)
         );

CREATE TABLE work_comments (
             id                            TEXT PRIMARY KEY,
             artifact_kind                 TEXT NOT NULL,
             artifact_id                   TEXT NOT NULL,
             doc_version                   TEXT NOT NULL,
             anchor_json                   TEXT NOT NULL,
             body                          TEXT NOT NULL,
             author                        TEXT NOT NULL,
             status                        TEXT NOT NULL,
             status_actor                  TEXT,
             last_resolved_with            TEXT,
             plain_text_projection_version INTEGER NOT NULL DEFAULT 0,
             created_at                    TEXT NOT NULL,
             updated_at                    TEXT NOT NULL,
             dismissed_at                  TEXT
         , intent TEXT, intent_confidence REAL, intent_classified_at TEXT, intent_overridden_by TEXT, revise_task_id TEXT, intent_classification_failed_at TEXT, intent_classification_error TEXT, reopened_at TEXT, guide_version_id TEXT REFERENCES pr_review_guide_versions(id), guide_context_json TEXT);

CREATE TABLE work_executions (
                id TEXT PRIMARY KEY,
                work_item_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                status TEXT NOT NULL,
                repo_remote_url TEXT NOT NULL,
                cube_repo_id TEXT,
                cube_lease_id TEXT,
                cube_workspace_id TEXT,
                workspace_path TEXT,
                priority INTEGER NOT NULL DEFAULT 0,
                preferred_workspace_id TEXT,
                created_at TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT
            , worker_branch_prefix TEXT, pre_start_failure_count INTEGER NOT NULL DEFAULT 0, dispatch_not_before TEXT, pr_url TEXT, pr_head_before TEXT, pr_head_after TEXT, pr_body_before TEXT, metadata_fix_confirmed_at TEXT, pinned_host_id TEXT, host_id TEXT, prefer_is_soft INTEGER NOT NULL DEFAULT 0, transient_failure_count INTEGER NOT NULL DEFAULT 0, allow_dirty INTEGER NOT NULL DEFAULT 0, branch_naming TEXT, dispatch_wait_reason TEXT, dispatch_wait_since TEXT, stop_seen INTEGER NOT NULL DEFAULT 0, revision_stop_contributed_head TEXT, pr_title_before TEXT, driver_runtime_state TEXT, driver TEXT, model TEXT, effort_level TEXT, pr_head_baseline_absorbed INTEGER NOT NULL DEFAULT 0, run_done_declared_at TEXT, run_done_outcome TEXT, run_undeclared_at TEXT, last_error TEXT, dispatch_wait_blocker_id TEXT, progression_neighbourhood TEXT, preserved_change_id TEXT, preserved_commit_id TEXT, preserved_commit_count INTEGER, operator_forced_admission INTEGER NOT NULL DEFAULT 0, lease_confirmed_at_millis INTEGER, cube_lease_generation INTEGER, created_via TEXT, progression_disposition TEXT, dispatch_not_before_source TEXT, launch_failed INTEGER NOT NULL DEFAULT 0, force_launched INTEGER NOT NULL DEFAULT 0, cancel_source TEXT, cancel_actor TEXT, cancel_reason TEXT, superseded_by_pr TEXT, experiment_arms TEXT, owner_task_id TEXT, explicit_start_queued INTEGER NOT NULL DEFAULT 0, terminal_cause TEXT, provider_resume_id TEXT, owner_started_at TEXT, last_failed_command TEXT, effort_value TEXT, effort_source TEXT, pr_head_recorded_at TEXT, completion_source TEXT);

CREATE TABLE work_item_dependencies (
                dependent_id     TEXT NOT NULL,
                prerequisite_id  TEXT NOT NULL,
                relation         TEXT NOT NULL DEFAULT 'blocks',
                created_at       TEXT NOT NULL,
                PRIMARY KEY (dependent_id, prerequisite_id, relation),
                CHECK (dependent_id <> prerequisite_id)
            );

CREATE TABLE work_runs (
                id TEXT PRIMARY KEY,
                execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
                agent_id TEXT NOT NULL,
                status TEXT NOT NULL,
                error_text TEXT,
                result_summary TEXT,
                transcript_path TEXT,
                artifacts_path TEXT,
                created_at TEXT NOT NULL,
                started_at TEXT,
                liveness_anchor_at TEXT,
                finished_at TEXT,
                host_id TEXT NOT NULL DEFAULT 'local',
                cube_workspace_id TEXT,
                remote_pid INTEGER,
                shell_pid INTEGER,
                tmux_server_label TEXT,
                tmux_session_name TEXT,
                tmux_spawn_token TEXT,
                tmux_spawn_state TEXT,
                tmux_pane_pid INTEGER,
                tmux_hosted INTEGER NOT NULL DEFAULT 0,
                tmux_observed_pane_dead INTEGER,
                tmux_observed_pane_dead_status TEXT,
                tmux_observed_session_name TEXT,
                tmux_pane_observation TEXT
            , progress_session_id TEXT, model TEXT, output_tokens INTEGER, input_tokens INTEGER, cache_creation_tokens INTEGER, cache_read_tokens INTEGER, cache_creation_5m_tokens INTEGER, cache_creation_1h_tokens INTEGER, rounds INTEGER, agent_active_ms INTEGER, turn_boundary_at TEXT, progress_ingress_checkpoint TEXT, semantic_progress_at TEXT, semantic_tool_condition TEXT, tmux_pane_observation_at TEXT, persona TEXT, persona_lease_active INTEGER NOT NULL DEFAULT 0
             CHECK (persona_lease_active IN (0, 1)), semantic_turn_condition TEXT, prompt_confirmed INTEGER, usage_unavailable TEXT DEFAULT 'No provider token usage observed', first_call_context_tokens INTEGER, first_call_cache_write_tokens INTEGER, peak_context_tokens INTEGER, compactions INTEGER, tool_calls_json TEXT, experiment_matches TEXT, provider_credits REAL, provider_credit_unit TEXT, provider_credit_provenance TEXT, usage_updated_at INTEGER);

CREATE TABLE worker_proposals (
             id              TEXT PRIMARY KEY,
             execution_id    TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
             work_item_id    TEXT,
             kind            TEXT NOT NULL,
             payload_json    TEXT NOT NULL,
             idempotency_key TEXT NOT NULL,
             state           TEXT NOT NULL DEFAULT 'proposed',
             decided_by      TEXT,
             decision_reason TEXT,
             applied_ref     TEXT,
             created_at      TEXT NOT NULL,
             decided_at      TEXT, no_op_completion_ready INTEGER NOT NULL DEFAULT 0,
             UNIQUE (execution_id, idempotency_key)
         );

CREATE INDEX answer_agent_runs_by_comment
             ON answer_agent_runs(comment_id, created_at);

CREATE INDEX answer_agent_runs_by_execution ON answer_agent_runs(execution_id);

CREATE UNIQUE INDEX attention_groups_grouping_key_idx
             ON attention_groups(grouping_key, generation);

CREATE UNIQUE INDEX attention_groups_product_short_id_idx
             ON attention_groups(product_id, short_id)
             WHERE short_id IS NOT NULL;

CREATE INDEX attention_groups_product_state_idx
             ON attention_groups(product_id, state, created_at);

CREATE INDEX attention_merges_canonical_idx
             ON attention_merges(canonical_attention_id, created_at)
             WHERE canonical_attention_id IS NOT NULL;

CREATE UNIQUE INDEX attention_merges_pair_uq
             ON attention_merges(canonical_attention_id, duplicate_attention_id)
             WHERE duplicate_attention_id IS NOT NULL;

CREATE INDEX attention_merges_work_item_idx
             ON attention_merges(canonical_work_item_id, created_at)
             WHERE canonical_work_item_id IS NOT NULL;

CREATE INDEX attentions_group_idx
             ON attentions(group_id, ordinal);

CREATE INDEX automation_dedup_suppressions_by_automation_idx
             ON automation_dedup_suppressions(automation_id, created_at);

CREATE INDEX automation_runs_by_automation_idx
             ON automation_runs(automation_id, scheduled_for);

CREATE INDEX automations_due_idx
             ON automations(enabled, next_due_at);

CREATE UNIQUE INDEX automations_product_short_id_idx
             ON automations(product_id, short_id) WHERE short_id IS NOT NULL;

CREATE UNIQUE INDEX boothby_actions_by_pass
             ON boothby_actions(pass_id, seq);

CREATE INDEX boothby_actions_by_target
             ON boothby_actions(target_kind, target_id);

CREATE INDEX boothby_findings_status_idx
             ON boothby_findings(status, last_seen DESC);

CREATE UNIQUE INDEX boothby_passes_single_open_idx
             ON boothby_passes((1))
             WHERE finished_at IS NULL;

CREATE INDEX boothby_passes_started_idx
             ON boothby_passes(started_at DESC);

CREATE INDEX comment_thread_entries_by_comment
             ON comment_thread_entries(comment_id, created_at);

CREATE INDEX conflict_resolutions_product_idx
             ON conflict_resolutions(product_id);

CREATE INDEX conflict_resolutions_status_idx
             ON conflict_resolutions(status);

CREATE INDEX conflict_resolutions_work_item_idx
             ON conflict_resolutions(work_item_id);

CREATE INDEX effort_escalations_product_idx
             ON effort_escalations(product_id, created_at);

CREATE INDEX effort_escalations_work_item_idx
             ON effort_escalations(work_item_id);

CREATE INDEX execution_driver_decisions_work_item_idx
             ON execution_driver_decisions(work_item_id);

CREATE INDEX github_api_calls_caller_idx
             ON github_api_calls(caller, started_at_ms);

CREATE INDEX github_api_calls_started_idx
             ON github_api_calls(started_at_ms);

CREATE UNIQUE INDEX github_merge_intents_active_work_item_idx
             ON github_merge_intents(work_item_id)
             WHERE status = 'active';

CREATE INDEX github_merge_intents_pr_head_idx
             ON github_merge_intents(pr_url, head_sha)
             WHERE status = 'active';

CREATE INDEX guide_comment_outcomes_by_task
             ON guide_comment_outcomes(revise_task_id);

CREATE UNIQUE INDEX ideas_product_short_id_idx
             ON ideas(product_id, short_id) WHERE short_id IS NOT NULL;

CREATE INDEX ideas_product_status_idx
             ON ideas(product_id, status, created_at);

CREATE INDEX idx_editorial_actions_product
             ON editorial_actions(product_id, created_at DESC);

CREATE TRIGGER immutable_guide_comment_context
         BEFORE UPDATE OF artifact_kind, artifact_id, guide_version_id, guide_context_json,
                          anchor_json, doc_version, plain_text_projection_version ON work_comments
         WHEN OLD.guide_version_id IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'guide comment authored context is immutable'); END;

CREATE INDEX magic_wand_dispatches_by_comment
             ON magic_wand_dispatches(comment_id, created_at);

CREATE UNIQUE INDEX planner_runs_one_per_project
             ON planner_runs(project_id)
             WHERE outcome IN ('running','staged','applied');

CREATE INDEX planner_runs_project_idx
             ON planner_runs(project_id, created_at);

CREATE INDEX pr_review_batches_cycle_root_idx
                 ON pr_review_batches(cycle_root_id, created_at);

CREATE INDEX pr_review_guide_attempts_comparison_idx
            ON pr_review_guide_attempts(comparison_id, created_at DESC);

CREATE INDEX pr_review_guide_attempts_execution_idx
            ON pr_review_guide_attempts(execution_id) WHERE execution_id IS NOT NULL;

CREATE UNIQUE INDEX pr_review_guide_attempts_idempotency_idx
            ON pr_review_guide_attempts(series_id, idempotency_token)
            WHERE idempotency_token IS NOT NULL;

CREATE UNIQUE INDEX pr_review_guide_attempts_one_live_series
           ON pr_review_guide_attempts(series_id) WHERE status IN ('queued', 'running');

CREATE INDEX pr_review_guide_attempts_series_idx
            ON pr_review_guide_attempts(series_id, request_epoch DESC);

CREATE INDEX pr_review_guide_source_comparisons_series_sequence_idx
            ON pr_review_guide_source_comparisons(series_id, observation_sequence DESC, captured_at DESC);

CREATE INDEX pr_review_guide_source_series_observation_idx
            ON pr_review_guide_source_series(root_task_id, latest_observation_sequence DESC, id DESC);

CREATE INDEX pr_review_guide_versions_series_idx
            ON pr_review_guide_versions(series_id, generated_at DESC);

CREATE UNIQUE INDEX pr_review_verdicts_batch_id_uidx
             ON pr_review_verdicts(batch_id) WHERE batch_id IS NOT NULL;

CREATE INDEX pr_review_verdicts_execution_idx
             ON pr_review_verdicts(execution_id);

CREATE UNIQUE INDEX pr_review_verdicts_proposal_id_uidx
             ON pr_review_verdicts(proposal_id) WHERE proposal_id IS NOT NULL;

CREATE INDEX pr_review_verdicts_work_item_idx
             ON pr_review_verdicts(work_item_id, created_at);

CREATE UNIQUE INDEX product_decisions_product_short_id_idx
             ON product_decisions(product_id, short_id) WHERE short_id IS NOT NULL;

CREATE INDEX product_decisions_product_status_idx
             ON product_decisions(product_id, status, created_at);

CREATE INDEX project_property_audit_project_idx
                ON project_property_audit(project_id, changed_at);

CREATE UNIQUE INDEX projects_product_short_id_idx
        ON projects(product_id, short_id) WHERE short_id IS NOT NULL;

CREATE UNIQUE INDEX projects_product_slug_idx
        ON projects(product_id, slug);

CREATE INDEX task_blocked_signals_active_idx
             ON task_blocked_signals(work_item_id, reason)
             WHERE cleared_at IS NULL;

CREATE INDEX task_targets_kind_value_idx
             ON task_targets(kind, value);

CREATE INDEX task_targets_task_id_idx
             ON task_targets(task_id);

CREATE UNIQUE INDEX tasks_external_ref_bound_uniq
        ON tasks (external_ref_kind, external_ref_canonical_id)
        WHERE external_ref_canonical_id IS NOT NULL
          AND external_ref_unbound_at  IS NULL
          AND deleted_at               IS NULL;

CREATE INDEX tasks_external_ref_idx
        ON tasks (external_ref_kind, external_ref_canonical_id)
        WHERE external_ref_canonical_id IS NOT NULL;

CREATE INDEX tasks_product_idx
        ON tasks(product_id, kind, deleted_at);

CREATE UNIQUE INDEX tasks_product_short_id_idx
        ON tasks(product_id, short_id) WHERE short_id IS NOT NULL;

CREATE INDEX tasks_project_idx
        ON tasks(project_id, deleted_at, ordinal);

CREATE INDEX tasks_repo_idx
        ON tasks(repo_remote_url, deleted_at) WHERE repo_remote_url IS NOT NULL;

CREATE UNIQUE INDEX trunk_merge_intents_active_work_item_idx
             ON trunk_merge_intents(work_item_id)
             WHERE status = 'active';

CREATE INDEX trunk_merge_intents_adopted_episode_idx
             ON trunk_merge_intents(work_item_id, adopted_at_head_sha, adopted_at_check_completed_at);

CREATE INDEX trunk_merge_intents_status_idx
             ON trunk_merge_intents(status);

CREATE INDEX trunk_merge_intents_work_item_idx
             ON trunk_merge_intents(work_item_id);

CREATE INDEX work_attachments_digest_idx
             ON work_attachments(content_digest);

CREATE INDEX work_attachments_work_item_idx
             ON work_attachments(work_item_id, created_at);

CREATE INDEX work_attention_items_execution_idx
                ON work_attention_items(execution_id, created_at);

CREATE INDEX work_attention_items_work_item_idx
            ON work_attention_items(work_item_id, created_at);

CREATE INDEX work_comments_by_artifact
             ON work_comments(artifact_kind, artifact_id, status);

CREATE INDEX work_comments_by_revise_task ON work_comments(revise_task_id);

CREATE INDEX work_comments_guide_version_idx ON work_comments(guide_version_id);

CREATE INDEX work_executions_ready_idx
                ON work_executions(status, priority, created_at);

CREATE INDEX work_executions_work_item_idx
                ON work_executions(work_item_id, created_at);

CREATE INDEX work_item_dependencies_dependent_idx
                ON work_item_dependencies(dependent_id, relation);

CREATE INDEX work_item_dependencies_prereq_idx
                ON work_item_dependencies(prerequisite_id, relation);

CREATE INDEX work_runs_execution_idx
                ON work_runs(execution_id, created_at);

CREATE UNIQUE INDEX work_runs_tmux_spawn_token_idx
                ON work_runs(tmux_spawn_token)
                WHERE tmux_spawn_token IS NOT NULL;

CREATE INDEX worker_proposals_work_item_idx
             ON worker_proposals(work_item_id, created_at);

CREATE TABLE project_postmortem_signals (
            project_id TEXT PRIMARY KEY REFERENCES projects(id)
        );

CREATE TRIGGER project_postmortem_project_done
        AFTER UPDATE OF status ON projects
        WHEN NEW.status = 'done' AND OLD.status != 'done'
        BEGIN
            INSERT OR IGNORE INTO project_postmortem_signals VALUES (NEW.id);
        END;

CREATE TABLE execution_restore_reports (execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE, report TEXT NOT NULL);

CREATE UNIQUE INDEX work_runs_live_persona ON work_runs(persona)
             WHERE persona_lease_active = 1;

CREATE UNIQUE INDEX work_runs_execution_persona_lease ON work_runs(execution_id)
             WHERE persona_lease_active = 1;

CREATE TABLE pr_review_guide_updates (
            attempt_id TEXT PRIMARY KEY REFERENCES pr_review_guide_attempts(id) ON DELETE CASCADE,
            previous_version_id TEXT NOT NULL REFERENCES pr_review_guide_versions(id) ON DELETE CASCADE
         );

CREATE TABLE pr_review_guide_automatic_attempts (
            attempt_id TEXT PRIMARY KEY REFERENCES pr_review_guide_attempts(id) ON DELETE CASCADE
         );

CREATE TABLE pr_review_guide_revision_heads (
            root_task_id TEXT NOT NULL,
            pr_url TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            revision_task_id TEXT NOT NULL,
            observation_sequence INTEGER NOT NULL,
            PRIMARY KEY(root_task_id, pr_url, head_sha)
         );

CREATE TABLE pr_review_guide_head_ancestry (
            root_task_id TEXT NOT NULL,
            pr_url TEXT NOT NULL,
            parent_sha TEXT NOT NULL,
            child_sha TEXT NOT NULL,
            PRIMARY KEY(root_task_id, pr_url, parent_sha, child_sha)
         );

CREATE INDEX tasks_pr_url_idx ON tasks(pr_url) WHERE pr_url IS NOT NULL;

CREATE INDEX work_executions_in_flight_idx
     ON work_executions(created_at, id, repo_remote_url, workspace_path)
     WHERE status NOT IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
       AND cube_lease_id IS NOT NULL;

CREATE INDEX work_attention_items_open_kind_idx ON work_attention_items(kind) WHERE status = 'open';

CREATE TABLE board_runtime_epoch (
         work_item_id TEXT PRIMARY KEY NOT NULL,
         epoch INTEGER NOT NULL
     ) WITHOUT ROWID;

CREATE TRIGGER board_runtime_epoch_execution_insert
     AFTER INSERT ON work_executions
     BEGIN
         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_runtime_epoch_execution_update
     AFTER UPDATE ON work_executions
     BEGIN
         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_runtime_epoch_execution_reassigned
     AFTER UPDATE OF work_item_id ON work_executions
     WHEN OLD.work_item_id IS NOT NEW.work_item_id
     BEGIN
         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_runtime_epoch_execution_delete
     AFTER DELETE ON work_executions
     BEGIN
         INSERT INTO board_runtime_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_runtime_epoch_run_insert
     AFTER INSERT ON work_runs
     BEGIN
         INSERT INTO board_runtime_epoch(work_item_id, epoch)
         SELECT work_item_id, 1 FROM work_executions WHERE id = NEW.execution_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_runtime_epoch_run_update
     AFTER UPDATE OF status, execution_id, created_at ON work_runs
     BEGIN
         INSERT INTO board_runtime_epoch(work_item_id, epoch)
         SELECT work_item_id, 1 FROM work_executions WHERE id = NEW.execution_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_runtime_epoch(work_item_id, epoch)
         SELECT work_item_id, 1 FROM work_executions
         WHERE id = OLD.execution_id AND OLD.execution_id IS NOT NEW.execution_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_runtime_epoch_run_delete
     AFTER DELETE ON work_runs
     BEGIN
         INSERT INTO board_runtime_epoch(work_item_id, epoch)
         SELECT work_item_id, 1 FROM work_executions WHERE id = OLD.execution_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TABLE "ci_remediations" (
             id                  TEXT PRIMARY KEY,
             product_id          TEXT NOT NULL,
             work_item_id        TEXT NOT NULL,
             pr_url              TEXT NOT NULL,
             pr_number           INTEGER NOT NULL,
             head_branch         TEXT NOT NULL,
             head_sha_at_trigger TEXT NOT NULL,
             head_sha_after      TEXT,
             attempt_kind        TEXT NOT NULL,
             consumes_budget     INTEGER NOT NULL,
             failed_checks       TEXT NOT NULL,
             triage_class        TEXT,
             log_excerpt         TEXT,
             status              TEXT NOT NULL,
             failure_reason      TEXT,
             cube_lease_id       TEXT,
             cube_workspace_id   TEXT,
             worker_id           TEXT,
             created_at          TEXT NOT NULL,
             started_at          TEXT,
             finished_at         TEXT, failure_kind TEXT NOT NULL DEFAULT 'pr_branch_ci', before_commit_sha TEXT, revision_task_id TEXT, queue_base_sha TEXT, requeue_enqueued_at INTEGER, failure_check TEXT NOT NULL DEFAULT '', failure_detail TEXT, human_granted INTEGER NOT NULL DEFAULT 0,
             UNIQUE (work_item_id, head_sha_at_trigger, attempt_kind, failure_check)
         );

CREATE INDEX ci_remediations_product_idx
             ON ci_remediations(product_id);

CREATE INDEX ci_remediations_status_idx
             ON ci_remediations(status);

CREATE INDEX ci_remediations_work_item_idx
             ON ci_remediations(work_item_id);

CREATE TABLE board_review_epoch (
         work_item_id TEXT PRIMARY KEY NOT NULL,
         epoch INTEGER NOT NULL
     ) WITHOUT ROWID;

CREATE TRIGGER board_review_epoch_task_insert
     AFTER INSERT ON tasks
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT NEW.parent_task_id, 1 WHERE NEW.parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_task_update
     AFTER UPDATE OF kind, status, deleted_at, parent_task_id, pr_url, pr_head_sha,
                     ci_required_state, pr_mergeable_state, last_reviewed_sha, name, description
     ON tasks
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT NEW.parent_task_id, 1 WHERE NEW.parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT OLD.parent_task_id, 1
         WHERE OLD.parent_task_id IS NOT NULL AND OLD.parent_task_id IS NOT NEW.parent_task_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_task_delete
     AFTER DELETE ON tasks
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (OLD.id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT OLD.parent_task_id, 1 WHERE OLD.parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_verdict_insert
     AFTER INSERT ON pr_review_verdicts
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_verdict_update
     AFTER UPDATE ON pr_review_verdicts
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT OLD.work_item_id, 1 WHERE OLD.work_item_id IS NOT NEW.work_item_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks
         WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_verdict_delete
     AFTER DELETE ON pr_review_verdicts
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_execution_insert
     AFTER INSERT ON work_executions
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_execution_update
     AFTER UPDATE OF work_item_id, kind, status, finished_at, pr_head_after ON work_executions
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (NEW.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT OLD.work_item_id, 1 WHERE OLD.work_item_id IS NOT NEW.work_item_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks
         WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_execution_delete
     AFTER DELETE ON work_executions
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch) VALUES (OLD.work_item_id, 1)
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_proposal_insert
     AFTER INSERT ON worker_proposals
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT NEW.work_item_id, 1 WHERE NEW.work_item_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_proposal_update
     AFTER UPDATE OF work_item_id, kind, state, payload_json ON worker_proposals
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT NEW.work_item_id, 1 WHERE NEW.work_item_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = NEW.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT OLD.work_item_id, 1
         WHERE OLD.work_item_id IS NOT NULL AND OLD.work_item_id IS NOT NEW.work_item_id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT v.work_item_id, 1 FROM pr_review_verdicts v WHERE v.proposal_id = NEW.id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT t.parent_task_id, 1 FROM pr_review_verdicts v JOIN tasks t ON t.id = v.work_item_id
         WHERE v.proposal_id = NEW.id AND t.parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE TRIGGER board_review_epoch_proposal_delete
     AFTER DELETE ON worker_proposals
     BEGIN
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT OLD.work_item_id, 1 WHERE OLD.work_item_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT parent_task_id, 1 FROM tasks WHERE id = OLD.work_item_id AND parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT v.work_item_id, 1 FROM pr_review_verdicts v WHERE v.proposal_id = OLD.id
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         INSERT INTO board_review_epoch(work_item_id, epoch)
         SELECT t.parent_task_id, 1 FROM pr_review_verdicts v JOIN tasks t ON t.id = v.work_item_id
         WHERE v.proposal_id = OLD.id AND t.parent_task_id IS NOT NULL
         ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
     END;

CREATE INDEX idx_tasks_parent_kind_id ON tasks(parent_task_id, kind, id);

CREATE INDEX pr_review_verdicts_revision_idx
         ON pr_review_verdicts(work_item_id, revision_task_id)
         WHERE revision_task_id IS NOT NULL AND revision_task_id != '';

CREATE TABLE board_changes (
            sequence INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id TEXT,
            source TEXT NOT NULL
         );

CREATE TRIGGER board_changes_bound AFTER INSERT ON board_changes
         BEGIN DELETE FROM board_changes WHERE sequence <= NEW.sequence - 4096; END;

CREATE TABLE host_load_samples (
             -- Epoch MILLISECONDS (integer), UTC.
             ts_ms                  INTEGER PRIMARY KEY,
             logical_cpus           INTEGER,
             load_avg_1m            REAL,
             load_avg_5m            REAL,
             load_avg_15m           REAL,
             cpu_busy_pct           REAL,
             cpu_user_pct           REAL,
             cpu_system_pct         REAL,
             cpu_idle_pct           REAL,
             mem_total_bytes        INTEGER,
             mem_used_bytes         INTEGER,
             mem_compressor_bytes   INTEGER,
             mem_free_bytes         INTEGER,
             mem_available_bytes    INTEGER,
             mem_pressure_level_pct INTEGER,
             swap_total_bytes       INTEGER,
             swap_used_bytes        INTEGER
         );

CREATE TABLE task_status_audit (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            work_item_id TEXT NOT NULL,
            property TEXT NOT NULL,
            old_value TEXT,
            new_value TEXT,
            actor TEXT NOT NULL,
            changed_at TEXT NOT NULL,
            basis TEXT NOT NULL,
            age_is_lower_bound INTEGER NOT NULL DEFAULT 0
        , operation_id TEXT, reason_code TEXT, detail TEXT, execution_id TEXT, failure_stamp TEXT, failure_error TEXT, execution_ever_ran INTEGER, item_ever_ran INTEGER);

CREATE INDEX task_status_audit_item_property
            ON task_status_audit(work_item_id, property, id);

CREATE INDEX task_status_audit_item_event
            ON task_status_audit(work_item_id, id);

CREATE TABLE task_status_audit_context (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1) DEFAULT 1,
            basis TEXT NOT NULL, actor TEXT NOT NULL
        , reason_code TEXT, detail TEXT);

CREATE TABLE execution_sol_decisions (
            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
            eligible INTEGER NOT NULL, bucket INTEGER NOT NULL,
            percentage INTEGER NOT NULL, escalated INTEGER NOT NULL,
            arm TEXT NOT NULL, selected_model TEXT NOT NULL
         );

CREATE TABLE sol_pr_outcomes (
            work_item_id TEXT PRIMARY KEY REFERENCES tasks(id),
            baseline_head TEXT, first_head TEXT, first_ci TEXT, merged_at TEXT
         );

CREATE TABLE sol_failed_work_items (work_item_id TEXT PRIMARY KEY);

CREATE TRIGGER sol_failure_execution AFTER UPDATE OF status,model,run_undeclared_at,run_done_outcome ON work_executions
         WHEN NEW.model='gpt-6.1-sol' AND (NEW.status IN ('failed','abandoned')
             OR NEW.run_undeclared_at IS NOT NULL OR NEW.run_done_outcome='blocked')
         BEGIN INSERT OR IGNORE INTO sol_failed_work_items VALUES (NEW.work_item_id); END;

CREATE TRIGGER sol_failure_run AFTER UPDATE OF status ON work_runs
         WHEN NEW.status IN ('failed','abandoned')
         BEGIN INSERT OR IGNORE INTO sol_failed_work_items
             SELECT work_item_id FROM work_executions WHERE id=NEW.execution_id
             AND (model='gpt-6.1-sol' OR NEW.model='gpt-6.1-sol'); END;

CREATE INDEX work_executions_item_kind_status_finished_idx
     ON work_executions(work_item_id, kind, status, finished_at);

CREATE TABLE critical_requests (
            id TEXT PRIMARY KEY, items TEXT NOT NULL, ask TEXT NOT NULL,
            expires_at INTEGER NOT NULL, resolved_at TEXT, confirmed_by TEXT
        );

CREATE INDEX critical_requests_pending ON critical_requests(expires_at) WHERE resolved_at IS NULL;

CREATE TABLE critical_request_changes (
            request_id TEXT NOT NULL REFERENCES critical_requests(id),
            work_item_id TEXT NOT NULL, previous_priority TEXT NOT NULL,
            PRIMARY KEY(request_id, work_item_id)
        );

CREATE TABLE task_stuck_daily_snapshots (
            day INTEGER PRIMARY KEY,
            report_json TEXT NOT NULL
         );

CREATE TABLE execution_wait_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
            changed_at INTEGER NOT NULL,
            age_is_lower_bound INTEGER NOT NULL DEFAULT 0
         );

CREATE INDEX execution_wait_history_execution
            ON execution_wait_history(execution_id, id);

CREATE TRIGGER execution_wait_history_insert AFTER INSERT ON work_executions
         WHEN NEW.status = 'waiting_human' BEGIN
            INSERT INTO execution_wait_history (execution_id, changed_at)
                VALUES (NEW.id, strftime('%s','now'));
         END;

CREATE TRIGGER execution_wait_history_update AFTER UPDATE OF status ON work_executions
         WHEN NEW.status = 'waiting_human' AND OLD.status IS NOT NEW.status BEGIN
            INSERT INTO execution_wait_history (execution_id, changed_at)
                VALUES (NEW.id, strftime('%s','now'));
         END;

CREATE INDEX work_executions_operator_forced_idx
           ON work_executions(work_item_id) WHERE operator_forced_admission = 1;

CREATE TRIGGER work_executions_copy_operator_forced_admission
         AFTER INSERT ON work_executions
         BEGIN
           UPDATE work_executions SET operator_forced_admission = 1 WHERE id = NEW.id
             AND EXISTS (
               SELECT 1 FROM work_executions AS prev
               WHERE prev.work_item_id = NEW.work_item_id
                 AND prev.id != NEW.id
                 AND prev.operator_forced_admission = 1
                 AND prev.status NOT IN ('completed', 'failed', 'cancelled', 'orphaned', 'abandoned')
             );
         END;

CREATE TRIGGER work_executions_clear_operator_forced_on_terminal
         AFTER UPDATE OF status ON work_executions
         WHEN NEW.operator_forced_admission = 1
          AND NEW.status IN ('completed', 'failed', 'cancelled', 'orphaned', 'abandoned')
         BEGIN
           UPDATE work_executions SET operator_forced_admission = 0 WHERE id = NEW.id;
         END;

CREATE TABLE parking_audit_context (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1) DEFAULT 1,
    basis TEXT NOT NULL,
    actor TEXT NOT NULL
);

CREATE TABLE parking_audit_sink (
    work_item_id TEXT NOT NULL,
    old_value TEXT,
    new_value TEXT,
    actor TEXT NOT NULL,
    changed_at TEXT NOT NULL,
    basis TEXT NOT NULL
);

CREATE TRIGGER parking_audit_parked_at
AFTER UPDATE OF parked_at ON tasks
WHEN OLD.parked_at IS NOT NEW.parked_at
BEGIN
    INSERT INTO parking_audit_sink (work_item_id, old_value, new_value, actor, changed_at, basis)
    VALUES (
        NEW.id, OLD.parked_at, NEW.parked_at,
        COALESCE((SELECT actor FROM parking_audit_context), NEW.last_status_actor),
        strftime('%s','now'),
        COALESCE((SELECT basis FROM parking_audit_context), 'unattributed_write')
    );
END;

CREATE TRIGGER tasks_park_follows_project_membership
AFTER UPDATE OF project_id ON tasks
WHEN NEW.project_id IS NOT OLD.project_id
BEGIN
    UPDATE tasks SET parked_at = NULL, parked_by = NULL, parked_reason = NULL, parked_via = NULL
    WHERE id = NEW.id AND OLD.project_id IS NOT NULL AND parked_via = 'project:' || OLD.project_id;
    UPDATE tasks SET
        parked_at = (SELECT parked_at FROM projects WHERE id = NEW.project_id),
        parked_by = (SELECT parked_by FROM projects WHERE id = NEW.project_id),
        parked_reason = (SELECT parked_reason FROM projects WHERE id = NEW.project_id),
        parked_via = 'project:' || NEW.project_id
    WHERE id = NEW.id AND parked_at IS NULL AND NEW.project_id IS NOT NULL
      AND EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id AND parked_at IS NOT NULL);
END;

CREATE TRIGGER tasks_born_parked_with_parked_parent
AFTER INSERT ON tasks
WHEN NEW.kind = 'revision' AND NEW.parked_at IS NULL AND NEW.parent_task_id IS NOT NULL
 AND EXISTS (
    SELECT 1 FROM tasks parent
    WHERE parent.id = NEW.parent_task_id
      AND parent.parked_at IS NOT NULL
      AND parent.status NOT IN ('done', 'archived')
 )
BEGIN
    UPDATE tasks SET
        parked_at = (SELECT parked_at FROM tasks WHERE id = NEW.parent_task_id),
        parked_by = (SELECT parked_by FROM tasks WHERE id = NEW.parent_task_id),
        parked_reason = (SELECT parked_reason FROM tasks WHERE id = NEW.parent_task_id),
        parked_via = (SELECT parked_via FROM tasks WHERE id = NEW.parent_task_id)
    WHERE id = NEW.id;
END;

CREATE TABLE spoke_assignments (
            execution_id          TEXT NOT NULL,
            assignment_generation INTEGER NOT NULL,
            run_id                TEXT NOT NULL UNIQUE,
            spawn_token           TEXT NOT NULL UNIQUE,
            host_id               TEXT NOT NULL,
            repo_id               TEXT,
            workspace_id          TEXT,
            lease_id              TEXT,
            display_path          TEXT,
            pane_pid              INTEGER,
            in_doubt              INTEGER NOT NULL DEFAULT 0,
            created_at_ms         INTEGER NOT NULL,
            resolved_at_ms        INTEGER,
            resolution            TEXT,
            PRIMARY KEY (execution_id, assignment_generation)
         );

CREATE UNIQUE INDEX spoke_assignments_open_idx
            ON spoke_assignments(execution_id) WHERE resolved_at_ms IS NULL;

CREATE INDEX spoke_assignments_lease_idx
            ON spoke_assignments(host_id, lease_id) WHERE lease_id IS NOT NULL;

CREATE TABLE host_transports (
            host_id       TEXT PRIMARY KEY,
            transport     TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL
         );

CREATE TABLE host_command_journals (
            host_id    TEXT PRIMARY KEY,
            journal_id TEXT NOT NULL,
            received   INTEGER NOT NULL DEFAULT 0
         );

CREATE TABLE host_commands (
            host_id          TEXT NOT NULL,
            command_id       TEXT NOT NULL,
            sequence         INTEGER,
            run_execution_id TEXT,
            run_generation   INTEGER,
            run_id           TEXT,
            spawn_token      TEXT,
            request          BLOB NOT NULL,
            wire             BLOB NOT NULL,
            result           BLOB,
            created_at_ms    INTEGER NOT NULL,
            settled_at_ms    INTEGER,
            PRIMARY KEY (host_id, command_id)
         );

CREATE UNIQUE INDEX host_commands_sequence_idx
            ON host_commands(host_id, sequence) WHERE sequence IS NOT NULL;

CREATE TRIGGER tasks_born_parked_in_parked_project
AFTER INSERT ON tasks
WHEN NEW.parked_at IS NULL AND NEW.project_id IS NOT NULL
 AND NOT (NEW.kind = 'revision' AND EXISTS (
    SELECT 1 FROM tasks p WHERE p.id = NEW.parent_task_id
      AND p.parked_at IS NOT NULL AND p.status NOT IN ('done', 'archived')
 ))
 AND EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id AND parked_at IS NOT NULL)
BEGIN
    UPDATE tasks SET
        parked_at = (SELECT parked_at FROM projects WHERE id = NEW.project_id),
        parked_by = (SELECT parked_by FROM projects WHERE id = NEW.project_id),
        parked_reason = (SELECT parked_reason FROM projects WHERE id = NEW.project_id),
        parked_via = 'project:' || NEW.project_id
    WHERE id = NEW.id;
END;

CREATE TRIGGER tasks_reopened_in_parked_project
AFTER UPDATE OF status, deleted_at ON tasks
WHEN NEW.status NOT IN ('done', 'archived') AND NEW.deleted_at IS NULL
 AND (OLD.status IN ('done', 'archived') OR OLD.deleted_at IS NOT NULL)
 AND NEW.parked_at IS NULL
 AND EXISTS (SELECT 1 FROM projects WHERE id = NEW.project_id AND parked_at IS NOT NULL)
BEGIN
    UPDATE tasks SET
        parked_at = (SELECT parked_at FROM projects WHERE id = NEW.project_id),
        parked_by = (SELECT parked_by FROM projects WHERE id = NEW.project_id),
        parked_reason = (SELECT parked_reason FROM projects WHERE id = NEW.project_id),
        parked_via = 'project:' || NEW.project_id
    WHERE id = NEW.id;
END;

CREATE INDEX host_commands_run_idx
         ON host_commands(run_execution_id, run_generation)
         WHERE run_execution_id IS NOT NULL;

CREATE TABLE legacy_destinations (
            execution_id  TEXT PRIMARY KEY,
            host_id       TEXT NOT NULL,
            transport     TEXT NOT NULL,
            claimed_at_ms INTEGER NOT NULL
         );

CREATE TABLE parking_cancelled_executions (
            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE
        );

CREATE TABLE spoke_journals (
            host_id    TEXT PRIMARY KEY,
            journal_id TEXT NOT NULL,
            generation INTEGER NOT NULL DEFAULT 0,
            received   INTEGER NOT NULL DEFAULT 0,
            record_count   INTEGER NOT NULL DEFAULT 0,
            byte_count     INTEGER NOT NULL DEFAULT 0,
            pruned_through INTEGER NOT NULL DEFAULT 0
         );

CREATE TABLE spoke_ingress (
            host_id        TEXT NOT NULL,
            journal_id     TEXT NOT NULL,
            sequence       INTEGER NOT NULL,
            frame          BLOB NOT NULL,
            epoch          INTEGER NOT NULL,
            features       TEXT NOT NULL,
            observed_at_ms INTEGER NOT NULL,
            PRIMARY KEY (host_id, journal_id, sequence)
         );

CREATE TABLE legacy_store_cleanups (
            host_id TEXT NOT NULL,
            repo_path TEXT NOT NULL,
            cube_repo_id TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            last_attempt_at TEXT,
            last_error TEXT,
            completed_at TEXT,
            archived_count INTEGER NOT NULL DEFAULT 0,
            forgotten_count INTEGER NOT NULL DEFAULT 0,
            kept_count INTEGER NOT NULL DEFAULT 0,
            gc_error TEXT,
            PRIMARY KEY (host_id, repo_path)
         );

CREATE TABLE progression_actions (
            id TEXT PRIMARY KEY,
            work_item_id TEXT NOT NULL,
            execution_id TEXT NOT NULL,
            proposal_id TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            stuck_kind TEXT NOT NULL,
            verb TEXT NOT NULL,
            subject TEXT NOT NULL DEFAULT '',
            result_ref TEXT,
            created_at TEXT NOT NULL
         );

CREATE UNIQUE INDEX progression_actions_one_per_fingerprint
            ON progression_actions(work_item_id, fingerprint, verb);

CREATE INDEX progression_actions_by_item
            ON progression_actions(work_item_id, verb, stuck_kind);

CREATE TABLE progression_ladder (
            work_item_id TEXT PRIMARY KEY,
            reset_at INTEGER NOT NULL DEFAULT 0,
            reset_rowid INTEGER NOT NULL DEFAULT 0,
            question_id TEXT,
            question_reason TEXT,
            question_filed_at INTEGER,
            prior_state_json TEXT
         );

CREATE TRIGGER conflict_deferral_board_insert
            AFTER INSERT ON conflict_resolutions WHEN NEW.status = 'deferred'
         BEGIN
            INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'conflict_resolutions');
         END;

CREATE TRIGGER conflict_deferral_board_update
            AFTER UPDATE OF status ON conflict_resolutions
            WHEN OLD.status = 'deferred' AND NEW.status IS NOT OLD.status
         BEGIN
            INSERT INTO board_changes(item_id, source) VALUES (NEW.work_item_id, 'conflict_resolutions');
         END;

CREATE TABLE spoke_projection (
            host_id    TEXT PRIMARY KEY,
            journal_id TEXT NOT NULL,
            applied    INTEGER NOT NULL DEFAULT 0
         , halt_reason TEXT, stall_reason TEXT, stalled_since_ms INTEGER);

CREATE TABLE spoke_effects (
            host_id       TEXT NOT NULL,
            journal_id    TEXT NOT NULL,
            sequence      INTEGER NOT NULL,
            effect_kind   TEXT NOT NULL,
            effect_key    TEXT NOT NULL,
            state         TEXT NOT NULL,
            payload       BLOB NOT NULL,
            attempts      INTEGER NOT NULL DEFAULT 0,
            rejections    INTEGER NOT NULL DEFAULT 0,
            last_error    TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY (host_id, journal_id, sequence, effect_kind, effect_key)
         );

CREATE UNIQUE INDEX spoke_effects_key_idx
            ON spoke_effects(host_id, effect_kind, effect_key);

CREATE INDEX spoke_effects_pending_idx
            ON spoke_effects(host_id, sequence) WHERE state = 'pending';

CREATE TABLE spoke_pane_observations (
            execution_id          TEXT NOT NULL,
            assignment_generation INTEGER NOT NULL,
            host_id               TEXT NOT NULL,
            life                  INTEGER NOT NULL,
            session               TEXT NOT NULL,
            pane_id               TEXT NOT NULL,
            pid                   INTEGER NOT NULL,
            exit_code             INTEGER,
            boot_id               TEXT NOT NULL,
            source_sequence       INTEGER NOT NULL,
            observed_at_ms        INTEGER NOT NULL,
            PRIMARY KEY (execution_id, assignment_generation)
         );

CREATE TABLE spoke_turn_state (
            execution_id          TEXT PRIMARY KEY,
            assignment_generation INTEGER NOT NULL,
            parked                INTEGER NOT NULL
         );

CREATE TABLE spoke_applied_writes (
            application_key TEXT PRIMARY KEY,
            host_id TEXT NOT NULL,
            contract TEXT NOT NULL,
            accepted INTEGER NOT NULL,
            reason TEXT NOT NULL,
            result_json TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
         );

CREATE TABLE spoke_custody (
            execution_id          TEXT NOT NULL,
            assignment_generation INTEGER NOT NULL,
            resource              TEXT NOT NULL,
            host_id               TEXT NOT NULL,
            run_id                TEXT NOT NULL,
            kind                  TEXT NOT NULL,
            state                 TEXT NOT NULL,
            path                  TEXT NOT NULL DEFAULT '',
            materialized          INTEGER NOT NULL DEFAULT 0,
            total_bytes           INTEGER,
            artifact_kind         INTEGER,
            expected_digest       TEXT,
            metadata_json         TEXT,
            caught_up             INTEGER NOT NULL DEFAULT 0,
            reason                TEXT,
            source_sequence       INTEGER NOT NULL DEFAULT 0,
            created_at_ms         INTEGER NOT NULL,
            updated_at_ms         INTEGER NOT NULL,
            PRIMARY KEY (execution_id, assignment_generation, resource)
         );

CREATE INDEX spoke_custody_kind_idx
            ON spoke_custody(execution_id, kind, source_sequence);

CREATE TABLE dispatch_start_failures (
                        id TEXT PRIMARY KEY, execution_id TEXT NOT NULL REFERENCES work_executions(id) ON DELETE CASCADE,
                        happened_at TEXT NOT NULL, error_text TEXT NOT NULL);

CREATE INDEX dispatch_start_failures_execution ON dispatch_start_failures(execution_id);

CREATE TABLE pr_merge_evidence (
            root_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            canonical_pr_url TEXT NOT NULL,
            observed_at TEXT NOT NULL,
            PRIMARY KEY (root_task_id, canonical_pr_url)
         );

CREATE TABLE execution_state_transitions (
            execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
            changed_at INTEGER NOT NULL,
            age_is_lower_bound INTEGER NOT NULL DEFAULT 0
         );

CREATE TRIGGER execution_state_transitions_insert AFTER INSERT ON work_executions
         BEGIN
            INSERT INTO execution_state_transitions (execution_id, changed_at)
                VALUES (NEW.id, CAST(strftime('%s','now') AS INTEGER))
                ON CONFLICT(execution_id) DO UPDATE SET changed_at = excluded.changed_at, age_is_lower_bound = 0;
         END;

CREATE TRIGGER execution_state_transitions_update
         AFTER UPDATE OF status, dispatch_wait_reason ON work_executions
         WHEN OLD.status IS NOT NEW.status OR OLD.dispatch_wait_reason IS NOT NEW.dispatch_wait_reason
         BEGIN
            INSERT INTO execution_state_transitions (execution_id, changed_at)
                VALUES (NEW.id, CAST(strftime('%s','now') AS INTEGER))
                ON CONFLICT(execution_id) DO UPDATE SET changed_at = excluded.changed_at, age_is_lower_bound = 0;
         END;

CREATE TRIGGER board_runtime_epoch_run_finished
         AFTER UPDATE OF finished_at ON work_runs
         WHEN OLD.finished_at IS NOT NEW.finished_at
         BEGIN
             INSERT INTO board_runtime_epoch(work_item_id, epoch)
             SELECT work_item_id, 1 FROM work_executions WHERE id = NEW.execution_id
             ON CONFLICT(work_item_id) DO UPDATE SET epoch = epoch + 1;
         END;

CREATE TRIGGER supersede_answer_proposals
         AFTER UPDATE OF status ON work_comments
         WHEN OLD.status = 'answered' AND NEW.status IN ('awaiting_followup', 'active')
         BEGIN
             UPDATE comment_thread_entries
             SET proposed_edit = json_set(proposed_edit, '$.state', 'superseded')
             WHERE comment_id = NEW.id AND json_extract(proposed_edit, '$.state') = 'proposed';
         END;

CREATE TABLE merge_confirmed_revisions (
            request_id   TEXT PRIMARY KEY,
            work_item_id TEXT NOT NULL,
            pr_url       TEXT NOT NULL,
            revision_ids TEXT NOT NULL,
            intent_id    TEXT,
            created_at   TEXT NOT NULL
         );

CREATE INDEX idx_merge_confirmed_revisions_work_item
            ON merge_confirmed_revisions(work_item_id);

CREATE TABLE task_status_audit_operation (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1) DEFAULT 1,
            operation_id TEXT NOT NULL
        );

CREATE INDEX task_status_audit_operation_id
            ON task_status_audit(operation_id) WHERE operation_id IS NOT NULL;

CREATE TRIGGER task_status_audit_update_status
         AFTER UPDATE OF status ON tasks
         WHEN OLD.status IS NOT NEW.status 
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'status', OLD.status, NEW.status,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (
    SELECT 1 FROM work_executions we
    WHERE we.work_item_id = NEW.id
      AND (we.started_at IS NOT NULL
           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));
         END;

CREATE TRIGGER task_status_audit_insert_status
         AFTER INSERT ON tasks BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'status', NULL, NEW.status,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (
    SELECT 1 FROM work_executions we
    WHERE we.work_item_id = NEW.id
      AND (we.started_at IS NOT NULL
           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));
         END;

CREATE TRIGGER task_status_audit_insert_blocked_reason
         AFTER INSERT ON tasks BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'blocked_reason', NULL, NEW.blocked_reason,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE TRIGGER task_status_audit_update_dispatch_failed_reason
         AFTER UPDATE OF dispatch_failed_reason ON tasks
         WHEN OLD.dispatch_failed_reason IS NOT NEW.dispatch_failed_reason OR (NEW.dispatch_failed_reason IS NOT NULL AND NEW.dispatch_failed_at IS NOT OLD.dispatch_failed_at)
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'dispatch_failed_reason', OLD.dispatch_failed_reason, NEW.dispatch_failed_reason,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE TRIGGER task_status_audit_insert_dispatch_failed_reason
         AFTER INSERT ON tasks BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'dispatch_failed_reason', NULL, NEW.dispatch_failed_reason,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE TRIGGER task_status_audit_update_autostart
         AFTER UPDATE OF autostart ON tasks
         WHEN OLD.autostart IS NOT NEW.autostart 
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'autostart', OLD.autostart, NEW.autostart,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (
    SELECT 1 FROM work_executions we
    WHERE we.work_item_id = NEW.id
      AND (we.started_at IS NOT NULL
           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));
         END;

CREATE TRIGGER task_status_audit_insert_autostart
         AFTER INSERT ON tasks BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'autostart', NULL, NEW.autostart,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (
    SELECT 1 FROM work_executions we
    WHERE we.work_item_id = NEW.id
      AND (we.started_at IS NOT NULL
           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));
         END;

CREATE TRIGGER task_status_audit_update_deferred
         AFTER UPDATE OF deferred ON tasks
         WHEN OLD.deferred IS NOT NEW.deferred 
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'deferred', OLD.deferred, NEW.deferred,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (
    SELECT 1 FROM work_executions we
    WHERE we.work_item_id = NEW.id
      AND (we.started_at IS NOT NULL
           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));
         END;

CREATE TRIGGER task_status_audit_insert_deferred
         AFTER INSERT ON tasks BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'deferred', NULL, NEW.deferred,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NEW.dispatch_failed_at, NEW.dispatch_failed_error, EXISTS (
    SELECT 1 FROM work_executions we
    WHERE we.work_item_id = NEW.id
      AND (we.started_at IS NOT NULL
           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));
         END;

CREATE TRIGGER task_status_audit_abandon_execution
         AFTER UPDATE OF status ON work_executions
         WHEN NEW.status = 'abandoned' AND OLD.status IS NOT 'abandoned'
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis,
                 operation_id, reason_code, detail, execution_id, failure_stamp, failure_error,
                 execution_ever_ran, item_ever_ran)
            VALUES (NEW.work_item_id, 'execution_abandoned', OLD.status, 'abandoned',
                COALESCE((SELECT actor FROM task_status_audit_context), 'engine'),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'),
                (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context), 'unattributed_write'),
                (SELECT detail FROM task_status_audit_context),
                NEW.id,
                (SELECT dispatch_failed_at FROM tasks WHERE id = NEW.work_item_id),
                COALESCE(NEW.last_error, (SELECT dispatch_failed_error FROM tasks WHERE id = NEW.work_item_id)),
                NEW.started_at IS NOT NULL OR EXISTS (SELECT 1 FROM work_runs WHERE execution_id = NEW.id),
                EXISTS (
    SELECT 1 FROM work_executions we
    WHERE we.work_item_id = NEW.work_item_id
      AND (we.started_at IS NOT NULL
           OR EXISTS (SELECT 1 FROM work_runs wr WHERE wr.execution_id = we.id))));
         END;

CREATE TABLE task_auto_stop_ack (
            work_item_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
            acked_audit_id INTEGER NOT NULL,
            acked_at TEXT NOT NULL,
            acked_by TEXT NOT NULL
        );

CREATE TABLE merge_intents (
            id                TEXT PRIMARY KEY,
            work_item_id      TEXT NOT NULL,
            pr_url            TEXT NOT NULL,
            status            TEXT NOT NULL,
            approved_head_sha TEXT,
            decided_head_sha  TEXT,
            reason            TEXT,
            detail            TEXT,
            automatic_merges  INTEGER NOT NULL DEFAULT 0,
            fix_owed_since    TEXT,
            on_card           INTEGER NOT NULL DEFAULT 1,
            created_at        TEXT NOT NULL,
            ended_at          TEXT
         , last_dequeue_at INTEGER, traced_at TEXT, last_dequeue_reason TEXT, origin TEXT NOT NULL DEFAULT 'unknown'
                CHECK (origin IN ('human', 'automatic', 'unknown')), decision_id TEXT
                REFERENCES auto_merge_decisions(id), head_bounce TEXT);

CREATE UNIQUE INDEX merge_intents_active_idx
            ON merge_intents(work_item_id) WHERE status = 'active';

CREATE UNIQUE INDEX merge_intents_on_card_idx
            ON merge_intents(work_item_id) WHERE on_card = 1;

CREATE INDEX merge_intents_by_item
            ON merge_intents(work_item_id, created_at);

CREATE TRIGGER merge_intents_follow_task
         AFTER UPDATE OF status, blocked_reason, deleted_at, pr_url, parked_at, review_required_state ON tasks
         WHEN EXISTS (SELECT 1 FROM merge_intents WHERE work_item_id = NEW.id AND on_card = 1)
         BEGIN
            UPDATE merge_intents SET
                status = CASE
                    WHEN NEW.deleted_at IS NOT NULL THEN 'closed'
                    WHEN NEW.pr_url IS NOT OLD.pr_url THEN 'withdrawn'
                    WHEN NEW.status IN ('done', 'archived') THEN 'closed'
                    WHEN NEW.status NOT IN ('in_review', 'blocked') THEN 'withdrawn'
                    ELSE 'invalidated' END,
                reason = CASE
                    WHEN NEW.deleted_at IS NOT NULL THEN 'task_deleted'
                    WHEN NEW.pr_url IS NOT OLD.pr_url THEN 'pr_rebound'
                    WHEN NEW.status IN ('done', 'archived') THEN 'task_finished'
                    WHEN NEW.status NOT IN ('in_review', 'blocked') THEN 'moved_out_of_review'
                    WHEN (NEW.parked_at IS NOT NULL AND OLD.parked_at IS NULL) THEN 'parked'
                    WHEN (NEW.review_required_state = 'changes_requested' AND OLD.review_required_state IS NOT 'changes_requested') THEN 'changes_requested'
                    ELSE 'blocked' END,
                detail = CASE
                    WHEN NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR NEW.status NOT IN ('in_review', 'blocked') THEN NULL
                    WHEN (NEW.parked_at IS NOT NULL AND OLD.parked_at IS NULL) THEN 'Merge request ended: this item was parked. Merge again when it is ready.'
                    WHEN (NEW.review_required_state = 'changes_requested' AND OLD.review_required_state IS NOT 'changes_requested')
                        THEN 'Merge request ended: a reviewer requested changes. Merge again once they are addressed.'
                    ELSE 'Merge request ended: this item became blocked on something an automatic fix does not handle. Merge again once it is unblocked.' END,
                ended_at = strftime('%s', 'now'),
                fix_owed_since = NULL
            WHERE work_item_id = NEW.id AND status = 'active'
              AND (NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR NEW.status NOT IN ('in_review', 'blocked')
                   OR (NEW.parked_at IS NOT NULL AND OLD.parked_at IS NULL) OR (NEW.review_required_state = 'changes_requested' AND OLD.review_required_state IS NOT 'changes_requested') OR (NEW.status = 'blocked' AND COALESCE(NEW.blocked_reason, '') NOT IN ('merge_conflict', 'ci_failure', 'ci_failure_exhausted') AND (NEW.status IS NOT OLD.status OR NEW.blocked_reason IS NOT OLD.blocked_reason)));
            UPDATE merge_intents SET on_card = 0
            WHERE work_item_id = NEW.id AND on_card = 1
              AND (NEW.deleted_at IS NOT NULL OR NEW.pr_url IS NOT OLD.pr_url OR NEW.status NOT IN ('in_review', 'blocked'));
         END;

CREATE TRIGGER task_status_audit_update_pr_mergeable_state
         AFTER UPDATE OF pr_mergeable_state ON tasks
         WHEN OLD.pr_mergeable_state IS NOT NEW.pr_mergeable_state 
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'pr_mergeable_state', OLD.pr_mergeable_state, NEW.pr_mergeable_state,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE TRIGGER task_status_audit_insert_pr_mergeable_state
         AFTER INSERT ON tasks BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'pr_mergeable_state', NULL, NEW.pr_mergeable_state,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE TRIGGER task_status_audit_update_ci_required_state
         AFTER UPDATE OF ci_required_state ON tasks
         WHEN OLD.ci_required_state IS NOT NEW.ci_required_state 
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'ci_required_state', OLD.ci_required_state, NEW.ci_required_state,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE TRIGGER task_status_audit_insert_ci_required_state
         AFTER INSERT ON tasks BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'ci_required_state', NULL, NEW.ci_required_state,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE INDEX tasks_status_idx
        ON tasks(status, deleted_at);

CREATE INDEX tasks_open_idx
        ON tasks(status, deleted_at)
        WHERE status NOT IN ('done', 'archived');

CREATE INDEX tasks_dispatch_failed_idx
        ON tasks(id)
        WHERE dispatch_failed_reason IS NOT NULL;

CREATE INDEX work_executions_finished_at_idx
        ON work_executions(CAST(finished_at AS INTEGER));

CREATE INDEX work_executions_terminal_lease_idx
        ON work_executions(created_at, id)
        WHERE cube_lease_id IS NOT NULL
          AND status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned');

CREATE INDEX worker_proposals_undecided_idx
        ON worker_proposals(kind, created_at, id)
        WHERE state = 'proposed';

CREATE INDEX work_runs_local_shell_ended_idx
        ON work_runs(CAST(COALESCE(finished_at, created_at) AS INTEGER))
        WHERE host_id = 'local' AND shell_pid > 0;

CREATE TRIGGER task_status_audit_update_blocked_reason
         AFTER UPDATE OF blocked_reason ON tasks
         WHEN OLD.blocked_reason IS NOT NEW.blocked_reason OR (NEW.blocked_reason = 'worker_failed' AND EXISTS (
                SELECT 1 FROM task_status_audit_context WHERE basis IN ('blocking_dialog_on_screen','nudge_breaker','declared_blocked','delivered_without_pr','foreign_pr_binding','merged_unsupported_base','operator_no')))
         BEGIN
            INSERT INTO task_status_audit
                (work_item_id, property, old_value, new_value, actor, changed_at, basis, operation_id, reason_code, failure_stamp, failure_error, item_ever_ran)
            VALUES (NEW.id, 'blocked_reason', OLD.blocked_reason, NEW.blocked_reason,
                COALESCE((SELECT actor FROM task_status_audit_context), NEW.last_status_actor),
                strftime('%s','now'),
                COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write'), (SELECT operation_id FROM task_status_audit_operation),
                COALESCE((SELECT reason_code FROM task_status_audit_context),
                    (SELECT substr(b, 1, instr(b || ' ', ' ') - 1)
                     FROM (SELECT COALESCE((SELECT basis FROM task_status_audit_context), 'unattributed_write') AS b))),
                NULL, NULL, NULL);
         END;

CREATE TRIGGER project_postmortem_task_changed
        AFTER UPDATE OF status, project_id, deleted_at ON tasks
        WHEN OLD.project_id IS NOT NULL AND OLD.deleted_at IS NULL
          AND OLD.kind != 'design_postmortem'
          AND (OLD.kind != 'design' OR EXISTS (SELECT 1 FROM tasks INDEXED BY tasks_project_idx
                WHERE project_id = OLD.project_id
                AND kind IN ('project_task', 'investigation')
                AND status = 'done' AND deleted_at IS NULL))
          AND OLD.status NOT IN ('done', 'archived')
          AND (NEW.status IN ('done', 'archived') OR NEW.deleted_at IS NOT NULL
               OR NEW.project_id IS NOT OLD.project_id)
        BEGIN
            INSERT OR IGNORE INTO project_postmortem_signals VALUES (OLD.project_id);
        END;

CREATE TABLE dependency_cycle_members (
    work_item_id TEXT PRIMARY KEY NOT NULL
);

CREATE INDEX pr_review_guide_versions_attempt_idx
             ON pr_review_guide_versions(attempt_id);

CREATE INDEX pr_review_guide_versions_comparison_idx
             ON pr_review_guide_versions(comparison_id);

CREATE INDEX pr_review_guide_updates_previous_version_idx
             ON pr_review_guide_updates(previous_version_id);

CREATE INDEX tasks_positioning_refused_idx
        ON tasks(id)
        WHERE deleted_at IS NULL AND blocked_reason = 'workspace_positioning_refused';

CREATE INDEX tasks_open_pr_idx
        ON tasks(id)
        WHERE status NOT IN ('done', 'archived')
          AND deleted_at IS NULL
          AND pr_url IS NOT NULL AND pr_url != '';

CREATE INDEX tasks_pr_url_live_non_revision_idx
        ON tasks(pr_url)
        WHERE pr_url IS NOT NULL AND pr_url != ''
          AND deleted_at IS NULL AND kind != 'revision';

CREATE INDEX tasks_origin_pr_url_idx
        ON tasks(id)
        WHERE deleted_at IS NULL AND origin_pr_number IS NOT NULL
          AND pr_url IS NOT NULL AND pr_url != '';

CREATE INDEX work_executions_preserved_commit_idx
        ON work_executions(id)
        WHERE preserved_commit_id IS NOT NULL;

CREATE INDEX work_executions_never_started_prunable_idx
        ON work_executions(work_item_id, created_at, id)
        WHERE started_at IS NULL
          AND status IN ('abandoned', 'failed', 'orphaned', 'cancelled');

CREATE INDEX execution_bookmarks_recovered_from_idx
        ON execution_bookmarks(execution_id, recovered_from)
        WHERE recovered_from IS NOT NULL;

CREATE INDEX execution_bookmarks_archive_cleanup_idx
        ON execution_bookmarks(execution_id)
        WHERE archive_cleanup_pending = 1;

CREATE INDEX work_runs_ephemeral_transcript_idx
        ON work_runs(id)
        WHERE transcript_path IS NOT NULL
          AND (instr(transcript_path, '/boss-grok-homes/') > 0
            OR instr(transcript_path, '/boss-codex-homes/') > 0);

CREATE INDEX tasks_merge_queue_live_idx
        ON tasks(id)
        WHERE merge_queue_state IS NOT NULL
          AND status NOT IN ('done', 'archived')
          AND deleted_at IS NULL;

CREATE TABLE pr_review_guide_terminal_observations (
            root_task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
            canonical_pr_url TEXT NOT NULL,
            observed_at TEXT NOT NULL, disposition TEXT,
            PRIMARY KEY (root_task_id, canonical_pr_url)
         );

CREATE TABLE ci_merge_rebases (
            work_item_id     TEXT PRIMARY KEY,
            pr_url           TEXT NOT NULL,
            base_branch      TEXT NOT NULL,
            head_sha_before  TEXT,
            rebased_head_sha TEXT,
            created_at       TEXT NOT NULL
         );

CREATE TABLE coordinator_usage_slices (
             id TEXT NOT NULL UNIQUE,
             session_id TEXT NOT NULL,
             spawn_token TEXT,
             source TEXT NOT NULL,
             driver TEXT,
             launched_model TEXT,
             host_id TEXT NOT NULL DEFAULT 'local',
             status TEXT NOT NULL DEFAULT 'active',
             bucket_start_epoch_s INTEGER NOT NULL,
             first_event_at INTEGER NOT NULL,
             last_event_at INTEGER NOT NULL,
             model_key TEXT NOT NULL,
             model TEXT,
             input_tokens INTEGER,
             output_tokens INTEGER,
             cache_creation_tokens INTEGER,
             cache_creation_5m_tokens INTEGER,
             cache_creation_1h_tokens INTEGER,
             cache_read_tokens INTEGER,
             rounds INTEGER,
             agent_active_ms INTEGER,
             usage_unavailable TEXT,
             updated_at INTEGER NOT NULL, peak_context_tokens INTEGER, compactions INTEGER, inbound_turns INTEGER, experiment_arms TEXT, kind TEXT NOT NULL DEFAULT 'coordinator', effort_value TEXT, effort_source TEXT,
             PRIMARY KEY (session_id, bucket_start_epoch_s, model_key)
         );

CREATE INDEX coordinator_usage_slices_bucket_idx
             ON coordinator_usage_slices(bucket_start_epoch_s);

CREATE INDEX coordinator_usage_slices_spawn_token_idx
             ON coordinator_usage_slices(spawn_token) WHERE spawn_token IS NOT NULL;

CREATE TABLE driver_quota_snapshots (
             id                   INTEGER PRIMARY KEY AUTOINCREMENT,
             driver               TEXT    NOT NULL,
             observed_at_epoch_s  INTEGER NOT NULL,
             state                TEXT    NOT NULL,
             used_percent         REAL,
             window_kind          TEXT,
             window_minutes       INTEGER,
             resets_at_epoch_s    INTEGER,
             resets_at_text       TEXT,
             source               TEXT,
             failure_kind         TEXT,
             failure_reason       TEXT
         , credit_state TEXT);

CREATE INDEX idx_driver_quota_snapshots_observed_driver
             ON driver_quota_snapshots (observed_at_epoch_s, driver);

CREATE INDEX idx_driver_quota_snapshots_driver_id
             ON driver_quota_snapshots (driver, id);

CREATE INDEX work_executions_owner_task_idx
             ON work_executions(owner_task_id) WHERE owner_task_id IS NOT NULL;

CREATE TABLE pr_family_outcomes (
            work_item_id  TEXT PRIMARY KEY,
            opened_at     TEXT NOT NULL,
            first_driver  TEXT,
            baseline_head TEXT,
            first_head    TEXT,
            first_ci      TEXT,
            merged_at     TEXT
         , first_green_at TEXT, green_tracked INTEGER NOT NULL DEFAULT 0);

CREATE TABLE driver_quota_token_captures (
             sample_id INTEGER PRIMARY KEY REFERENCES driver_quota_snapshots(id) ON DELETE CASCADE
         );

CREATE TABLE driver_quota_token_capture_runs (
             sample_id                INTEGER NOT NULL REFERENCES driver_quota_token_captures(sample_id) ON DELETE CASCADE,
             run_id                   TEXT    NOT NULL,
             input_tokens             INTEGER,
             output_tokens            INTEGER,
             cache_creation_tokens    INTEGER,
             cache_creation_5m_tokens INTEGER,
             cache_creation_1h_tokens INTEGER,
             cache_read_tokens        INTEGER,
             agent_active_ms          INTEGER,
             usage_unavailable        INTEGER NOT NULL DEFAULT 0,
             finished                 INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (sample_id, run_id)
         ) WITHOUT ROWID;

CREATE INDEX work_runs_unfinished_idx
             ON work_runs(execution_id, id)
             WHERE finished_at IS NULL;

CREATE INDEX work_runs_finished_at_epoch_idx
             ON work_runs(CAST(finished_at AS INTEGER))
             WHERE finished_at IS NOT NULL;

CREATE TABLE coordinator_usage_capture_state (
        session_id TEXT PRIMARY KEY, gap TEXT, legacy_slices TEXT, spawn_token TEXT, launched_model TEXT, source TEXT, driver TEXT, host_id TEXT, experiment_arms TEXT, kind TEXT NOT NULL DEFAULT 'coordinator', effort_value TEXT, effort_source TEXT);

CREATE TABLE "coordinator_usage_facts" (
                 session_id TEXT NOT NULL,
                 fact_id TEXT NOT NULL,
                 bucket_start_epoch_s INTEGER NOT NULL,
                 model_key TEXT NOT NULL,
                 model TEXT,
                 assistant_message_id TEXT,
                 first_event_at INTEGER NOT NULL,
                 last_event_at INTEGER NOT NULL,
                 input_tokens INTEGER,
                 output_tokens INTEGER,
                 cache_creation_tokens INTEGER,
                 cache_creation_5m_tokens INTEGER,
                 cache_creation_1h_tokens INTEGER,
                 cache_read_tokens INTEGER,
                 rounds INTEGER,
                 agent_active_ms INTEGER,
                 usage_unavailable TEXT,
                 source_missing INTEGER NOT NULL DEFAULT 0, peak_context_tokens INTEGER, compactions INTEGER, inbound_turns INTEGER, context_unknown INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (session_id, fact_id)
             );

CREATE INDEX coordinator_usage_facts_session_bucket_idx
             ON coordinator_usage_facts(session_id, bucket_start_epoch_s, model_key);

CREATE INDEX coordinator_usage_slices_active_idx
             ON coordinator_usage_slices(session_id) WHERE status = 'active';

CREATE TABLE pr_review_finding_dispositions (
             id                     TEXT PRIMARY KEY,
             proposal_id            TEXT NOT NULL,
             work_item_id           TEXT NOT NULL,
             pr_url                 TEXT,
             review_round           INTEGER NOT NULL DEFAULT 0,
             finding_id             TEXT NOT NULL,
             severity               TEXT NOT NULL,
             reviewer_sources_json  TEXT NOT NULL DEFAULT '[]',
             disposition            TEXT NOT NULL,
             evidence               TEXT NOT NULL,
             triggered_confirmation INTEGER NOT NULL DEFAULT 0,
             owner_answer           TEXT,
             owner_answered_at      TEXT,
             created_at             TEXT NOT NULL,
             updated_at             TEXT NOT NULL
         , confirmation_question_id TEXT, finding_snapshot TEXT);

CREATE INDEX pr_review_finding_dispositions_work_item_idx
             ON pr_review_finding_dispositions(work_item_id, created_at);

CREATE INDEX pr_review_finding_dispositions_pr_round_idx
             ON pr_review_finding_dispositions(pr_url, review_round, finding_id);

CREATE UNIQUE INDEX pr_review_finding_dispositions_proposal_uidx
             ON pr_review_finding_dispositions(proposal_id);

CREATE TABLE pr_review_scope_decisions (
    id TEXT PRIMARY KEY,
    product_id TEXT NOT NULL,
    work_item_id TEXT NOT NULL,
    decision_task_id TEXT NOT NULL,
    proposal_id TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    review_round INTEGER NOT NULL,
    finding_id TEXT NOT NULL,
    finding_file TEXT NOT NULL,
    finding_title TEXT NOT NULL,
    finding_key TEXT NOT NULL,
    severity TEXT NOT NULL,
    scope_reason TEXT NOT NULL,
    trigger_a INTEGER NOT NULL DEFAULT 0,
    trigger_b INTEGER NOT NULL DEFAULT 0,
    trigger_c INTEGER NOT NULL DEFAULT 0,
    trigger_d INTEGER NOT NULL DEFAULT 0,
    answer TEXT NOT NULL DEFAULT 'unanswered',
    raised_at INTEGER NOT NULL,
    answered_at INTEGER, pr_url TEXT, pr_title TEXT,
    UNIQUE(proposal_id, finding_id)
);

CREATE INDEX idx_pr_review_scope_decisions_cycle
    ON pr_review_scope_decisions (work_item_id, answer);

CREATE INDEX idx_pr_review_scope_decisions_stats
    ON pr_review_scope_decisions (product_id, raised_at);

CREATE TABLE "pr_review_batch_members" (
             id                 TEXT PRIMARY KEY,
             batch_id           TEXT NOT NULL REFERENCES pr_review_batches(id) ON DELETE CASCADE,
             attempt            INTEGER NOT NULL CHECK (attempt >= 1),
             created_at         TEXT NOT NULL,
             provider_effort    TEXT NOT NULL,
             requested_driver   TEXT NOT NULL,
             resolved_model     TEXT NOT NULL,
             role               TEXT NOT NULL CHECK (role IN ('agy_reviewer', 'claude_reviewer', 'codex_reviewer', 'grok_reviewer', 'supervisor', 'post_merge_reviewer')),
             status             TEXT NOT NULL CHECK (status IN ('pending', 'running', 'reported', 'failed')),
             updated_at         TEXT NOT NULL,
             execution_id       TEXT REFERENCES work_executions(id) ON DELETE SET NULL,
             report_proposal_id TEXT,
             terminal_at        TEXT,
             UNIQUE (batch_id, role, attempt),
             UNIQUE (execution_id)
         );

CREATE INDEX pr_review_batch_members_batch_idx
             ON pr_review_batch_members(batch_id, role, attempt);

CREATE INDEX pr_review_finding_dispositions_question_idx
             ON pr_review_finding_dispositions(confirmation_question_id);

CREATE INDEX work_runs_created_at_idx
             ON work_runs(CAST(created_at AS INTEGER), id);

CREATE TABLE post_start_islands (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             driver TEXT NOT NULL, worker_kind TEXT NOT NULL,
             failures INTEGER NOT NULL DEFAULT 0, recent_items INTEGER NOT NULL DEFAULT 0,
             distinct_items INTEGER NOT NULL DEFAULT 0
         );

CREATE TABLE post_start_items (
             island INTEGER NOT NULL REFERENCES post_start_islands(id),
             work_item_id TEXT NOT NULL, failures INTEGER NOT NULL,
             PRIMARY KEY(island, work_item_id)
         );

CREATE TABLE post_start_pairs (
             driver TEXT NOT NULL, worker_kind TEXT NOT NULL,
             island INTEGER NOT NULL REFERENCES post_start_islands(id),
             PRIMARY KEY(driver, worker_kind)
         );

CREATE TABLE post_start_terminals (
             sequence INTEGER PRIMARY KEY AUTOINCREMENT,
             execution_id TEXT NOT NULL UNIQUE REFERENCES work_executions(id) ON DELETE CASCADE,
             island INTEGER REFERENCES post_start_islands(id)
         );

CREATE TABLE post_start_members (
             execution_id TEXT PRIMARY KEY REFERENCES work_executions(id) ON DELETE CASCADE,
             sequence INTEGER NOT NULL UNIQUE,
             island INTEGER NOT NULL REFERENCES post_start_islands(id),
             work_item_id TEXT NOT NULL, finish_epoch INTEGER NOT NULL
         );

CREATE INDEX post_start_members_island ON post_start_members(island, sequence);

CREATE TABLE post_start_resets (
             sequence INTEGER NOT NULL, driver TEXT NOT NULL, worker_kind TEXT NOT NULL,
             PRIMARY KEY(sequence, driver, worker_kind)
         );

CREATE TABLE network_probe_results (
            host_id TEXT NOT NULL,
            endpoint TEXT NOT NULL,
            probed_at INTEGER NOT NULL,
            reachable INTEGER NOT NULL,
            consecutive_failures INTEGER NOT NULL DEFAULT 0,
            evidence_json TEXT NOT NULL,
            PRIMARY KEY (host_id, endpoint)
         );

CREATE TABLE progression_network_items (
            work_item_id TEXT PRIMARY KEY,
            execution_id TEXT NOT NULL,
            host_id TEXT NOT NULL,
            endpoint TEXT NOT NULL DEFAULT '',
            failure_class TEXT NOT NULL,
            failure_excerpt TEXT NOT NULL,
            verdict TEXT NOT NULL,
            active INTEGER NOT NULL DEFAULT 1,
            evidence TEXT NOT NULL DEFAULT '',
            retries_used INTEGER NOT NULL DEFAULT 0,
            last_retry_at INTEGER,
            next_retry_at INTEGER,
            held_since INTEGER NOT NULL,
            first_seen_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
         );

CREATE INDEX progression_network_items_active
            ON progression_network_items(active, verdict, host_id, endpoint);

CREATE INDEX merge_intents_untraced_idx
            ON merge_intents(work_item_id) WHERE traced_at IS NULL AND status != 'active';

