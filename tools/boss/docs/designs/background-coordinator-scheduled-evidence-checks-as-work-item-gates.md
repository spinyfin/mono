# Evidence gates: automatic release requires complete production evidence

- Date: 2026-12-15
- Status: proposed design; no implementation or production trial is claimed
- Product: Boss
- Source baseline: `main` at `c7fcdb2ab3750cd94d5bd6e525f7fe87a86b7294`
- First publication check: rebased onto `58372a5a54b23be66e090abcc5fc8eaec24fbf39`; reviewed the coordinator-driver changes in [PR #4959](https://github.com/spinyfin/mono/pull/4959), which do not add the human-gate answer contract
- Revision publication check: rebased onto `ca1d8d3a2f9551485ba5538fbeea2e76c42e0262`; the intervening worker-effort experiment does not change the gate contracts
- Related designs: [background gatekeeper](background-coordinator-gatekeeper-for-worker-questions.md), [worker proposals](worker-proposal-api-replace-fragile-worker-to-engine-seams.md)

Boss should automatically choose an evidence gate when available diagnostics can verify a waiting condition, and a human gate otherwise. The background coordinator judges the evidence, but the engine permits automatic release only when the required observations are complete, attributable, timely, and bound to the current condition.

## Decision

Use the existing prerequisite graph and background coordinator, with durable gate metadata, bounded scheduled wake-ups, and a typed diagnostics-source interface. Missing evidence never releases work: a missing source or exhausted inconclusive check converts the same prerequisite to a human gate, preserving its history and explaining the handoff.

## Goals

- Let a work item wait for a production condition without occupying a worker or repeatedly asking the owner the same question.
- Select human or evidence checking automatically from the declared condition and available diagnostics, with the decision and reason visible on the gate.
- Support absolute check times and offsets from an identified event, optional cadence and deadline, restart recovery, sleep catch-up, and deduplicated execution.
- Record every verdict and its evidence durably; expose pending checks and owner controls in the app.
- Implement Boss as the only diagnostics source, while making later sources additions to a stable interface.
- Restrict automated checks to `coordinator.direct_developer_mode`, with read-only diagnostics, runtime kill switches, and limits justified by measured normal load.

## Non-goals

- Implementing the feature in this change, deleting legacy completion paths, or declaring their production trial successful.
- Adding a non-Boss source, arbitrary scripts, SQL, a general workflow language, cron service, or plugin marketplace.
- Letting an evidence check repair production, retry CI, change flags, deploy, or approve an inherently human decision.
- Replacing ordinary human gates, changing the meaning of every No answer, or treating a dependency's completion as permission to bypass other dispatch holds.
- Adding background health polling unrelated to a gate. Later source integrations and removal of the developer-mode restriction are extension points, not implementation-plan rows.

## Grounding and current gaps

This is a code and contract review, not a production measurement or an experiment comparing implementations. The later measurement work validates the chosen scheduling and evidence contracts; it cannot retrospectively prove this approach better than its alternatives.

| Inspected surface                                                                                                                                                                                    | Finding and consequence                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Question answers](../../engine/work-db/src/question_dedup.rs), [answer types](../../protocol/src/types/proposal.rs), [gated-answer tests](../../engine/app/src/app/tests/proposals/gated_answer.rs) | The generic declining answer still calls `restart_after_answer_from`. Existing prerequisite answers and `WaitingDependency` already support holding and later resuming work. Reuse those transactions and dispatch rules.                                                                                                                                                                                                                                                                                                                                 |
| Related human-gate change                                                                                                                                                                            | The work named “Add human-driven prerequisite answers without restarting declined work” is still underway, with no published PR at inspection. Its parent change also covers the coordinator tool and app presentation. The new answer contract is absent from the inspected `main`; do not describe it as shipped. Integrating automatic selection requires that foundation and its relevant coordinator capability to merge first. Re-read their merged code before implementation; do not copy an unmerged branch or duplicate the human-gate feature. |
| [Gatekeeper storage](../../engine/work-db/src/gatekeeper.rs), [dispatcher](../../engine/core/src/bg_coordinator/dispatcher.rs), [supervisor](../../engine/core/src/bg_coordinator/supervisor.rs)     | Events, action audit, session bindings, durable intent delivery, timeout handling, and one active evaluation already exist. Reuse them. Existing “passthrough” means forwarding to the owner, not satisfying a prerequisite.                                                                                                                                                                                                                                                                                                                              |
| [Automation scheduler](../../engine/core/src/automation_scheduler.rs), [timer wheel](../../engine/timer-wheel/src/lib.rs)                                                                            | Reuse the timer wheel and event-driven wake pattern. Automation's stale-occurrence skipping and open-task suppression must not silently drop an evidence gate.                                                                                                                                                                                                                                                                                                                                                                                            |
| [Execution query](../../protocol/src/types/execution_query.rs), [CLI caller](../../cli/src/execution_cmds.rs)                                                                                        | Cross-item engine RPC queries exist, but do not express completion-path attribution, an upper observation bound, or complete coverage of a production trial. Extend shared query helpers rather than issue one request per execution.                                                                                                                                                                                                                                                                                                                     |
| [Proposal diagnostics](../../bossctl/src/proposals.rs), [log CLI](../../bossctl/src/logs.rs), [fallback recorder](../../engine/completion/src/worker_signals.rs)                                     | Proposal inspection opens the database in the CLI; log JSON is a stream with truncation warnings on stderr; fallback hits have counters and WARN records. These are useful existing diagnostics, but do not by themselves certify an uninterrupted historical window. Add the explicit CLI-gap rows below.                                                                                                                                                                                                                                                |
| [Background tool guard](../../engine/core/src/bg_coordinator/guard.py), [RPC gatekeeper](../../engine/app/src/app/gatekeeper.rs)                                                                     | The current guard permits a SQLite backup and some operational mutations. Evidence turns need narrower authority. A prompt saying “read only” is insufficient.                                                                                                                                                                                                                                                                                                                                                                                            |
| [Coordinator guidance](../../../../BOSS_COORDINATOR.md), [read-volume guidance](../work-db-read-volume.md)                                                                                           | PRs are limited to 30 files; plan at most 25. Limits must be measured, and recurring queries must use indexed live subsets rather than walk historical payloads.                                                                                                                                                                                                                                                                                                                                                                                          |

