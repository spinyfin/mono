# Owner answers: the owner decides, the engine acts

A question on the board is a decision. It is never a to-do for the person answering it. When an answer means the board should change, the engine makes that change in the same step that records the answer, or it refuses the answer and says why.

This page covers the mechanisms that hold that rule for questions asked by a progression run.

## Binding a change to an answer

A progression run that needs the owner ends with `boss propose done --outcome blocked --question …`. It can bind a board change to any answer:

```sh
boss propose done --outcome blocked --summary "A cancelled build-fix blocks the conflict work" \
  --question "Skip that build-fix so the conflicts can be resolved?" --answer-type yes-no --criterion 2 \
  --explanation 'Context:' '…' 'Yes:' '…' 'No:' '…' 'Recommendation:' '…' \
  --on-answer 'yes=archive-revision <id>' --on-answer 'no=start <id>'
```

`<answer>` is `yes` or `no`, or the option label of a multiple-choice question, verbatim. The changes are:

| Change                                      | What the engine does when the answer is picked                                                                                                                                         |
| ------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `archive-revision <id>`                     | Closes a revision of the item's own PR chain, withdraws its not-yet-started runs, and releases whatever waited on it.                                                                  |
| `start <id>`                                | Starts the row, as an explicit start by the owner.                                                                                                                                     |
| `undepend <dependent-id> <prerequisite-id>` | Removes that dependency and unblocks the dependent if nothing else holds it.                                                                                                           |
| `set-priority <id> <priority>`              | Sets `low`, `medium`, `high` or `critical`, through the ordinary task update, as the owner. `critical` is allowed because the answerer is the human owner.                             |
| `stop-worker <id>`                          | Cancels the execution a worker is on, in the answer's transaction. After the answer commits, the engine releases the worker's pane and workspace lease.                                |
| `merge <id>`                                | Records the owner's request to merge the item's pull request (the item must be `in_review` with a PR) (an already-standing request leaves the answer recorded with nothing to change). |
| Option disposition `park` / `archive`       | Parks or archives the item the question is about. No `--on-answer` binding needed.                                                                                                     |

The change is made with the owner's authority. The agent's own `archive-revision` needs proof that a revision is dead (its parent PR green, or the revision already delivered). The owner's answer is the decision that it is not wanted, so no proof is asked for.

### Checked when the question is asked

The declaration is refused, and the run can ask again properly, when:

- a bound change names a row outside the run's neighbourhood (the item, its revisions, its direct prerequisites and dependents);
- a bound change cannot be made, or would change nothing (the revision is already closed, the dependency does not exist);
- the question cites criterion 1 or 2, which means it asks for an action, and none of its answers is one the engine carries out. No answer to such a question could change anything, and the next run would be refused exactly as the first was;
- the wording hands the change to the owner (see below);
- the run is not a progression run. Only a progression run has a neighbourhood to bound a change by.

### Applied when the owner answers

The change is made in the transaction that records the answer, and only when the owner answers. A coordinator or progression answerer records no bound change: the answer is refused with a typed failure, nothing is written, and the question stays open. Three things can happen:

