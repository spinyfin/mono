# CI continuation: delivering a PR before its CI finishes

A run that is opted in ends as soon as the engine confirms the PR head it published. The run, worker slot and workspace are released through the normal terminalization. The engine then waits for CI on its own, using the PR observations the merge poller already makes. There is no extra polling loop.

**This ships inert.** Nothing calls the opt-in yet, so no run takes this path until a launch treatment does.

## Opting a run in

Call `WorkDb::opt_in_ci_continuation(execution_id)` when the run is launched, and give that worker instructions to declare delivery without waiting for CI. The decision is stored per execution, so treatment eligibility belongs to the launch code and the state machine needs no change.

The kill switch is the engine feature flag `worker_ci_continuation` (default on). Off means no new hold is created, including for opted-in runs. Holds that already exist are still carried to completion, and a further delivery to a held PR keeps waiting.

## What is held

The hold records the PR, the producing execution and the GitHub-confirmed head. It works the same for an engine-owned draft, an ordinary PR and an already-published PR. While it is `waiting` or `failed`, the card stays `active`: the engine does not move it to `in_review`, admit an automated review or capture a review-guide source.

```mermaid
stateDiagram-v2
    [*] --> waiting: delivery accepted
    waiting --> failed: required check failed or cancelled
    failed --> waiting: rebuild or new head
    waiting --> satisfied: passed, review owed
    waiting --> released: passed, no review owed
    satisfied --> released: review admitted
```

## Outcomes

- **Passed**, or the base branch requires no checks: the hold is released, the card moves to `in_review` and any owed review is admitted.
- **Failed or cancelled:** the existing CI watch handles it, with infrastructure and flaky classification and rebuilds first, then a CI-fix revision under the usual attempt limits.
- **New push or rebase:** success on the old head no longer counts. A head written by a later run that has not delivered is not adopted.
- **Nothing settles for two hours and no run is working on the PR** (CI never started, checks missing, probes failing): an attention item of kind `pr_ci_continuation_stalled` asks a person to look. It clears by itself once the head or its state changes.
- **A person moves or closes the card:** the hold is dropped.
- **The card is parked:** the hold is left as it is until the card is un-parked. A merged or closed PR is still recorded.

## Diagnosing a passing head that remains held

`CI continuation held` records the PR URL, observed and accepted heads, owning card, delivering revision and run, check completeness, individual check results, required contexts, and the release decision. The card's passing CI indicator alone does not prove that the publication evaluator had a complete probe and the full required context set.

The reason distinguishes absent or failed probes, missing node identity, incomplete checks, a changed head during the required-context lookup, failed or timed-out reads, and a cancelled evaluation. When the required checks pass, the transactional refusal identifies an inactive card, an unfinished writer, or a later writer that has not delivered the observed head. Missing or already-released holds are identified too. `draft publication waiting reason changed` records the separate draft-publication gate and its producer history when its stored reason changes.

Continuation diagnostics emit once per live head and reason, shared across full and targeted passes. An engine restart emits fresh evidence; memory for finished holds and superseded heads is discarded. These diagnostics do not release a hold, change the stall deadline, or replace the review owed after CI passes.
