# Merge intent: a merge request that outlives its attempt

When someone asks Boss to merge a work item, the engine starts a merge attempt: a place in GitHub's merge queue, an armed auto-merge, or a Trunk queue entry. That attempt can end without merging, usually because CI failed in the queue or the PR conflicts with its base. The engine then fixes the cause with a CI-fix or conflict-resolution revision.

The request itself is recorded separately, as a **merge intent** on the work item, and a failed attempt does not clear it. It records which PR head the person approved, it stands while the fix is made, and it ends on a specific event with a reason the card shows.

One Merge click remains authorization to finish behavior-preserving automatic conflict and CI repairs and merge the repaired PR. Repairs that change the approved behavior still require review. The existing clean-probe event continues the request after required checks and review are ready. It does not create a new request or require another click.

## How it relates to the other merge records

| Record                                            | What it is                                                                   | Lifetime                                                                                           |
| ------------------------------------------------- | ---------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `merge_intents`                                   | A person's request to merge this item's PR, and the head they approved.      | Until the PR merges or one of the events under [What ends an intent](#what-ends-an-intent).        |
| `github_merge_intents`                            | One `gh pr merge --auto --squash` that GitHub accepted for one exact head.   | Retired when that head leaves the queue, the head moves, or the PR merges or closes.               |
| `trunk_merge_intents`                             | One Trunk queue submission, resubmitted by the poller after an eviction fix. | Until Trunk merges or cancels it, or the CI budget is exhausted.                                   |
| `tasks.merge_queue_state = 'resolving_conflicts'` | A merge that hit a conflict the engine is resolving mechanically.            | Until the rebase lands and the merge is re-requested, or the resolution needs a revision or fails. |

The last three each track one submission to a merge mechanism. `merge_intents` is the request behind them. On a GitHub-native product it is the only record still standing once a submission has left the queue; a Trunk submission stays `active` through an eviction and its fix on its own.

## When an intent is recorded

Every accepted Merge When Ready records one, replacing any intent already standing for the item (asking again is a fresh approval of the PR as it is now):

- **GitHub cannot queue pending checks.** The engine records the approved head and a `waiting_for_checks` reason atomically. The existing merge poller includes active requests on every pass, including after restart. The card says "Will merge when checks pass". The poller submits the pinned head when required checks pass and there are no conflicts; failed checks and conflicts transfer the same request to the automatic repair flow only when repairs are enabled and not suppressed or exhausted; otherwise the request ends with the reason. Requested review changes, an unrelated changed head or a definite merge refusal leave a visible paused explanation. Temporary GitHub or network failures keep the request active for the next sweep. A branch-rule refusal with no pending required check is an error, and a clean poll contradicted by a new wait pauses with an explanation rather than silently retrying forever. A successful submission clears the waiting reason atomically with its GitHub submission record.
- **GitHub-native merge accepted.** The approved head is the one `gh pr merge --match-head-commit` was pinned to.
- **GitHub refused the request because of a deferred conflict.** The request still stands and releases the conflict. The approved head is the one the merge poller last stored for the PR.
- **Trunk submission accepted.** The approved head is the one the merge poller last stored for the PR.

A request refused for a reason other than pending checks or a deferred conflict creates no standing intent: the person saw the error. Its receipt remains in the lifecycle ledger. If the approved head cannot be read, the intent is recorded without one, and the item is later treated as changed (see below).

## What ends an intent

| Event                                                                                                                  | Status         | Reason                      | Stays on the card |
| ---------------------------------------------------------------------------------------------------------------------- | -------------- | --------------------------- | ----------------- |
| The merge poller observes the PR merged                                                                                | `merged`       | `merged`                    | no                |
| The item finishes any other way (PR closed unmerged, marked done, archived)                                            | `closed`       | `task_finished`             | no                |
| The item is deleted                                                                                                    | `closed`       | `task_deleted`              | no                |
| The card is moved out of review                                                                                        | `withdrawn`    | `moved_out_of_review`       | no                |
| The item is bound to a different PR                                                                                    | `withdrawn`    | `pr_rebound`                | no                |
| A merge is requested again                                                                                             | `superseded`   | `new_request`               | no                |
| The item is parked, directly or through its project                                                                    | `invalidated`  | `parked`                    | yes               |
| A reviewer requests changes                                                                                            | `invalidated`  | `changes_requested`         | yes               |
| A revision is created that is not a CI fix or conflict resolution                                                      | `invalidated`  | `non_remediation_revision`  | yes               |
| The item becomes blocked for a reason other than a merge conflict or CI failure                                        | `invalidated`  | `blocked`                   | yes               |
| The PR leaves GitHub's merge queue for a reason other than failed checks or a merge conflict                           | `lapsed`       | `removed_from_merge_queue`  | yes               |
| Failed checks, and a CI fix will not be minted because the CI-fix budget is spent (PR-head checks)                     | `needs_review` | `ci_failure_exhausted`      | yes               |
| Failed checks, and a merge-queue CI fix will not be minted because the budget is spent                                 | `needs_review` | `queue_ci_budget_exhausted` | yes               |
| Failed checks, and a CI fix will not be minted (maintenance off, suppressed, or the same-head episode already handled) | `needs_review` | `no_decision`               | yes               |

Notes on the rows that are easy to get wrong:

- **Automatic repairs keep it active.** `blocked: ci_failure` and `blocked: merge_conflict`, and revisions created by CI remediation (`created_via` starting `ci-fix:`) or conflict resolution (`merge-conflict:`), are the engine fixing what ended the attempt. Exhausted automatic CI fixes and manually stopped conflict resolution end it with a specific card explanation. Every other revision source ends the intent: automated review findings, review-guide and document comments, a person's request, a progression run. New rows use the structured `ci_failure_exhausted` and `queue_ci_budget_exhausted` reasons. The exact text of the `MERGE_INTENT_DETAIL_*` constants still identifies older `no_decision` rows and must not be reworded.
- **Raising, resetting, or retrying the CI-fix budget, or a successful CI remediation, takes a budget-exhausted sentence off the card.** The "budget is spent" sentence is no longer true even if that same head still fails. The next fail poll re-stamps a pause if the extra attempts are used up.
- **Removal from the queue by hand is a withdrawal.** The dequeue reason comes from GitHub's timeline. Failed checks and a merge conflict are what the engine fixes, so the intent stands through them — unless a CI fix will not be minted, in which case it ends as `needs_review` rather than wait forever. Any other reason, including one the engine does not recognise, ends it, so that a later fix cannot act on a request someone took back.
- **Un-parking does not revive it.** A parked item gets no upkeep, so what was approved may be stale by the time it returns.
- **The rules are enforced where the card is written.** Finishing, deletion, a move out of review, a PR rebind, parking, requested changes, a non-remediation revision and an unrelated block are SQLite triggers on `tasks` (`merge_intents_follow_task`, `merge_intents_end_on_revision`), so every writer of those columns is covered without knowing about intents. The module documentation in `tools/boss/engine/work-db/src/merge_intent.rs` is the reference.

An intent that "stays on the card" is shown until the person acts on it: the card leaves review, is bound to another PR, or a merge is requested again. A later revision or a moved PR head does not take the sentence off. The request is still gone and Merge still has to be clicked again, and a card that drops the sentence while fixes are still running returns to Ready looking as if no merge was ever asked for.

## While a worker fixes a conflict

A merge request can be accepted by GitHub on a PR that conflicts with its base: GitHub arms auto-merge and waits. The engine then resolves the conflict. A mechanical rebase keeps the attempt alive and re-requests the merge on the rebased head. When the conflict needs a worker, the attempt is stopped instead:

1. The card leaves Merging with "Merge paused: Conflict resolution needs a revision".
2. On its next pass the merge poller runs `gh pr merge --disable-auto`. GitHub's timeline shows this as auto-merge "manually disabled" by the engine's account, seconds after it was enabled.
3. The merge intent stays `active`.

Auto-merge is turned off because GitHub's auto-merge is not tied to a head: left armed, it would merge whatever the worker pushes the moment checks pass, before the automatic review has seen it. Turning it off is safe because the request is kept and settled when the item is mergeable again, as the next section describes. A merge stopped after a rebase that left CI failing (`ci_merge_rebase`) is turned off and kept the same way.

## When the item is mergeable again

Repair publication, mechanical conflict resolution, and a committed review verdict request a targeted reconciliation of the PR. These requests are not discarded during the full sweep's quiet period: the local write may have happened after that sweep's observation. The poller probes GitHub again and applies the same readiness gates; the periodic sweep remains the recovery path. After a succeeded conflict repair, a mergeable head accounted for by the recorded repair chain shows an automatic waiting status while checks run or repair/review is active. Failed checks, unresolved findings, missing review, and blocked repairs identify the gate and the human action needed when no fix is in flight. A changed head without a recorded repair keeps the conflict warning and requires human action; it does not promise an automatic merge retry.

On every clean probe of an open PR that is not parked, the merge poller's host settles the item's standing intent (`tools/boss/engine/core/src/merge_intent.rs`). It acts only when all of these hold:

1. The card is in Review's **Ready** section, or would be Ready if its queue-rejection label were absent, and the PR is mergeable: in review, not blocked, no revision queued or running, no AI review pending or with unaddressed findings, required CI green. Ready can also hold a deferred-conflict card that is otherwise reviewable; settling still requires the PR to be mergeable, so those cards wait. A queue-rejection badge alone does not skip those Ready gates. A stale queue-rejection badge can place an otherwise-ready card in Blocked; settling ignores only that badge and preserves the other readiness gates.
2. No submission is live: no active `github_merge_intents` row and no active `trunk_merge_intents` row. A live submission owns what happens next.
3. No CI remediation or conflict resolution attempt is pending or running.
4. No fix is owed. If the PR left the merge queue on failed checks, the intent waits until a CI remediation attempt exists for that merge-queue episode (the same identity as `ci_remediation_exists_for_merge_queue_episode`), including an older terminal attempt for the same head. If no attempt will be minted — automatic PR maintenance is off, the CI-fix budget is spent or zero, a person suppressed CI remediation, or the episode is already handled — the intent ends immediately as `needs_review` instead of standing. As a backstop, an owed fix older than ten minutes with no attempt is treated as no decision and the card returns to Review.

Then it compares the approved head with the head the poller last stored:

- An unchanged head continues the same request after a completed repair. Without a repair or live submission it ends as `lapsed` / `attempt_ended`, asking the person to click Merge again because no submission or repair remains to act on the request.
- A repaired head continues only when a finished conflict or CI attempt records that exact head, including a receipt copied back by publication completion when the poller retires the attempt before the worker records its publication. A pending attempt or unfinished linked revision can still publish a receipt. Once neither can do so, a head without a matching receipt ends as `needs_review` / `changed_outside_remediation`, with both short commit hashes.
- A skipped or missing AI review verdict does not end a verified repair request. The Ready-section gates still block pending reviews and unaddressed findings; the semantic comparison decides whether a ready repair can continue.
- Before submitting a changed repaired head, compare the approved PR patch and the repaired PR patch, each against its own merge base. Compare authored added and removed lines per file, ignoring hunk offsets, context lines, and generated lockfile regeneration (`Cargo.lock`, `MODULE.bazel.lock`). Identical authored contributions need no model review and do not require a new human review. A new head SHA is not itself a reason to block. Otherwise, the shared utility model judges whether the repair preserves the approved behavior. Mechanical reconciliation, moves to match main, formatting, lint and test repairs that preserve coverage can continue; behavior changes end the request with `needs_review`, naming the files whose authored lines differ and what changed. If the comparison cannot be computed (fetch failure, missing merge base), the request ends as `needs_review` with that reason; it never silently continues.
- When the `merge_intent_lockfile_verification` engine feature flag is enabled (default on, toggleable live via `bossctl flags`), generated lockfiles (`MODULE.bazel.lock`, `Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`, `yarn.lock`, `uv.lock`, `poetry.lock`) that lack an inline GitHub JSON patch or changed across the repair are verified positively by regenerating them from the merged manifests in a clean checkout of the repaired head (seeded from the repaired PR's merge base, using Bazel's hermetic `@rules_rust//tools/upstream_wrapper:cargo` for `Cargo.lock` when the workspace uses `rules_rust`) and requiring byte-for-byte equality with the committed lockfile. A mismatch or regeneration failure keeps the block with a specific reason naming the file and what differed; ordinary large text files whose inline JSON `patch` was omitted by GitHub's per-file cap fall back to validated `Accept: application/vnd.github.diff` hunks, while binary, mode-changed, or truncated files still fail closed. Turning `merge_intent_lockfile_verification` off reverts immediately to requiring inline JSON text patches for every file.
- Successful assessments are stored for the exact repaired head. Every later repair is compared against the original approval, preventing small behavior changes from accumulating across rounds. Incomplete or oversized comparisons and deterministic model failures end with a review explanation. Transient failures are stored per request and head, wait at least 60 seconds times the attempt count between calls, and end after three failures. A crash after the last claim also ends after that claim expires. No failed assessment authorizes a merge.
- A changed head with no automatic repair needs review. An unknown head cannot authorize a submission.

A successful continuation records the queued state and clears the old departure in the same transaction, then publishes a card-specific runtime invalidation. The card can show Merging before a later GitHub queue observation; no app polling or cache bypass is needed.

The continuation pins the GitHub request to that head. Recording the accepted submission and incrementing `automatic_merges` is atomic and conditional on the original intent still being active. The original id, request time and approved head remain unchanged through every round. Repeated observations see the live submission and do not enqueue again. Cancellation during the GitHub call leaves a durable disarm obligation instead of reviving the request.

GitHub refusals leave the card with the specific reason. Unanswered submissions retain the request for up to five consecutive attempts; the same head permits at most three accepted automatic resubmissions. A new repaired head that passes semantic review resets that count, so any number of verified repair rounds can continue the original request.

Handing a conflict or CI fix to a revision worker disarms GitHub while the worker edits the PR. That safety action ends only the submission; it does not withdraw the standing request. A pending disarm must finish before the repaired head is resubmitted.

A standing intent also counts as "a merge has been requested" for [just-in-time conflict resolution](conflict-resolution-deferral.md): a conflict that appears after a failed attempt is resolved for the merge that was asked for, instead of waiting to be asked again.

## Where it shows

- **Card.** Outside the Merging section, a request that ended shows the engine's sentence under the title, ahead of an earlier "Merge paused" label. A failure to disarm GitHub auto-merge outranks both the ended sentence and live status, because the PR can still merge. Otherwise, a live worker or dispatch status (including a queued revision's "Next up") outranks that sentence. A request that still stands shows "Merge requested" when nothing more specific is showing. A card in Merging shows the merge's own progress.
- **Card popover.** A "Merge request" row: the sentence, the two short heads when a decision compared them, and the count of automatic re-merges when there are any.
- **`boss task show` / `boss chore show`.** `Merge request: <status> (requested <time>)`, the approved head, the head when decided, the reason code and the sentence. `--json` carries the same record as `merge_intent`.
- **Engine log.** `merge intent: item is mergeable again; request kept and merge requested again` identifies the repaired head and resubmission count; the board refresh carries `merge_intent_remerged`. An ended request logs `merge intent: item is mergeable again; request ended and card left in review`, with `status`, `reason` and `decided_head_sha`, and refreshes with `merge_intent_settled`.
- **Database.** `merge_intents` keeps every intent, including superseded ones: `status`, `reason`, `detail`, `approved_head_sha`, `decided_head_sha`, `automatic_merges`, `created_at`, `ended_at`.

