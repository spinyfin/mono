# Dispatch focus mode

Focus mode restricts **automatic** dispatch to a chosen set of projects and products. It replaces the manual pattern of pausing global dispatch and force-launching every item in the projects being worked on.

```
bossctl dispatch focus set <project-or-product>...   # replace the set
bossctl dispatch focus add <project-or-product>...
bossctl dispatch focus remove <project-or-product>...
bossctl dispatch focus clear                          # focus mode off
bossctl dispatch focus show                           # the set + how many rows it holds
```

Targets are project or product ids, project short ids (`P<n>`), or product slugs. Tasks are refused: focus scopes whole projects and products. `bossctl dispatch state` and `bossctl state` print the focus set; `bossctl dispatch diagnose <id>` says whether focus is holding that execution.

Focus mode is on while the set is non-empty. The set is persisted in the engine metadata KV (`dispatch_focus`) and restored before the first scheduler drain, so a restart does not release held rows. If the persisted value cannot be read after a few attempts, the engine starts with focus off and `bossctl dispatch focus show` / `bossctl dispatch state` print a warning with the error until the next focus update; re-apply the set with `bossctl dispatch focus set`.

## It is an admission gate and nothing else

Focus never rewrites a work item: no autostart flip, no deferral, no status change. Out-of-scope rows keep their `ready` execution untouched and carry the `focus_mode` dispatch wait reason, exactly as rows carry `dispatch_paused` or `interactive_concurrency_cap`. Clearing focus, or adding a row's project or product, lets them dispatch on the next pass. Rows are held, never dropped.

