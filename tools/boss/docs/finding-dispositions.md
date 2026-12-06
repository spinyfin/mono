# Rejected review findings

A revision worker that has checkable evidence a review finding is wrong can say so instead of building the change: `boss propose finding-disposition --finding <id> --disposition rejected_premise|not_reproducible|already_handled --evidence "<text>"`. The engine stores each rejection in `pr_review_finding_dispositions` (work item, PR, review round, finding id, severity, reviewer sources, disposition, evidence). This page covers what the engine does with those rows afterwards.

## Resolutions: a finding that asks for a recorded disposition

Some findings are not satisfied by a code change but by a recorded scope disposition: typically a `deferred_scope` or brief-conformance finding that says the gap is acceptable once it is recorded as handled elsewhere or intentionally deferred. The review supervisor says so in structured fields, not prose: `required_resolution: "scope_disposition"` and a `resolution_rationale` stating what the record must say. The engine renders them into the revision description as `**Required resolution:**` and `**Resolution rationale:**` lines under the finding header, and reads them back from there (`parse_revision_findings`).

For such a finding the worker records `boss propose finding-disposition --finding <id> --disposition scope_disposition --evidence "<text>"`. That is a **resolution, not a rejection** (`FindingDisposition::is_rejection` is false):

- It never counts toward the rejection majority threshold. Every scope disposition is marked `triggered_confirmation` and needs the owner's decision before `delivered` is accepted. Needs Attention shows the finding, severity and evidence with “Confirm: accept the scope disposition” and “Reject: fix the finding in this PR”. Confirm allows a running revision to finish with the disposition and restores an already-delivered revision to review; Reject resumes the revision to fix the finding. Existing unanswered scope dispositions are reconciled into the same decision flow only for the latest revision in an idle family, including rows recorded before confirmation was required. Older revision rows remain historical.
- It is accepted only for a finding whose description lists `Required resolution: scope_disposition`; for any other finding the proposal is refused. A finding without the structured field still has to be fixed or rejected, and a rejection of it (including `already_handled`) goes through the owner gate below unchanged.
- The evidence must be checkable, like any disposition, **and** must cite the PR, commit, or `file:line` named in the finding's resolution rationale. Checkable evidence that is unrelated to or contradicts that rationale is refused, so a real disagreement stays on the rejection path (and the owner gate).
- The next review round is shown the required rationale beside the worker's evidence and asked to confirm they match. It must not raise the finding again without new evidence when they do; the engine holds back a re-raise that has no labelled `New evidence:` line whatever its severity.
- `boss report findings` leaves resolutions out of rejection counts and rates; they remain in `rows`.

## What shows where

- **The work item.** `boss task show <id>` lists the item's recorded dispositions with the evidence and how the owner ruled (`finding_dispositions` in `--json`). Rejections print under `Rejected review findings:`; a recorded scope disposition prints under `Findings resolved by a recorded scope disposition:` (or `Recorded review findings:` when both kinds are present). When run on a PR's chain-root task or chore, it includes dispositions recorded on that item's revisions (`include_chain_revisions: true`). Work-item-scoped disposition reads are allowed on worker-tier connections, and `task show` warns to stderr and continues with an empty list if the read fails.
- **The next review round.** The review brief packet (`ReviewBriefPacket::rejected_findings`, assembled by `WorkDb::rejected_findings_for_review` for the chain root and every revision on it) puts the rejections and their evidence in front of every reviewer, including the post-merge reviewer. A reviewer may raise one again only with new evidence; repeating the finding is not new evidence. Rejections the owner overturned are listed separately and may be raised like any finding.

## The owner's decision

Owner answers bind to the PR URL, finding id and a stored snapshot of the finding's contents. Repeating a proposal in another run or review round preserves the original evidence, question and answer. A changed finding (including new evidence or a changed resolution rationale) needs a new decision; unrelated commits and reviewer ordering do not invalidate an answer. Existing dispositions receive snapshots during upgrade only when their finding id parses uniquely in the stored task description, and duplicate unanswered rows inherit an already recorded answer for the same PR and finding.