## Other merge paths

Trunk submissions retain their own eviction/repair continuation. Mechanical conflict continuation hands standing requests to the semantic gate. GitHub queue CI workers hand both changed and unchanged verified heads to the engine and never enqueue themselves. The engine reads complete request history, including withdrawn requests hidden from the card. A legacy queue failure with no history adopts its queued head as the original approval once; existing history is never replaced. Verification evidence remains mandatory, but an engine-owned continuation needs no worker queue receipt. Linking an ordinary CI-fix revision changes the active GitHub submission to `disarm_pending` in the same transaction, preventing an armed auto-merge from bypassing repair review. The poller must finish disarming before continuation.

There is no dedicated withdraw control: moving the card out of review or removing the PR from GitHub’s merge queue withdraws the request. Parking, requested review changes, non-remediation revisions, terminal PRs and unrelated blocks retain their existing endings and explanations.

Dequeue replay protection uses the engine host’s UTC clock and GitHub’s timeline timestamps; these require synchronized clocks.

## Conflict and CI repair examples

In [PR #4125](https://github.com/spinyfin/mono/pull/4125), the automatic repair grouped main's `primary_stage` field and the approved PR's `applicable_drivers` field into `ExperimentFocus`, with matching callers in `cost_report/outcomes.rs` and `app/cost.rs`. This is behavior-preserving reconciliation: stage values and driver filtering remain the same. The growth from +232/-31 to +311/-55 in `experiments.rs` is not itself a reason to withdraw approval. Comparing each PR patch against its own merge base excludes the newly incorporated main feature. A repair that instead broadens driver enrollment needs review, even if it changes fewer lines.

Linking a conflict revision calls `merge_conflict_merging::stop`, which retires the GitHub submission and leaves a durable disarm obligation. This protects an in-flight repair while preserving the merge request for semantic review and continuation.

## Lifecycle history and click diagnostics

`boss task show <item> --json` keeps the existing on-card `merge_intent` and adds:

- `merge_intent_state`: `state` (`pending` or `none`), `since` (the active request's ISO-8601 UTC timestamp, otherwise null), and `waiting_on` (the last recorded wait reason, otherwise null).
- `merge_intent_history`: oldest first in ledger order, including requests that no longer appear on the card. Text output prints the latest eight events.

History fields are snake_case: `event`, `timestamp` (UTC), `head_sha`, `pr_url`, `intent_id` (when a standing request or submission exists), `actor`, `surface`, `reason`, `detail`, `code_path`, and `age_is_lower_bound`. A null head means it was unknown. Observations use the latest stored PR head; submissions and head-change decisions carry the head the operation used. Surfaces are `app_button`, `cli_or_socket`, `engine_internal`, or `unknown`. Non-app socket callers cannot reliably be distinguished as CLI versus other clients; their process, session, and request IDs are included in `code_path`.

`requested` records receipt of a click or client request, before the engine decides whether to honor it. `confirmation_required` records the `open_revisions` gate; `accepted` records creation of the standing request. Subsequent events include `attempt_recorded` (a Trunk attempt reserved before submission or adopted from a queue observation), `deferred`, `merge_attempted`, `attempt_failed`, `enqueued`, `queue_state`, `dequeued`, `attempt_ended`, `cleared`, and `merged`. A submission and its standing request may each record `merged`; their `intent_id` values distinguish them. Repeated identical deferrals and dequeue classifications are coalesced until another event or head change. The poller records `deferred` with reason `waiting_for_conflict_resolution` on every observation of a conflicting PR whose request is waiting on conflict resolution, so the wait is visible even though merging resumes only after a clean probe. The conflict-continuation and disarm-race re-arm paths record `merge_attempted` (with `conflict_resolved` or `rearm_after_disarm_race` as the reason) and `attempt_failed`, like the other merge paths.

Events use `task_status_audit` with property `merge_intent`. Database triggers record transitions in the same transaction as the write, including clears caused by task updates and revisions. The merge poller copies committed events to `engine-audit.log` as `event: merge_intent`, with the lifecycle kind in `lifecycle_event`. Its durable cursor resumes after restart and retries failed log writes. A crash between emission and cursor commit may repeat an `audit_id`; the unpruned database ledger is authoritative. Existing requests receive one `historical_state` record on upgrade, using their stored state and timestamps and an unknown actor; intermediate events and attribution cannot be recovered retrospectively.

The app logs through `MergeRequestDiagnostics`, in unified logging under `dev.spinyfin.bossmacapp` / `merge-request` and in the app IPC JSONL log. `MergeWhenReadyControl`, the button on board cards and in the review-guide viewer, logs `button_clicked` (with `surface`) when the button action runs, `confirmation_shown`, a `confirmation_answer` with `dialog` `merge_when_ready` and answer `confirm` or `cancel`, and `confirmation_dismissed` when the dialog closes without an answer. After the person confirms, `ChatViewModel.mergeWhenReady` logs `request_started`, or `click_dropped` with `request_in_flight` or `no_pr`, then request scheduling and socket writes, and engine replies (including confirmation requests); the open-revisions dialog logs its own `confirmation_answer` with `dialog` `open_revisions`. A press swallowed by `.disabled` while a request is already in flight never reaches the button action, so it is unobservable; the control's `isRequesting` state is the only trace. Local-only events have direction `app`; requests and replies carry their wire request ID. Comparing app `request_sent` with the engine's `requested` record distinguishes an ignored click from a request that reached the engine. A socket-write record describes a send attempt, not proof of engine receipt. None of this changes when merge intent is honored or cleared.

## Stale badge timing investigation

The historical timeline for mono#4415 establishes a delay but does not establish its cause. Before mono#4432, re-enqueue already published a structural invalidation after committing the queued state. No available frontend timing connects the full-board read to the reported minute-long stale badge. Using a card runtime invalidation avoids that full-board read, but is an unverified mitigation for the observed lag.

The remaining investigation is tracked here: capture timestamps for the re-arm transaction, invalidation publication, app receipt, card or board read start/completion, and rendered badge update for the same PR head during a reproduction. Compare those timestamps to locate the delay before attributing it to event delivery, read admission, projection work, or rendering. The automated tests establish immediate persisted state and the emitted event class; they do not measure frontend delivery or prove the observed lag is fixed.