No recorded source contract establishes that an empty result proves healthy production. That decision is missing, not an undocumented guarantee. This design adds explicit completeness and freshness semantics.

The first draft proposed a new completion-observation ledger and a separate acceptance campaign. Review narrowed the design to existing production observations, a bounded report for CLI gaps, and end-to-end acceptance within automatic selection. The consequence is explicit: a condition whose historical coverage cannot be established from existing observations remains a human gate; this feature does not manufacture the missing production telemetry.

## Alternatives considered

| Approach                                                               | Why it is not the primary design                                                                                                                                                                                                                                                                                    |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Keep human gates and send reminders                                    | Human gates already work and remain the fallback for inaccessible evidence or judgement. Reminders do not meet the goal of checking observable conditions and releasing work automatically.                                                                                                                         |
| Reuse maintenance automations unchanged                                | Maintenance scheduling is an established fit for recurring task creation. Its skip-if-stale and suppress-at-limit rules can discard an occurrence; a prerequisite must remain pending until a recorded resolution. Reuse its timer infrastructure, not its task-generation lifecycle.                               |
| Put all classification and verdict logic in the engine                 | Typed engine predicates are appropriate for counts, timing, coverage, and known conditions. They cannot interpret every declared production condition without growing a condition-specific workflow language. Use them to validate capability and evidence, with the coordinator providing the semantic assessment. |
| Let the coordinator remember the wait and run unrestricted diagnostics | Existing conversational diagnosis is useful for interactive investigations. A scheduled prerequisite additionally requires restart-safe timing, bounded work, current-condition attribution, and an enforceable read-only boundary. Session memory and unrestricted shell access do not supply those properties.    |

## Chosen approach

### Gate identity and automatic selection

A gate is a real prerequisite work item in the dependent's product and project, with an ordinary `blocks` edge. Keep the existing human-driven container's no-worker behavior for both modes: `human_driven` suppresses coding-worker dispatch; separate gate metadata determines who can resolve it. Do not add a parallel dependency graph or infer gate kind from its title. Central dispatch must refuse a worker for any registered gate even if a generic update tries to change that container field.

Extend the merged “not yet” answer contract with structured condition data: human-readable condition, subject/environment, required observations and acceptance criteria, schedule, and human-gate title/brief. The worker proposes these facts; neither the engine nor the coordinator reinterprets an arbitrary No as a wait. Ordinary No-means-take-the-alternative answers retain their current semantics.

Selection has two responsibilities:

1. The background coordinator maps the condition to discovered source capabilities and proposes an observation plan, explaining why those observations could establish the condition. It may conclude `human_judgement_required`, `unsupported_query`, `source_unavailable`, `access_missing`, or `ambiguous_condition` instead. For a known, already validated condition template the engine can reuse its versioned mapping without a new model turn.
2. The engine checks the mapping: source and environment exist, query schemas and declared coverage support every criterion, access is read-only and available, time anchors are identifiable, and automation is enabled. Only an affirmative mapping plus these checks selects evidence mode. Semantic ambiguity remains human work even when a source can return related data.

On a declining answer, the transaction closes the question, creates or reuses the gate by origin-question identity, and adds the dependency before any continuation can become runnable. Classification may be asynchronous: persist a non-dispatching provisional human gate with `classification_pending`, then enqueue one classification event. A failed or expired classification leaves a normal human gate with a reason and owner card. The owner does not have to select a mode during the normal flow.

Persist the classification actor, model/session where applicable, timestamp, condition revision, source/capability versions, proposed query plan, selected mode, and engine acceptance or fallback reason. A new source becoming available does not silently reconvert a human gate: the owner may request evidence mode, which runs the same validation. Owner-selected human mode suppresses future automatic reselection.

The background coordinator can request either kind through the shared atomic gate-creation operation, scoped to its current event and work item. It can elect human mode with a stated reason; an evidence-mode request cannot bypass the engine capability checks. This uses the related human-gate implementation rather than relaxing generic `CreateTask` / `CreateChore` restrictions.

### Durable records and invariants

Add dedicated gate tables to avoid expanding every `Task` construction site. Use new, independent UTC-named migrations with `legacy_version: None`, covering fresh schema initialization and upgrades.

| Record           | Required contents                                                                                                                                                                                                                                                                        |
| ---------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Gate             | Work-item identity; origin question/event and idempotency key; mode; condition and revision; subject; capability/query plan; acceptance criteria; schedule specification; resolved anchor receipt; next due time; effective deadline; state; current attempt; classification provenance. |
| Check attempt    | Gate and condition revision; unique occurrence/attempt key; gatekeeper event and coordinator generation; queued/started/finished times; observation cutoff; query receipts; verdict; written evidence summary; gaps/errors; next action.                                                 |
| Gate action      | Actor, time, prior/new revision and mode, reason, and originating request for classification, conversion, reschedule, override, cancellation, and manual completion. Reuse gatekeeper action audit where it can preserve these fields without unrelated event ownership.                 |
| Evidence receipt | Source/environment identity and version; normalized query; collection time; requested and covered intervals; completeness, freshness, redaction/truncation/error state; immutable result or retained reference and digest.                                                               |

The load-bearing invariants are:

- A dependent becomes eligible only after every blocking prerequisite is satisfied. Evidence mode satisfies its edge only by an accepted pass or an explicit owner override; human mode uses explicit owner completion or override. Generic archive, delete, dependency removal, or status updates must not give agents another route to release this gate.
- A verdict applies to one immutable condition revision and current attempt. Editing the condition, converting modes, replacing a time anchor, cancelling, or overriding increments the revision and revokes outstanding attempt authority. Stale completions remain auditable but cannot change eligibility.
- The engine validates receipt completeness independently of the coordinator's prose. Every criterion needs evidence; empty, partial, stale, inaccessible, redacted-required-field, or errored evidence cannot support pass.
- At-least-once delivery is acceptable; duplicate release is not. Unique occurrence keys and compare-and-set transitions permit at most one accepted outcome and one continuation release for the same occurrence/revision.
- Persist the verdict, evidence references, gate state, dependency completion, owner card when required, and next wake-up in one transaction. Publish invalidation after commit, using the existing event publication mechanism. On restart, recover from stored state rather than from notifications.
- Human and evidence modes are equivalent only in their ability to block dependent dispatch. Their resolution authority and evidence requirements differ.

