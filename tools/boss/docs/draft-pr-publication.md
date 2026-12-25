# Draft PRs: opened by a run, published by the engine

A run that creates a PR opens it as a draft. The engine marks it ready for review once the work has been delivered and the required checks pass, so a PR does not look ready while its run is still working on it.

The `worker_pr_draft_publication` feature flag (default on) controls creation only. Turning it off makes new PRs normal ones again; drafts the engine already opened are still published.

## Creation

`boss pr status` tells the run whether to create a draft (`create_draft`), and `cube pr create` applies it. No worker instruction is needed for it. The engine records an intent when it asks a run with no PR for a draft, and ownership when Cube reports `draft true`. If that report is lost, the merge poller adopts the draft from the intent. A draft the engine never asked for is never adopted.

Only creation reads the policy. A run that pushes to an existing PR leaves its draft state alone. If GitHub says the repository does not support drafts, Cube opens a normal PR.

With the `default_pr_draft_mode` setting on, the draft is recorded as manual: a person publishes it and the engine does not.

## Publication

Each merge poller pass publishes every watched draft whose conditions hold, using the observations the pass already made. No separate loop runs. A draft is published when all of these are true:

- The newest run that could push to the PR completed with its work delivered, and no such run is queued, waiting on a dependency or running. A newer run that failed or was cancelled withdraws an earlier delivery. If runs are not asked to declare delivery, a completed run counts.
- The PR head is the head that delivery was accepted for.
- Every required check on that head passed, or the base branch requires none.

The delivered head is the one Cube reported to that run when it published, or failing that the head GitHub showed when the run declared delivery. When the engine itself moves that head (for example a mechanical conflict rebase), delivery carries forward to the pushed head. If a mechanical rebase is halted for deletion sign-off, its pushed head is recorded and delivery carries forward when a person moves the card back to Review. A head pushed by hand is never adopted: the draft stays, the item says so, and pressing Merge accepts that head.

The order does not matter: a delivery declared before checks finish is published when they pass. State is stored in the database, so an engine restart changes nothing.

Publishing one PR costs one GraphQL query (head and base), two REST reads (branch rules and protection) and one `markPullRequestReadyForReview` mutation. A draft waiting on a run or a check costs nothing beyond its normal probe. When the required checks cannot be proven, the reads are repeated at most every 5 minutes. The reads are bounded to 60 seconds and the mutation to 120.

Repeating a publication is safe. A PR observed as not a draft is recorded as published without any call.

## Failures

Failed reads and failed mutations are handled alike. A rate limit, timeout or other transient error is retried with backoff, up to 8 attempts per delivered head. A refusal from GitHub is retried up to 3 attempts. After that the engine stops until a new head is delivered, or until a person presses Merge again.

When nothing will publish a draft without something else happening, the work item shows **Pull request is still a draft** with the reason: the run stopped before declaring delivery, the latest commit was not delivered by a run, required checks failed with no run working on a fix, GitHub does not show that every required check passed, GitHub did not describe the PR well enough to publish it, or GitHub kept refusing. The item clears once that changes.

## Merging a draft

Pressing Merge on a draft the engine will publish is not an error. The request is kept: a direct merge waits as an ordinary [merge intent](merge-intent.md) and a Trunk submission is parked, and both continue after publication. If the head changes before then, the existing rules for a changed head apply. A manual draft is still refused.

## History

`task_status_audit` records when the engine opened the draft and when it was published. Nothing is backfilled for older PRs.