- **It is made.** The item's description gains a line saying what the engine did, so the next progression run neither repeats it nor asks for it again. The engine log has `operator answer: made the board change bound to the chosen answer`.
- **Nothing was left to change** (the revision was closed in the meantime). The answer is recorded and the description says so.
- **It cannot be made** (a worker got onto the revision after the question was asked; the engine's start path refuses). The answer is refused with the reason, nothing is recorded, and the question stays open for the other answer or a dismissal. The card shows the reason.

An answer that binds no change behaves as before: it is recorded on the item's description and the next progression run acts on it with its own verbs.

### Dropping a dependency the owner decided to drop

Once the owner has decided that an item stops waiting on something, the engine makes whatever that needs true. It does not come back to ask for the dependency to be cleared, and it does not ask the same decision twice.

When the prerequisite is another revision of the same pull request and the item is a revision too, removing the dependency is a reordering of two writers of one branch:

- **The prerequisite has runs waiting to start** (`queued`, `ready`, `waiting_dependency`). They are withdrawn with the recorded cause `owner_answer_dropped_dependency`, the prerequisite is made to wait on the item instead (`blocked: dependency`), and it is started again when the item has published. A delivered revision that was restarted keeps its status, so its run is parked as `waiting_dependency` rather than withdrawn.
- **A worker is on the prerequisite.** The worker is left to finish. The dependency is removed and the item gets its run straight away; dispatch runs one writer per pull request at a time, so that run starts when the worker stops. Nothing is asked in the meantime.
- **Neither.** Only the dependency is removed.

The item is then unblocked and given a run, which for conflict work is the rebase.

An answer that binds no change grants no authority to reorder dependencies. The next run uses its own verbs under their normal checks; a refused dependency drop still requires a new question with an explicit bound action.

## Closing already-satisfied chores

A background coordinator asking whether a chore should close uses `boss gatekeeper resolve <event-id> --outcome raise-card --on-item <item-id> --complete-on-yes` with a yes/no card. Eligible items include chores and follow-ups outside projects; follow-ups in a project remain project work and cannot use this close binding. The item may have previous completed or failed executions. It must have no owned pull request and no unfinished executions; the engine checks these conditions both when creating the card and when recording the owner's Yes.

Yes records the owner's decision in the description and status audit, marks the chore done, and releases dependents without creating another execution. No records the declined closure and resumes work. Only the human owner can authorize closure; the coordinator still cannot set status or answer its own close card. Ordinary yes/no cards retain their resume behavior and must not promise closure.

The binding is validated in `question_completion.rs` and `gatekeeper_resolution.rs` and applied by `question_dedup.rs`. An owner-confirmed closure needs no worker no-op declaration or pull request.

For workers that independently establish no changes are needed, completion still verifies the workspace. `CommandWorkspaceDiffVerifier` in `completion/src/lib.rs` snapshots and compares the whole contribution from `fork_point(@ | trunk())` to `@`. This includes changes committed below an empty working copy, while excluding upstream changes fetched by another workspace after the worker's own clean-tree check. A tree already identical to trunk also remains a verified no-op, including work incorporated by a squash merge. A command error or remaining contribution still refuses completion; an earlier clean result cannot hide later edits.

## What a question may not say

A progression question is refused when its question text, an option label, or the part of the explanation that says what an answer does is worded so that the owner would make the change. For a yes/no question that is everything but `Context:` and `Details:`. For a multiple-choice question `Context:` is kept, because that is where each option's outcome is described:

- "by hand", "manually", "yourself";
- "you" or "please" governing a board verb: "you archive", "please delete", "you will need to start";
- a sentence that opens with a board verb and says where to do it: "Delete the cancelled row on the board";
- a command to run: `bossctl …`, `boss task …`.

An option label in the first person ("I will delete the cancelled row now") is refused for every kind of run, at payload validation: a label names what happens when it is picked.

A board verb on its own is fine. "Archive the cancelled build-fix" is what the engine does when `archive-revision` is bound to that answer.

The same two functions (`owner_handoff_wording`, `owner_voiced_label` in `boss_protocol`) are run over every option set `engine_option_sets()` returns. Producers read their labels from that list, so a new engine-defined option is checked by the same test.

### What a bound change does not do

- **`merge` records the request; it does not perform the merge.** A standing merge request is the durable owner approval described in [merge-intent](merge-intent.md). Today no code path turns a standing request into a merge attempt (see "Not yet automatic" there), so the answer takes effect as a recorded approval, not as a merged pull request.
- **Binding an answer to another open question is not supported.** A question belongs to one item and one run, and the answer transaction records one question; answering another item's question would need that question's identity, a check that it is still open, and the owner's authority, none of which a bound change carries. A run that needs the owner's decision on another question asks its own question about that decision.
- **Stop is refused for no live worker.** `stop-worker` on an item with no worker is refused when the question is asked (it would change nothing), and an answer whose worker has finished in the meantime records that nothing was left to stop.

### What happens when the board moved since the question was asked

The change is resolved again inside the answer's transaction. A deleted target is refused for start, stop-worker, priority, or merge, and a deleted or closed dependent for undepend; start and priority also refuse terminal items, and a new merge request requires an in-review item with a pull request. Other refusals include a worker now on a revision to be closed, a start-path refusal, a target outside the run's neighbourhood, or a non-owner answerer. On refusal, nothing is changed and the question stays open.

A deleted or terminal revision to be archived, an already-standing merge request or completed PR item, an unchanged priority, a dependency already removed, a start whose item already has a queued or running run, or a stop-worker with no live worker instead records the answer with “nothing was left to change”. If the priority has changed since the question was asked, the chosen priority overwrites it. An archived item is not proof that its PR merged.

When a recorded prerequisite settles (`done` or `archived`), the dependency cascade also revisits decisions about it. A progression action question (criterion 1 or 2) offering to merge that prerequisite is withdrawn with reason `prerequisite_completed` (or `prerequisite_archived` when archived, without claiming a merge), without recording an owner answer. The engine restores the state before the question and runs normal dependency release. Other prerequisites, CI failures, owner holds, and unrelated queued decisions remain in force; progression can reconsider the remaining problem. A matching structured wait question shares the same queued-decision preservation and (when asked by progression) prior-hold restore, using the dependency-edge resolution path for worker-asked waits. Policy questions remain open.

The dependency recovery sweep also revisits these cards, including cards left open before an engine restart. New progression questions retain a full snapshot of the prior hold; older cards recover the available status, reason and autostart fields from the audit (leaving the card open if the audit cannot identify a valid prior hold). If an answer arrives before reconciliation, a merge action targeting a `done` item is already satisfied and the answer continues normally.

## Withdrawing cards whose premise no longer holds

When a progression run (or the escalation ladder) raises a question, the engine records the facts the question was computed from in `metadata` under `operator_question.premises.<question-id>`:

- **Referenced rows** (`referenced_rows`): every neighbour row named by `--on-answer`, a link-prerequisite target, or the question's text, options, and explanation, together with its status and whether it was deleted when the question was asked.
- **Blocking edges** (`blocking_edges`): `blocks` edges gating the item itself or touching a referenced row.
- **Pull-request facts** (`pr`): the chain root's `pr_head_sha`, plus `ci_required_state` when the question was raised from a CI-related stuck state or CI-fix revision, and `pr_mergeable_state` when raised from a conflict state or conflict revision.
- **Pre-question state** (`prior_state`): the item's state before `awaiting_operator_answer` parked it.

Those premises are re-checked whenever rows are deleted or change status, `blocks` edges are added or removed, or the merge poller (or a `pr status --refresh` probe) observes new pull-request state. When any recorded premise no longer holds, the engine withdraws the card immediately (`status = 'withdrawn'`) with a specific `withdrawn_reason` (for example `withdrawn: the row it asked about (<id>) was deleted`, `withdrawn: blocking edge <dependent> -> <prerequisite> was removed`, or `withdrawn: pull request head moved (<old> -> <new>)`) and restores the item's pre-question state (`in_review` for an open PR owner) without waiting for the owner.

Cards whose premises still hold stay open: unrelated row edits, unreferenced sibling revisions, polls that report the same head and check state, and background CI completions on non-CI product questions leave the card untouched.

## Withdrawing cards whose premise no longer holds

When a progression run (or the escalation ladder) raises a question, the engine records the facts the question was computed from in `metadata` under `operator_question.premises.<question-id>`:

- **Referenced rows** (`referenced_rows`): every neighbour row named by `--on-answer`, a link-prerequisite target, or the question's text, options, and explanation, together with its status and whether it was deleted when the question was asked.
- **Blocking edges** (`blocking_edges`): `blocks` edges gating the item itself or touching a referenced row.
- **Pull-request facts** (`pr`): the chain root's `pr_head_sha`, plus `ci_required_state` when the question was raised from a CI-related stuck state or CI-fix revision, and `pr_mergeable_state` when raised from a conflict state or conflict revision.
- **Pre-question state** (`prior_state`): the item's state before `awaiting_operator_answer` parked it.

Those premises are re-checked whenever rows are deleted or change status, `blocks` edges are added or removed, or the merge poller (or a `pr status --refresh` probe) observes new pull-request state. When any recorded premise no longer holds, the engine withdraws the card immediately (`status = 'withdrawn'`) with a specific `withdrawn_reason` (for example `withdrawn: the row it asked about (<id>) was deleted`, `withdrawn: blocking edge <dependent> -> <prerequisite> was removed`, or `withdrawn: pull request head moved (<old> -> <new>)`) and restores the item's pre-question state (`in_review` for an open PR owner) without waiting for the owner.

Cards whose premises still hold stay open: unrelated row edits, unreferenced sibling revisions, polls that report the same head and check state, and background CI completions on non-CI product questions leave the card untouched.

## Moot CI-fix attempts

A CI-fix revision is created by a `ci_remediations` attempt, and the two are meant to end together. When the revision never gets a worker (its run was cancelled, it was left with automatic start off), the attempt stays `pending` with nothing to finish it, and:

- every later revision on the PR waits behind the dead one;
- for a merge-queue failure, the PR's stored CI state reads `fail` although every check on its head passes;
- the board keeps the attempt's "ci failing (n/m)" badge.

On every open probe with green head CI, whatever the mergeability, the merge poller retires such an attempt, archives its revision and releases what waited on it. That includes an item held on `awaiting_operator_answer` with an open question: the poller probes it to retire a moot fix and re-check any progression question's pull-request premises. If the question was a worker question (or its premises still hold), the question hold stays in place and the row is not admitted to automatic remediation or merge; if retiring the fix or advancing the PR invalidated a progression question's premise, that card is withdrawn and the item returns to `in_review`.

A merge-queue failure is not a required check on the PR head. Head CI is green by construction for those, so a ready or autostart queue-side fix stays pending until one of the three reasons below. Closing it on green head CI alone would drop a real prerequisite. The next writer that can make a queue-side fix moot is a runnable revision of the same PR chain, not a parked dependent or a dependent on another PR.

The reason is recorded as the attempt's `failure_reason`:

| `failure_reason`                      | When                                                                                                                                                                                                                           |
| ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `moot_head_ci_green`                  | The failure was on the PR head, and the head is green now.                                                                                                                                                                     |
| `moot_conflict_preempts_queue_fix`    | The failure was on a merge-queue build, and the PR now conflicts with its base. It cannot re-enter the queue until the conflict is resolved, which moves the head.                                                             |
| `moot_stopped_ahead_of_queued_writer` | The failure was on a merge-queue build, the fix was stopped (no run queued, automatic start off), and another writer on the PR is queued behind it. That writer moves the head, which supersedes a merge-queue failure anyway. |
| `moot_revision_closed`                | The revision was already archived or deleted. Only the attempt is retired.                                                                                                                                                     |
| `revision_archived_by_owner`          | The owner's answer closed the revision (see above).                                                                                                                                                                            |

Left alone, always:

- a revision a worker is on (`claimed`, `running`, `waiting_human`);
- a revision that has delivered (`in_review`, or its implementation completed);
- a merge-queue fix on a PR that still merges cleanly, unless it is both stopped and in another writer's way. Head CI is green by construction for a merge-queue failure, and a fix that is queued to run is doing its job;
- a parked item.

The retire emits `CiFailureCleared`, and the same pass writes the head's real CI state. An owner answer that archives the revision publishes the same event after commit, so the card's "ci failing" badge is not left on a stale pending row. To see it happen, read `ci_watch: retired a moot CI-fix attempt` in the engine log, or `boss engine ci list --work-item <id>`.

## Where the code is

- Bound changes, wording refusal, and the answer hook: `tools/boss/engine/work-db/src/answer_actions.rs`, called from `apply_run_done` and from `answer_operator_question_from`.
- Wire types, the `--on-answer` spelling and the wording functions: `tools/boss/protocol/src/types/answer_actions.rs`.
- What the agent is told: `tools/boss/engine/progression-brief/src/catalogue.rs`.
- The merge request a `merge` change records: `record_merge_intent_in_tx` in `tools/boss/engine/work-db/src/merge_intent.rs`.
- The worker teardown a `stop-worker` change needs after commit: the answer handler in `tools/boss/engine/app/src/app/work_items.rs`.