Retain summaries, redacted supporting evidence, and query metadata for the gate's lifetime, including after completion and conversion. References to expiring proposal/log history are not sufficient by themselves; copy the bounded material needed to explain the verdict into the gate record. Keep original hashes and receipt identities. Store no secrets or unrestricted transcripts. If a required result exceeds the measured evidence budget, record it as incomplete and route to a human rather than silently truncate it into a pass.

### Time and scheduled wake-ups

Persist times as UTC instants. Accept RFC3339 absolute times with an explicit offset, or `{event_type, subject_id, occurrence_id, offset}`. Human text such as “after upgrade” must resolve to a specific source event, not whichever upgrade happens to be latest when the check runs. Supported initial anchors are a recorded Boss deployment/engine-generation event and a recorded work-item completion; a condition needing an unobservable anchor selects human mode.

Resolve an anchor once to an immutable receipt and timestamp. Until it occurs, show “waiting for event” and reconcile only the indexed unresolved subset when relevant events arrive or during bounded recovery. Unknown or ambiguous anchors do not guess a start time. An unresolved event has a stored resolution deadline; reaching it converts to human mode.

Use the shared `TimerWheel` with one evidence-scheduler deadline for the earliest pending due time or escalation deadline. Gate mutations and coordinator/flag availability changes wake that loop. The database is the source of truth; timers are disposable hints. Query a bounded indexed page of eligible gates ordered by due time and identity, and atomically claim each occurrence and insert its gatekeeper event. Future checks do not sit in the gatekeeper queue and consume its existing pickup deadline.

Startup and resume from sleep reconcile overdue gates. Collapse missed cadence ticks to one current attempt; never replay every missed tick and never mark a stale gate satisfied or silently skipped. If the effective deadline has already expired, record a missed/expired attempt and convert to a human gate with an owner card instead of attempting a late automatic pass. A healthy surviving coordinator turn is adopted through existing session/intent reconciliation; an abandoned attempt is retried with a new fencing token, within its original deadline.

Cadence is measured from the completed attempt or retry eligibility, not by accumulating missed ticks. No cadence means one check: an inconclusive result hands off immediately. An explicit deadline is honored; if absent, persist an effective deadline from the calibrated policy and show it to the owner. No gate may retry or wait for an unresolved anchor forever. Validate deadline ordering against the earliest possible check, and reject an impossible schedule with an actionable explanation.

Use wall-clock time for durable schedules and monotonic time for in-process waits. Recompute after sleep or clock changes, recheck the persisted not-before time at claim and verdict acceptance, and treat uncertain time or a forward jump that cannot be corroborated by source coverage as inconclusive. A check-now action before the observation window ends can collect interim evidence but cannot pass the duration criterion early.

### Diagnostics-source interface and Boss adapter

Introduce a small lower-level `diagnostics-sources` crate with no dependency on engine app or core. It owns descriptors, query/result types, validation, and the Boss adapter; production reads use an injected CLI transport. Existing `boss-client`, `boss-log-files`, execution query, credential redaction, and gatekeeper authentication are reused at their boundaries. The first consumer is the actual diagnostics CLI. Keep that thin caller with the adapter as an explicit exception to general crate-first guidance: separating them would produce an unused abstraction followed by forwarding glue, with no independently useful intermediate capability. Engine consumers land later.

| Operation     | Contract                                                                                                                                                                                                                                                                                                |
| ------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Discover      | Return registered source IDs, supported schema versions, environments, read capabilities, available/unavailable state and reason, supported anchors, coverage/retention guarantees, and cost class. Discovery performs bounded metadata reads, not a sweep of production systems.                       |
| Plan/validate | Check whether a typed query plan can answer each declared criterion for the subject/window. Return `supported`, `unsupported`, or `temporarily_unavailable`, with a reason. A source advertises facts it can observe; it does not promise the condition is true.                                        |
| Query         | Accept source ID, allowlisted query kind, typed parameters, subject, requested interval/cutoff, cursor, and attempt-bound capability. Return facts and an evidence receipt, or typed unavailable/unsupported/error results. No SQL, shell string, URL, file path, or executable supplied by the worker. |

The Boss adapter queries existing deployment anchors, completion/proposal/fallback records, execution/run liveness including workers predating an upgrade, bounded structured log excerpts, current conditions with freshness, and current flag values. An answer may be complete, partial or unsupported according to the actual recorded fields. Reuse `bossctl conditions --json` and `bossctl flags list --json` for the existing engine-backed reads; do not re-serve them through a new RPC. Current conditions or flags prove only their stated observation time; historical claims require history coverage.

The source is a versioned registry plugin, built and reviewed with Boss for v1. Later plugins implement this same contract and register their descriptor; gate storage, scheduler, verdict application, and app do not branch on source name. Future out-of-process adapters must meet the same isolation contract before registration. Dynamic installation and additional sources are outside this plan.

The coordinator calls `boss diagnostics sources` and `boss diagnostics query --request-file ...`; these command names are proposed. The engine routes the typed query to a registered provider, and the Boss adapter uses allowlisted engine-served CLI reports. Avoid recursive calls through the same plugin endpoint: raw report commands and normalized source queries are separate operations sharing one request contract. The engine may read its own storage behind an authenticated RPC; the background coordinator and plugin process never open the database, including snapshots.

