# Human attention: reach the owner with few asks, and settle the rest

- **Date:** 2026-12-09. Revised 2026-12-14 and 2026-12-17.
- **Status:** Design for review. This document changes no behaviour. No new implementation row is filed until the repo owner has reviewed it.
- **Requested by:** the repo owner on 2026-12-09; re-scoped by the repo owner on 2026-12-15.
- **Baseline:** origin `main` at `991b6392f9d910903031cedaf4e773cd77d6a66b` and the engine's attention report of 2026-12-17.
- **Scope:** `tools/boss/protocol`, `tools/boss/engine`, `tools/boss/cli`, `tools/boss/app-macos`.
- **Related designs:** [Attentions](attentions.md), [Notification dedup scoring](notification-dedup-scoring.md), [Needs Attention](needs-attention-blocked-workers-ask-the-operator-a-typed-question-on-the-kanban.md), [Background coordinator gatekeeper](background-coordinator-gatekeeper-for-worker-questions.md), [Auto-merge intent for low-risk PRs](auto-merge-intent-for-low-risk-prs.md), [Dispatch halt state vs attention items](dispatch-halt-state-vs-attention-items.md), [Task persistence, parking and autonomous progression](task-persistence-parking-and-autonomous-progression.md), [Worker escalation that reaches the human](worker-escalation-that-reaches-the-human-without-killing-the-run.md), [Comments in the markdown viewer](comments-in-markdown-viewer.md), [Auto-populate project tasks](auto-populate-project-tasks-on-design-pr-merge.md), [Navigator work view](navigator-work-view.md).
- **Related contracts:** [Attention report](../attention-report.md), [Attention lifecycle](../attention-lifecycle.md), [Owner answers](../owner-answers.md), [Merge intent](../merge-intent.md), [Coordinator session handoff](../coordinator-session-handoff.md), [Finding dispositions](../finding-dispositions.md).
- **Vocabulary:** "The owner" is the person the code calls the operator. "The background coordinator" is the unattended gatekeeper coordinator; older task names call it the background reviewer. "The interactive coordinator" is the coordinator session the owner chats with. "An ask" is anything that needs the owner to decide or act: a card question, a merge approval, a document question, or a fleet emergency. It is not the existing `boss decision` command, which records standing product rulings.

The goal of this project is that Boss runs by itself and pulls the owner in only when needed, with requests that are short, clear and answerable in place; that stale requests go away on their own; and that follow-ups are never lost. Boss misses that goal today in two ways that the earlier versions of this design did not address. It cannot say whether the owner has seen an ask, because nothing records it. And it asks a lot: 16 card questions a day, plus a merge approval for most of about 78 merged pull requests a day. This version is built around those two facts. Everything else is in support of them.

## Revision — 2026-12-17: rebuilt around reach and load

On 2026-12-15 the repo owner judged that the project had drifted: it was polishing the attention machinery instead of solving the problem it was opened for. The review behind that judgement found four things, and all four hold up against the current code and numbers.

- **The design answered the wrong question.** It asked "what is allowed to ask, and who is responsible when an ask is stale?". Two thirds of the rows hardened wording, templates, premises and popovers on a surface where 92% of questions were already answered.
- **Nothing measured reach or load.** No record exists of when the owner sees an ask, and no number adds up what reaches the owner across all surfaces.
- **The one surface the owner reads was left out.** The interactive coordinator chat was excluded for everything except three fleet emergencies.
- **New quiet places were added.** A Candidates tray with no badge and no notification, and a health pane inside the Gatekeeper Digest window, both repeat what went wrong with the Notifications window.

What changes in this version:

