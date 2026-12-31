# Deferred-scope triage

Live deferred-scope declarations (`boss propose deferred-scope`) require an
explicit `--category`:

- `--category later`: coherent, worker-executable work that can run in a later
  PR. The engine records a candidate in `candidate_tasks` (never a work item
  directly) with a proposed outcome (see below) and enqueues
  `candidate_review`. When a deferral candidate becomes a task, it receives a
  `blocks` dependency on any unfinished origin PR chain root.
  Until then an origin notice lists the remainders and says no task is
  scheduled. This notice appears even when background review is off, stays
  after KEEP, and clears when nothing remains pending. Choosing to fix a
  shared candidate in one PR removes only that PR chain's origins.
- `--category blocked`: work prevented by missing access, credentials,
  hardware/environment, an owner decision, or another external constraint.
  Requires `--blocker-kind` and `--unblock`. The engine records an
  `origin_gaps` row (and one compact decision request on the origin for
  `owner-decision` blockers) without creating any work item, candidate, or
  execution at intake. Non-decision gaps are also reviewed for strictly
  required human setup once their implementation PR is known.

## Required human setup

A PR that cannot function until a person completes setup must propose that
setup, not merely say it ships inert. Add `--human-setup-file <path>` to a
blocked deferred-scope proposal. Its JSON contains `action`,
`nonfunctional_without`, `human_only_reason`, `steps` (a checklist array),
`before_merge`, `completion`, and optional `waiting_work_items` (selectors
for existing work that cannot succeed before setup).

The background coordinator checks the PR, project plan and existing human
tasks. It accepts only finite actions necessary to make the delivered work
function that an agent cannot perform with its access. Signing in, accepting
terms, exporting a credential, buying something or touching a device can
qualify. Verification, tests, review, measurement, screenshots, monitoring,
merging and optional improvements never justify a human task. Uncertainty
means rejection with a recorded reason; the original gap remains.

`boss gatekeeper resolve --outcome required-human-setup --verdict accept`
requires a reviewed `--human-setup-file`. `--existing-task` merges into an
open human task in the same project, including one already in the plan.
Otherwise an existing open setup for the PR is updated, or one human-driven
task is created. A repeat preserves checklist progress and existing plan
prose. Named dependent work waits on that task; completing it uses the normal
human completion flow. No worker runs for setup. Closing the implementation
PR without merging archives a task this feature created once no other live PR
needs it. A task that already existed (such as a plan task) stays open and
keeps gating its dependents; only the closed PR's generated section is removed.
This also applies when the originating item is already done, archived or
deleted. Reopening the PR puts its accepted setup back for review, which
restores the task or section; the reopen is seen once the originating item is
back in a status whose PR is watched. Setup already completed is not reopened.

Reject with `--verdict reject`; both verdicts require the ordinary structured
outcome (`--summary-file`) explaining the evidence. Old blocked reports can
be reviewed without a setup file: the coordinator must recover complete
instructions from the PR or reject them. Review uses the existing bounded
retry mechanism and does not ask the owner a creation question.

`required_human_setup_tasks` defaults on and can be disabled at runtime to
restore gap-only recording and stop setup review and lifecycle changes.
Review also requires `background_coordinator` to be enabled.

Declarations without `--category` are rejected. Historical deferred-scope
follow-up tasks (created before classification or converted from legacy
`deferred_scope` attentions) are not re-migrated; the sections below cover the
`deferred_scope_reviews` hold that continues to govern those historical
follow-up tasks.

The `deferred_scope_classified_routing` kill switch defaults on. Turning it
off restores legacy gated follow-up creation for declarations and scope
dispositions presented to or accepted by the owner. The separate major-scope
owner gate still applies. Accepted scope always appends the deferred-scope
audit marker read by later revision and post-merge reviews, without creating
a task while classified routing is on.

## What becomes of left-out work

The `left_out_work_outcomes` flag (on by default) requires that each item left
out of a PR ends up filed as follow-up work or dropped. Nothing is filed or
dropped until the question is answered.

**Proposing.** The worker states what it proposes when it declares `later` work:

