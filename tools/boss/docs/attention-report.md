# Attention health report

`boss report attention [--since <window>] [--json]` reads a single, read-only attention health snapshot from the engine (`FrontendRequest::GetAttentionReport` → `FrontendEvent::AttentionReport`).

The wire payload is a list of titled sections, each carrying ordered labelled values (`Count`, `Share`, `DurationSecs`, or `Text`, with optional grouping and notes). Later changes add new measurement sections in `tools/boss/engine/work-db/src/attention_report.rs` without changing the wire contract, CLI renderer, or app decoder.

Because this verb only reads local engine state, it carries no feature flag. In the request contract it is a replayable bulk read allowed for coordinator, CLI, app, and background-reviewer sessions (`WorkerAccess::Coordinator`, `ProgressionAccess::Deny`).

## Windowing rules

- `--since <window>` accepts relative durations (`7d`, `28d`, `90d`, `24h`), RFC3339 timestamps, `YYYY-MM-DD`, or Unix epoch seconds. Omitting `--since` reports all-time figures.
- **Flow and outcome counts** respect `--since`:
  - Card-question outcomes (`opened`, `answered`, `withdrawn`, `dismissed`) and owner answer latencies use a **creation cohort** (`created_at >= since`): questions created before `since` are excluded even if answered inside the window, and questions created inside the window carry their outcome into the cohort.
  - Closed attention-group outcomes, terminal background-reviewer events, and owner overrides of reviewer verdicts include rows whose closure or event timestamp (`actioned_at`/`dismissed_at`, `resolved_at`, or `updated_at`/`rejected_at`) is `>= since`.
- **Current open-backlog counts** always reflect live state at `generated_at_epoch_s`, independent of `--since`: open card questions beyond 3 and 7 days, open attention groups and their age bands, open engine signals and stale kinds, automation-created tasks not started after 14 days, and active (`queued`/`evaluating`) reviewer events.

## Sections

### 1. Card questions (`card_questions`)

Measures owner-facing `operator_questions` rows (excluding rows held in `pending_gatekeeper`, rows settled autonomously by the background reviewer before reaching a card, and pre-answered `dependency_edge` rows with `answered_at = created_at` that never opened on a card):

- **Counts:** `opened`, `answered`, `withdrawn`, `dismissed` (`dismissal_json IS NOT NULL` or `withdrawn_reason = 'dismissed'`), `open_now`, `open_over_3d`, and `open_over_7d`. Flow counts (`opened`, `answered`, `withdrawn`, `dismissed`) are windowed as a creation cohort (`created_at >= since`). Open link questions later auto-closed by a dependency edge (`answered_by = 'dependency_edge'` with `answered_at > created_at`) count toward `opened` but are excluded from owner-answered counts and answer-latency quantiles.
- **Owner time to answer:** median and 90th-percentile (nearest-rank `ceil(0.9 * n)`) seconds from `created_at` to `answered_at` across owner-answered questions in the creation cohort (`created_at >= since`).
- **By producer:** derived from stored columns (`gatekeeper_events.disposition`, `operator_questions.question_kind`, and structural links):
  - `worker`: direct worker-proposal questions (`worker_proposals`) and `origin_gap` decisions.
  - `reviewer_rewritten`: `gatekeeper_events.disposition = 'forwarded'`.
  - `reviewer_raised`: `gatekeeper_events.disposition = 'raised_card'`, `question_kind = 'candidate_review'`, or reviewer-inserted cards with `execution_id IS NULL`.
  - `fail_open_passthrough`: `passthrough_unavailable`, `passthrough_timeout`, `passthrough_loop_cap`, or `passthrough_rate_limit`.
  - `engine`: progression ladder (`proposal_id LIKE 'ladder:%'`), architectural-mismatch conflict cards (`conflict_resolution_id`), major deferred-scope gates (`deferred_scope_owner_decisions`), finding confirmation / review-scope cards (`pr_review_finding_dispositions.confirmation_question_id`, `finding_decision_explanations`), and engine sweep cards with no execution or proposal.
  - `worker_or_engine`: coarser parent bucket emitted whenever rows carry no explicit producer and stored columns cannot distinguish worker vs engine without guessing.

### 2. Attention groups (`attention_groups`)

- **Open backlog:** total open groups (`state IN ('open', 'partially_answered')`), oldest open group age, mutually exclusive age bands (`< 3 days`, `3 to 7 days`, `7 to 30 days`, `> 30 days`), and counts grouped by `(kind, source_kind)`.
- **Closed outcomes:** `closed_total`, `closed_actioned`, `closed_dismissed`, and `acted_on_share` (`actioned / (actioned + dismissed)`), scoped to closed groups whose closure timestamp falls in the window.

### 3. Engine signals (`engine_signals`)

Aggregates `work_attention_items` across the fleet:

- **Open counts:** `open_total`, `open_over_7d`, and `open_by_kind.<kind>` ordered by open count descending, annotated with each kind's declared `ClearedBy` rule from [`attention-lifecycle.md`](attention-lifecycle.md) (or `unregistered`).
- **Kinds with no clearing owner:** `unregistered_open_kinds` lists open kinds absent from `ATTENTION_LIFECYCLES`.
- **Stale kinds:** `stale_kinds` lists kinds with at least one open signal older than 7 days and zero non-open rows (e.g. `resolved` or `accepted`) with `resolved_at` in the last 30 days.

### 4. Automation-created tasks (`automation_tasks`)

Counts open non-revision tasks created by automated sources (`source_automation_id IS NOT NULL`, `bg_coordinator*` excluding `bg_coordinator:followup_card:*` decision cards, `engine_auto`, `deferred-scope:*`, `boothby:*`, `pr_review:post_merge:*`, and `external_tracker_sync`):

- `not_started_over_14d`: `status = 'todo'`, no `work_executions` row with `started_at IS NOT NULL`, and age at least 14 days, broken down by source when non-zero.
- `open_automation_tasks`: total currently open (`status NOT IN ('done', 'archived')`) tasks from those automated sources.

### 5. Background reviewer filter (`background_reviewer_filter`)

Reuses `GatekeeperTriggerKind` and `GatekeeperDisposition` directly over `gatekeeper_events` plus candidate review tables (`candidate_reviews` / `candidate_tasks`):

- **Rates:** overall and per-`GatekeeperTriggerKind` `forward_raise_rate` (`forwarded + raised_card` over terminal events) and `fail_open_rate` (`passthrough_unavailable + passthrough_timeout + passthrough_loop_cap + passthrough_rate_limit` over terminal events). Active (`queued`/`evaluating`) events are reported separately and excluded from terminal denominators.
- **Dispositions:** terminal counts per `GatekeeperTriggerKind` and per `GatekeeperDisposition`, plus per-reason fail-open passthrough counts.
- **Owner overrides of reviewer verdicts:** measured signal (never an error, since owner decisions are final by policy) combining `SupersededByOperator` gatekeeper dispositions with owner candidate overrides where `owner_final = 1` and `closure_reason IS NULL` (owner accepted a reviewer-`REJECT` candidate, owner rejected a reviewer-`KEEP` candidate, or owner restored a reviewer-`REJECT` candidate). Because restoring a rejected candidate removes its `candidate_reviews` row, the reviewer's verdict is recovered from `candidate_reviews` or the immutable `gatekeeper_actions` audit log. Automatic closures such as `duplicate_task`, non-owner scope retirements (`owner_final = 0`), owner accepts of `KEEP` candidates, and owner answers to `RAISE` cards are excluded.