| Area           | Before                                            | Now                                                                                                                      |
| -------------- | ------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| Core question  | What may ask, and who withdraws it                | Did the owner see it in time, and should Boss have settled it instead ([sections 1 to 5](#1-reach))                      |
| Surfaces       | Board card first; chat only for three emergencies | One feed of asks, shown in the coordinator chat panel, the session-start brief, system notifications and the card        |
| Volume         | Measured, with no target                          | Targets per day across all surfaces, including merges, with an alarm                                                     |
| Urgency        | One notification per question, all alike          | Two lanes set by the engine: needs you now, and can wait                                                                 |
| Authority      | The human-only list was a fixed input             | The list is still the owner's. Section 3 proposes changes for the owner to accept or refuse, each with a safety argument |
| Holding places | Tray and pane the owner had to go and look at     | Every holding place has a deadline and a default outcome that Boss carries out                                           |
| Measures       | Answer rate on cards                              | Asks per day, time to seen, time to answer, share settled by Boss, stale before seen                                     |
| Plan           | 41 rows, mostly contract and lifecycle            | 17 keep, 12 change, 7 cancel, 5 defer, and 14 new rows. The active plan has 29 rows                                      |
| Flags          | Dark launches with a study before each            | Every switch defaults on, as an emergency off switch                                                                     |

The decisions the repo owner approved on 2026-12-14 all stand. They are restated in the next section, and the sections they refer to keep their numbers.

### Verification against current main

Every file and line below was checked at `991b6392f9d910903031cedaf4e773cd77d6a66b`. Most line numbers in the 2026-12-14 version had moved.

| Fact this design relies on                                                                                                                                                                                                               | Where                                                                                                                                                                    |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| The human-only list, and the rule that only a blocking prerequisite or a Boss bug may start automatically                                                                                                                                | `engine/core/src/bg_coordinator/environment.rs:368-373`                                                                                                                  |
| The background coordinator is told not to use START for candidates                                                                                                                                                                       | `engine/core/src/bg_coordinator/environment.rs:203-213`                                                                                                                  |
| Owner Yes on a candidate Raise card already creates the task in one step, behind `candidate_decisions` (default on)                                                                                                                      | `engine/work-db/src/candidate_review.rs:584`, `candidate_decisions.rs:69`, `:172`                                                                                        |
| Owner Yes on a deferred-scope Raise sets the existing task running without the shared transaction                                                                                                                                        | `engine/work-db/src/deferred_scope_triage.rs:544`; START, KEEP, REJECT and RAISE at `:592`                                                                               |
| A stalled candidate review or deferred-scope review still files an owner attention                                                                                                                                                       | `engine/work-db/src/candidate_review.rs:225`, `deferred_scope_triage.rs:383`                                                                                             |
| An origin-gap decision is still inserted as an open question with no coordinator review                                                                                                                                                  | `engine/work-db/src/origin_gaps.rs:177`                                                                                                                                  |
| The follow-up triage path that creates tasks, and the paced drain that feeds it                                                                                                                                                          | `engine/work-db/src/attentions.rs:1338`, `gatekeeper_resolution.rs:1126`, `gatekeeper.rs:2227`                                                                           |
| A design cannot complete without a stored plan that the coordinator has reviewed                                                                                                                                                         | `engine/work-db/src/project_plans.rs:229`, `:241`, `:1135`, `:1893`                                                                                                      |
| One engine decision already goes to the coordinator first: what to do when a worker declares that it could not finish. The coordinator may run it again once, park it, or pass it on (mono#5126, switch `declared_incomplete_decisions`) | `engine/core/src/bg_coordinator/environment.rs`, `engine/work-db/src/declared_incomplete.rs`                                                                             |
| The other engine-written questions go straight to the owner                                                                                                                                                                              | `engine/work-db/src/progression/progression_ladder.rs:1001`, `review/review_scope_gate.rs:699`, `merge/merge_intent_decision.rs:431`, `deferred_scope_owner_gate.rs:886` |
| Existing card checks to reuse                                                                                                                                                                                                            | `protocol/src/types/gatekeeper.rs:420` (`validate_gatekeeper_card`), `protocol/src/types/gatekeeper_card_effects.rs`                                                     |
| The shared condition registry, which now includes `CiStalled`                                                                                                                                                                            | `protocol/src/health_wire.rs:110`, `engine/app/src/app/conditions.rs:676`, `:735`                                                                                        |
| The owner notification feed lists only blocked tasks, candidates and origin gaps, and is dropped if no app is listening                                                                                                                  | `engine/app/src/app/decision_notifications.rs`                                                                                                                           |
| A question is re-notified after three days                                                                                                                                                                                               | `engine/storage-values/src/progression.rs:183`                                                                                                                           |
| The session-start brief has no list of open asks                                                                                                                                                                                         | `engine/core/src/coordinator_handoff.rs:516`; the untrusted-text fence it uses is at `:432`                                                                              |
| An engine prompt to the chat costs a model turn and proves only that the coordinator received it                                                                                                                                         | `engine/coordinator-chat/src/service.rs:547`                                                                                                                             |
| Nothing records that the owner has seen anything                                                                                                                                                                                         | No such table, column or wire request exists in `engine/work-db`, `protocol` or `app-macos`                                                                              |

Paths in this document are relative to `tools/boss` unless they start at the repository root.

## Decisions approved on 2026-12-14

The first revision matched the design to the background coordinator as built. The repo owner approved these decisions, and they are unchanged.

- **A. Who decides candidates.** The background coordinator decides first. The owner sees what it raises, and can inspect everything in the Candidates tray. The owner's accept, reject or restore is final and overrides any coordinator verdict, including for deferred scope. Origin-chain edges are kept.
- **B. One meaning for Raise.** The owner's Yes on any card the coordinator raises performs the action, through one shared candidate-to-task transaction. There is no second decision.
- **C. Follow-up triage Accept and Forward retire** once candidates are on, and the backlog conversion is coordinated with the coordinator's follow-up drain.
- **D. One Start policy.** Deferred-scope START and candidate Start share one eligibility rule and one recursion guard. The guard covers every path by which the coordinator creates a task.
- **E. No release gate after plan approval.** The coordinator reviews the stored plan before a design completes. Running a failed plan again is an engine or coordinator action and never an owner request.
- **F. Smaller points.** Origin-gap decisions go through the coordinator. A stalled review leaves the work in the tray, marked unreviewed, and files no owner attention. Fleet and CI-stall alerts use the existing condition registry. Measurement covers the coordinator's own filtering.

Two of these are already partly live on main. Decision B holds for candidates through `candidate_decisions`, which also supplies the final owner authority of decision A, so the separate `candidate_owner_authority` flag named in the first revision is not needed. The `CiStalled` condition and its detector exist (mono#4993).

## Verdict

1. **An ask counts only when the owner has seen it.** The engine records when each ask became visible to the owner, when it was seen, and when it was answered. Getting it seen is Boss's job.
2. **One feed, shown where the owner already looks.** The engine serves a single list of everything that needs the owner, from every store. The app pins it at the top of the interactive coordinator chat. Each new coordinator session opens with it. The card stays the place with full context.
3. **Two lanes.** The engine marks each ask "needs you now" or "can wait". By default the owner sees and is interrupted by only the first. The second is one line, presented once a day.
4. **Few asks, and a number to hold Boss to.** The proposed target is at most 50 asks a day of every kind without any new authority, and at most 25 if the owner accepts the delegations proposed here. Today it is up to 94.
5. **Boss settles more, on evidence.** Questions the engine writes go to the background coordinator first, which they skip today. A kind of decision can be handed to the coordinator only by the owner, only after the record shows the owner nearly always takes the recommendation, and it can be taken back with one switch.
6. **Nothing is held quietly.** Every place that holds something for the owner has a deadline and a default outcome that Boss carries out when it passes. Being listed somewhere is not enough.
7. **Success is measured against the goal:** asks per day, time to seen, time to answer, the share Boss settled, and asks that went stale before the owner saw them.

## The contested property

The contested property is **whether an ask reaches the owner in time, and whether it needed to reach the owner at all**.

> An ask is delivered when the owner has seen it, not when it has been stored or listed. Until then it is Boss's problem. Boss may bring an ask to the owner only if neither the engine nor the background coordinator is able and allowed to settle it.

Five invariants follow.

- **Stored is not delivered.** An ask that is open and unseen past its lane's limit is a fault in Boss, and it is reported as one. The owner is never at fault for not having looked.
- **One list, many views.** Every surface renders the same engine feed. No surface keeps its own list, and answering in one place clears it in all of them.
- **The coordinator looks first.** Every ask that contains a judgement passes the background coordinator before the owner sees it, whoever wrote it: a worker, a reviewer or the engine. The exceptions are the merge approval itself and conditions the engine verifies, which contain nothing for the coordinator to judge.
- **Holding something has a deadline.** A holding place without a date and a default outcome is not allowed.
- **Targets are alarms, never caps.** Going over a target is a defect to fix at its source. It never hides, delays or drops an ask. This keeps the rule set by [Task persistence](task-persistence-parking-and-autonomous-progression.md), where `expected_questions_per_week` already works this way.

The rules the first version was built on still hold as support: an ask is a typed decision about a named subject, and the engine withdraws it when its reason goes away.

## Problem and findings

Figures are from `boss report attention` on 2026-12-17 (seven days ending that morning) unless stated. That report is read-only and anyone can run it again.

### How much reaches the owner

| What reaches the owner                  | Last 7 days | Per day | Source                                                                           |
| --------------------------------------- | ----------: | ------: | -------------------------------------------------------------------------------- |
| Card questions opened                   |         114 |    16.3 | Attention report                                                                 |
| Pull requests merged in this repository |         547 |      78 | GitHub search, 2026-12-10 to 2026-12-16                                          |
| **Combined, upper bound**               |     **661** |  **94** | Not every merge is proven to be an owner press; one press can outlive CI repairs |
| Design-document questions               | not counted |       – | Three groups are open and nothing counts them as load                            |
| Follow-up groups filed in Notifications | not counted |       – | Listed where the owner does not look; 249 are open                               |

Merging is human-only, so it is by far the largest thing Boss asks of the owner, and the earlier versions of this design did not mention it.

### Where card questions come from

| Written by                                    |  Opened | Answered | Withdrawn | Dismissed | Median time to answer | 90th percentile |
| --------------------------------------------- | ------: | -------: | --------: | --------: | --------------------- | --------------- |
| A worker, unfiltered                          |       0 |        0 |         0 |         0 | –                     | –               |
| Worker text rewritten by the coordinator      |      41 |       35 |         4 |         2 | 1h 21m                | 16h 21m         |
| Raised by the coordinator                     |      33 |       20 |        11 |         2 | 4m                    | 1h 18m          |
| Passed through because the coordinator failed |       1 |        0 |         1 |         0 | –                     | –               |
| The engine                                    |      26 |       23 |         3 |         0 | 48m                   | 17h 20m         |
| Worker or engine, not separable in old rows   |      13 |        7 |         6 |         0 | 38m                   | 19h 34m         |
| **All**                                       | **114** |   **85** |    **25** |     **4** | **34m**               | **13h 34m**     |

Three things stand out.

- **The coordinator's filter works for workers.** No worker question reached the owner without passing it.
- **The engine skips the filter.** Between 26 and 39 cards, 23% to 34% of the total, were written by the engine and went straight to the owner. One kind now goes to the coordinator first (mono#5126, merged as this revision was written). These figures are from before that.
- **One card in five was pointless.** 25 of the 114 (22%) were withdrawn before anyone answered. The reason to ask had gone.

### What the coordinator already settles

| Trigger                   | Reviewed | Settled by the coordinator | Passed to the owner | Failed open |
| ------------------------- | -------: | -------------------------: | ------------------: | ----------: |
| Worker question           |       83 |                   41 (49%) |                  41 |           1 |
| Worker declared blocked   |       80 |                   43 (54%) |                  25 |           2 |
| Request for more effort   |       39 |                   31 (79%) |                   3 |           4 |
| Ambiguous or exhausted CI |       21 |                   20 (95%) |                   0 |           1 |
| Follow-up proposals       |       86 |                   65 (76%) |                   1 |           0 |
| Deferred scope            |       16 |                  16 (100%) |                   0 |           0 |
| Candidate                 |       19 |                   16 (84%) |                   0 |           0 |
| Project plan              |       38 |                   33 (87%) |                   4 |           0 |
| Live blocker report       |        1 |                          0 |                   0 |           0 |
| **All**                   |  **383** |              **265 (69%)** |              **74** |       **8** |

The remaining 36 were overtaken by a newer event or an owner action. Set against the 114 cards that reached the owner, Boss settled 265 of 379, or **about 70%**.

Failing open is no longer a big source of load. It was 8 of 383 in the last week. The all-time rate of 37% comes almost entirely from one early episode in which 237 follow-up reviews timed out.

### How an ask reaches the owner, and where that breaks

- **One notification, then three days of silence.** The app posts one system notification for each new question, all with the same weight. The engine's reminder comes after three days (`engine/storage-values/src/progression.rs:183`).
- **Only if the app is listening.** The feed is published to connected subscribers and dropped otherwise. Nothing records whether it was delivered.
- **Only some asks.** The feed covers blocked tasks, candidates and origin gaps. It leaves out questions on work that cannot be parked, design-document questions, merge-ready pull requests and fleet conditions.
- **Not where the owner is.** The surface the owner demonstrably uses is the interactive coordinator chat. Neither that chat nor the brief that opens each session says what is waiting.
- **Nobody knows whether it was seen.** "Median time to answer" mixes two different delays: how long the ask sat unseen, and how long the decision took. Only Boss can fix the first one.

### Where things go quiet

| Holding place                     | What sits there now                                     | What makes it surface |
| --------------------------------- | ------------------------------------------------------- | --------------------- |
| Attention groups in Notifications | 249 open; 247 older than 7 days, 124 older than 30 days | Nothing               |
| Engine signals                    | 25,556 open; 22,144 older than 7 days; 37 stale kinds   | Nothing               |
| Tasks created by automations      | 346 open; 59 not started after 14 days                  | Nothing               |
| Design-document questions         | 3 open groups                                           | Nothing               |
| Candidates (planned tray)         | Kept proposals                                          | Nothing, as designed  |
| Attention health (planned pane)   | The numbers in this section                             | Nothing, as designed  |

The signal count is fleet-wide. The 306 quoted in the first version was for a subset of tasks, so the two must not be read as growth.

Attention groups also show why listing is not enough. Of the 714 groups ever closed, 86 (12%) led to anything. Once the coordinator began deciding them, 35 of the 69 closed in the last week did.

### Findings from the first version that still hold

- The three stores hold different things. Card questions block work, follow-ups block nothing, and most engine signals are records. One list with one badge gives them equal weight.
- Engine signals pile up because many kinds have no code that clears them. mono#5051 fixes the three kinds that dominated the first inventory.
- Dismissing a card leaves its task blocked, and nothing reads the owner's note.
- A question from a task that cannot be parked is stored as withdrawn and shows only in Notifications.

## Goals

1. **Reach.** The owner sees every ask that needs them now within minutes while they are at the machine, and every other ask within a day.
2. **Load.** The owner gets few asks, counted across every surface, against a target that Boss is responsible for meeting.
3. **Autonomy.** Boss settles everything it is able and allowed to settle, and the owner can widen what it is allowed to settle, kind by kind, on evidence.
4. **Priority.** What needs the owner now is separate from what can wait, and only the first interrupts.
5. **Nothing lost.** Everything held for later has a date and a default outcome that Boss carries out.
6. **Asks worth answering.** Each ask is short, says what each choice does, recommends one, and opens the exact thing to look at.
7. **Numbers that show whether this works**, taken from the goal and not from the existing card surface.

## Non-goals

- **Deciding for the owner what may be delegated.** This document proposes. The human-only list in `engine/core/src/bg_coordinator/environment.rs:368-373` changes only when the owner accepts a proposal in [section 3](#3-load-and-autonomy).
- **Building low-risk automatic merging.** [Auto-merge intent for low-risk PRs](auto-merge-intent-for-low-risk-prs.md) already owns that. This design counts its effect and depends on it.
- **Automatic answers.** Time never answers an ask. It can move an ask to the urgent lane, and it can end a holding period for something that was never an ask.
- **Capping asks.** Targets raise an alarm. They never hide, delay or drop an ask.
- **Mirroring asks into GitHub comments.** That would create a place to answer that Boss cannot take back.
- **Reworking every engine signal.** Signals are the engine's records. They are not an owner surface ([section 4](#4-no-quiet-sinks)).
- **Deleting history.** Every closure records a reason, and rows are kept.
- **Re-opening historical deferred scope.** Existing deferred tasks keep their identity and their gates.

An outbound channel away from the Mac (phone, email or Slack) was a non-goal. It is now an open question for the owner, with a recommendation, because reach is the point of the project.

## Alternatives considered

### For reaching the owner

| Option                                                   | Verdict                         | Why                                                                                                                                                                                                                               |
| -------------------------------------------------------- | ------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Pin asks in the coordinator chat panel, drawn by the app | **Chosen, main surface**        | It is where the owner already is. The app draws it from engine data, so it costs no model turn, puts no worker text into the coordinator's context, and can record what was on screen. Answers are the owner's own button presses |
| List asks in the session-start brief                     | **Chosen, second surface**      | It costs nothing extra and lets the owner ask "what needs me?". It covers only the start of a session, and it reaches the coordinator first, so it cannot be the main route                                                       |
| Send each ask into the chat as an engine message         | Kept for fleet emergencies only | Each one costs a model turn and takes over the conversation. Delivery proves that the coordinator got it, not that the owner did. At 16 asks a day it would make the chat unreadable                                              |
| System notification for every ask                        | Narrowed to the urgent lane     | This is today's behaviour. With equal weight for everything, the urgent ones are lost among the rest                                                                                                                              |
| Improve the Notifications window                         | Rejected                        | It is a place to go and look. 247 of its 249 entries are more than a week old                                                                                                                                                     |
| A new "inbox" window                                     | Rejected                        | Same reason. The navigator's Attention slot already serves as an index                                                                                                                                                            |
| Phone, email or Slack                                    | Open; recommended "not yet"     | It helps only when the owner is away. Time to seen, split by active and away, will show how much that costs. It also sends project text to an outside service, which needs the owner's approval                                   |
| Let the background coordinator write to the chat         | Rejected again                  | It reads worker text, which is untrusted. A write path from there into the session that acts for the owner is a route from any worker to the owner's authority. The engine writes and delivers instead                            |

### For reducing load

| Option                                                    | Verdict                               | Why                                                                                                                                                 |
| --------------------------------------------------------- | ------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| Improve the wording of asks                               | Kept only as far as it is built       | 85 of the 89 asks that were answered or dismissed were answered. Better wording does not reduce how many there are                                  |
| A daily cap                                               | Rejected                              | It hides the problem by losing decisions                                                                                                            |
| Send engine-written asks through the coordinator          | **Chosen**                            | It needs no new authority. The coordinator settles half of the worker questions it sees, and the engine's cards skip it                             |
| Check that an ask is still needed just before it is shown | **Chosen**                            | One ask in five was withdrawn before it was answered                                                                                                |
| Approve several ready pull requests together              | **Chosen, subject to the owner**      | The owner still approves every one. It cuts presses on the largest source of load                                                                   |
| Give the coordinator wider authority at once              | Rejected                              | The human-only list is the owner's. Nothing today records how often the owner agrees with the recommendation, so there is no evidence to rest it on |
| Let the owner hand over one kind of decision at a time    | **Chosen as a mechanism, nothing on** | Each kind has its own evidence, daily limit and off switch                                                                                          |

### Kept from the first version

Follow-ups stay out of the task list, because a task row counts as open work everywhere and most suggestions are declined. They are candidates instead. Design-document questions do not become comment threads, because a thread has no choices and no bound answer. Attention groups are not repaired, because they mix things that block work with things that do not.

## The core design

Sections 1 to 5 answer the five questions this project exists to answer. Sections 6 to 18 are the mechanics that support them. Sections 11, 12, 13 and 15 keep their earlier numbers because the approved decisions refer to them.

```mermaid
flowchart LR
  W[Workers, reviewers, engine] --> C{Background coordinator}
  C -->|settles it| D[Done: one line in the daily summary]
  C -->|needs the owner| F[Feed of asks]
  M[Ready pull requests] --> F
  E[Verified fleet conditions] --> F
  F --> N[Needs you now]
  F --> L[Can wait]
  N --> S[Coordinator chat, notification, Dock badge]
  L --> B[One line, once a day]
  S --> R[Seen, then answered]
  B --> R
```

### 1. Reach

#### One feed

The engine serves one list of open asks, the **feed**. It is computed from the stores that exist today, so nothing moves and nothing is stored twice. Each entry has a stable id, the subject, the kind, the one-line question, the choices and the recommendation, what is waiting on it, its lane with the reason for it, and when it became visible, was first seen and was last announced.

The feed includes every open card question, whatever the status of its task; questions raised on candidates, origin gaps and plans; design-document questions; pull requests that are ready and need the owner's approval; and the conditions in [section 13](#13-fleet-and-ci-stall-alerts). It replaces the `work.decisions` snapshot, which covers only part of this.

The feed is a new crate, `engine/owner-asks`, holding the entry type, the lane rule and the batch rule as pure functions. `work-db` supplies the rows and `engine/app` publishes them. A command, `boss waiting`, prints the same list, so the interactive coordinator can answer "what needs me?" from the engine and not from memory.

#### Where each kind of ask appears

"Seen within" is a target. "While active" means the owner has used the app or written in the chat in the last ten minutes.

| Kind of ask                                                                      | Where it appears                                                                         | How the owner is told                                                      | Usual lane                                            | Seen within                          |
| -------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------- | -------------------------------------------------------------------------- | ----------------------------------------------------- | ------------------------------------ |
| Work has stopped across the fleet                                                | Chat panel, health banner                                                                | Notification at once, and an engine message to the interactive coordinator | Now                                                   | 15 minutes while active              |
| Something only the owner can do on an account or a machine: sign in, quota, disk | Chat panel, Window → CI & Host Health                                                    | Notification at once                                                       | Now if work is stopped, otherwise can wait            | 15 minutes while active, or 24 hours |
| A product or scope decision raised by the coordinator                            | Chat panel, and the card of the work it is about                                         | By lane                                                                    | Can wait, unless it meets a rule in section 2         | 24 hours                             |
| Security or check exception, including the file limit                            | Chat panel, and the card                                                                 | By lane                                                                    | Can wait, unless it meets a rule in section 2         | 24 hours                             |
| Park, archive or discard work                                                    | Chat panel, and the card                                                                 | By lane                                                                    | Can wait                                              | 24 hours                             |
| A plan question the coordinator could not settle                                 | Chat panel, and the design task's card                                                   | By lane                                                                    | Now if the project has nothing else to run            | 15 minutes while active, or 24 hours |
| Questions in a design document                                                   | Chat panel as one ask for the document, opening at the questions; the design task's card | By lane                                                                    | Can wait                                              | 24 hours                             |
| An unfinished chain or origin gap that needs a choice                            | Chat panel, and the card of the original work                                            | By lane                                                                    | Can wait                                              | 24 hours                             |
| A candidate the coordinator raised                                               | Chat panel, and the Candidates tray                                                      | By lane                                                                    | Can wait                                              | 24 hours                             |
| Feature flag, traffic share, dispatch pause or critical priority                 | Chat panel, and the card                                                                 | By lane                                                                    | Now if it is stopping work, otherwise can wait        | 15 minutes while active, or 24 hours |
| Merge approval                                                                   | Chat panel as one line, "Ready to merge: 6", opening the list; the card in Review        | Counted in the line; notification only in the urgent lane                  | Can wait, unless critical or holding up three or more | 24 hours                             |

#### The surfaces

1. **The coordinator chat panel is the main one.** A strip is pinned above the conversation. It shows each "now" ask as a complete card using the question component the board already has: the question, the choices with what each does, the recommendation, and a link to the exact thing to look at. Below that are two single lines, "4 can wait" and "Ready to merge: 6", which expand. When the feed is empty the strip is not shown. The app draws the strip from the feed. No model turn is used, worker text never enters the coordinator's context, and an answer goes through the same request as a press on the card, so it counts as the owner's own ([Owner answers](../owner-answers.md)).
2. **The session-start brief lists what is waiting.** The engine adds a section with the "now" asks in full and a count of the rest. Titles written by workers or the background coordinator go inside the fence the brief already uses for untrusted text. The coordinator is told to open with these and to use `boss waiting` when asked.
3. **System notifications and the Dock badge** are for the "now" lane only. The badge is the number of "now" asks. Pressing a notification opens the ask.
4. **The card, or the document, stays the place with full context.** Nothing is removed from the board.

The chat panel depends on `coordinator_native_chat`, which is on by default. If it is off, the brief, the notification and the card still carry everything.

#### When an ask counts as seen

| Moment    | Recorded when                                                                                                                                                                                                                                                                                          |
| --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Created   | The ask became visible to the owner. Time spent in coordinator review is reported separately and does not count                                                                                                                                                                                        |
| Announced | A notification was accepted by the system, the daily batch was shown, or a session brief carried it                                                                                                                                                                                                    |
| Seen      | The whole question was on screen in the front window for two seconds, or the owner pressed its notification, or answered it. A count such as "4 can wait" is not "seen". Neither is a mention by the coordinator, which is recorded as "mentioned", because the engine cannot tell whether it was read |
| Answered  | The answer was accepted                                                                                                                                                                                                                                                                                |

Each event is added to a table and never changed: the ask, the surface, the moment, and whether the owner was active. That gives time to seen and time to answer for each kind, lane and surface. For a pull request, "created" is the moment it became ready to merge.

An ask in the "now" lane that stays unseen for 15 minutes while the owner is active is announced once more. After an hour it is reported as a missed target. The record is never used to judge the owner; it is used to find surfaces that do not work.

### 2. Prioritisation

The engine sets the lane. A worker or the coordinator cannot simply claim that something is urgent.

**An ask needs the owner now when one of these is true:**

1. Work has stopped across the fleet, or an account or machine problem that only the owner can fix is stopping work.
2. A Critical item is stopped on it.
3. It holds up three or more other items, or its project has nothing else it can run.
4. It has a real deadline within the next six hours.
5. It could wait, but it has now held up work for 24 hours.

**Everything else can wait.** The background coordinator may move an ask up if it gives a reason, which is stored, shown with the ask, and counted. It cannot move one down.

| Lane          | In the chat panel     | Notification                                   | Dock badge  | When it is presented                                                                                        |
| ------------- | --------------------- | ---------------------------------------------- | ----------- | ----------------------------------------------------------------------------------------------------------- |
| Needs you now | A full card           | At once, grouped if several arrive in a minute | Counted     | Immediately. Repeated after 15 minutes if unseen while the owner is active, then every four hours           |
| Can wait      | One line with a count | None                                           | Not counted | Once a day, at the owner's first activity after a set hour (09:00 by default). Always open to look at early |

The daily batch is one screen: the asks that can wait, oldest first; how many pull requests are ready; and one line on what Boss decided by itself since the last batch, with a link to the details. Answering all, some or none is fine. What remains comes back the next day, or moves up under rule 5.

**What this costs.** An ask that can wait may now wait up to a day, where the median is 34 minutes today. That is the price of fewer interruptions. Rule 5 limits it, the owner can open the line at any time, and the report adds up the hours that work spent parked on the owner so the cost stays visible. If that total rises by more than a quarter over two weeks, the lanes need changing. The kill switch restores one notification for each ask.

### 3. Load and autonomy

#### Targets

An ask counts once, when it is first announced or seen on any surface. Presses to approve a merge count too.

| Per day                       | Today        | Stage 1: no new authority | Stage 2: if the owner accepts the delegations below |
| ----------------------------- | ------------ | ------------------------- | --------------------------------------------------- |
| Decisions                     | 16.3         | 10                        | 5                                                   |
| … of which need the owner now | not measured | 3                         | 2                                                   |
| Merge approvals (presses)     | up to 78     | 40                        | 20                                                  |
| **All asks**                  | **up to 94** | **50**                    | **25**                                              |

**How stage 1 is reached.**

- 39 cards a week are, or may be, written by the engine and skip the coordinator. Worker questions that go through it are settled about half the time. The same rate removes about 20.
- 25 cards a week are withdrawn before they are answered. Checking the reason again just before an ask is shown removes most of them. About five of these are also in the first group.
- That takes 114 down to about 74 a week, or 10.6 a day. The last step to 10 has to come from the coordinator raising fewer of the blocks that workers declare, where it now passes on 31%.
- Approving ready pull requests in groups halves the presses if the average group is two.

Stage 2 depends on the owner's decisions below and on the separate auto-merge project, so its numbers are an estimate.

**When a target is missed**, the report says so and the strip shows one line: "Boss asked 71 times yesterday; the target is 50. Biggest source: engine questions about scope." The background coordinator gets the same condition and may file a fix for the biggest source through its existing bug path. Nothing is held back.

#### Who settles each kind of ask

| Kind of ask                                                                                                                          | Evidence, last 7 days                          | Who settles it from now on                                                                                                                                            |
| ------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Worker questions                                                                                                                     | Coordinator settled 49%, passed on 49%         | Coordinator first, as today. Delegation by kind may widen what it settles                                                                                             |
| Blocks declared by workers                                                                                                           | Settled 54%, raised 31%                        | Coordinator first, as today. The report breaks raises down by reason, so the largest can be fixed at its source                                                       |
| Questions the engine writes: review scope, finding decisions, merge-intent holds, stuck-work choices, prerequisites, major deferrals | 26 to 39 cards, none of them reviewed          | **Change:** coordinator first. It answers what it is allowed to, and passes the rest on with a recommendation. The parts on the human-only list still go to the owner |
| A worker that declared it could not finish                                                                                           | Coordinator first since mono#5126; no data yet | Coordinator, as built. It may run the work again once or park it. This is the pattern for the row above                                                               |
| Requests for more effort                                                                                                             | Settled 79%; 4 timeouts                        | Coordinator. On a timeout the engine applies its existing automatic rule, and the owner is not asked                                                                  |
| Ambiguous or exhausted CI                                                                                                            | 20 of 21 settled, none passed on               | Coordinator. Never an ask                                                                                                                                             |
| Follow-up proposals                                                                                                                  | 65 of 86 settled, 1 raised                     | Coordinator, as candidates. Asked only if the coordinator raises one                                                                                                  |
| Deferred scope and candidates                                                                                                        | 32 of 35 settled, none raised                  | Coordinator. It may start small, well-evidenced work ([section 11](#11-follow-ups-as-candidates))                                                                     |
| Origin gaps                                                                                                                          | No sample yet                                  | **Change:** coordinator first                                                                                                                                         |
| Plan approval                                                                                                                        | 33 of 38 settled, 4 raised                     | Coordinator. Raises only a product choice                                                                                                                             |
| Releasing a plan's tasks, or running a failed plan again                                                                             | –                                              | Engine, then coordinator. Never an ask                                                                                                                                |
| Design-document questions                                                                                                            | 3 groups open in Notifications                 | **Change:** coordinator first, then one ask for each document                                                                                                         |
| Merge approval                                                                                                                       | Up to 78 a day                                 | Owner. Group approval now; the auto-merge project for low-risk pull requests later                                                                                    |
| Security and check exceptions, traffic share, critical priority, discarding unpublished work                                         | Not separable in the report                    | Owner                                                                                                                                                                 |
| Fleet-wide stops, accounts and machines                                                                                              | –                                              | Engine recovery first, then the owner                                                                                                                                 |

#### Handing over a kind of decision

The owner can delegate one kind of decision to the background coordinator. Nothing is delegated when this ships.

- **Only the owner can switch it on or off.** Coordinator sessions, interactive or background, are refused.
- **Evidence comes first.** The report shows, for each kind, how often the owner's answer matched the recommendation. A kind is offered for delegation after at least 30 owner answers, with at least 95% matching and none reversed within 14 days. The owner may still say no, or say yes earlier.
- **Every delegation has limits:** a daily maximum, a condition the engine checks itself, and an undo. At the maximum, the next case becomes an ordinary ask.
- **It is visible.** Each use is recorded as decided by the coordinator under that delegation, and appears in the daily batch.
- **It switches itself off** if the owner reverses two uses within seven days, and says so.

#### Proposals for the human-only list

These are for the owner to decide. The list stays as it is until they do.

| On the list today                | Proposal                                                                                                                                                        | Safety argument                                                                                                                                                                                                                       | Recommendation                                                   |
| -------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| Park work                        | The coordinator may park any item after two failed attempts with the same cause. It may already park work whose worker declared it could not finish (mono#5126) | Nothing is lost: the branch, the pull request and the history stay, and one press resumes it. At most five a day. Not for Critical items or items that others wait on                                                                 | **Yes**                                                          |
| Archive work                     | The coordinator may archive an item that the engine can prove is obsolete                                                                                       | The engine checks the proof: a merged pull request that delivers it, or a live duplicate. The row stays and the owner can restore it. At most five a day. Not if there are unpublished changes                                        | **Yes**                                                          |
| Lift a dispatch pause            | The coordinator may lift a pause that Boss itself set, once its cause has cleared                                                                               | The engine set it and can check that the cause is gone. A pause the owner set is never touched                                                                                                                                        | **Yes**                                                          |
| Merge                            | Low-risk pull requests merge without a press                                                                                                                    | Owned by [the auto-merge project](auto-merge-intent-for-low-risk-prs.md), with its own size, path, review and head checks. In its calibration over 983 pull requests, 22 (2.2%) passed every rule, and no merge path is qualified yet | **Yes, when that project is ready.** Its effect will be small    |
| Merge                            | Standing approval for all pull requests of a plan the owner approved                                                                                            | It could remove the most load, though nobody has measured how many merges belong to an approved plan. But plan approval says what to build, and not that the code is right. A bad merge reaches main before anyone looks              | **Not now.** Look again with three months of post-merge findings |
| Feature flags                    | The coordinator may switch off a default-on switch after a verified regression                                                                                  | Turning off a kill switch restores known behaviour. But tying a regression to one switch is a judgement, and the older behaviour is not always the safer one                                                                          | **Not yet.** Ask in the urgent lane with a recommendation        |
| Security and check exceptions    | No change                                                                                                                                                       | An exception is a change of policy, and the one asking is the one who gains                                                                                                                                                           | **Stay with the owner**                                          |
| Traffic share, critical priority | No change                                                                                                                                                       | Rare, and they express what the owner wants                                                                                                                                                                                           | **Stay with the owner**                                          |
| Discard unpublished work         | No change                                                                                                                                                       | It cannot be undone                                                                                                                                                                                                                   | **Stay with the owner**                                          |

#### Approving several pull requests at once

The "Ready to merge" line opens a list: title, size, review result and checks for each pull request. The owner can tick several and press once. The engine records a separate approval for each pull request at the exact head that was shown. One whose head has changed since is left out and reported. Pull requests with open findings, a check exception or a security flag cannot be ticked in the list and are approved one by one. After the press each one follows [Merge intent](../merge-intent.md) as if it had been pressed alone.

### 4. No quiet sinks

For everything Boss holds, this table says what happens if the owner never looks.

| Holding place                                      | Deadline                                                    | What Boss does when it passes                                                                  | When the owner hears about it                                                           |
| -------------------------------------------------- | ----------------------------------------------------------- | ---------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| Open asks                                          | By lane: 15 minutes while active, or 24 hours               | Announces again, moves "can wait" up when it holds up work, and reports a missed target        | Always                                                                                  |
| Kept candidates                                    | 14 days, then up to two renewals of 30 days                 | The coordinator decides again: start it, renew it with a reason, or let it lapse with a reason | In the daily batch: "Boss started 2 and dropped 5 suggestions". An ask if it raises one |
| Unreviewed candidates and deferred scope           | 48 hours                                                    | Retries the review. After that, one coordinator-health condition covers all of them            | Once, as one condition. Never item by item                                              |
| Follow-up groups in Notifications                  | Converted once, then gone                                   | Each becomes a candidate or is closed with a reason. The window is hidden                      | One line with the totals                                                                |
| Origin gaps                                        | 7 days                                                      | The coordinator looks again: settle it, raise it, or record why it still stands                | When it needs a choice                                                                  |
| Design-document questions                          | 24 hours to be seen; 21 days without activity on the design | The coordinator settles what it can. For an idle design, it proposes keeping or shelving it    | One ask for each document                                                               |
| Parked work                                        | 14 days                                                     | The coordinator resumes it, splits it, or proposes archiving it                                | When it needs a choice                                                                  |
| Tasks created by automations that have not started | 14 days                                                     | The coordinator starts, merges or archives them, as far as it is allowed                       | In the daily batch                                                                      |
| Engine signals                                     | None. They are records                                      | They clear by rule or with their item. A kind that needs the owner must enter the feed         | Never from here                                                                         |
| Attention health                                   | Checked every day                                           | A missed target becomes a condition, and the coordinator files a fix                           | One line in the strip, only when a target is missed                                     |
| Account and machine conditions                     | When automatic recovery ends                                | Enters the feed                                                                                | At once if it stops work                                                                |

One daily sweep enforces this. For each holding place it counts what is past its deadline. Anything overdue goes back to whoever is responsible for it, and if it is still overdue a day later the sweep raises one condition for that holding place. The target for overdue items is zero.

A new holding place has to declare its deadline, its default outcome and who carries it out, in code. The sweep works from those declarations, so a place without one cannot be added by accident.

### 5. Success metrics

| Measure                        | Definition                                                                                                                   | Today                                                             | Target                                                                                |
| ------------------------------ | ---------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------- | ------------------------------------------------------------------------------------- |
| **Asks per day**               | Asks first announced or seen that day, on every surface, with merge presses on their own line                                | 16.3 decisions, up to 78 merges                                   | 10 and 40, then 5 and 20                                                              |
| **Time to seen**               | From created to seen, by lane, with time while the owner was active and away kept apart                                      | Not measured                                                      | Now: 90% within 15 minutes while active. Can wait: 90% within 24 hours                |
| **Time to answer**             | From created to answered, and from seen to answered                                                                          | Median 34 minutes, 90th percentile 13.5 hours, from created       | Now: 90% within an hour while active. From seen to answered: median under two minutes |
| **Share settled by Boss**      | Decisions settled by the engine or the coordinator, out of those plus the ones that reached the owner. Merges are kept apart | About 70% (265 of 379)                                            | 80%, then 90%                                                                         |
| **Stale before seen**          | Asks withdrawn before the owner saw them, out of all that were announced                                                     | 22% withdrawn before an answer (25 of 114); "before seen" unknown | Under 5%                                                                              |
| **Overdue in a holding place** | Items past the deadline in section 4                                                                                         | 247 attention groups older than 7 days                            | 0                                                                                     |

Two guards keep these honest. If Boss settles more but gets it wrong, **owner reversals** rise; the limit is 5% of what the coordinator settled. There were 14 owner actions that overtook a coordinator review in the last week, and none of them overrode a candidate verdict. If batching makes work wait, **hours parked on the owner** rise, as described in section 2.

The targets fit together. At stage 1, Boss settles about 20 more a week and about 70 reach the owner: 285 of 355, or 80%. At stage 2 about 35 reach the owner: 320 of 355, or 90%. The answer rate on cards is no longer a headline number. It was 92% when this project was opened, and the problem was already there.

## Supporting mechanics

### 6. What may become an ask

| Class           | What it is                                                       | Where it lives                                                          | Does it ask?                         |
| --------------- | ---------------------------------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------ |
| Ask             | A decision only the owner can make, with something waiting on it | The feed, and its subject: a card, a document passage or a pull request | Yes                                  |
| State           | A condition the engine can describe, with a known remedy         | The card's status row, the project header, or Window → CI & Host Health | No, until the remedy needs the owner |
| Candidate       | Optional work nobody is waiting on                               | The Candidates tray, with a deadline                                    | No, unless the coordinator raises it |
| Record          | Something that happened                                          | With the thing that happened                                            | No                                   |
| Fleet emergency | A verified condition that stops work everywhere                  | The feed, in the urgent lane                                            | Yes                                  |

An ask must pass four tests: something concrete waits on it; the engine and the coordinator cannot settle it, or are not allowed to; it can be put as two to six choices with a recommendation; and the owner can open what it is about. Asking for a review of a whole pull request, reporting that something is unreachable, or filing a suggestion all fail.

### 7. What an ask contains, and how it is answered

mono#5028 adds the typed fields beside each question: subject, reason, what to look at, choices with consequences, recommendation, details, and who wrote it. It records what would be refused and refuses nothing. The feed needs the subject and the recommendation from it, and so does the evidence for delegation, so this row is kept.

The rest of the earlier contract work is cut back. `validate_gatekeeper_card` (`protocol/src/types/gatekeeper.rs:420`) and the check that an over-limit split names only effects that are wired up stay the only validators for cards the coordinator writes. There is no second validator, no template library and no enforcement flag. Candidate cards and origin-gap questions are written by agents, not by engine templates, and they pass the same validator. The text the coordinator passes on is the coordinator's responsibility, and the report shows which kinds take the owner longest to answer.

Every writer goes through one insert. That is where an ask gets its first reviewer, its lane inputs and its "created" time. The exact list of writers comes from the source, not from a hand-kept list.

Answers use the verbs that exist today. An answer on any surface closes the ask on all of them. "None of these" keeps its current effect; sending the owner's note back to whoever asked is deferred.

### 8. When an ask goes away

The engine withdraws an ask when its reason to exist has gone. It checks at two moments: **just before the ask is first shown or batched**, and in the existing five-minute reconcile sweep. The first is new, and it is what brings "stale before seen" down.

The conditions checked are the ones that account for most withdrawals: the work item is still open; the pull request is still open; the run that asked is still waiting; the failing check is still red on the current head; the prerequisite is still unmet; the finding has no disposition; the candidate decision or origin gap is still current; and the question is still in the document.

The earlier plan to withdraw inside every write path is cancelled. Those rows touched many writers to save at most five minutes, and a check just before the ask is shown gives the owner the same result. The existing rules that withdraw at once stay.

A wrong withdrawal would lose a decision. So each one records the condition that failed, nothing is deleted, the report lists them, and `request_premise_withdrawal` turns the behaviour off.

### 9. Engine signals are records

Engine signals are not an owner surface. mono#5051 makes the three largest kinds clear when their cause ends. Two rules cover the rest: a kind that needs the owner must publish to the feed, and a kind that needs nobody must clear with its item or by age. The deadline sweep reports kinds that do neither. There is no project to rework each of the registered kinds.

### 10. Design-document questions

The questions beside a design (`<doc>.attentions.json`) go to the background coordinator first, with the design and its project. It answers what the code, the project's goals or earlier rulings already settle, and records why. What is left becomes **one ask for the document**: "The design for X has 3 questions", listing each question with its choices and recommendation, and opening the document at the first one. The viewer sidebar shows that ask there, and answers it.

The sidebar needs work for this. It reads attention groups today (`DesignRendererView.swift`, `DesignRendererQuestionsPanel.swift`), so writing the questions to the card-question store alone would open a document with none. A card question also cannot hold them yet: a per-item question gives every item the same choices and takes no typed text. So one change comes before ingestion. It lets each item carry its own choices or take a typed answer, records which document an ask is about, and has the sidebar show that ask. A document with no such ask still shows its attention groups.

One ask for each document avoids reworking the rule that allows one open question per item. Placing questions in the margin and applying partial answers are deferred.

| What happens to the design                  | What happens to its questions                                                                     |
| ------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| Merged                                      | Closed as merged, and counted as unanswered                                                       |
| Closed without merging, deleted or archived | Withdrawn                                                                                         |
| Parked                                      | Hidden with it, and shown again when it resumes                                                   |
| No commit, comment or answer for 21 days    | The coordinator settles the rest if it can, or proposes keeping or shelving the design as one ask |

### 11. Follow-ups as candidates

Decisions A to D apply in full. Much of this is built: the store, the coordinator's review, the owner's accept, reject and restore, and project postmortem intake. What remains is starting good work without the owner, and making sure nothing sits.

**The coordinator decides first.** It keeps, starts, rejects or raises. Keep sets a date on which it has to decide again. Raise is an ask in the feed that says exactly what Yes will do.

**The owner's word is final.** Accept, reject and restore override any verdict and any lapse. A late coordinator result cannot overwrite them, because the transaction checks a decision generation. Owner rejection suppresses equivalent proposals for 90 days; restore lifts that.

**Yes means it is done.** Owner Accept, and Yes on a raised candidate, on raised deferred scope or on an old follow-up Forward card, all use the transaction in `candidate_decisions.rs:69`. It claims the source, creates or reuses the task, keeps every origin and chain edge, and closes the ask, all at once. A repeated answer makes one task. Deferred scope does not go through it yet (`deferred_scope_triage.rs:544`). A historical deferred task is reused and never created again.

**One Start policy.** `candidate_reviewer_start` is on by default and covers candidates and deferred scope. To start, an item must be trivial or small, must not be a project, must have no live duplicate, must belong to an active product, must state concrete evidence, and must pass the recursion guard. At most five start in a day for each product. Otherwise it is kept, with the failed check recorded. Each start appears in the daily batch, and the owner can stop it like any task. The earlier two-week study with nothing started is dropped, because the guard, the limit and the switch bound the risk, and waiting for the owner to confirm each case would itself be load.

**One recursion guard**, `coordinator_creation_guard`, covers every path on which the coordinator creates a task: candidate and deferred-scope Start, legacy follow-up Accept while it exists, prerequisites, Boss bug filing and over-limit splits. A task the coordinator created cannot lead to another one through a different route. The start rule at `environment.rs:368-373` changes to name candidates and deferred scope beside prerequisites and Boss bugs.

**Follow-up triage retires.** With `candidate_tasks` on, `boss gatekeeper followup accept` and `forward` return a typed result that points to the candidate path, and the paced drain (`gatekeeper.rs:2227`) stops adding events.

**When the coordinator cannot review**, the item stays in the tray marked unreviewed. No owner attention is filed, nothing lapses, and the 48-hour rule in section 4 applies.

**The tray is for looking, not for processing.** It lists kept, unreviewed, rejected and lapsed candidates with their origin, reason and date, and offers Accept, Reject and Restore. It has no badge, because nothing in it needs the owner: that is what the deadline guarantees. The daily batch links to it.

**Origin gaps.** A blocked deferral becomes an origin-gap record, not a task. When it needs a choice, the coordinator reviews it first and then raises it (`origin_gaps.rs:177` inserts it directly today). If the coordinator cannot run, the question is passed on marked as not reviewed, because here work really is blocked on an answer. That is the one difference from candidates.

### 12. Planner outcomes

Decision E applies. The coordinator's approval of the stored plan is the only gate.

| Outcome                                    | What happens                                                                     |
| ------------------------------------------ | -------------------------------------------------------------------------------- |
| Plan approved and the design merged        | The engine creates and releases the tasks, in dependency order                   |
| The project already has tasks              | Matched by title. Nothing is duplicated or silently rewritten                    |
| Missing or invalid plan, or over a limit   | Back to the coordinator to repair. The limit stays                               |
| Interrupted or failed for a passing reason | The engine retries once, then the coordinator, with a bounded number of attempts |
| Duplicate suppressed by an automation      | Recorded with the automation                                                     |

None of these is an ask. Only a product choice that the coordinator cannot make reaches the owner, before the plan is approved.

### 13. Fleet and CI-stall alerts

The source is the existing condition registry (`ConditionKind`, `protocol/src/health_wire.rs:110`), which the coordinator reads through `bossctl conditions`. No second detector or list of conditions is added.

| Condition                                         | Evidence                                                                                                   | Coordinator asked after | Reaches the owner after |
| ------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- | ----------------------- | ----------------------- |
| Infrastructure unreachable                        | The outage condition is active and at least one item is waiting on that endpoint                           | 10 minutes              | 30 minutes              |
| CI not moving                                     | `CiStalled`: several pull requests have checks pending and none has changed state, after automatic retries | 30 minutes              | 60 minutes              |
| Merge detection stalled                           | The merge poller's stall condition is active                                                               | 15 minutes              | 30 minutes              |
| Account or machine problem only the owner can fix | The credential, quota or disk condition is active, automatic recovery has ended, and work is waiting       | Not asked               | At once                 |

When a condition reaches the first time, the coordinator gets an event and may use the remedies it already has. When it reaches the second, the engine publishes an urgent ask, posts the notification and, for the three fleet conditions, queues one message to the interactive coordinator through `queue_engine_prompt`. The engine writes the message from its own record: what is down, since when, what is waiting and what was tried. The background coordinator's note, if any, goes inside the untrusted-text fence.

The earlier design needed two keys, an escalation verb, an id and a verify command. That is cancelled. It protected against an agent inventing an emergency, and no agent can start one here, because the engine acts only on its own condition. The background coordinator still cannot write to the chat.

It stays rare: one message for each occurrence, again only after six hours, and at most two messages in 24 hours and four in seven days. At the limit the chat message is dropped, but the ask and the notification are not. A message still in the queue is withdrawn if the condition clears. The detector, the coordinator's event and the delivery each have a switch, all on by default.

### 14. Feature flags

Every behaviour change has a runtime switch, one file in `engine/feature-flags/src/flags/`. All default **on**. None of these rows is an experiment.

| Flag                                 | State on main       | What turning it off restores                                                       |
| ------------------------------------ | ------------------- | ---------------------------------------------------------------------------------- |
| `owner_ask_seen_tracking`            | New                 | No exposure records                                                                |
| `owner_ask_feed`                     | New                 | The `work.decisions` snapshot as today                                             |
| `coordinator_chat_asks`              | New                 | No strip in the chat panel                                                         |
| `session_brief_asks`                 | New                 | The brief as today                                                                 |
| `owner_ask_batching`                 | New                 | One notification for each question, and a reminder after three days                |
| `owner_load_alarm`                   | New                 | The report without a condition or a line in the strip                              |
| `engine_questions_coordinator_first` | New                 | Engine questions go straight to the owner                                          |
| `owner_delegations`                  | New                 | Every delegation is ignored. With it on, nothing is delegated until the owner acts |
| `group_merge_approval`               | New                 | Pull requests are approved one at a time                                           |
| `holding_place_deadlines`            | New                 | No sweep. Holding places keep their own rules                                      |
| `request_premise_withdrawal`         | New                 | Only today's withdrawal rules                                                      |
| `candidate_reviewer_start`           | New                 | Start is recorded and the candidate is kept                                        |
| `coordinator_creation_guard`         | New                 | Today's separate rules for each path                                               |
| `candidate_relevance_review`         | New                 | No second look and no lapse                                                        |
| `origin_gap_coordinator_review`      | New                 | Origin-gap questions go straight to the owner                                      |
| `decision_cards_for_unparkable`      | New                 | Questions from work in review are stored as withdrawn                              |
| `planner_outcome_requests`           | New                 | Planner notices as today                                                           |
| `design_doc_requests`                | New                 | Document questions become attention groups                                         |
| `attention_backlog_conversion`       | New                 | Attention groups stay as they are                                                  |
| `candidate_tasks`                    | Exists, default off | Follow-up groups as today. The retirement row changes the default to on            |
| `candidate_decisions`                | Exists, default on  | The owner's one-step Yes and final authority                                       |
| `ci_stall_detection`                 | Exists, default off | No detector. The fleet row changes the default to on                               |
| `fleet_episode_review`               | In mono#5024, off   | No coordinator event for a fleet condition. The row changes the default to on      |
| `coordinator_urgent_escalation`      | New                 | Conditions stay in the health window                                               |
| `attention_signal_clears`            | In mono#5051, off   | Signals stay open as today. To be changed to on before that pull request merges    |
| `request_admission_shadow`           | In mono#5028, on    | No typed fields and no would-refuse record                                         |

Some off states put work back on paths that the removal wave deletes: the old snapshot, the notification for each question, attention groups and follow-up triage. "Retire the switches whose off state needs the old paths" therefore deletes `owner_ask_feed`, `owner_ask_batching`, `planner_outcome_requests`, `design_doc_requests`, `attention_backlog_conversion`, `candidate_tasks`, `attentions_questions_backstop` and `bg_coordinator_followup_triage`, and makes the new behaviour unconditional. The table describes these switches up to then.

`request_admission_enforce`, `none_of_these_guidance` and `candidate_owner_authority` from earlier versions are dropped.

### 15. Measurement

The measures in section 5 go into the existing report, `boss report attention`. It gains three sections: **load** (asks per day by kind, lane and surface, with merges), **reach** (time to seen, time to answer, missed targets, stale before seen) and **autonomy** (share settled, hours parked on the owner, and, for each kind, how often the owner's answer matched the recommendation).

It already reports the coordinator's own filtering, as decision F asks, and keeps doing so: outcomes by trigger, the share passed on or raised, the share that failed open, and owner overrides by earlier verdict. Rates show their denominators. Failing open is counted once for each review and not for each retry.

The targets are constants in the engine, shown by the report and compared every day. A missed target becomes a condition in the registry. The health pane shows the same numbers for anyone who wants the detail, and nobody has to open it for a missed target to surface.

### 16. The existing backlog

The conversion handles the 249 open attention groups in small batches, and records a reason for each:

1. Engine notices are closed as retired notices.
2. Follow-ups on archived products are closed with that reason.
3. A follow-up that matches an existing task is closed and linked to it.
4. Follow-ups that match each other become one candidate with several origins.
5. The rest become candidates waiting for the coordinator's review, at a steady pace.
6. Design questions whose design is still open move to the feed. Others are closed.

It runs after the follow-up drain has stopped. It skips a group that has an active follow-up event, and checks again inside the transaction that claims the group, so a late answer and the conversion cannot both create something. The report shows a preview first. The review is a one-time cost of roughly 200 to 350 evaluations, estimated at $50 to $100 from the observed cost of $0.20 to $0.25 each.

The Notifications window is hidden as soon as no group is open, and removed in the last row. Engine signals need no conversion: they drain as their rules take effect. Tables and read commands stay as history.

### 17. What this changes in earlier designs

| Earlier decision                                                                                                                     | Now                                                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------- |
| [Attentions](attentions.md): one window for questions and follow-ups                                                                 | Superseded. The window goes                                                                              |
| [Notification dedup scoring](notification-dedup-scoring.md)                                                                          | Superseded and removed (mono#4989)                                                                       |
| Needs Attention: card questions are separate, and time never answers them                                                            | Stands                                                                                                   |
| Gatekeeper: no posting into the coordinator chat, no new alert channel                                                               | Changed. The app shows asks in the chat panel. Only the engine may post a message, for fleet emergencies |
| Gatekeeper: follow-up Accept creates a parked task                                                                                   | Retired once candidates are on                                                                           |
| Task persistence: no daily cap on questions; a weekly alarm                                                                          | Stands, and is extended to all asks                                                                      |
| [Decision kept in mono#4390](https://github.com/spinyfin/mono/pull/4390): a question from work in review shows only in Notifications | Replaced by `decision_cards_for_unparkable`                                                              |
| [Worker escalation that reaches the human](worker-escalation-that-reaches-the-human-without-killing-the-run.md)                      | Stays unbuilt. A worker reaches the owner only through the coordinator                                   |
| This design, first version: the chat is excluded, the human-only list is fixed, and no target is set for volume                      | Reversed by the re-scope                                                                                 |

Tests that assert an old rule change in the pull request that changes the rule.

### 18. How each part is checked

- **Each row carries its own check** in a running engine or app, and before and after screenshots where it changes the screen. There is no final verification row.
- **Two weeks of numbers come before the third wave.** Rows in the third wave start once the reach and load report has 14 days of data. If time to seen misses its target, fixing that comes first.
- **Races get tests:** an answer on two surfaces at once, the owner's override against a late coordinator verdict, the conversion against the drain, and a withdrawal against an answer.
- **Each switch is tested off as well as on.**
- **Every path by which the coordinator creates a task** is tested against the recursion guard.

## Risks / open questions

### Risks

- **Batching hides something urgent.** The engine's rules may put an ask in the wrong lane. The 24-hour rule, the visible count in the strip, the coordinator's promotion and the switch limit the damage. "Can wait" asks that the owner answers within minutes of the batch will show which rules are wrong.
- **The strip becomes another thing to ignore.** If it is always full it will be. It shows at most three full cards and then a count, and the target of three urgent asks a day is the real protection.
- **Seen is measured wrongly.** Two seconds in the front window does not prove reading. It is a consistent measure, and comparing surfaces matters more than the exact number.
- **The coordinator settles something it should not.** Owner reversals are counted, delegations have limits and switch themselves off, and the human-only list is unchanged until the owner acts.
- **Engine questions slow down.** Passing them through the coordinator adds a review, and failing open has to work. If the coordinator is down or times out, the question is passed on as it is today.
- **Starting candidates creates unwanted work.** Five a day, small work only, with a guard and a switch. The report shows how started tasks ended.
- **Group approval becomes rubber-stamping.** Only pull requests with a clean review and green checks can be ticked, and each shows its review result. Post-merge findings for group approvals are reported apart from single ones.
- **The merge figure is an upper bound.** Nothing records owner presses as such. The report row fixes that, and the merge targets may need to change when it lands.
- **The conversion and the drain race.** Covered in section 16.
- **Six related pull requests are open, and four of them conflict with main.** Their verdicts are in the table below. mono#4954, on keeping deferred scope visible, is separate work, and it touches the same files as the Start row, so it should land first.

### Open questions

- How much time to seen is lost while the owner is away from the Mac? The first two weeks of data answer this.
- How many merges are owner presses, and how many belong to an approved plan?
- Which kinds do the engine's own cards fall into? The report does not split them yet, and the per-card digest is open only to the coordinator and the owner, so this design could not check it.

### Decisions for the owner

Nothing below is assumed. Rows that depend on an answer say so.

1. **Are the load targets right?** At most 50 asks a day with no new authority (10 decisions and 40 merge presses), then 25. _Recommended: yes, as a start, to be looked at again after two weeks of data._
2. **Which delegations do you accept?** _Recommended: yes to parking after two failures, to archiving proven-obsolete work, and to lifting pauses that Boss set itself; not yet for switching off a faulty feature; not now for standing merge approval._ Section 3 gives the safety argument for each. Nothing is delegated until you say so.
3. **May several ready pull requests be approved with one press?** You still approve every one, at the exact version shown. _Recommended: yes._ The row for it waits for this answer.
4. **Should asks that can wait come once a day?** The default hour is 09:00. _Recommended: yes._ The cost is that some answers come later than they do now.
5. **Should Boss reach you away from the Mac?** It would send short project text to a phone, email or chat service. _Recommended: not yet. Decide once the data shows whether urgent asks are missed mainly while you are away._

No questions manifest accompanies this document, so nothing here is filed into the Notifications window that it retires.

## Implementation plan

### Verdict on every existing row

This covers all 41 rows that exist today, by title. "Built" is the state on 2026-12-17.

- **Keep** (17): serves the goal as written.
- **Change** (12): needs a new brief. The table says what changes, and the breakdown below has the new brief.
- **Cancel** (7): polish that does not serve the goal.
- **Defer** (5): worth doing later, not part of this plan.

| Existing row                                                                               | Built           | Verdict    | Why, or what changes                                                                                                                            |
| ------------------------------------------------------------------------------------------ | --------------- | ---------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| Reject unregistered attention kinds at filing, re-raise and resolve                        | mono#4636       | **Keep**   | Built on: the deadline sweep relies on kinds being registered                                                                                   |
| Classify deferred scope as later work or blocked, and route it through candidates          | mono#4825       | **Keep**   | Built on: later work is settled without the owner                                                                                               |
| Review-finding decision card repeats the finding title four times                          | mono#4678       | **Keep**   | A finished fix. Nothing here depends on it                                                                                                      |
| Store candidates with origins and intake dedup                                             | mono#4679       | **Keep**   | Built on: the candidate store                                                                                                                   |
| Review stored candidates with Keep, Reject and origin decisions                            | mono#4757       | **Keep**   | Built on: the coordinator's review. **Remove** its stall attention to the owner, in "Recheck candidate relevance and lapse expired candidates"  |
| Record structured origin gaps and owner decisions without creating work                    | mono#4791       | **Keep**   | Built on: the record. **Remove** the question it puts straight to the owner, in "Raise questions about unparkable work as decision cards"       |
| Centralize deferred-scope marker rendering                                                 | mono#4858       | **Keep**   | A finished refactor. Nothing here depends on it                                                                                                 |
| Make legacy deferred-scope owner-gate fixture tolerate optional payload fields             | mono#4873       | **Keep**   | A finished test fix. Nothing here depends on it                                                                                                 |
| Centralize origin-gap types and lifecycle helpers                                          | mono#4890       | **Keep**   | Built on, with the origin-gap record                                                                                                            |
| Report attention health from the engine                                                    | mono#5001       | **Keep**   | Built on: the report gains load, reach and autonomy                                                                                             |
| Route project postmortem follow-ups into candidate intake                                  | mono#4990       | **Keep**   | Built on: one path for follow-ups                                                                                                               |
| List candidates and let the owner accept, reject or restore them                           | mono#4952       | **Keep**   | Built on: the owner's final say                                                                                                                 |
| Remove the unwired notification scoring                                                    | mono#4989       | **Keep**   | Finished. It removed dead code                                                                                                                  |
| Detect CI that is not moving                                                               | mono#4993       | **Keep**   | Built on: a source for fleet emergencies. Its switch goes on with the fleet row                                                                 |
| Move CI infrastructure-failure notices out of Settings into the operational alerts surface | mono#5034, open | **Keep**   | Finish it. It conflicts with main                                                                                                               |
| Add request fields and the admission check in shadow mode                                  | mono#5028, open | **Keep**   | Finish it. The feed and the evidence for delegation use its fields. It conflicts with main                                                      |
| Clear the cycle-limit, CI-exhausted and stale-batch signals behind attention_signal_clears | mono#5051, open | **Keep**   | Finish it, with its switch on by default                                                                                                        |
| Show attention health in the app                                                           | mono#5053, open | **Change** | A pane nobody has a reason to open is a quiet sink. Hold it until the new measures exist, lead with them, and open it from a missed-target line |
| Open fleet-condition episodes and ask the background reviewer                              | mono#5024, open | **Change** | Switches on by default, owner thresholds as in section 13, and no verify step. It conflicts with main                                           |
| Route every card-question writer through one admitted insert                               | No              | **Change** | The purpose becomes one place for first review, lane and timing, not a full contract for each writer                                            |
| Give every request premises and check them in the reconcile sweep                          | No              | **Change** | Fewer conditions, also checked just before an ask is shown, and on by default                                                                   |
| Let the background reviewer start obvious candidates behind candidate_reviewer_start       | No              | **Change** | On by default with a daily limit, sharing one policy and one recursion guard with deferred scope                                                |
| Recheck candidate relevance and lapse expired candidates                                   | No              | **Change** | Every kept candidate has a date and an outcome, shown in the daily batch                                                                        |
| Show the Candidates tray on the board                                                      | No              | **Change** | For looking and overriding. It is linked from the daily batch and no longer expected to be read                                                 |
| Raise questions about unparkable work as decision cards                                    | No              | **Change** | Delivered by the feed, for any subject, with origin gaps through the coordinator first                                                          |
| Replace planner notices with a release request and automatic re-runs                       | No              | **Change** | No release request. Renamed "Handle approved planner outcomes and retries without owner requests"                                               |
| Ingest design-document questions as anchored requests                                      | No              | **Change** | Coordinator first, then one ask for each document. It takes in the idle-design rule                                                             |
| Convert the attention backlog and hide the empty Notifications window                      | No              | **Change** | Coordinates with the follow-up drain, and is on by default                                                                                      |
| Deliver a verified escalation to the interactive coordinator                               | No              | **Change** | The engine acts on its own condition, and publishes an urgent ask as well as the message                                                        |
| Hold every status popover to the state-with-a-button rule                                  | mono#5009, open | **Cancel** | Popover polish. The pull request is finished except for conflicts and can merge as an ordinary app fix, outside this project                    |
| Fill engine-authored card questions from typed templates                                   | No              | **Cancel** | Better wording for questions that should mostly not reach the owner. They go to the coordinator first instead                                   |
| Refuse a request that fails the contract once then use the engine template                 | No              | **Cancel** | Enforces form. The existing card validator stays, and shadow records show where it matters                                                      |
| Withdraw requests inline where the premise changes                                         | No              | **Cancel** | Many writers changed to save at most five minutes. The check before an ask is shown covers it                                                   |
| End signals with their item and name a decision point for every owner-decided kind         | No              | **Cancel** | Reworks records the owner never sees. The deadline sweep reports the kinds that still matter                                                    |
| Allow several open document requests on one decision card                                  | No              | **Cancel** | One ask for each document makes it unnecessary                                                                                                  |
| Check and record escalation requests and let a session verify one                          | No              | **Cancel** | No agent can start an emergency, so there is nothing to verify                                                                                  |
| Have workers and design workers supply the request fields                                  | No              | **Defer**  | Improves the content of asks. Look again if time from seen to answered misses its target                                                        |
| Render request fields in the shared question component                                     | No              | **Defer**  | Goes with the row above                                                                                                                         |
| Send the note on a declined request back to whoever asked                                  | No              | **Defer**  | 4 of 114 asks were dismissed in the last week                                                                                                   |
| Progress answered and idle designs                                                         | No              | **Defer**  | The idle rule moves to the design-question row. Applying partial answers can wait                                                               |
| Show design questions in the document margin and on the document card                      | No              | **Defer**  | The viewer sidebar will show the ask, and the problem is reaching the owner                                                                     |

### What already merged that becomes dead weight

No merged row is wasted as a whole. These parts are removed by the rows named:

| Dead weight                                                                                           | Removed by                                                                                                                                             |
| ----------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Owner attentions when candidate or deferred-scope review stalls                                       | "Recheck candidate relevance and lapse expired candidates" and "Give everything held for the owner a deadline"                                         |
| Origin-gap questions sent straight to the owner                                                       | "Raise questions about unparkable work as decision cards"                                                                                              |
| Follow-up triage Accept and Forward, with the paced drain                                             | Switched off by "Retire follow-up triage Accept and Forward when candidates are enabled", and deleted by "Remove the paths the decision feed replaces" |
| The `work.decisions` snapshot, the path that notifies for each question, and the Notifications window | "Remove the paths the decision feed replaces"                                                                                                          |
| The off switches that still lead to those paths                                                       | "Retire the switches whose off state needs the old paths"                                                                                              |

### New rows

| New row                                                                | Serves          | What it adds                                                            | Files |
| ---------------------------------------------------------------------- | --------------- | ----------------------------------------------------------------------- | ----- |
| Record when the owner sees each decision                               | Reach           | A record of when each ask was announced, seen and answered              | 21    |
| Serve one feed of owner decisions with a lane for each                 | Reach, priority | One list of everything waiting, with its lane, and `boss waiting`       | 28    |
| Show decisions that need the owner in the coordinator chat             | Reach           | The strip in the coordinator chat                                       | 14    |
| Open each coordinator session with the decisions waiting               | Reach           | Asks in the session-start brief                                         | 6     |
| Deliver what can wait once a day and remind by urgency                 | Priority        | The daily batch, the Dock badge, and notifications only for urgent asks | 14    |
| Report asks per day, time to seen and the share settled by Boss        | Measures        | The success metrics, and a line when a target is missed                 | 12    |
| Send engine-written questions to the background coordinator first      | Autonomy        | 26 to 39 cards a week get a first review                                | 17    |
| Let the owner delegate a decision kind to the coordinator              | Autonomy        | Owner-controlled delegation with limits                                 | 26    |
| Approve several ready pull requests with one press                     | Load            | Fewer merge presses                                                     | 22    |
| Retire follow-up triage Accept and Forward when candidates are enabled | Load            | One path for follow-ups. In the design since 2026-12-14, never filed    | 13    |
| Give everything held for the owner a deadline                          | No quiet sinks  | A checked deadline for every holding place                              | 19    |
| Show a design document's question ask in the viewer sidebar            | Reach           | The ask can be read and answered beside the document                    | 13    |
| Retire the switches whose off state needs the old paths                | Cleanup         | No switch can send work to a removed path                               | 31    |
| Remove the paths the decision feed replaces                            | Cleanup         | The old snapshot, window and verbs are gone                             | 30    |

### Order

| Wave                        | Rows                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | What it gives the owner                                                                      |
| --------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------- |
| 1. Reach and measurement    | Record when the owner sees each decision; Serve one feed of owner decisions with a lane for each; Show decisions that need the owner in the coordinator chat; Open each coordinator session with the decisions waiting; Deliver what can wait once a day and remind by urgency; Move CI infrastructure-failure notices out of Settings into the operational alerts surface; Add request fields and the admission check in shadow mode; Clear the cycle-limit, CI-exhausted and stale-batch signals behind attention_signal_clears; Report asks per day, time to seen and the share settled by Boss                                                                 | Sees what is waiting in the chat, is interrupted only for urgent asks, and the numbers start |
| 2. Autonomy and emergencies | Route every card-question writer through one admitted insert; Send engine-written questions to the background coordinator first; Let the background reviewer start obvious candidates behind candidate_reviewer_start; Let the owner delegate a decision kind to the coordinator; Raise questions about unparkable work as decision cards; Handle approved planner outcomes and retries without owner requests; Give every request premises and check them in the reconcile sweep; Approve several ready pull requests with one press; Open fleet-condition episodes and ask the background reviewer; Deliver a verified escalation to the interactive coordinator | Gets fewer asks, and always hears about a fleet-wide stop                                    |
| 3. Nothing sits             | Retire follow-up triage Accept and Forward when candidates are enabled; Recheck candidate relevance and lapse expired candidates; Show the Candidates tray on the board; Show a design document's question ask in the viewer sidebar; Ingest design-document questions as anchored requests; Convert the attention backlog and hide the empty Notifications window; Give everything held for the owner a deadline; Show attention health in the app                                                                                                                                                                                                                | Follow-ups, designs and old notifications reach an outcome                                   |
| 4. Removal                  | Retire the switches whose off state needs the old paths; Remove the paths the decision feed replaces                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | The old paths are gone                                                                       |

**Wave 1 and wave 2 can run side by side.** The breakdown lists exact dependencies.

**Wave 3 waits for evidence.** It starts after the reach and load report has 14 days of data. If time to seen misses its target then, fixing reach comes first.

**Two rows wait for the owner.** Group approval needs decision 3. Delegation needs decision 2, and is not built if nothing is delegated.

mono#4954 is open work outside this project that keeps deferred scope visible. It touches the files of the Start row and should merge before it.

### Size

A pull request may change 45 files. Each row is planned at 40 or fewer, with at most three deliverables and 1,500 changed lines. The largest is 31 files. Where a pull request is already open, the estimate covers what is left to change. The 1,500-line figure plans work still to be written: mono#5028 (25 files, 1,676 lines) and mono#5024 (29 files, 1,730 lines) are already open and well inside the 45-file limit, so they merge whole.

## Proposed implementation task breakdown

29 rows: 14 new, 12 materially changed and 3 unchanged. Cancelled and deferred rows are not repeated here. The existing tasks are to be reconciled with this list by title after the repo owner has reviewed the design; nothing has been filed from it.

Unless a brief says otherwise, every switch restores today's behaviour when it is off, each row tests it off as well as on, and a row that changes the screen includes before and after screenshots. "(new)" marks a file that the row creates.

### Record when the owner sees each decision

**New — 2026-12-17.** Today nothing records whether the owner saw a question. Add an append-only table of announced, seen, mentioned and answered moments for each open ask, with the surface and whether the owner was active. The app reports "seen" when the whole question has been on screen in the key window for two seconds, or its notification is pressed. Only the app may report it; coordinator sessions are refused. Start with the board card, the question popover and notifications, so there is a baseline before any new surface ships.

Switch: `owner_ask_seen_tracking`, on.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Exposure table and store
2. App request, with access limited to the app
3. Reporter on the card, the popover and notifications

Likely changed files:

- `tools/boss/engine/work-db/src/schema_owner_ask_exposures.rs` (new)
- `tools/boss/engine/work-db/src/owner_ask_exposures.rs` (new)
- `tools/boss/engine/work-db/src/owner_ask_exposures_tests.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/feature-flags/src/flags/owner_ask_seen_tracking.rs` (new)
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/owner_ask_exposures.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/app-macos/Sources/OwnerAskExposureReporter.swift` (new)
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/ReviewNotificationCenter+Decisions.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Tests/BossTests/OwnerAskExposureTests.swift` (new)

Estimated size: ~21 files / ~900 changed lines

Reasoning: Reach cannot be improved or even judged without it, and the baseline has to come first.

Scope: in-scope

Effort: medium

Dependencies: none

### Serve one feed of owner decisions with a lane for each

**New — 2026-12-17.** Compute one list of open asks from the existing stores: card questions whatever the status of their task, questions on candidates, origin gaps and plans, open design-document question groups, and pull requests that are ready and need approval. Give each a lane by the rules in section 2, with the reason. Publish it on the `owner.asks` topic and print it with `boss waiting`. The entry type and the lane rule live in a new crate, `engine/owner-asks`, as pure functions; the engine crates only wire them. Use the typed fields from mono#5028 when they are present and the parsed explanation otherwise.

Switch: `owner_ask_feed`, on.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. `engine/owner-asks` crate with the entry and lane rules
2. Feed query and published topic
3. `boss waiting`

Likely changed files:

- `tools/boss/engine/owner-asks/BUILD.bazel` (new)
- `tools/boss/engine/owner-asks/Cargo.toml` (new)
- `tools/boss/engine/owner-asks/src/lib.rs` (new)
- `tools/boss/engine/owner-asks/src/lane.rs` (new)
- `tools/boss/engine/owner-asks/src/tests.rs` (new)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/feature-flags/src/flags/owner_ask_feed.rs` (new)
- `tools/boss/engine/work-db/src/owner_ask_feed.rs` (new)
- `tools/boss/engine/work-db/src/owner_ask_feed_tests.rs` (new)
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/protocol/src/types/owner_ask.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/owner_asks.rs` (new)
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/decision_notifications.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/cli/src/waiting_commands.rs` (new)
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/lib.rs`

Estimated size: ~28 files / ~1,350 changed lines

Reasoning: Every reach surface, the lanes and the load count need one definition of what is waiting.

Scope: in-scope

Effort: large

Dependencies: Record when the owner sees each decision

### Show decisions that need the owner in the coordinator chat

**New — 2026-12-17.** Pin a strip above the conversation in the coordinator chat panel, drawn by the app from the feed. "Needs you now" asks are full cards using the shared question component, at most three before a count. "N can wait" and "Ready to merge: N" are single lines that expand. No model turn is used and no worker text reaches the coordinator. Answers use the same request as the card. Report exposures from the strip. Include before and after screenshots with no asks, one, and many.

Switch: `coordinator_chat_asks`, on.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Feed client and model in the app
2. The strip, with answers in place
3. Exposure reports from the strip

Likely changed files:

- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatAskStrip.swift` (new)
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatAskStripModel.swift` (new)
- `tools/boss/app-macos/Sources/OwnerAskModels.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel+OwnerAsks.swift` (new)
- `tools/boss/app-macos/Sources/BossCoordinatorChatAsksCapture.swift` (new)
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatPanel.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/BossCapturePlan.swift`
- `tools/boss/app-macos/Tests/BossTests/CoordinatorChatAskStripTests.swift` (new)
- `tools/boss/engine/feature-flags/src/flags/coordinator_chat_asks.rs` (new)

Estimated size: ~14 files / ~1,000 changed lines

Reasoning: It puts asks on the surface the owner demonstrably uses.

Scope: in-scope

Effort: large

Dependencies: Serve one feed of owner decisions with a lane for each

### Open each coordinator session with the decisions waiting

**New — 2026-12-17.** Add a "Waiting for you" section to the engine-written coordinator session brief: "now" asks in full, then counts. Text written by workers or the background coordinator goes inside the existing untrusted-text fence. Tell the coordinator to open with it and to use `boss waiting` when asked what is waiting. Record these as announced, not seen. Update the handoff guide.

Switch: `session_brief_asks`, on.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Brief section with fenced text
2. Coordinator instruction to open with it

Likely changed files:

- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/core/src/coordinator_tmux/session_start.rs`
- `tools/boss/engine/feature-flags/src/flags/session_brief_asks.rs` (new)
- `tools/boss/engine/work-db/src/owner_ask_exposures.rs` (from an earlier row)
- `tools/boss/engine/work-db/src/owner_ask_feed.rs` (from an earlier row)
- `tools/boss/docs/coordinator-session-handoff.md`

Estimated size: ~6 files / ~350 changed lines

Reasoning: It also reaches sessions that run in a terminal, where the strip is not shown.

Scope: in-scope

Effort: small

Dependencies: Serve one feed of owner decisions with a lane for each

### Deliver what can wait once a day and remind by urgency

**New — 2026-12-17.** Notify at once only for the "now" lane, grouped, and count only that lane in the Dock badge. Hold the rest for one daily batch at the first owner activity after a set hour (default 09:00 local). Announce a "now" ask again after 15 unseen minutes while the owner is active, then every four hours. Move an ask up once it has held up work for 24 hours. The batch has one line on what Boss decided since the last one. Replace the fixed three-day reminder. Off restores a notification for each question.

Switch: `owner_ask_batching`, on.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Batch and reminder rules in `engine/owner-asks`
2. Notifications and Dock badge by lane
3. The daily batch, with the line on what Boss decided

Likely changed files:

- `tools/boss/engine/owner-asks/src/batch.rs` (new)
- `tools/boss/engine/owner-asks/src/batch_tests.rs` (new)
- `tools/boss/engine/owner-asks/src/lib.rs` (from an earlier row)
- `tools/boss/engine/app/src/app/decision_notifications.rs`
- `tools/boss/engine/app/src/app/owner_asks.rs` (from an earlier row)
- `tools/boss/engine/storage-values/src/progression.rs`
- `tools/boss/engine/feature-flags/src/flags/owner_ask_batching.rs` (new)
- `tools/boss/app-macos/Sources/ReviewNotificationCenter.swift`
- `tools/boss/app-macos/Sources/ReviewNotificationCenter+Decisions.swift`
- `tools/boss/app-macos/Sources/DecisionReminderSchedule.swift`
- `tools/boss/app-macos/Sources/BossMacApp.swift`
- `tools/boss/app-macos/Sources/OwnerAskDockBadge.swift` (new)
- `tools/boss/app-macos/Sources/OwnerAskBatchView.swift` (new)
- `tools/boss/app-macos/Tests/BossTests/OwnerAskBatchTests.swift` (new)

Estimated size: ~14 files / ~950 changed lines

Reasoning: Separating what is urgent only helps if the rest stops interrupting.

Scope: in-scope

Effort: medium

Dependencies: Serve one feed of owner decisions with a lane for each; Show decisions that need the owner in the coordinator chat

### Move CI infrastructure-failure notices out of Settings into the operational alerts surface

**Unchanged in substance — existing task name retained.** Finish mono#5034 as written. It moves CI infrastructure notices out of Settings into the operational alerts window, which section 13 links to. Rebase and merge.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Rebase and merge the open pull request

Likely changed files:

- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/app-macos/Sources/BossConditionsCapture.swift`

Estimated size: ~2 files / ~60 changed lines still to change. mono#5034 is 31 files / 1,157 lines as it stands

Reasoning: Operational alerts get one home, outside Settings.

Scope: in-scope

Effort: small

Dependencies: none

### Add request fields and the admission check in shadow mode

**Unchanged in substance — existing task name retained.** Finish mono#5028 as written. Its typed subject and recommendation feed the list of asks and the evidence for delegation. Admission stays in shadow: there is no later row that refuses.

Switch: `request_admission_shadow`, on.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Rebase and merge the open pull request

Likely changed files:

- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/lib.rs`

Estimated size: ~3 files / ~60 changed lines still to change. mono#5028 is 25 files / 1,676 lines as it stands

Reasoning: The evidence for delegation needs typed recommendations.

Scope: in-scope

Effort: small

Dependencies: none

### Clear the cycle-limit, CI-exhausted and stale-batch signals behind attention_signal_clears

**Unchanged in substance — existing task name retained.** Finish mono#5051, with its switch on by default. The three largest signal kinds then clear when their cause ends.

Switch: `attention_signal_clears`, changed to on before merge.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Default the switch to on, and merge

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/attention_signal_clears.rs` (from mono#5051)

Estimated size: ~1 files / ~20 changed lines still to change. mono#5051 is 29 files / 1,175 lines as it stands

Reasoning: It removes most of the standing signals with no further work.

Scope: in-scope

Effort: small

Dependencies: none

### Report asks per day, time to seen and the share settled by Boss

**New — 2026-12-17.** Extend `boss report attention` with load (asks per day by kind, lane and surface, with owner merge presses), reach (time to seen and to answer, missed targets, stale before seen) and autonomy (share settled, hours parked on the owner, and how often the answer matched the recommendation, by kind). Split engine-written cards by kind. Hold the targets as engine constants, and raise one registry condition when one is missed for a day. Show it as one line in the strip. Never hold an ask back because of a target.

Switch: `owner_load_alarm`, on.

Wave 1: reach and measurement.

Task kind: project_task

Major deliverables:

1. Load, reach and autonomy sections in the report
2. Targets, the missed-target condition and its line in the strip

Likely changed files:

- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/work-db/src/attention_report_load.rs` (new)
- `tools/boss/engine/work-db/src/attention_report_load_tests.rs` (new)
- `tools/boss/protocol/src/types/attention_report.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/engine/app/src/app/attention_report.rs`
- `tools/boss/client/src/attention_report.rs`
- `tools/boss/docs/attention-report.md`
- `tools/boss/engine/feature-flags/src/flags/owner_load_alarm.rs` (new)
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatAskStrip.swift` (from an earlier row)

Estimated size: ~12 files / ~900 changed lines

Reasoning: These are the success metrics, and they decide whether the later waves go ahead.

Scope: in-scope

Effort: medium

Dependencies: Record when the owner sees each decision; Show decisions that need the owner in the coordinator chat; Add request fields and the admission check in shadow mode

### Route every card-question writer through one admitted insert

**Materially changed — 2026-12-17.** Send every writer of a card question through one insert function. The change to the brief: its purpose is now that one place decides who reviews an ask first, stamps when the owner could first see it, and supplies the lane inputs. The work to build a full contract for each writer is dropped. Find the writers from the source, with a scan test that fails on a direct insert and names the file. Behaviour is the same as today until the next row uses it, so it needs no switch.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. One insert used by every writer
2. Scan test for direct inserts

Likely changed files:

- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/progression/progression_ladder.rs`
- `tools/boss/engine/work-db/src/review/review_scope_gate.rs`
- `tools/boss/engine/work-db/src/prerequisite_edge_resolution.rs`
- `tools/boss/engine/work-db/src/prerequisite_question.rs`
- `tools/boss/engine/work-db/src/finding_decision.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/candidate_review.rs`
- `tools/boss/engine/work-db/src/origin_gaps.rs`
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/tests/question_insert_scan_tests.rs` (new)

Estimated size: ~13 files / ~700 changed lines

Reasoning: Coordinator-first review, lanes and time to seen all depend on there being one way in.

Scope: in-scope

Effort: medium

Dependencies: Record when the owner sees each decision; Add request fields and the admission check in shadow mode

### Send engine-written questions to the background coordinator first

**New — 2026-12-17.** Questions the engine writes go straight to the owner today. Route them to the background coordinator first: stuck-work choices, review scope, finding decisions, merge-intent holds, prerequisites and major deferrals. It answers what its authority allows and passes on the rest with a recommendation. Parts on the human-only list still reach the owner. Follow the pattern of mono#5126, which did this for work a worker declared incomplete. A timeout or failure passes the question on unchanged, as today. Report each kind apart.

Switch: `engine_questions_coordinator_first`, on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Coordinator event for engine-written questions
2. Authority and prompt for each kind
3. Fail-open and reporting by kind

Likely changed files:

- `tools/boss/engine/work-db/src/engine_question_review.rs` (new)
- `tools/boss/engine/work-db/src/engine_question_review_tests.rs` (new)
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/progression/progression_ladder.rs`
- `tools/boss/engine/work-db/src/review/review_scope_gate.rs`
- `tools/boss/engine/work-db/src/finding_decision.rs`
- `tools/boss/engine/work-db/src/merge/merge_intent_decision.rs`
- `tools/boss/engine/work-db/src/prerequisite_question.rs`
- `tools/boss/engine/work-db/src/deferred_scope_owner_gate.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/engine/feature-flags/src/flags/engine_questions_coordinator_first.rs` (new)

Estimated size: ~17 files / ~1,200 changed lines

Reasoning: 26 to 39 cards a week skip the filter that settles about half of the rest.

Scope: in-scope

Effort: large

Dependencies: Route every card-question writer through one admitted insert

### Let the background reviewer start obvious candidates behind candidate_reviewer_start

**Materially changed — 2026-12-17.** Let the coordinator start an eligible candidate. What changes: it is on by default, with no two-week study first; one eligibility rule covers candidates and deferred scope; at most five start in a day for each product; each start shows in the daily batch. Eligible means trivial or small, not a project, no live duplicate, an active product, concrete evidence, and the recursion guard passed, all checked when it is applied. The guard covers candidate and deferred Start, legacy follow-up Accept, prerequisites, Boss bug filing and over-limit splits, using stored ancestry. Update the start rule in the coordinator environment.

Switches: `candidate_reviewer_start` and `coordinator_creation_guard`, both on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Shared eligibility and recursion guard
2. Candidate Start with the daily limit
3. Deferred-scope Start and the owner Yes on the shared transaction

Likely changed files:

- `tools/boss/engine/work-db/src/coordinator_creation_policy.rs` (new)
- `tools/boss/engine/work-db/src/coordinator_creation_policy_tests.rs` (new)
- `tools/boss/engine/work-db/src/candidate_review.rs`
- `tools/boss/engine/work-db/src/candidate_decisions.rs`
- `tools/boss/engine/work-db/src/deferred_scope_triage.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/gatekeeper_guard.rs`
- `tools/boss/engine/work-db/src/attentions.rs`
- `tools/boss/engine/work-db/src/followup_shape.rs`
- `tools/boss/engine/work-db/src/question_dedup.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/engine/feature-flags/src/flags/candidate_reviewer_start.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/coordinator_creation_guard.rs` (new)

Estimated size: ~19 files / ~1,300 changed lines

Reasoning: Follow-ups are only "never lost" if good ones get done without the owner.

Scope: in-scope

Effort: large

Dependencies: none

### Let the owner delegate a decision kind to the coordinator

**New — 2026-12-17.** Let the owner hand one kind of decision to the coordinator, and take it back. Each delegation names the kind, a daily limit and a condition the engine checks itself. Setting one is owner-only; every coordinator session is refused. Build the kinds the owner accepts in this design; if none are accepted, do not build this row. At the limit the next case becomes an ask. Two owner reversals in seven days switch a delegation off and say so. Uses are recorded under the delegation and shown in the daily batch.

Switch: `owner_delegations`, on (nothing is delegated until the owner acts).

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Delegation store and owner-only verbs
2. Engine checks, limits and automatic switch-off
3. Coordinator authority for delegated kinds

Likely changed files:

- `tools/boss/engine/owner-asks/src/delegation.rs` (new)
- `tools/boss/engine/owner-asks/src/delegation_tests.rs` (new)
- `tools/boss/engine/owner-asks/src/lib.rs` (from an earlier row)
- `tools/boss/engine/work-db/src/schema_owner_delegations.rs` (new)
- `tools/boss/engine/work-db/src/owner_delegations.rs` (new)
- `tools/boss/engine/work-db/src/owner_delegations_tests.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/owner_delegations.rs` (new)
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/cli/src/delegation_commands.rs` (new)
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/lib.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/feature-flags/src/flags/owner_delegations.rs` (new)

Estimated size: ~26 files / ~1,350 changed lines

Reasoning: It is the only way to reach the second load target without changing the human-only list in code.

Scope: in-scope

Effort: large

Dependencies: Report asks per day, time to seen and the share settled by Boss; Send engine-written questions to the background coordinator first

### Raise questions about unparkable work as decision cards

**Materially changed — 2026-12-17.** Questions from work that is in review, done or archived are lost to the board today. Raise them as asks on the right subject, whatever the status of the task. What changes: the feed is now the delivery path, so any subject will do; origin-gap questions go to the coordinator first and pass on marked as not reviewed when it cannot run; both switches are on by default.

Switches: `decision_cards_for_unparkable` and `origin_gap_coordinator_review`, both on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Asks on work that cannot be parked
2. Origin gaps reviewed by the coordinator first

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/decision_cards_for_unparkable.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/origin_gap_coordinator_review.rs` (new)
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/proposal_apply.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/navigator_projection.rs`
- `tools/boss/engine/work-db/src/attentions/worker_questions.rs`
- `tools/boss/engine/work-db/src/origin_gaps.rs`
- `tools/boss/engine/work-db/src/origin_gaps_tests.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_routing_tests.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_withdrawal_tests.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/app/src/app/decision_notifications.rs`
- `tools/boss/app-macos/Sources/WorkBoardCardBadgeStrip.swift`
- `tools/boss/app-macos/Sources/Models+OperatorQuestion.swift`
- `tools/boss/app-macos/Tests/BossTests/OperatorQuestionKanbanTests.swift`

Estimated size: ~19 files / ~1,000 changed lines

Reasoning: These questions are real and the owner never sees them.

Scope: in-scope

Effort: medium

Dependencies: Route every card-question writer through one admitted insert; Serve one feed of owner decisions with a lane for each

### Handle approved planner outcomes and retries without owner requests

**Materially changed — 2026-12-17.** This replaces the row "Replace planner notices with a release request and automatic re-runs". The coordinator approves the stored plan, and that is the only gate. A merged design with an approved plan creates and releases its tasks. A project that already has tasks is matched by title. An invalid or over-limit plan goes back to the coordinator. A failed run is retried once by the engine with an idempotent key, then by the coordinator a bounded number of times. None of these asks the owner.

Switch: `planner_outcome_requests`, on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Outcomes handled by the engine or coordinator
2. Bounded, idempotent retries
3. Planner notices no longer filed as owner attentions

Likely changed files:

- `tools/boss/engine/work-db/src/project_plans.rs`
- `tools/boss/engine/work-db/src/project_plans/tests.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/app/src/app/planner_ops.rs`
- `tools/boss/engine/core/src/populator.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/feature-flags/src/flags/planner_outcome_requests.rs` (new)

Estimated size: ~9 files / ~750 changed lines

Reasoning: It removes a whole kind of ask.

Scope: in-scope

Effort: medium

Dependencies: none

### Give every request premises and check them in the reconcile sweep

**Materially changed — 2026-12-17.** Withdraw an ask when its reason has gone. What changes: check just before an ask is first shown or batched, as well as in the five-minute sweep; cover only the conditions in section 8; on by default. Record the condition that failed. Nothing is deleted.

Switch: `request_premise_withdrawal`, on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Conditions and their checks
2. Check before delivery and in the sweep
3. Withdrawals by condition in the report

Likely changed files:

- `tools/boss/engine/work-db/src/request_premises.rs` (new)
- `tools/boss/engine/work-db/src/tests/request_premises_tests.rs` (new)
- `tools/boss/engine/work-db/src/owner_ask_feed.rs` (from an earlier row)
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/attention_reconcile.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/attention_reconcile_sweep.rs`
- `tools/boss/protocol/src/types/request_fields.rs` (from mono#5028)
- `tools/boss/engine/feature-flags/src/flags/request_premise_withdrawal.rs` (new)
- `tools/boss/docs/attention-lifecycle.md`

Estimated size: ~12 files / ~850 changed lines

Reasoning: 22% of asks are withdrawn before they are answered.

Scope: in-scope

Effort: medium

Dependencies: Route every card-question writer through one admitted insert; Serve one feed of owner decisions with a lane for each

### Approve several ready pull requests with one press

**New — 2026-12-17.** Needs the owner's yes to decision 3. Open the "Ready to merge" line as a list with title, size, review result and checks. Let the owner tick several and approve them once. Send one existing merge request for each pull request, with the exact head that was shown. Leave out and report any whose head has changed. Those with open findings, a check exception or a security flag cannot be ticked. Count one press. Report post-merge findings apart from single approvals.

Switch: `group_merge_approval`, on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Group approval request over the existing one
2. The list with eligibility and results

Likely changed files:

- `tools/boss/engine/app/src/app/review.rs`
- `tools/boss/engine/app/src/app/review_conflict_merge.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/review_group_merge.rs` (new)
- `tools/boss/engine/app/src/app/review_group_merge_tests.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/engine/work-db/src/owner_ask_feed.rs` (from an earlier row)
- `tools/boss/engine/work-db/src/owner_ask_exposures.rs` (from an earlier row)
- `tools/boss/app-macos/Sources/ReadyToMergeList.swift` (new)
- `tools/boss/app-macos/Sources/BossReadyToMergeCapture.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel+ReviewActions.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatAskStrip.swift` (from an earlier row)
- `tools/boss/app-macos/Tests/BossTests/ReadyToMergeListTests.swift` (new)
- `tools/boss/engine/feature-flags/src/flags/group_merge_approval.rs` (new)

Estimated size: ~22 files / ~1,150 changed lines

Reasoning: Merge presses are the largest part of the load, and this removes some with no new authority.

Scope: in-scope

Effort: large

Dependencies: Show decisions that need the owner in the coordinator chat; Report asks per day, time to seen and the share settled by Boss

### Open fleet-condition episodes and ask the background reviewer

**Materially changed — 2026-12-17.** Finish mono#5024, with two changes before it merges: both switches on by default, and the owner thresholds in section 13. It opens an episode from the existing condition registry and gives the coordinator an event. Drop any preparation for a verify command.

Switches: `fleet_episode_review` and `ci_stall_detection`, both changed to on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Switches on by default, with the thresholds in section 13
2. Rebase and merge the open pull request

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/fleet_episode_review.rs` (from mono#5024)
- `tools/boss/engine/feature-flags/src/flags/ci_stall_detection.rs`
- `tools/boss/engine/core/src/fleet_condition_sweep.rs` (from mono#5024)
- `tools/boss/engine/work-db/src/fleet_episodes.rs` (from mono#5024)
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/protocol/src/health_wire.rs`

Estimated size: ~7 files / ~200 changed lines still to change. mono#5024 is 29 files / 1,730 lines as it stands

Reasoning: A fleet-wide stop is the one thing that must always reach the owner.

Scope: in-scope

Effort: medium

Dependencies: none

### Deliver a verified escalation to the interactive coordinator

**Materially changed — 2026-12-17.** Publish an urgent ask when a fleet condition passes its owner threshold, or when an account or machine condition only the owner can fix is stopping work. For the three fleet conditions, also queue one engine-written message to the interactive coordinator. What changes: the engine acts on its own condition, so the escalation verb, its id and the verify step are gone; owner-only conditions are included; the limits cap the chat message, never the ask. Withdraw a queued message if the condition clears.

Switch: `coordinator_urgent_escalation`, on.

Wave 2: autonomy and emergencies.

Task kind: project_task

Major deliverables:

1. Urgent asks from conditions
2. Engine message to the interactive coordinator, with limits
3. Withdrawal when the condition clears

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/coordinator_urgent_escalation.rs` (new)
- `tools/boss/engine/coordinator-chat/src/queue.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/coordinator-chat/src/queue_tests.rs`
- `tools/boss/engine/core/src/coordinator_tmux/chat_delivery.rs`
- `tools/boss/engine/core/src/fleet_condition_sweep.rs` (from mono#5024)
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/engine/work-db/src/fleet_episodes.rs` (from mono#5024)
- `tools/boss/engine/work-db/src/owner_ask_feed.rs` (from an earlier row)
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/handler_helpers.rs`
- `tools/boss/app-macos/Sources/ReviewNotificationCenter.swift`
- `tools/boss/docs/coordinator-session-handoff.md`

Estimated size: ~13 files / ~900 changed lines

Reasoning: It closes the path from detection to the owner.

Scope: in-scope

Effort: medium

Dependencies: Open fleet-condition episodes and ask the background reviewer; Deliver what can wait once a day and remind by urgency

### Retire follow-up triage Accept and Forward when candidates are enabled

**New — 2026-12-17.** In the design since 2026-12-14, and never filed. With candidates on, `boss gatekeeper followup accept` and `forward` return a typed result that points to the candidate path, and the paced drain stops adding events. Convert outstanding Forward cards, and raised deferred scope, by a stable source key, so that Yes uses the shared transaction once. Change the default of `candidate_tasks` to on. Off restores follow-up triage, until the switch is retired.

Switch: `candidate_tasks`, changed to on.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Retired accept, forward and drain
2. Conversion of outstanding Forward cards
3. `candidate_tasks` on by default

Likely changed files:

- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/attentions.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/candidate_review.rs`
- `tools/boss/engine/work-db/src/deferred_scope_triage.rs`
- `tools/boss/engine/work-db/src/question_dedup.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_routing_tests.rs`
- `tools/boss/engine/work-db/src/tests/followup_gating_tests.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/feature-flags/src/flags/candidate_tasks.rs`

Estimated size: ~13 files / ~900 changed lines

Reasoning: Two paths for the same follow-up can create the work twice.

Scope: in-scope

Effort: medium

Dependencies: Let the background reviewer start obvious candidates behind candidate_reviewer_start

### Recheck candidate relevance and lapse expired candidates

**Materially changed — 2026-12-17.** Give every kept candidate a date and make the coordinator decide again on it. What changes: on by default; the outcome is start, renew or lapse, where Start uses the shared policy; the outcome shows in the daily batch; and stalled reviews fail open to the tray, with the owner attention in the merged candidate review row removed. Look again at 14 days, or when the origin pull request closes unmerged. Renew for 30 days at most twice, so nothing is held for longer than 74 days. Nothing lapses while the coordinator is unavailable.

Switch: `candidate_relevance_review`, on.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Dated second look with start, renew or lapse
2. Stalled reviews fail open without an owner attention

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/candidate_relevance_review.rs` (new)
- `tools/boss/engine/core/src/candidate_review_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/work-db/src/candidate_tasks.rs`
- `tools/boss/engine/work-db/src/tests/candidate_tasks_tests.rs`
- `tools/boss/engine/work-db/src/candidate_review.rs`
- `tools/boss/engine/work-db/src/deferred_scope_triage.rs`

Estimated size: ~11 files / ~850 changed lines

Reasoning: Without a date the candidate store is the next quiet sink.

Scope: in-scope

Effort: medium

Dependencies: Let the background reviewer start obvious candidates behind candidate_reviewer_start

### Show the Candidates tray on the board

**Materially changed — 2026-12-17.** Show the candidate store in the app. What changes: it is for looking and overriding, not for processing. It has no badge, because the dates guarantee an outcome. The daily batch links to it, and unreviewed items are marked. Accept, Reject and Restore use the merged verbs. It shows nothing new to act on, so it needs no switch beyond `candidate_tasks`. Include before and after screenshots.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Tray with origin, reason and date
2. Owner actions, with a link from the daily batch

Likely changed files:

- `tools/boss/app-macos/Sources/CandidateTray.swift` (new)
- `tools/boss/app-macos/Sources/CandidateModels.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel+Candidates.swift` (new)
- `tools/boss/app-macos/Sources/BossCandidateTrayCapture.swift` (new)
- `tools/boss/app-macos/Sources/WorkBoardColumnScrollView.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+WorkBoardSections.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardBadgeStrip.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Tests/BossTests/CandidateTrayTests.swift` (new)

Estimated size: ~12 files / ~900 changed lines

Reasoning: The owner can check and override what the coordinator did.

Scope: in-scope

Effort: medium

Dependencies: Recheck candidate relevance and lapse expired candidates

### Show a design document's question ask in the viewer sidebar

**New — 2026-12-17.** Do this before the questions move to the card-question store, so the Open document button never opens a document without them. Let a per-item question give each item its own choices or take a typed answer, and let its subject name a document. When a document has an open ask, the viewer sidebar shows it with the shared question component and answers it with the same verb as the card. When it has none, the sidebar shows attention groups as today. It needs no switch of its own: nothing writes such an ask until the next row, behind `design_doc_requests`. Include app tests for both sources and before and after screenshots.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Per-item choices and typed answers on a card question
2. Viewer sidebar reads and answers the document's ask

Likely changed files:

- `tools/boss/protocol/src/types/proposal.rs`
- `tools/boss/protocol/src/types/answer_labels.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/app-macos/Sources/Models+OperatorQuestion.swift`
- `tools/boss/app-macos/Sources/OperatorQuestionItemViews.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+OperatorQuestions.swift`
- `tools/boss/app-macos/Sources/DesignRendererView.swift`
- `tools/boss/app-macos/Sources/MarkdownDocumentChrome.swift`
- `tools/boss/app-macos/Sources/DesignRendererQuestionsPanel.swift`
- `tools/boss/app-macos/Sources/BossCustomDisclosureCaptureView.swift`
- `tools/boss/app-macos/Tests/BossTests/OpenQuestionGroupsForDocPathTests.swift`
- `tools/boss/app-macos/Tests/BossTests/OperatorQuestionCardRenderTests.swift`

Estimated size: ~13 files / ~900 changed lines

Reasoning: The sidebar reads only attention groups, so moving the questions without this would hide them.

Scope: in-scope

Effort: large

Dependencies: Serve one feed of owner decisions with a lane for each

### Ingest design-document questions as anchored requests

**Materially changed — 2026-12-17.** Read questions from a design's manifest into the card-question store instead of an attention group. What changes: the coordinator reviews them first and answers what is already settled; what is left becomes one ask for the document, with an Open document button; on by default. Close, hide or withdraw with the design as section 10 says. An answer starts one revision of the design, as today. Include the idle rule: after 21 quiet days the coordinator settles the rest or raises one ask to keep or shelve the design.

Switch: `design_doc_requests`, on.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Coordinator review of document questions
2. One ask for each document
3. Lifecycle with the design, including idle designs

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/design_doc_requests.rs` (new)
- `tools/boss/engine/core/src/attentions_detector.rs`
- `tools/boss/engine/core/src/design_detector.rs`
- `tools/boss/engine/work-db/src/design_requests.rs` (new)
- `tools/boss/engine/work-db/src/design_requests_tests.rs` (new)
- `tools/boss/engine/work-db/src/request_premises.rs` (from an earlier row)
- `tools/boss/engine/work-db/src/owner_ask_feed.rs` (from an earlier row)
- `tools/boss/engine/work-db/src/comments.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`

Estimated size: ~14 files / ~1,000 changed lines

Reasoning: Design questions reach only a window the owner does not open.

Scope: in-scope

Effort: large

Dependencies: Send engine-written questions to the background coordinator first; Give every request premises and check them in the reconcile sweep; Show a design document's question ask in the viewer sidebar

### Convert the attention backlog and hide the empty Notifications window

**Materially changed — 2026-12-17.** Convert the open attention groups by the rules in section 16. What changes: on by default, after the preview has been shown; it runs once the follow-up drain has stopped and skips groups with an active follow-up event, checking again in the claim; and the window is hidden when no group is open.

Switch: `attention_backlog_conversion`, on.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Preview and batched conversion with reasons
2. Window hidden when nothing is open

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/attention_backlog_conversion.rs` (new)
- `tools/boss/engine/work-db/src/backlog_conversion.rs` (new)
- `tools/boss/engine/work-db/src/backlog_conversion_tests.rs` (new)
- `tools/boss/engine/work-db/src/candidate_tasks.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/work-db/src/tests/attention_group_closure_reason_tests.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/attention_reconcile_sweep.rs`
- `tools/boss/app-macos/Sources/ContentViewChrome.swift`
- `tools/boss/app-macos/Sources/BossMacApp.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+Attentions.swift`
- `tools/boss/app-macos/Tests/BossTests/AttentionsTests.swift`
- `tools/boss/docs/designs/attentions.md`

Estimated size: ~16 files / ~1,100 changed lines

Reasoning: 247 groups older than a week are follow-ups that were lost in practice.

Scope: in-scope

Effort: large

Dependencies: Retire follow-up triage Accept and Forward when candidates are enabled; Ingest design-document questions as anchored requests

### Give everything held for the owner a deadline

**New — 2026-12-17.** Add a crate, `engine/holding-places`, in which each holding place declares its deadline, its default outcome and who carries it out: open asks, candidates, unreviewed deferrals, origin gaps, design questions, parked work, and automation tasks that have not started. A daily sweep counts what is overdue and returns it to whoever is responsible. If it is still overdue a day later, raise one condition for that holding place, never one for each item. Signal kinds with no rule to clear them are reported here too. Removes the stall attentions for deferred scope.

Switch: `holding_place_deadlines`, on.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Declared deadlines in `engine/holding-places`
2. Daily sweep that returns or raises overdue items
3. Overdue count in the report

Likely changed files:

- `tools/boss/engine/holding-places/BUILD.bazel` (new)
- `tools/boss/engine/holding-places/Cargo.toml` (new)
- `tools/boss/engine/holding-places/src/lib.rs` (new)
- `tools/boss/engine/holding-places/src/tests.rs` (new)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/core/src/holding_place_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/Cargo.toml`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/work-db/src/holding_places.rs` (new)
- `tools/boss/engine/work-db/src/holding_places_tests.rs` (new)
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/deferred_scope_triage.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/feature-flags/src/flags/holding_place_deadlines.rs` (new)

Estimated size: ~19 files / ~1,100 changed lines

Reasoning: It turns "never lost" into something the engine checks.

Scope: in-scope

Effort: large

Dependencies: Recheck candidate relevance and lapse expired candidates; Report asks per day, time to seen and the share settled by Boss

### Show attention health in the app

**Materially changed — 2026-12-17.** Hold mono#5053 until the new report sections exist. Then lead the pane with the measures in section 5, take the targets from the engine, and open it from the missed-target line in the strip. The existing detail stays below. Update the screenshots.

Wave 3: nothing sits.

Task kind: project_task

Major deliverables:

1. Success measures and targets at the top
2. Opened from the missed-target line

Likely changed files:

- `tools/boss/app-macos/Sources/AttentionHealthModels.swift` (from mono#5053)
- `tools/boss/app-macos/Sources/AttentionHealthPane.swift` (from mono#5053)
- `tools/boss/app-macos/Sources/BossAttentionHealthCapture.swift` (from mono#5053)
- `tools/boss/app-macos/Sources/ChatViewModel+AttentionHealth.swift` (from mono#5053)
- `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatAskStrip.swift` (from an earlier row)
- `tools/boss/app-macos/Sources/GatekeeperDigestWindow.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Tests/BossTests/AttentionHealthTests.swift` (from mono#5053)

Estimated size: ~8 files / ~400 changed lines still to change. mono#5053 is 13 files / 575 lines as it stands

Reasoning: The detail should be one click from the line that says something is wrong.

Scope: in-scope

Effort: small

Dependencies: Report asks per day, time to seen and the share settled by Boss; Show decisions that need the owner in the coordinator chat

### Retire the switches whose off state needs the old paths

**New — 2026-12-17.** Do this once every switch below has been on for four weeks and no attention group is open. Delete the switches whose off state puts work on a path the next row removes, and delete the branches that read them, so the new behaviour is unconditional. Nothing changes while the switches are on. It adds no switch; the way back is to revert it.

Switches: removes `owner_ask_feed`, `owner_ask_batching`, `planner_outcome_requests`, `design_doc_requests`, `attention_backlog_conversion`, `candidate_tasks`, `attentions_questions_backstop` and `bg_coordinator_followup_triage`.

Wave 4: removal.

Task kind: project_task

Major deliverables:

1. Switches deleted
2. Old-path branches no longer reachable

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/owner_ask_feed.rs` (from an earlier row)
- `tools/boss/engine/feature-flags/src/flags/owner_ask_batching.rs` (from an earlier row)
- `tools/boss/engine/feature-flags/src/flags/planner_outcome_requests.rs` (from an earlier row)
- `tools/boss/engine/feature-flags/src/flags/design_doc_requests.rs` (from an earlier row)
- `tools/boss/engine/feature-flags/src/flags/attention_backlog_conversion.rs` (from an earlier row)
- `tools/boss/engine/feature-flags/src/flags/candidate_tasks.rs`
- `tools/boss/engine/feature-flags/src/flags/attentions_questions_backstop.rs`
- `tools/boss/engine/feature-flags/src/flags/bg_coordinator_followup_triage.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/app/src/app/proposals.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/decision_notifications.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep/backlog_tests.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/attentions_detector.rs`
- `tools/boss/engine/core/src/populator.rs`
- `tools/boss/engine/core/src/attention_reconcile_sweep.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/pr_transition.rs`
- `tools/boss/engine/completion/src/postmortem_followups.rs`
- `tools/boss/engine/completion/src/tests/postmortem_followups.rs`
- `tools/boss/engine/work-db/src/proposals.rs`
- `tools/boss/engine/work-db/src/proposals/flags.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/candidate_review_tests.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_routing_tests.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_owner_pending_tests.rs`
- `tools/boss/engine/work-db/src/tests/upkeep_producer_tests.rs`
- `tools/boss/engine/work-db/src/tests/followup_shape_tests.rs`

Estimated size: ~31 files / ~900 changed lines

Reasoning: A switch that sends follow-ups or design questions to a removed window would lose them.

Scope: in-scope

Effort: medium

Dependencies: Deliver what can wait once a day and remind by urgency; Handle approved planner outcomes and retries without owner requests; Convert the attention backlog and hide the empty Notifications window; Retire follow-up triage Accept and Forward when candidates are enabled; Ingest design-document questions as anchored requests

### Remove the paths the decision feed replaces

**New — 2026-12-17.** Do this after the switches are retired. Remove the `work.decisions` snapshot and its notification path, the Notifications window, and the follow-up accept and forward verbs with their drain. The viewer sidebar stops reading attention groups. Keep the group views that the item navigator still uses, and keep the tables and read commands as history. No behaviour changes, so it needs no switch. If it would pass 40 files, split the app half from the engine half.

Wave 4: removal.

Task kind: project_task

Major deliverables:

1. Old decisions snapshot and notification path removed
2. Notifications window removed
3. Follow-up triage verbs and drain removed

Likely changed files:

- `tools/boss/engine/app/src/app/decision_notifications.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/attentions.rs`
- `tools/boss/engine/work-db/src/tests/followup_gating_tests.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_routing_tests.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/app-macos/Sources/AttentionsView.swift`
- `tools/boss/app-macos/Sources/AttentionModels.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+Attentions.swift`
- `tools/boss/app-macos/Sources/BossMacApp.swift`
- `tools/boss/app-macos/Sources/ContentViewChrome.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Tests/BossTests/AttentionsTests.swift`
- `tools/boss/app-macos/Sources/DesignRendererView.swift`
- `tools/boss/app-macos/Sources/DesignRendererQuestionsPanel.swift`
- `tools/boss/app-macos/Tests/BossTests/OpenQuestionGroupsForDocPathTests.swift`

Estimated size: ~30 files / ~1,400 changed lines

Reasoning: Leaving the old paths in place would keep two answers to "what is waiting".

Scope: in-scope

Effort: medium

Dependencies: Retire the switches whose off state needs the old paths