Pre-merge review **batches** are the one exception, because a batch holds a four-unit review-pool reservation from creation until it completes or fails. While focus is on, an out-of-scope review is not admitted (it goes through the same deferred-admission sweep as a full pool). A review is in scope when the root that owns the PR is, or when the item whose push is being reviewed is (see [Reviews of a revision's push](#reviews-of-a-revisions-push)). Setting or narrowing focus releases never-started out-of-scope batches so in-scope reviews can use those reservations; a batch that already has a started member keeps its reservation. An operator all-spawns dispatch pause (reviews held) uses the same rule; the default `new_work` pause does not, because reviews stay exempt and can still start. A pause persisted without a scope resolves from its origin exactly as the coordinator restores it (operator: `new_work`). The spawn-breaker's automatic pause is transient and does not defer admission or release reservations. Explicitly started batches (`bossctl review start`) are never released and are admitted even when focus or an all-spawns pause would hold the PR for automatic admission, because they are requested by name and admission records launch intent, so their members dispatch through focus on their own. A batch with a member already claimed for spawn is also kept. The deferred-admission sweep checks the hold locally before fetching PR metadata, so held roots with no review history cost no external fetch per pass; roots with review history still run the immutable-head settlement checks.

A held review does not hold the merge. A row waiting for an out-of-scope review stays `active`, and the merge poller watches its PR for a merge or a close whatever the focus set is (see [Rows watched only for merge or close](merge-poller-detection-pass.md#rows-watched-only-for-merge-or-close)). When the PR merges the row goes to `done`, the review guides still queued for it are cancelled, and its deferred-admission item is resolved.

## What is in scope

A work item is in scope when any of these holds (`tools/boss/engine/work-db/src/dispatch_focus.rs` is the single implementation):

1. its `project_id` is a focused project. A project's design seed task is an ordinary task with `project_id` set, so it counts as the project;
2. its `product_id` is a focused product (any project, or none);
3. it was explicitly started: `bossctl agents launch`, or its card moved to Doing on the board (see [Moving a card to Doing](#moving-a-card-to-doing)). This fact is stored on the work item for its lifetime and survives engine restarts;
4. its lineage roots in an in-scope item. A `revision` (including engine-minted review, CI-fix and merge-conflict revisions) resolves through each parent in its chain. A `followup` (including a post-merge review followup) resolves through `origin_task_short_id` to the task it followed up. Both steps repeat.

Executions keyed by something other than a task are attributed to the task that owns them:

| Execution           | Attributed to                                                                                                                                                                                                                    |
| ------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `pr_review`         | the task whose PR is reviewed (`work_item_id`), then rules 1-4. A member of a pre-merge batch is also attributed to the item whose push the batch reviews. A review of an out-of-scope PR is held with `focus_mode`, not skipped |
| `pr_review_guide`   | the root task of the comparison's series, or the item whose push a pre-merge batch at the guide's head reviews                                                                                                                   |
| `answer_agent`      | the task owning the commented design/investigation doc, or the root task of the commented review guide's series                                                                                                                  |
| `automation_triage` | the automation's product                                                                                                                                                                                                         |

A row that cannot be attributed to anything is out of scope: focus admits only what it can prove is in scope. If scope cannot be resolved at all (a database error), the pass holds every ready row.

### Reviews of a revision's push

A pre-merge review is keyed on the review-cycle root, the task that owns the PR. The batch, its reviewer executions and the review guide all name that root, not the revision whose push they review. Rule 4 walks up from an item, so resolving the root never finds a launch recorded on one of its revisions.

The review is therefore attributed to both. Each batch records the item that pushed the head it reviews (`pr_review_batches.producing_work_item_id`), and the review is in scope when either the root or that item is. This covers admission, the release of never-started reservations, every member of the batch (both reviewers, the supervisor, retries), a generation re-minted at the same head, and the review guide for that head.

The practical case is `bossctl agents launch <revision>` on a PR whose owning row is out of focus. The revision runs, pushes, and the review of that push is admitted and dispatched without a second command. The owning row stays out of scope, and so do its other revisions. That includes a revision the engine mints from the review's findings: new revisions are parented to the root, not to the revision that was launched, so launch it (or the root) if it should run while focus excludes the product.

## Precedence

- The **global dispatch pause** overrides focus. The focus gate runs after the pause gate and only ever holds more, so focus never resumes anything while paused, and a paused row shows `dispatch_paused` rather than `focus_mode`. Under the default `new_work` pause, PR reviews stay exempt from the pause, so they follow focus instead. An `all_spawns` pause holds reviews too, so pre-merge admission defers those batches the same way focus does rather than letting them occupy reservations they cannot use.
- The spawn-breaker's half-open recovery probe is an automatic path, so it respects focus: under a breaker pause it picks its canary only from ready rows inside the focus set, and admits nothing when every ready row is out of scope or scope cannot be resolved. Explicit launches and review-start requests grant focus admission. A breaker-origin pause is never overridable: persisted operator-forced admission does not dispatch through it.
- `bossctl agents launch` (`force_dispatch`) bypasses focus, as it bypasses an operator-origin pause. Its engine-minted reviews, CI-fixes, merge-conflict revisions and post-merge reviews inherit focus admission for the lifetime of the explicitly launched item. A launched revision carries that admission to the pre-merge review of what it pushes, and no further (see [Reviews of a revision's push](#reviews-of-a-revisions-push)). That inherited admission does not bypass the pause or concurrency cap. `bossctl work start --force` (the pause-only override) does **not** bypass focus: the admission preview reports a `focus_mode` blocker and the request is refused with the same guidance.
- Moving a card to Doing in the app is the same explicit start as `bossctl agents launch`, except that overriding an operator pause requires confirmation: see [Moving a card to Doing](#moving-a-card-to-doing).
- The interactive concurrency cap applies as usual to in-scope rows.
- `bossctl review start --pr <n>` records the same durable focus admission as an explicit launch, for every reviewer in the admitted batch and the item's later review follow-ups. Reservation capacity, pauses, and concurrency limits still apply; other out-of-focus items remain held.
- A review guide (`prgc_…`, or its execution id) cannot be launched on its own: `agents launch` refuses with the parent's start command: `bossctl agents launch <root>` when a review execution is already queued, otherwise `bossctl review start --pr <n> --repo <owner/repo>` (launching a root whose PR is bound but never reviewed hits the bound-PR refusal). Both `dispatch diagnose` and the focus-held review attention name that command; a held answer-agent comment has no launch verb, so `diagnose` names none for it.
- Priority `critical` bypasses the pause and the cap but not focus.
- Answering a worker's blocking question mints a ready execution for the row; under focus mode an in-scope row dispatches without any force-launch.
- Work created by answering an architectural-mismatch question carries a persisted operator-forced admission. Once that work is ready, the drain dispatches it through an operator-origin pause and outside the focus set. Writer exclusion, the claim, and the lease bound still apply. A breaker-origin pause holds the row as `dispatch_paused` and keeps the flag. The admission is consumed when the row is admitted or goes terminal.

## Moving a card to Doing

Dropping a card on Doing is the owner's explicit start gesture, and the engine treats it as one. In the request that moves the card it starts the item the way `bossctl agents launch` does:

- the item's execution is created, or the one already queued for it is reused, by the same request path a launch uses. A stuck item's progression run is not such an execution and never stands in for one;
- that execution is claimed past the focus set and the interactive concurrency cap, growing its pool by one slot up to the pool's hard cap;
- the launch is recorded on the item (scope rule 3), so its reviews, CI-fixes, merge-conflict revisions and post-merge reviews stay admitted while focus excludes its project or product.

The request answers once a worker slot is claimed, not once the worker is running. A start that then fails is retried or reported by the ordinary pre-start handling, as it is for any claimed row.

The app asks before overriding a dispatch pause. A confirmed board launch bypasses focus and the interactive cap and records launch intent, just like an unpaused board launch. Its pause override applies only to the observed operator pause with the default scope; a replacement pause or breaker pause is still enforced at spawn. A drop without confirmation is refused while paused. A `critical` item keeps its exemption from a default-scope operator pause.

Transient startup checks (boot recovery and local capability discovery) and the per-repository workspace setup limit delay an accepted launch in the background, while it holds its durable execution claim and worker slot. A failed runtime preflight (such as unavailable tmux), a pause without confirmation, an incompatible reservation, or a rejected claim refuses the move. The card stays in its previous column and shows the reason. Refusal preserves open questions, deferral and failure markers, records no launch intent, and cancels a newly prepared execution; a previously queued or stale CI-remediation execution retains its prior state.

A pool at its hard cap does not refuse the move: the start queues. The card moves to Doing with the same start effects and launch intent an immediate start records, and its execution waits as `ready` with wait reason `explicit_start_queued` ("waiting for a worker slot") and a durable `explicit_start_queued` marker on the row. The drain exempts a marked row from the interactive concurrency cap, so it takes the first slot that frees in its pool instead of waiting for the pool to fall back under the cap. A dispatch pause still holds the queued start. Recorded launch intent already places the row inside any focus set, so focus does not hold it. Nothing is created and then cancelled. The one exception is a confirmed pause override at a full pool, which is still refused: the confirmation covers the pause the owner saw, and a queued row could not carry it to a later spawn. If the queued start itself cannot be recorded, the move is refused with the full-pool reason and rolled back like any other refusal.

Only the board gesture is a launch. Any other move to `active` (`boss task move --to active`, an agent's status edit) is an ordinary start: it queues a `ready` execution that waits for the focus set, the cap and a free slot like any other row.

## Explicit launches at capacity

`bossctl agents launch <work-item>` skips automatic admission. When the main pool's 100 regular workers are occupied, it starts in one of **eight overflow slots**, with stable worker identities `worker-33` through `worker-40` and pane slots 61–68. The app labels these workers **Overflow** and `bossctl agents list` prints `overflow=true`. An overflow slot is released by normal worker teardown and can be reused by another explicit launch. A launch past the eight-slot limit fails with an error naming the limit; it does not wait silently.

Use `--wait-for-slot` to wait for a regular slot instead of taking overflow, optionally with `--timeout <seconds>`. Overflow is specific to this explicit CLI request: board starts, recovery probes, automatic dispatch and automatic continuations do not inherit it. Automation, review and progression keep their existing caps and slot ranges. Overflow workers contribute to the main pool's `busy_count()` after obtaining a workspace, so automatic admission remains held while the count is at or above the configured concurrency limit. Other launch gates, including workspace acquisition, still apply.

Explicit CLI and board launches share the startup pacer with automatic dispatch. With `worker_start_pacing` on (the default), at most eight workers start concurrently, with main starts limited to six so other pools retain two startup positions. Waiting explicit launches retain their admission and slot claim, show `Waiting for other workers to finish starting`, and stop waiting when cancelled. Finishing or failing a start releases its permit. Turning the switch off restores unpaced startup.