```
boss propose deferred-scope --category later … --outcome file \
  --follow-up-title "<title>" --follow-up-description "<brief>" --fits-one-pr yes|no
boss propose deferred-scope --category later … --outcome drop --drop-reason "<why>"
```

Without `--outcome`, the engine proposes one follow-up built from the summary
and reason.

**Reviewing.** For work left out of an item that has not finished, the
coordinator's `candidate_review` must be `--verdict keep` with
`--follow-up file` or `--follow-up drop`. Omit `--parts-file` or
`--drop-reason` to confirm the proposal. `--parts-file` corrects it, and splits
work that needs more than one PR: every part must fit one PR. A plain `keep` is
refused, as is `raise`. `reject` is allowed only for `duplicate` or
`already_done`, because only the owner drops left-out work.

**Asking.** The routine leftover card has one row per item and three choices. Each choice states
what it does, and the recommended one follows the proposed outcome.

| Choice                         | Effect                                                                                                                                                                                                              |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Leave out and file follow-up` | Files each uncovered single-PR part in the answer transaction, in the originating project. Parts wait for that PR to merge, then start on their own in order. Oversized proposals use the review/design flow below. |
| `Leave out and drop it`        | Records a final rejection and reason, including for saved work shared by several PR chains, so later reviews do not raise it again.                                                                                 |
| `Fix in this PR`               | Resumes or revises the originating PR to do the work.                                                                                                                                                               |

Duplicate checks run per part. A covered part uses its existing task as the
predecessor for later work; uncovered parts are still filed. The whole item is
closed as a duplicate only when every part is covered. Answering again, or
repeating the answer after a restart, creates no second task.

For an oversized proposal with a pending review, File records approval and
waits for a split into single-PR parts. Review commits its verdict without
creating tasks; the engine then consumes the stored approval in a separate
transaction. The merge hold remains while that split is pending. If review is
unavailable or stalled, File creates a project design seed that must split the
work before implementation. Later single-PR parts retain the origin's placement
rather than moving into that design seed's project.

The major-deferral gate retains its saved answer labels and now shows the
proposed file/drop outcome. Approved follow-ups use the same candidate filing
path, project placement, and merge dependencies. Accepting the reduced scope
permanently records a final drop.

**Work with no card.** Saved `later` work that no review finding covers gets the
same card on the originating item once it has a PR. While that card is owed,
the engine refuses to merge the PR, although the Merge controls may still be shown.
Suggestions saved without a proposed outcome, from before this behaviour, are
left alone.

Turning the flag off restores the two-choice card
(`Accept: leave out of this PR` / `Fix in this PR`), stops storing proposed
outcomes, drops the review requirement and releases the merge hold. Cards
already stored keep the choices they were raised with.

## What review needs

Coordinator review of a held item runs only when **both** of these are true:

1. The `background_coordinator` feature flag is **on**. It is **off by
   default**. Turning it off is also the kill switch: active gatekeeper
   events fail open, but a `deferred_scope` fail-open does **not** release
   the hold and does **not** file a question card.
2. The originating item has a bound pull request. The review prompt is the
   origin PR body and diff summary; without a URL the coordinator has
   nothing to inspect.

If either is missing, no review event is created. The follow-up stays in
Backlog with autostart off. Enabling `background_coordinator` after a PR
exists is what starts review.

## Visibility when review cannot run

The gatekeeper timeout sweep (every 15 seconds) still looks at held items
even when the coordinator is off. It files **one**
`deferred_scope_review_stalled` attention on the follow-up, and the item
stays held, when:

- The origin finished (`done` or `archived`) without a pull request
  (immediate).
- The hold has had no review event for the coordinator queue bound (15
  minutes). Typical causes: the coordinator flag is off, or the origin
  still has no pull request.
- Review has failed eight times in a row (usually because the origin PR
  could not be read). Automatic retries then stop.

A later successful review enqueue or verdict clears that attention. There is
no owner override command that records a verdict without going through
review or a RAISE question.

## What to do

- To have the coordinator triage held remainders, turn `background_coordinator`
  on and make sure the origin has a pull request.
- To schedule or drop a saved `later` item, answer its card.
- For a held historical follow-up: turn autostart on after a KEEP verdict,
  archive it after a REJECT verdict, or answer No on a RAISE question.