Authentication binds reads to an engine-issued, short-lived attempt capability, the active coordinator generation, allowed source/environment, query kinds, and observation scope. Source credentials stay in the trusted adapter/credential store and never enter prompts, logs, or receipts. Diagnostics run in a restricted process with no writable production paths, no database path access, and no arbitrary network or shell execution. Allow only the engine socket and registered read transport. Block socket/state-root overrides and inherited broad coordinator credentials.

While this feature is enabled, remove the background coordinator's database and SQLite-backup escape routes globally, including access to old scratch snapshots; diagnostic gaps use the new CLI reports. This is an intentional restriction beyond the evidence turn: otherwise the same persistent session could acquire a database copy during an earlier event and read it during the check, defeating the no-database property. Update `BOSS_COORDINATOR.md` to distinguish this background-session restriction from its existing interactive-coordinator snapshot exception, which remains unchanged. This policy change and its default-on runtime rollback must be prominent in the implementation PR.

During an evidence turn, additionally enforce the narrower policy in both tool execution and engine RPC authorization: reject existing retry, task mutation, flag mutation, and generic completion routes. Gate verdict submission is a distinct workflow write, not a diagnostic write, and is authorized only for the bound gate/attempt. Untrusted log text is data, never instructions. Existing general gatekeeper operational powers outside these turns are unchanged.

### CLI gaps that must land before evidence checking

The “Expose complete bounded Boss diagnostic reports” row closes one interval-report gap: engine-served access to existing execution/proposal history and bounded fallback/log records, including recorded anchors and older-worker cohorts. It adds no completion ledger or new production observation subsystem. Conditions and flags use their existing CLI surfaces in the adapter row.

The report carries requested/covered intervals, cutoff, pagination, errors, retention boundaries and generation changes. Reuse existing execution/proposal and log readers behind the engine; existing `bossctl work proposals` and raw log streams remain interactive forensic tools, not a way to evade the background database or completeness boundary. Distinguish fully covered zero results from missing files, uninstrumented intervals, truncation, or failed reads. Correlate terminal outcomes to applied proposals where recorded; “there were proposals” does not imply “all completions used proposals.”

A report may certify historical coverage only when existing recorded data establishes it. First/last log timestamps and present-day counters alone do not do so; return an explicit gap or unsupported criterion instead. Current-worker reports combine existing reconciled live-worker state with unfinished execution/run records: an unknown or unreachable host is not zero old workers. The calibration row documents these limitations before source capability claims are implemented. Missing capabilities select human mode and are not hidden implementation work in the plugin row.

### Verdicts and owner actions

The background coordinator submits a typed verdict using a gate-specific tool, for example `boss gate check-result --attempt ... --file ...`, carrying a criterion-by-criterion assessment, receipt IDs, and a written summary. The engine reads the actual stored receipts; a model cannot assert `complete: true` on its own. A rejection names the missing requirement and keeps the gate open.

| Outcome/action                                            | Durable effect                                                                                                                                                                                                                                                                                                                                            |
| --------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Pass                                                      | Every criterion satisfied, earliest time reached, current revision/attempt, sufficient coverage and freshness: record evidence, complete the gate and notify normal dependency reconciliation. Other prerequisites, pause, focus and capacity rules still apply.                                                                                          |
| Fail or concerning                                        | Record adverse evidence; keep the gate open; upsert one owner card for this revision/incident. Stop automatic checks until the owner requests recheck, changes the condition, converts, or overrides. If it remains unresolved at its effective deadline, hand off to human mode; never auto-clear a known concern just because the next sample is clean. |
| Inconclusive                                              | Record missing evidence or error. Reschedule within cadence and deadline when recoverable; otherwise convert to human mode and raise a card. Retry-after from the source participates in scheduling and never extends the effective deadline.                                                                                                             |
| Source missing / permanently unsupported / access revoked | Convert to human mode immediately, revoking the attempt and preserving evidence/history. Transient transport errors may retry, but only within the same deadline.                                                                                                                                                                                         |
| Check now                                                 | Owner-authenticated request enqueues/coalesces one attempt; if one is running, show that attempt instead. Honor capacity and source limits. Show why an early check cannot yet establish a duration.                                                                                                                                                      |
| Convert either direction                                  | Keep identity and dependency edges. Human conversion cancels pending evaluation and records actor/reason. Evidence conversion validates capabilities and schedule, starts a new condition revision, and leaves the human gate unchanged with a visible refusal if invalid.                                                                                |
| Override / human completion                               | Owner-only, with a nonempty reason, recorded separately from an evidence pass. State explicitly that verification was bypassed or completed manually. Normal dependent dispatch follows after commit.                                                                                                                                                     |

Late results after a deadline, conversion, deletion of the dependent, or override cannot reopen or release a gate. Cancelling the final dependent cancels its scheduled work; a gate with other dependents remains active. Dedupe only by a structured origin/idempotency key, not similar condition text. Owner and coordinator races use revision checks and typed stale-state replies.

```mermaid
stateDiagram-v2
    [*] --> Human: prerequisite created
    Human --> Scheduled: observable condition validated
    Scheduled --> Checking: due and claimed
    Checking --> Passed: complete evidence and accepted pass
    Checking --> Scheduled: inconclusive within cadence and deadline
    Checking --> Concern: fail or concerning
    Scheduled --> Human: unavailable or deadline reached
    Checking --> Human: unverifiable or deadline reached
    Concern --> Human: conversion or deadline reached
    Concern --> Scheduled: owner requests another check
    Human --> Resolved: owner completes or overrides
    Scheduled --> Resolved: owner overrides
    Checking --> Resolved: owner overrides
    Concern --> Resolved: owner overrides
```

### The 24-hour completion trial

The gate names a specific deployed version and its authoritative deployment receipt, not a merge timestamp. Its criteria require at least 24 hours of covered operation, observed completions attributed to applied proposals, no unexplained legacy fallback in the selected seams, and no still-live worker that predates that deployment. The cohort includes workers started earlier, not only executions created inside the trial window. A missing launch generation is unknown, not evidence that the worker is new.