Legacy rows have no historical description: the upgrade uses the description present at upgrade time, which may differ from what the owner saw. Unparseable or ambiguous legacy findings keep a NULL snapshot and are excluded from automatic decision reuse and duplicate recovery.

Without a PR URL, decisions are reused only within the same work item. A different proposed disposition is refused; repeated proposals with the same disposition retain the evidence the owner saw and log that reuse.

Repeated proposals for the same PR and finding retain the original answer, so a restarted worker never re-raises a decided question. Submitting a confirmation question when no decision is owed is refused explicitly. A later delivery failure, such as unverifiable mergeability, does not reopen the finding decision.

Every scope disposition requires a decision, regardless of severity or count: “Confirm: accept the scope disposition” or “Reject: fix the finding in this PR”. A pending scope decision does not lower the rejection thresholds below. When both kinds require confirmation, the card names scope dispositions and rejected findings separately, and its choices explicitly accept or reject both sets. Scope decisions are excluded from the rejection confirmation and overturn-rate statistics.

The engine refuses completion until the required question is raised. A recovery sweep raises missing questions for the latest revision only, skips families with any live execution, and leaves historical rounds untouched. Confirm on a recovered delivered revision restores it to review without another worker run; Reject resumes it to fix the findings. Each recovery runs in its own transaction, and a failed recovery does not prevent stale-attention cleanup or recovery of other revisions.

A rejection (`rejected_premise`, `not_reproducible`, `already_handled`) is recorded without asking, except when a revision rejects **more than half of its non-overturned findings** or **any critical or high finding**. That marks uncovered rejections `triggered_confirmation`, and the owner is asked for all owed rejections together. Rejections already covered by an open or answered decision are left untouched, so a later high/critical or majority-crossing rejection (after Confirm or Overturn) triggers a fresh decision covering only the new uncovered rejections.

The question is an ordinary multiple-choice operator question (`Confirm: the rejections stand` / `Overturn: fix the rejected findings`), so it appears on the board's decision surface and answers like any other. While a decision is owed:

- The engine refuses `delivered`, `no-changes-needed`, bare `blocked`, or `blocked` with an unrelated question or mismatched choice labels (`finding_confirmation::refuse_unconfirmed_finish`), and puts the exact command in the refusal so the decision cannot be skipped and the owner's answer cannot be lost.
- If the worker ends without declaring done (a crash, reap, driver fatal exit, or nudge breaker), the engine builds and inserts the confirm/overturn `OperatorQuestion` itself, links it to every owed rejection, and parks the revision as `blocked: awaiting_operator_answer` so the decision still appears on the board.
- Answering restarts the revision with the recorded answer in its brief, and writes `confirmed` or `overturned` plus the time onto every rejection the question covers. An overturned rejection cannot be submitted again for the same finding.

## `boss report findings`

Reads the stored rows and the findings sent to revision workers (counted from non-deleted review revisions' descriptions created in the requested window) over a window: `--product`, `--since`, `--until`, `--severity`, `--disposition`, `--source`, `--json`.

- **Consistent cohort and distinct finding counts.** Both numerator and denominator select non-deleted revisions created in the window. Repeated proposals for the same `(work_item_id, review_round, finding_id)` are preserved in `rows` as history, while counts and rates count each distinct rejected finding once using its latest (canonical effective) disposition.
- **Rejection counts and rates** per product, severity, disposition and reviewer source. A rate divides distinct rejected findings by findings sent in the same cohort; for `by_disposition`, the denominator is total findings sent in the cohort, so each disposition's rate is its share of reviewed findings.
- **Owner decisions** raised, confirmed, overturned and pending, and the **overturn rate** (overturned over answered). Only decisions linked to an operator question (`confirmation_question_id IS NOT NULL`) count as raised or pending. A high overturn rate means workers are dodging work; a reviewer source with many confirmed rejections is producing bad findings.
