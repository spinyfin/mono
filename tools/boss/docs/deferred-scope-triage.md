# Deferred-scope triage

Live deferred-scope declarations (`boss propose deferred-scope`) require an
explicit `--category`:

- `--category later`: coherent, worker-executable work that can run in a later
  PR. The engine records a candidate in `candidate_tasks` (never a work item
  directly) and enqueues `candidate_review` (`Keep`, `Reject` with a closed-set
  reason, or `Raise` as a compact decision on the origin). When a `kept`
  deferral candidate is later accepted into a task, it still receives a
  `blocks` dependency on any unfinished origin PR chain root.
  Until candidate acceptance is available, an origin notice lists the
  remainders and explicitly says no task is scheduled. This notice appears
  even when background review is off, stays after KEEP, and clears when
  nothing remains pending. Choosing to fix a shared candidate in one PR
  removes only that PR chain's origins.
- `--category blocked`: work prevented by missing access, credentials,
  hardware/environment, an owner decision, or another external constraint.
  Requires `--blocker-kind` and `--unblock`. The engine records an
  `origin_gaps` row (and one compact decision request on the origin for
  `owner-decision` blockers) without creating any work item, candidate, or
  execution.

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
- To schedule a KEEP item later, turn autostart on after the verdict.
- To drop an item that should not run, archive it after a REJECT verdict, or
  answer No on a RAISE question.