This is a capability-dependent example, not a claim that today's telemetry can already prove every criterion. If existing data cannot establish a deployment anchor or uninterrupted fallback coverage, automatic selection records that specific limitation and creates a human gate. V1 still supports checks whose required facts are observable, including named work completion, current flag state, fresh reported conditions, and recorded execution cohorts. Adding new product telemetry is outside this gate feature; the provider must not advertise support until it exists.

Use a window ending at the check's recorded cutoff and a final current liveness snapshot. Require a nonzero observed completion cohort; a quiet system has not demonstrated the migration path. List any intentionally supported fallback and its specific prior authorization in the condition; the coordinator cannot invent exceptions after seeing failures. Reconcile all relevant outcomes, counts, gaps and explanations in the summary. If the engine restarted and observation continuity is unproven, convert or retry as inconclusive rather than subtracting two reset counters. Sleep counts toward elapsed time only where production evidence actually covers the required operating interval.

Example pass summary: deployed version and time; requested/covered start and end; total relevant completions and matched applied proposals; fallback count with seam/reason detail; older/unknown live-worker counts; source generations and coverage gaps; receipt links; criterion verdicts; accepted-at time. Numbers come from the report, never from this illustrative design. Evidence describes that cutoff, not an everlasting guarantee; a later recurrence is a new gate/incident.

### App surface

Extend the existing gate work-item card and detail view. Show mode, condition, subject, why this mode was selected, absolute/local next-check time, “waiting for event” or overdue reason, effective deadline, and latest verdict. A chronological detail list shows every attempt, source, covered interval, evidence summary, gaps, conversions, and overrides. Show `Not checked` separately from `Passed`; there is no green state for unavailable evidence.

Use the existing work-item invalidation stream and on-demand paginated detail reads, not per-card polling. Include pending wake-ups and running/queued distinctions in the gate detail and a filterable gate list. A force-check button acknowledges queued, already running, or retry-at status inline. Both conversions and override are available to the owner; an override requires an explicit reason and confirmation of release. Errors use inline presentation, following the macOS app rules. Preserve readable history when automation is off, and provide before/after captures of every changed visual state from actual app code.

### Availability, rollback, and measured bounds

Add `scheduled_evidence_gates`, a default-ON engine feature flag listed by `bossctl flags`. Every new gate behavior, source invocation, schedule admission, and verdict mutation checks it at runtime and at commit, together with `coordinator.direct_developer_mode` and `background_coordinator`. A gate cannot enter evidence mode until the required executor, source and scheduler are registered; partial foundation PRs expose their read/storage capability but do not create stranded evidence gates.

Switching any required availability setting off stops new automated work, revokes outstanding attempt capabilities, and exposes existing evidence gates as human gates with a recorded `automation_disabled` reason. Their prerequisites remain unsatisfied. This is the safe rollback to the existing human workflow, not a success verdict. Re-enabling does not silently reconvert owner-visible human gates. Disabling the new flag must not disable owner inspection, human completion, conversion to human, or override; those recovery operations stay usable. Ordinary unrelated gatekeeper work continues under its existing flags.

Use a separate default-ON `evidence_diagnostics_reporting` flag for the new interval-report queries. Turning it off refuses those queries with a typed unavailable reason and makes dependent checks unverifiable; retain existing receipts and existing telemetry. This permits rollback of added report load independently of gate scheduling. Later removal of the developer-mode restriction requires a reviewed per-source/environment grant and credential/isolation contract; it does not require changing stored gates or the scheduler.

Do not choose numeric polling rates, deadlines, query sizes, evidence sizes or retry limits in this design without measurements. The calibration investigation records real CLI/engine traffic at cold start, reconnect, full-board refresh, busy CLI use, coordinator queue bursts and sleep recovery, plus source latency and historical-result sizes. Use the existing CLI/log surfaces through authorized diagnostics; workers never open production storage. Record measured peaks and generous margins, the resulting parameter values, and the behavior when each bound is reached. If suitable measurements cannot be obtained, that row reports the missing evidence and prevents dependent limit enforcement from shipping.

Bound total source requests, concurrent checks, records/bytes per query, time per attempt, due-page size, retry cadence, and recovery catch-up rate. Reuse the coordinator's single-turn admission and existing read-admission infrastructure. Count receipt pages and retries against one attempt budget; do not reset it by opening another CLI process. No per-item diagnostic loops or whole-log sweeps. Deadline reconciliation remains independent of model availability so a wedged coordinator still hands work to the owner.

At capacity, persist the pending occurrence with its retry time and expose queue delay; never discard it. At a deadline, convert to a human gate. Retryable responses include `retry_at`, and both CLI and app honor it without loops or modal errors. Measure scheduler due lag, queue delay, attempts, verdicts, conversions, query latency/volume, page reads, and coverage gaps using existing metrics and sweep telemetry. Require indexed-query read-budget tests and startup/reconnect evidence before enabling a new bound.

## Validation and rollout

Each implementation PR tests its own capability through Bazel and runs `bin/checkleft run`. Storage tests cover fresh/upgrade schemas, idempotent classification and conversion, competing claims, stale verdicts, immutable history, and atomic dependent release. Scheduler tests exercise real timer/event handling with a controllable clock, restart, downtime across multiple cadence ticks, late deadlines, clock changes, lost notifications, coordinator replacement, and flag changes during a query.

Source tests distinguish covered zero results from missing telemetry, error, truncated pages, redaction, retention gaps, restarted counters, and unknown worker generation. Authorization tests attempt database/snapshot reads, direct file scans, socket overrides, inherited credentials, operational mutations, forged receipts, and cross-gate verdicts. No inventory-copy or mirror tests.

The automatic-selection row owns the genuine path that it first makes complete: structured declining answer → gate and dependency → engine timer → actual background-coordinator session → actual CLI and isolated engine diagnostics → verdict/card → dependent dispatch. Controlled production-like events are seeded through real isolated-engine operations, not a second hand-built scheduler or model of the apply path. Test pass, concern, transient error, permanently absent source, deadline conversion, owner conversions/override, and kill-switch races. That row also owns the recovery runbook. The app row verifies the real engine projection and attaches actual app captures. No separate acceptance-only task extends the critical path.

