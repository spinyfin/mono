# Rejected review findings

A revision worker that has checkable evidence a review finding is wrong can say so instead of building the change: `boss propose finding-disposition --finding <id> --disposition rejected_premise|not_reproducible|already_handled --evidence "<text>"`. The engine stores each rejection in `pr_review_finding_dispositions` (work item, PR, review round, finding id, severity, reviewer sources, disposition, evidence). This page covers what the engine does with those rows afterwards.

## What shows where

- **The work item.** `boss task show <id>` lists the item's rejections with the evidence and how the owner ruled (`finding_dispositions` in `--json`).
- **The next review round.** The review brief packet (`ReviewBriefPacket::rejected_findings`, assembled by `WorkDb::rejected_findings_for_review` for the chain root and every revision on it) puts the rejections and their evidence in front of every reviewer, including the post-merge reviewer. A reviewer may raise one again only with new evidence; repeating the finding is not new evidence. Rejections the owner overturned are listed separately and may be raised like any finding.

## The owner's decision

Rejections are recorded without asking, except when a revision rejects **more than half of its findings** or **any critical or high finding**. That marks the revision's rejections `triggered_confirmation`, and the owner is asked once, for all of them.

The question is an ordinary multiple-choice operator question (`Confirm: the rejections stand` / `Overturn: fix the rejected findings`), so it appears on the board's decision surface and answers like any other. The worker raises it with its own `blocked` declaration. While a decision is owed, the engine refuses a `delivered` or `no-changes-needed` declaration from that revision and puts the exact command in the refusal (`finding_confirmation::refuse_unconfirmed_finish`), so the decision cannot be skipped. Answering restarts the revision with the recorded answer in its brief, and writes `confirmed` or `overturned` plus the time onto every rejection the question covers. An overturned rejection cannot be submitted again for the same finding.

Limits worth knowing:

- One decision per revision. Rejections made after it was raised are recorded without asking again.
- A worker that ends its run without declaring done (a crash, a reap) never reaches the refusal, so no decision is raised for it.

## `boss report findings`

Reads the stored rows and the findings sent to revision workers (counted from the review revisions' descriptions) over a window: `--product`, `--since`, `--until`, `--severity`, `--disposition`, `--source`, `--json`.

- Rejection counts and rates per product, severity and reviewer source. A rate is rejected findings over findings sent in the same window. Disposition has no denominator: a disposition is only recorded for a rejected finding.
- Decisions raised, confirmed, overturned and pending, and the **overturn rate** (overturned over answered). A high overturn rate means workers are dodging work. A reviewer source with many confirmed rejections is producing bad findings.
