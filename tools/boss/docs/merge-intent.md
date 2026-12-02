# Merge intent: a merge request that outlives its attempt

When someone asks Boss to merge a work item, the engine starts a merge attempt: a place in GitHub's merge queue, an armed auto-merge, or a Trunk queue entry. That attempt can end without merging, usually because CI failed in the queue or the PR conflicts with its base. The engine then fixes the cause with a CI-fix or conflict-resolution revision.

The request itself is recorded separately, as a **merge intent** on the work item, and a failed attempt does not clear it. It records which PR head the person approved, it stands while the fix is made, and it ends on a specific event with a reason the card shows.

**A Merge click sticks.** When the item is mergeable again, the engine requests the merge again under the same request if the PR is still the one that was approved, or if the engine's own conflict and CI fixes are all that changed it and the automatic review cleared the result. Otherwise the request ends, the card stays in Review, and a sentence on the card says why and that Merge has to be clicked again. A request never ends without that sentence and a line in the engine log. See [When the item is mergeable again](#when-the-item-is-mergeable-again) and [Limits](#limits).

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

- **GitHub cannot queue pending checks.** The engine records the approved head and a `waiting_for_checks` reason atomically. The existing merge poller includes active requests on every pass, including after restart. The card says "Will merge when checks pass". The poller submits the pinned head when required checks pass and there are no conflicts; failed checks, conflicts, requested review changes, a changed head or a definite merge refusal leave a visible paused explanation. Temporary GitHub or network failures keep the request active for the next sweep. A branch-rule refusal with no pending required check is an error, and a clean poll contradicted by a new wait pauses with an explanation rather than silently retrying forever. A successful submission clears the waiting reason atomically with its GitHub submission record.
- **GitHub-native merge accepted.** The approved head is the one `gh pr merge --match-head-commit` was pinned to.
- **GitHub refused the request because of a deferred conflict.** The request still stands and releases the conflict. The approved head is the one the merge poller last stored for the PR.
- **Trunk submission accepted.** The approved head is the one the merge poller last stored for the PR.

A request refused for a reason other than pending checks or a deferred conflict records nothing: the person saw the error. If the approved head cannot be read, the intent is recorded without one, and the item is later treated as changed (see below).

## What ends an intent