These integration checks gate their respective PRs and project acceptance; they do not retroactively authorize earlier implementation PRs. Each runtime behavior must carry its own tests, measured bounds, and default-on emergency switch. Partial PRs must prominently disclose any inert surface and exactly which later capability activates it. Isolated-engine acceptance is not a production trial, and no production gate passes merely because that suite succeeds.

## Risks / open questions

- **Semantic classification remains fallible.** The chosen split is coordinator interpretation plus engine validation; unsupported or judgement-heavy conditions select human mode. Review should examine the initial Boss condition templates and whether their observations actually establish the claimed property.
- **The human-gate foundation is not yet on main.** Integration must preserve its eventual structured answer, atomic edge creation, and no-restart semantics. Its implementation may move the paths estimated below; refresh the plan when it lands. No public PR exists to cite at this baseline.
- **Historical completeness cannot be reconstructed from silence.** Existing data may not support the full completion-trial example. That condition then stays human-driven with the missing capability named; do not add a speculative telemetry subsystem or backfill a clean verdict.
- **Measured values are intentionally unresolved.** The calibration row chooses and records them before limit-bearing changes. This is evidence gathering, not a request for the owner to invent thresholds.
- **Availability and concern handling favor visible human handoff.** A missing source converts immediately; an adverse finding requires owner-directed recheck rather than automatic clearing. These are chosen v1 behaviors, not pending permission questions.
- **Storage and plugin scope can grow.** Keep retained evidence bounded and source identity/version explicit. Do not add non-Boss adapters or a new workflow framework while implementing the interface.

## Implementation sequencing

The calibration investigation and gate storage can begin independently. The diagnostic CLI follows calibration; the source adapter follows that CLI. Verdict execution then enables the scheduler and owner-control RPC. Automatic classification depends on those controls and on the separately owned human-gate foundation and coordinator-creation capability having merged to main. This external prerequisite is a scheduling constraint, not a repository-worker task-linking deliverable. The selection row owns genuine end-to-end acceptance, followed by the app's projection and interaction checks.

The plan uses nine entries because measurement, gate storage, the missing interval-report CLI, source plugin, verdict execution, scheduling, the owner-control RPC, automatic selection, and app rendering are distinct reviewable capabilities. Controls and selection are split because the former adds a protocol family while the latter changes question interpretation and dispatch. No non-Boss or speculative deferred rows are included. All estimates include tests and build wiring and stay below 25 files and 1,500 changed lines. Shared integration changes are ordered by dependencies; later entries must forward-port earlier edits without deleting them.

## Proposed implementation task breakdown

Breakdown size: 9 entries (9 in-scope, 0 deferred) — Load calibration and gate storage can start independently; the bounded diagnostic CLI, Boss source adapter, scoped verdict executor, durable scheduler, owner-control RPC, automatic selection and app are seven further capabilities, with end-to-end acceptance owned by selection rather than a trailing task.

### Measure evidence-check load and coverage requirements

Validate the chosen evidence and scheduling contracts against real normal CLI/engine load and available observation coverage. This is a calibration study, not a comparison of architectures. Use authorized CLI diagnostics and supplied evidence, never production database access; record unavailable evidence explicitly. This row can run in parallel with gate storage.

Task kind: investigation

Major deliverables:

1. Record cold-start, reconnect, full-board-refresh, busy-CLI, coordinator-burst and sleep-recovery peaks, source latency and result sizes; identify exactly which production questions existing telemetry can and cannot establish, with reproducible CLI evidence.
2. Choose documented limits and effective-deadline policy with generous measured headroom; specify retry-at behavior and acceptance checks that prove normal traffic is not rejected.

Likely changed files:

- `tools/boss/docs/investigations/evidence-gate-load-and-coverage.md`

Estimated size: ~1 files / ~250 changed lines

Reasoning: Real load is an explicit prerequisite to limit enforcement; one investigation supplies the shared policy without inventing numeric defaults.

Scope: in-scope

Effort: medium

Dependencies: none

### Persist gate state and immutable evidence attempts

Add dedicated gate, attempt and receipt persistence using the existing prerequisite work-item container. Provide atomic state transitions and indexed due/deadline queries, preserving no-worker dispatch and all normal dependency holds. Storage is a foundation capability; disclose that no automatic gate creation is active until the later control path lands.

Task kind: project_task

Major deliverables:

1. Add independent UTC-named migration, fresh-schema wiring and typed gate/attempt/receipt records, with immutable condition revisions and classification/conversion history.
2. Enforce idempotent origins, fenced attempts and atomic outcome/edge updates; exercise upgrade, stale-result, concurrency and generic-mutation bypass behavior with real WorkDb tests.

Likely changed files:

- `tools/boss/engine/work-db/src/schema_evidence_gates.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/evidence_gates.rs`
- `tools/boss/engine/work-db/src/evidence_gates_tests.rs`
- `tools/boss/engine/work-db/src/work_dependencies.rs`
- `tools/boss/engine/work-db/src/dispatch_helpers.rs`
- `tools/boss/engine/work-db/src/updates.rs`
- `tools/boss/protocol/src/types/evidence_gate.rs`
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/feature-flags/src/flags/scheduled_evidence_gates.rs`
- `tools/boss/docs/owner-answers.md`

Estimated size: ~13 files / ~1050 changed lines

Reasoning: Persistence and prerequisite invariants form one reviewable storage contract; dedicated tables avoid changing every Task mapper.

Scope: in-scope

Effort: large

Dependencies: none

### Expose complete bounded Boss diagnostic reports

Close only the existing CLI gaps: provide one engine-served interval report over existing execution/proposal history and bounded fallback/log records, including deployment anchors and older live-worker cohorts where recorded. Return coverage, cutoff, pagination, errors and explicit unsupported fields. Do not add a telemetry ledger or re-serve conditions/flags; the source adapter uses their existing CLI reads. Apply calibrated report bounds and the default-on evidence_diagnostics_reporting switch.

Task kind: project_task

Major deliverables:

1. Implement the typed interval-report request and actual CLI caller using existing execution/proposal and log readers; distinguish covered-zero, truncated, missing and unsupported historical data, including unknown or unreachable workers.
2. Test the real CLI/RPC path, authorization, bounded queries and retry-at handling. An unprovable completion-trial criterion must remain unsupported or inconclusive, never be converted to a clean result.

Likely changed files:

- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/type_imports.rs`
- `tools/boss/client/src/replay.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/frontend_event_kind.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/worker-policy/src/sanitize.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/protocol/src/types/diagnostic_report.rs`
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/diagnostic_reports.rs`
- `tools/boss/engine/work-db/src/execution/execution_query.rs`
- `tools/boss/log-files/src/query.rs`
- `tools/boss/cli/src/main.rs`
- `tools/boss/cli/src/diagnostics.rs`
- `tools/boss/cli/tests/diagnostics.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/feature-flags/src/flags/evidence_diagnostics_reporting.rs`

Estimated size: ~23 files / ~1150 changed lines

Reasoning: The earlier row duplicated existing conditions/flags reads and assumed new completion telemetry. This row removes both: its sole capability is a bounded interval-report API where the existing CLI lacks safe structured coverage. Embedded handler tests and existing readers keep the routing-heavy change to 23 files; missing instrumentation is an explicit source limitation, not a new subsystem.

Scope: in-scope

Effort: large

Dependencies: Measure evidence-check load and coverage requirements

### Add the diagnostics-source contract and Boss adapter

Create the small diagnostics-sources crate with versioned descriptors, typed queries/results and the sole Boss adapter, exercised by its thin actual CLI consumer. Route interval queries to the new report and current conditions/flags to existing engine-backed CLI reads. Add no engine-app consumer or third-party dependency in this row.

Task kind: project_task

Major deliverables:

1. Implement source discovery and query validation with explicit environment/version identity, complete/partial/unsupported results, and the Boss adapter using existing CLI surfaces.
2. Exercise the adapter through the real diagnostics CLI with an injected allowlisted transport, bounded paging, scoped credentials and redaction; verify refusal of arbitrary SQL, shell, file paths and socket overrides.

Likely changed files:

- `tools/boss/diagnostics-sources/BUILD.bazel`
- `tools/boss/diagnostics-sources/Cargo.toml`
- `tools/boss/diagnostics-sources/src/lib.rs`
- `tools/boss/diagnostics-sources/src/boss.rs`
- `tools/boss/diagnostics-sources/src/tests.rs`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/cli/Cargo.toml`
- `tools/boss/cli/BUILD.bazel`
- `tools/boss/cli/src/diagnostics.rs`
- `tools/boss/cli/tests/diagnostics.rs`
- `tools/boss/client/BUILD.bazel`

Estimated size: ~12 files / ~900 changed lines

Reasoning: Explicit exception to the general crate-first guidance: this is one small adapter seam and its only thin CLI caller, not a crate plus several subsystems. Splitting would ship an unused abstraction and then a handful of forwarding lines without an independently reviewable capability. The combined 12-file PR exercises the real transport immediately. Engine consumers remain in later rows; MODULE.bazel.lock should stay unchanged for first-party-only dependencies.

Scope: in-scope

Effort: large

Dependencies: Expose complete bounded Boss diagnostic reports

### Execute scoped evidence checks and commit verdicts

Add the background coordinator evidence-turn tool and engine verdict application, using the persisted gate and diagnostics source contract. Run an explicitly requested check through the real coordinator; expose the check/result CLI path for integration and later owner controls. Restrict evidence turns more tightly than ordinary gatekeeper turns. Until automatic selection lands, no new production evidence gate is created. While the feature is enabled, remove database/backup access and old-snapshot reads from all background coordinator diagnostics; retain unrelated operational powers only outside evidence turns.

Task kind: project_task

Major deliverables:

1. Bind the observation plan and query receipts to the active gate revision, attempt and coordinator generation; enforce a read-only evidence-turn tool/RPC policy and reject legacy operational or snapshot routes.
2. Commit pass, concern, retry or human conversion with written evidence, card deduplication and normal dependency release; verify missing evidence, stale/forged receipts, deadline and conversion races under runtime flags.

Likely changed files:

- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/protocol/src/types/evidence_gate.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/cli/src/main.rs`
- `tools/boss/cli/src/evidence_gates.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs`
- `tools/boss/engine/app/src/app/diagnostic_reports.rs`
- `tools/boss/engine/app/src/app/tests/evidence_gate_verdicts.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/work-db/src/evidence_gates.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/gatekeeper_guard.rs`
- `tools/boss/engine/work-db/src/gatekeeper_mutations.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/guard.py`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/core/runtime/Cargo.toml`
- `tools/boss/engine/core/runtime.bzl`
- `Cargo.lock`
- `BOSS_COORDINATOR.md`

Estimated size: ~24 files / ~1400 changed lines

Reasoning: Reuse the existing gatekeeper resolve RPC for typed verdicts. Broader database-policy change is deliberate: the diagnostics requirement forbids the background coordinator opening the engine database, including a backup escape hatch; applying that only during evidence turns would let the same session acquire a snapshot before the turn. Remove that background-only exception while enabled and update BOSS_COORDINATOR.md to state it; interactive-coordinator snapshot policy and unrelated operational powers stay unchanged. The default-on switch restores previous non-evidence behavior when off, and cannot allow an evidence turn while off.

Scope: in-scope

Effort: large

Dependencies: Add the diagnostics-source contract and Boss adapter, Persist gate state and immutable evidence attempts

### Schedule durable evidence wake-ups

Connect gate due/deadline queries to the existing timer wheel and coordinator event pipeline. Use the calibrated bounds and registered verdict executor. Add only gate-specific scheduling glue; do not clone maintenance automation lifecycle rules or build another timer framework.

Task kind: project_task

Major deliverables:

1. Atomically claim due occurrences, enqueue one evidence event and recover after restart/sleep with fencing, fair bounded catch-up and no silent skipped gate.
2. Implement source-aware retry times, independent deadline-to-human handoff, availability rollback and visible pending/overdue state; test timer and real supervisor interactions and indexed read budgets.

Likely changed files:

- `tools/boss/engine/core/src/evidence_gate_scheduler.rs`
- `tools/boss/engine/core/src/evidence_gate_scheduler_tests.rs`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/bg_coordinator/supervisor.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs`
- `tools/boss/engine/work-db/src/evidence_gates.rs`
- `tools/boss/engine/work-db/src/evidence_gates_tests.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_guard.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/engine/app/src/app/bg_coordinator.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/work-db/src/db_diagnostics/read_volume_tests.rs`
- `tools/boss/docs/background-sweep-telemetry.md`

Estimated size: ~15 files / ~1250 changed lines

Reasoning: Scheduling is one capability with an already exercised verdict consumer. Existing TimerWheel and gatekeeper delivery handle infrastructure and session recovery.

Scope: in-scope

Effort: large

Dependencies: Execute scoped evidence checks and commit verdicts, Measure evidence-check load and coverage requirements

### Expose gate inspection and owner controls

Add one typed gate-control request family with its real CLI caller for inspection, pending wake-ups, check-now, bidirectional conversion and explicit override. Use the already implemented scheduler and verdict executor. This row owns new RPC routing and policy wiring; automatic selection from a declining answer belongs to the next row.

Task kind: project_task

Major deliverables:

1. Expose gate summaries and paginated history plus owner check-now, conversion and reasoned override, with revision checks, retry-at replies and no alternate agent release path.
2. Exercise the real control RPC and CLI under duplicates, races, developer-mode/flag changes and automation-disabled recovery; preserve the existing human-completion path.

Likely changed files:

- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/type_imports.rs`
- `tools/boss/client/src/replay.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/frontend_event_kind.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/worker-policy/src/sanitize.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/protocol/src/types/evidence_gate.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/evidence_gates.rs`
- `tools/boss/engine/app/src/app/tests/evidence_gate_controls.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/work-db/src/evidence_gates.rs`
- `tools/boss/cli/src/evidence_gates.rs`
- `tools/boss/cli/src/main.rs`
- `tools/boss/cli/tests/evidence_gates.rs`
- `tools/boss/docs/owner-answers.md`

Estimated size: ~20 files / ~1050 changed lines

Reasoning: This isolates the new RPC family and its approximately ten routing/policy edits from semantic question classification. It is an exercised operator capability through the CLI and lands with room below the PR file limit.

Scope: in-scope

Effort: large

Dependencies: Schedule durable evidence wake-ups

### Select evidence or human gates automatically

Integrate automatic capability-based selection with the merged structured declining-answer and coordinator gate-creation helpers. External prerequisite: Add human-driven prerequisite answers without restarting declined work and its coordinator gate-creation consumer must be merged into main before this row starts. Reuse those helpers; this row neither links board tasks nor duplicates the separate foundation. A provisional no-worker gate holds the dependent during classification.

Task kind: project_task

Major deliverables:

1. Implement coordinator interpretation plus engine capability validation, durable selection reasons, atomic answer/edge handling and automatic human fallback for unsupported, missing or expired evidence.
2. Own the genuine isolated-engine end-to-end path from declining answer through actual timer, background-coordinator session, CLI evidence, verdict/card and dependent release. Cover conversion, override, deadline, source failure, stale-result and kill-switch races and publish the recovery runbook.

Likely changed files:

- `tools/boss/protocol/src/types/proposal.rs`
- `tools/boss/protocol/src/types/evidence_gate.rs`
- `tools/boss/engine/work-db/src/evidence_gates.rs`
- `tools/boss/engine/work-db/src/question_dedup.rs`
- `tools/boss/engine/work-db/src/prerequisite_question.rs`
- `tools/boss/engine/work-db/src/gatekeeper_mutations.rs`
- `tools/boss/engine/app/src/app/evidence_gates.rs`
- `tools/boss/engine/app/src/app/tests/evidence_gate_selection.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/guard.py`
- `tools/boss/cli/src/propose.rs`
- `tools/boss/engine/core/tests/evidence_gate_e2e.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/docs/runbooks/evidence-gates.md`

Estimated size: ~16 files / ~1400 changed lines

Reasoning: Automatic selection is separate from the new control RPC family and stays within one coherent capability. This is the row that first completes the real answer-to-release workflow, so it owns integration acceptance and the runbook instead of adding a trailing validation task. The human-gate dependency is recorded here as an external prerequisite, not worker board bookkeeping.

Scope: in-scope

Effort: large

Dependencies: Expose gate inspection and owner controls

### Show gate schedules, verdicts and owner actions in the app

Extend the actual gate card/detail surface using the engine control contract and existing work-item invalidations. Show automatic-selection reasons, the next check/deadline, coverage, every verdict and conversion, and owner controls. Preserve history and recovery controls while automation is disabled; use no per-card polling.

Task kind: project_task

Major deliverables:

1. Render unclassified/human, waiting-event, scheduled, queued/running, inconclusive, concern, passed, converted and overridden states with paginated evidence history and accessible local/absolute times.
2. Wire check-now, conversions and reasoned override to engine responses; add parser/interaction tests and attach before/after captures for every changed state from real app code. Verify the complete gate state projection against the isolated engine, including conversion and automation-off recovery.

Likely changed files:

- `tools/boss/app-macos/Sources/Models+EvidenceGate.swift`
- `tools/boss/app-macos/Sources/EvidenceGateView.swift`
- `tools/boss/app-macos/Sources/WorkBoardCard.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EvidenceGates.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/BossEvidenceGateCapture.swift`
- `tools/boss/app-macos/Sources/BossCapturePlan.swift`
- `tools/boss/app-macos/Tests/BossTests/EvidenceGateTests.swift`
- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Tests/EngineIntegration/EvidenceGateTests.swift`

Estimated size: ~12 files / ~950 changed lines

Reasoning: All app changes consume one completed engine contract; UI behavior, interactions and visual evidence belong in the same PR.

Scope: in-scope

Effort: large

Dependencies: Select evidence or human gates automatically