| Event                                                                                                                                        | Status                     | Reason                     | Stays on the card |
| -------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------- | -------------------------- | ----------------- |
| The merge poller observes the PR merged                                                                                                      | `merged`                   | `merged`                   | no                |
| The item finishes any other way (PR closed unmerged, marked done, archived)                                                                  | `closed`                   | `task_finished`            | no                |
| The item is deleted                                                                                                                          | `closed`                   | `task_deleted`             | no                |
| The card is moved out of review                                                                                                              | `withdrawn`                | `moved_out_of_review`      | no                |
| The item is bound to a different PR                                                                                                          | `withdrawn`                | `pr_rebound`               | no                |
| A merge is requested again                                                                                                                   | `superseded`               | `new_request`              | no                |
| The item is parked, directly or through its project                                                                                          | `invalidated`              | `parked`                   | yes               |
| A reviewer requests changes                                                                                                                  | `invalidated`              | `changes_requested`        | yes               |
| A revision is created that is not a CI fix or conflict resolution                                                                            | `invalidated`              | `non_remediation_revision` | yes               |
| The item becomes blocked for a reason other than a merge conflict or CI failure                                                              | `invalidated`              | `blocked`                  | yes               |
| The PR leaves GitHub's merge queue for a reason other than failed checks or a merge conflict                                                 | `lapsed`                   | `removed_from_merge_queue` | yes               |
| Failed checks, and a CI fix will not be minted (maintenance off, budget spent or zero, suppressed, or the same-head episode already handled) | `needs_review`             | `no_decision`              | yes               |
| The item is mergeable again and the merge is not requested again (see [the next section](#when-the-item-is-mergeable-again))                 | `needs_review` or `lapsed` | see below                  | yes               |

Notes on the rows that are easy to get wrong:

- **Automatic fixes never end it.** `blocked: ci_failure`, `blocked: ci_failure_exhausted` and `blocked: merge_conflict`, and revisions created by CI remediation (`created_via` starting `ci-fix:`) or conflict resolution (`merge-conflict:`), are the engine fixing what ended the attempt. Every other revision source ends the intent: automated review findings, review-guide and document comments, a person's request, a progression run.
- **Review findings on a fix do end it.** The automatic review looks at what a conflict or CI fix pushed. If it asks for changes, the fix altered the PR enough to need more work than the person approved, so the request ends with "Merge request ended: the automatic review asked for changes after the merge was requested. Review the result, then merge again." This is the threshold between a fix the request survives and one it does not.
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

On every clean probe of an open PR that is not parked, the merge poller's host settles the item's standing intent (`tools/boss/engine/core/src/merge_intent.rs`). It acts only when all of these hold:

1. The card is in Review's **Ready** section, or would be Ready if its queue-rejection label were absent, and the PR is mergeable: in review, not blocked, no revision queued or running, no AI review pending or with unaddressed findings, required CI green. Ready can also hold a deferred-conflict card that is otherwise reviewable; settling still requires the PR to be mergeable, so those cards wait. A queue-rejection badge alone does not skip those Ready gates. This is the engine's existing definition of "could be merged right now", not a second one.
2. No submission is live: no active `github_merge_intents` row and no active `trunk_merge_intents` row. A live submission owns what happens next. A stopped attempt whose auto-merge is still being turned off counts as live.
3. No CI remediation or conflict resolution attempt is pending or running.
4. No fix is owed. If the PR left the merge queue on failed checks, the intent waits until a CI remediation attempt exists for that merge-queue episode (the same identity as `ci_remediation_exists_for_merge_queue_episode`), including an older terminal attempt for the same head. If no attempt will be minted — automatic PR maintenance is off, the CI-fix budget is spent or zero, a person suppressed CI remediation, or the episode is already handled — the intent ends immediately as `needs_review` instead of standing. As a backstop, an owed fix older than ten minutes with no attempt is treated as no decision and the card returns to Review.

Then it compares the approved head with the head the poller last stored, and either requests the merge again or ends the intent.

### The merge is requested again

On a product that merges through GitHub directly, the request still stands in these cases:

| What the engine holds                                                                                                                                                                          | Logged reason                |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------- |
| Head unchanged: the PR is the one the person approved                                                                                                                                          | `pr_unchanged`               |
| Head changed, the engine's own fixes account for every step from the approved head to this one, and the review gate skipped the result as a no-op (a pure rebase, or an empty or trivial diff) | `fix_below_review_threshold` |
| Head changed, the engine's own fixes account for every step from the approved head to this one, and the automatic review of this exact head finished with no findings                          | `fix_reviewed_clean`         |

The engine runs the same `gh pr merge --auto --squash` the Merge button runs, pinned with `--match-head-commit` to the head it just checked, so a push that lands in between is refused by GitHub rather than merged. It records the new submission, moves the card to Merging, and counts the merge in `automatic_merges`. The intent stays `active` with `approved_head_sha` unchanged and `decided_head_sha` set to the head merged instead. The popover shows "Re-merged automatically N×".

"Account for every step" is checked from the `head_sha_before` / `head_sha_after` columns of succeeded attempts, plus abandoned merge-queue attempts the reaper superseded (`merge_queue_trigger_superseded`) and verified rebounce deliveries (`verified_requeue`). Each of those recorded the head it started from and the head it produced. The produced head is the commit GitHub confirmed for that revision run (`work_executions.pr_head_after`, filled onto the attempt at retirement or, if retirement won the race, copied onto the ended attempt when the execution completed). A later GitHub snapshot is never used when a confirmed commit exists, so an outside push is not absorbed into the hop. A failed or non-pushing attempt, a push that lands beside a successful fix, or two attempts that leave the same head for different heads breaks the chain, and the request ends as `changed_outside_remediation`. A no-op skip of the current head clears only when each head back along that chain is itself a no-op skip until the approved head or a head the review cleared; a head nobody judged (a review skipped at the cycle cap, say) is not laundered by a later pure rebase.

The review verdict is the judgement of what the fixes did to the PR. It is the verdict the card's review badge shows for the current head, so nothing is re-judged here. A verdict for an earlier head, a review skipped at the review-cycle cap, a review that gave up, and an item the automatic review does not cover are all "not cleared": a judgement that is missing is not approval.

One request is requested again at most three times (`MAX_AUTOMATIC_MERGES`). Each CI fix and conflict resolution is already bounded by its own budget; this bounds a merge that keeps being accepted and keeps not completing.

### The intent ends

| What the engine holds                                                             | Status         | Reason                        | The card says                                                                                                                              |
| --------------------------------------------------------------------------------- | -------------- | ----------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ |
| Head changed by automatic fixes; the automatic review has not cleared the result  | `needs_review` | `no_decision`                 | "Review before merging again: an automatic CI fix changed the PR (aaaaaaa → bbbbbbb) and the automatic review has not cleared the result." |
| Head changed; no automatic fix ran since                                          | `needs_review` | `changed_outside_remediation` | "Review before merging again: the PR changed without an automatic fix (aaaaaaa → bbbbbbb)."                                                |
| Head changed beyond what the automatic fixes account for                          | `needs_review` | `changed_outside_remediation` | "Review before merging again: the PR changed beyond what the automatic fixes account for (aaaaaaa → bbbbbbb)."                             |
| Either head unknown                                                               | `needs_review` | `no_decision`                 | "Review before merging again: the merge ended and the PR could not be confirmed unchanged."                                                |
| The merge was already requested again three times                                 | `needs_review` | `remerge_limit`               | "Review before merging again: the merge was requested again automatically 3 times and has not completed."                                  |
| GitHub refused the merge the engine requested again                               | `lapsed`       | `remerge_refused`             | "Merge again when ready: GitHub refused the automatic merge at bbbbbbb (first line of GitHub's answer)."                                   |
| GitHub did not answer the merge the engine requested again, five settles in a row | `lapsed`       | `remerge_unanswered`          | "Merge again when ready: GitHub did not answer 5 automatic requests to merge at bbbbbbb (first line of the failure)."                      |
| Trunk product, head changed by automatic fixes                                    | `needs_review` | `no_decision`                 | "Review before merging again: an automatic CI fix changed the PR (aaaaaaa → bbbbbbb)."                                                     |
| Trunk product, head unchanged                                                     | `lapsed`       | `attempt_ended`               | "Merge again to retry: the merge at aaaaaaa did not complete and the PR is unchanged."                                                     |

Each sentence leads with what to do and why, because a card shows about two lines of it; the popover and `boss task show` carry it whole.

`no_decision` means no safe automatic merge decision is available: automatic fixes changed the PR and nothing cleared the result, a required fix was declined or never started, or a head is unknown. The detail identifies which case needs a person to decide. An unknown head is never treated as unchanged. A refused merge is not retried: GitHub's answer is the reason. A request that gets no answer (`gh` did not run, or the call failed on the network, a server error or a rate limit) is not a refusal: the request stands and the next settle asks again, up to five times in a row before it ends as `remerge_unanswered`. The count is in memory, so a restart gives a request a fresh allowance.

A Trunk product is resubmitted by its own standing Trunk submission after an eviction fix. Once that submission has ended there is nothing in this step that can resubmit it, so the request ends with a sentence as before.

A standing intent also counts as "a merge has been requested" for [just-in-time conflict resolution](conflict-resolution-deferral.md): a conflict that appears after a failed attempt is resolved for the merge that was asked for, instead of waiting to be asked again.

## Where it shows

- **Card.** Outside the Merging section, a request that ended shows the engine's sentence under the title, ahead of an earlier "Merge paused" label. A failure to disarm GitHub auto-merge outranks both the ended sentence and live status, because the PR can still merge. Otherwise, a live worker or dispatch status (including a queued revision's "Next up") outranks that sentence. A request that still stands shows "Merge requested" when nothing more specific is showing. A card in Merging shows the merge's own progress.
- **Card popover.** A "Merge request" row: the sentence, the two short heads when a decision compared them, and the count of automatic re-merges when there are any.
- **`boss task show` / `boss chore show`.** `Merge request: <status> (requested <time>)`, the approved head, the head when decided, the reason code and the sentence. `--json` carries the same record as `merge_intent`.
- **Engine log.** Every time a request is kept, requested again or ended, with the reason:

  | Record                                                                          | When                                                                                                                                               |
  | ------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
  | `merge intent: request kept; its merge attempt was stopped`                     | Conflict resolution or a CI-failed rebase stopped the attempt. `reason`, and `github_auto_merge_disarm_queued` when auto-merge will be turned off. |
  | `merge_when_ready: GitHub auto-merge turned off for a stopped merge attempt`    | The poller ran `gh pr merge --disable-auto`. `reason` is the card's paused label; `merge_request_standing` says whether a request is kept.         |
  | `merge intent: request kept; an automatic fix revision started for it`          | A CI-fix or conflict revision was created while a request stood. `created_via` names it.                                                           |
  | `merge intent: item is mergeable again; request kept and merge requested again` | The merge was requested again. `reason` is one of the three above, with `head_sha` and `automatic_merges`.                                         |
  | `merge intent: item is mergeable again; request ended and card left in review`  | The settle step ended the request instead of requesting the merge again. `status`, `reason` and `decided_head_sha`.                                |
  | `merge intent: request ended`                                                   | Any ending, whoever made it, once each: `status`, `reason`, `detail`, both heads and `ended_at`.                                                   |

  Most endings are made by triggers on `tasks`, which cannot log. Each ended row carries `traced_at`; the merge poller logs untraced endings at the start of every pass, and the settle step logs its own at once. An ending made by a trigger is therefore logged up to one poll interval after its `ended_at`. The board refresh after a settle carries the reason `merge_intent_settled` or `merge_intent_remerged`.

- **Database.** `merge_intents` keeps every intent, including superseded ones: `status`, `reason`, `detail`, `approved_head_sha`, `decided_head_sha`, `automatic_merges`, `created_at`, `ended_at`, `traced_at`.

## Limits

Dequeue replay protection and CI-fix ownership assume the engine host's UTC clock is synchronized with GitHub. Requests and remediation rows use the host clock; timeline events use GitHub's clock. A host clock ahead of GitHub can reject a fresh departure as historical, and a host clock behind GitHub can misattribute a newly minted fix. These comparisons require synchronized clocks.

These are limits of the current behaviour, stated so that nobody reads more into a standing intent than it does.

- **The review verdict is the only judgement of a fix.** Nothing compares the diff at the approved head with the diff at the fixed head. A product or item the automatic review does not cover never has its fixes cleared, so its fixed PRs return to Review with the reason. A change that adds another judgement must keep "no decision" a reason to return to Review: a judgement that is missing, fails or is unsure is not approval.
- **A fix's recorded heads are trusted.** The chain from the approved head to the current one is built from the heads each succeeded attempt recorded, plus abandoned merge-queue-superseded and verified-requeue attempts that recorded both heads. Each produced head is the execution's delivered push, not a later observation of the PR. An attempt that ended without recording the head it started from or produced leaves a gap, and the request ends in Review rather than merge.
- **Four existing automatic paths do not consult the intent.** A Trunk-queue product resubmits the PR after an eviction fix. A PR whose GitHub auto-merge stayed armed through a red PR-branch CI run merges when the fix turns it green. A merge that hit a conflict the engine could rebase mechanically is re-requested once the rebase lands (`resolving_conflicts`). A merge-queue-rebounce CI-fix worker re-enqueues its verified fixed head using pinned GitHub auto-merge or `enqueuePullRequest` (`execution-runner/src/runner/prompt.rs`, `compose_queue_ci_fragment`); `queue_ci_evidence` verifies the receipt. All four predate merge intents, merge without the review verdict this step requires, and carry on even if the intent has since ended (a reviewer requesting changes mid-rebase does not stop the re-request). While one is live an intent that still stands simply stays `active`. Gating them under the standing intent and its verdict must include the worker requeue, including refusing a missing or ambiguous verdict.
- **No dedicated withdraw control.** A person withdraws a request by moving the card out of review or removing the PR from GitHub's merge queue.
- **An ended sentence can outlive the heads it names.** It stays until the person acts, so after later pushes the pair in "(aaaaaaa → bbbbbbb)" is the pair that was compared when the request ended, not the current head.
