# Human attention: one typed decision on its subject, admitted by contract and withdrawn by the engine

- **Date:** 2026-12-09
- **Status:** Design for review. This document changes no behaviour.
- **Requested by:** the repo owner on 2026-12-09.
- **Baseline:** origin `main` at `bce19d90`. Inventory figures were gathered on 2026-12-09 from the engine through the CLI. Code citations were re-read on the baseline and name a file and a symbol, not a line.
- **Scope:** `tools/boss/protocol`, `tools/boss/engine`, `tools/boss/cli`, `tools/boss/app-macos`.
- **Related designs:** [Attentions](attentions.md), [Notification dedup scoring](notification-dedup-scoring.md), [Needs Attention](needs-attention-blocked-workers-ask-the-operator-a-typed-question-on-the-kanban.md), [Background coordinator gatekeeper](background-coordinator-gatekeeper-for-worker-questions.md), [Dispatch halt state vs attention items](dispatch-halt-state-vs-attention-items.md), [Task persistence, parking and autonomous progression](task-persistence-parking-and-autonomous-progression.md), [Worker escalation that reaches the human](worker-escalation-that-reaches-the-human-without-killing-the-run.md), [Comments in the markdown viewer](comments-in-markdown-viewer.md), [Comment-triggered document revisions](comment-triggered-document-revisions.md), [Auto-populate project tasks](auto-populate-project-tasks-on-design-pr-merge.md), [Navigator work view](navigator-work-view.md).
- **Related contracts:** [Attention lifecycle](../attention-lifecycle.md), [Owner answers](../owner-answers.md), [Finding dispositions](../finding-dispositions.md).
- **Vocabulary:** "the owner" is the person the code calls the operator. "The background reviewer" is the unattended gatekeeper coordinator. "The interactive coordinator" is the coordinator session the owner chats with.

Boss asks for the owner's attention through three separate stores, and they perform very differently: questions on kanban cards get answered (71 of 77), attentions mostly get dismissed (about 8% of closed groups were acted on), and engine signals mostly never clear (262 of 306 open for more than a week). This design keeps exactly one thing that asks, says what it must contain and when the engine must take it away, and gives everything that is not a decision a home that does not ask.

## Verdict

Keep one thing that asks the owner for attention, and make the engine responsible for both its quality and its removal.

1. **One asking thing.** A _request_ is a decision with concrete options about one named subject. It lives where card questions live today (`operator_questions`) and is shown on its subject: the kanban card, or the passage of the design document.
2. **Admitted by one contract.** Every producer, whether a worker, the background reviewer, a progression agent or the engine itself, goes through one admission function in the engine. A request with no subject, no narrowed pointer to what to look at, no consequences on its options, or no recommendation is refused before it is stored. Today these rules exist only in the worker CLI.
3. **Withdrawn by the engine.** Every request declares the facts it depends on. The write path that changes a fact withdraws the request in the same transaction, and one periodic reconcile is the backstop. A stale request is an engine defect with a named owner, never a chore for the owner.
4. **Four homes that do not ask.** State the engine can describe goes on the card's status row with its remedy as a button. Follow-up ideas become _candidates_ in a collapsed tray per product. Engine notices stay in the record they describe. Fleet emergencies go to the health banner and, rarely, to the interactive coordinator.
5. **The attention-group store stops being a human surface.** Its questions become requests, its follow-ups become candidates, its engine notices stop being filed, and the Notifications window leaves the owner's view once the backlog has drained: its toolbar button is shown only while an attention group is open.
6. **Every engine signal gets a clearing owner.** Three kinds account for 283 of the 306 open signals, and none of the three has any code path that clears it.
7. **Urgent escalation takes two keys.** The background reviewer may _request_ an escalation; the engine verifies the named condition against its own health data, writes the message itself, caps and deduplicates it, and delivers it to the interactive coordinator with an id the coordinator can check. It ships off behind a flag.
8. **Measured where the owner already looks.** Acted-on share, time to answer, age of open items, candidate outcomes and escalations per week are reported by one verb and shown in one pane.

## The contested property

The contested property is **what is allowed to ask, and who is responsible when an ask is wrong or stale**.

> A request for the owner's attention is a typed decision attached to the thing it is about. It is admitted only if it passes one engine-enforced content contract, and it carries machine-checkable premises that the engine uses to withdraw it. Anything that is not a decision is never presented as one.

Four invariants follow. Each is stated at the level of the property it protects, with the dimension on which any equivalence holds.

- **One asking surface.** There is one stored kind of thing that asks, one validator in front of its only insert path, and one component that renders it. Producers are equal with respect to _admission_ (the same validator, the same refusals). They are not equal with respect to _trust_: text that originates from a worker still passes the background reviewer before the owner sees it.
- **Stale is the engine's defect.** An open request whose premise is false is a bug. The owner is the write path that changed the fact; the periodic reconcile only bounds how long a missed case can last. Dismissing is never the way stale things go away.
- **Not asking is still a decision about where it goes.** Each class that may not ask has a named home. "Do not raise a request" never means "drop it".
- **Rarity is measured, not capped.** No volume limit may silently drop a decision. The one capped channel is the interrupt for fleet emergencies, and its state stays visible on the health banner when the interrupt is suppressed.

## Problem and findings

### Three stores, three outcomes

| Store                                               | What it holds                                                  | Where the owner sees it                                                    | Open now                                                                            | Outcome                                         |
| --------------------------------------------------- | -------------------------------------------------------------- | -------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- | ----------------------------------------------- |
| Attention groups (`attention_groups`, `attentions`) | Questions and follow-ups                                       | Notifications window, navigator Attention slot; never on a card            | 256 groups / 407 members; 205 older than 7 days, 121 older than 30, oldest 178 days | 49 groups acted on against 588 dismissed        |
| Engine signals (`work_attention_items`)             | Failure and operational signals with a declared clearing shape | Per work item or per run only; no fleet-wide list or aggregate verb exists | 306 on 245 tasks; 262 older than 7 days, 156 older than 30                          | Three kinds hold 283 of the 306 and never clear |
| Card questions (`operator_questions`)               | Typed questions that park the task in Doing, Needs Attention   | On the card                                                                | 3                                                                                   | 71 of 77 answered, 2 withdrawn, 1 dismissed     |

The difference tracks placement and contract, not volume. Card questions sit on their subject, have typed answers that do something, and are withdrawn by about ten hand-written rules. Attentions sit in a separate window, mostly describe finished work, and by design never close.

### What is in the attention-group pile

- **Follow-ups on finished work.** 251 of the 256 open groups are follow-ups. 242 of those sit on tasks that are done or deleted. `engine/work-db/src/attentions/lifecycle.rs` excludes follow-ups from closure on purpose ("followups are filed as a task finishes and are meant to outlive it"), so nothing ever removes them.
- **Engine notices filed as follow-ups.** Three engine writers file notices into this store with `kind("followup")` and `source_kind("manual")`: the auto-populate outcome notice (`engine/core/src/populator.rs`, group key prefix `followup|populate`; 39 open, 15 of them on archived projects), the "planner run interrupted by engine restart" notice (`engine/app/src/app/server/startup_attentions.rs`, `raise_recovered_planner_run_attentions`), and the automation duplicate-suppression notice (`engine/work-db/src/automations.rs`, `source_kind("automation_dedup_gate")`). Each duplicates a record that already has its own surface: the project header's planner affordance with Release and Undo (`app-macos/Sources/PlannerAffordances.swift`, `PlannerRunAffordance`) and the automation suppression list (`ListAutomationDedupSuppressions`).
- **Decisions and planned work mislabelled as follow-ups.** One open follow-up reads "If the repo owner accepts that recommendation, set ...", which is a pending decision. Another is a design task that no task ever implemented. Both are invisible among the low-value items next to them.
- **Scoring that does nothing.** Every member has `score` 1 and `confidence_source` "structured". The dedup scorer is not wired: `engine/app/src/app/attentions.rs` carries a `TODO` where `decide_dedup` would be called.
- **Design questions that outlive their design.** A design question 138 days old sits on an open, untouched design PR with four options and no recommendation. There is a rule that resolves a design's questions when its PR merges and no rule for a design PR that closes unmerged.

### Why engine signals never clear

- `pr_review_cycle_bound` (209 open) is a string literal filed in `engine/completion/src/pr_transition.rs` and `engine/completion/src/run_done_declaration.rs`. It is not a constant in `engine/storage-values/src/attention_kinds.rs`, so it has no entry in `ATTENTION_LIFECYCLES` and escapes the test that every kind constant is registered. No code names it in order to resolve it. It is also load-bearing: `engine/work-db/src/unscheduled_wait.rs` reads an open one as a hold on the card.
- `ci_remediation_exhausted` (44 open) is declared `ClearedBy::HumanDecision` with the reason that clearing it "would silently hand the item a fresh budget". The budget is not in the signal: it is `tasks.ci_attempts_used`, which `retry_ci_remediation_in_tx` in `engine/work-db/src/blocking.rs` resets without resolving the signal. Nothing else resolves it either.
- `pr_review_batch_stale` (30 open) is declared `ClearedBy::HumanDecision` because it "records that a review batch was reaped". It is a record of something that already happened, held open as if a decision were pending.
- `ClearedBy` has no shape for "the work item ended", and `HumanDecision` does not say where the human decides. 42 of the 101 registered kinds declare `HumanDecision`. Since engine signals are deliberately not rendered on cards ([Dispatch halt state vs attention items](dispatch-halt-state-vs-attention-items.md)), a kind declared this way with no card question and no button has no place where the decision can be made.

### Where the content rules are enforced today

- The labelled explanation (`Context:`, `Yes:`, `No:`, `Recommendation:`, `Details:`) is checked in `cli/src/propose/explanation.rs` only. The engine's `engine/proposal-validation` does not check it.
- `OperatorQuestion` in `protocol/src/types/proposal.rs` is `{ text, answer_type, explanation }`. It has no field for a subject, for what to look at, or for a recommendation. The app recovers the recommendation by parsing prose (`recommendedOption(among:)` in `app-macos/Sources/OperatorQuestionExplanation.swift`). A subject exists only inside per-item choices.
- Nine production `INSERT INTO operator_questions` statements in six modules of `engine/work-db/src` write question rows: the shared `insert_question_row` in `gatekeeper.rs`, two decision-card inserts in `gatekeeper_resolution.rs`, one each in `progression_ladder.rs` and `review_scope_gate.rs`, two in `prerequisite_edge_resolution.rs` (one records an already-answered question, one promotes a waiting linked question by copying its stored JSON), and two inside the SQL trigger in `question_dedup.rs` that promotes a linked question the same way. None of them runs a content check, so every engine-authored question bypasses the CLI rules entirely. This week's examples (process narrative on forwarded cards, a popover pointing at "the changes above" with nothing above) are what that produces.

### Two dead ends and one missing channel

- A question from an item that cannot be parked (already in review) skips the background reviewer, is stored as withdrawn and appears only in Notifications (mono#4384). On 2026-12-09 the owner chose to keep this rule in mono#4390. Notifications is the surface the owner does not read.
- Dismissing a card question leaves the task `blocked` with `blocked_reason = 'question_dismissed'` and `autostart = 0` (`engine/work-db/src/question_dismissal.rs`). The note the owner typed goes nowhere.
- The background reviewer's only channel to the owner is a card. `engine/app/src/app/background_confinement.rs` denies it `CoordinatorChat` and `SetCoordinatorHandoff`. It is driven by events, and no event describes a fleet-wide condition, so during an outage it is never asked. The engine has health issue kinds for an unreachable endpoint (`infrastructure_outage` in `engine/progression-network-gate/src/lib.rs`) and a stalled merge poller (`engine/merge-poller/src/pass_trace.rs`), and no detector for "CI is not moving".

## Goals

- One model of "a thing that needs the owner", with a high bar and explicit examples of what does not qualify.
- Every request says why the owner is seeing it, exactly what to look at, what each choice does, and which choice is recommended, and it says nothing about how it reached them.
- Every request is attached to its context: the card, the passage of the design document, the PR and files it is about.
- Every request, signal and candidate stops being shown when its premise stops being true, with a named owner for each trigger and no indefinite accumulation.
- A defined raising bar for each kind of agent, with the background reviewer as the filter in front of the owner.
- Design-document questions anchored in the document, alongside comment threads, with a rule for abandoned designs.
- A rare, verified, rate-limited path from the background reviewer to the interactive coordinator.
- Follow-ups that are never lost and never in the way: linked candidates with an origin, a rationale, dedup, expiry and one-click accept or reject.
- A decision for each of the three stores and for the existing backlog.
- Numbers that say whether this works, visible in the app.

## Non-goals

- **A new outbound channel.** No Slack, email or digest. The task-persistence design made the same choice, and nothing here needs one.
- **Mirroring requests into GitHub PR comments.** That would create a second place to answer, on a surface the engine cannot withdraw from.
- **Timeouts or automatic answers on decisions.** The Needs Attention design ruled out "No automatic Yes or No", and a decision that answers itself is not the owner's decision. Age is shown and reminded instead.
- **A per-day cap on requests.** The task-persistence design rejected it because it hides a breach by dropping questions. Volume is measured and treated as a defect to fix at the producer.
- **Changing which actions are human-only.** The list in `engine/core/src/bg_coordinator/environment.rs` (merges, security and check exceptions, feature flags, traffic allocation, dispatch pause overrides, destructive actions, critical priority) is an input here.
- **Moving every engine signal to a typed board field.** This design fixes the rule and the kinds that dominate the backlog. It does not re-home each of the 101 registered kinds.
- **Redesigning the comment-thread substrate.** Anchors, the margin and answer agents are reused as built.
- **Re-opening historical deferred scope.** Scope a task was asked to deliver and did not is not optional work. Existing deferrals stay real, gated, linked tasks as mono#4399 built them, and nothing reclassifies or migrates them. New deferrals are classified explicitly as later work or blocked (section 11): `later` goes through candidates, and `blocked` goes to durable origin-gap records.
- **Deleting anything.** Every closure is a recorded state change with a reason, as in the attention lifecycle contract.
- **Redoing work in flight.** Narrative removal (mono#4540, merged), the merge popover (mono#4542 merged, mono#4502 open), CI retry (mono#4541, merged), the Start review button (mono#4549), creator labels (mono#4553, merged), subject headers (mono#4390) and the single choice component are prerequisites, not scope.

## Alternatives considered

Each alternative is followed by the reason it was not chosen and the fact that reason rests on, so the rejection can be checked.

### A. Repair the attention-group store in place

Wire the dedup scorer, add closure rules for follow-ups, and show groups on cards.

Not chosen. The store holds two populations that need opposite treatment: a question holds something up and must be answered, and a follow-up holds nothing up. One list with one badge gives them the same weight, which is how five questions came to sit among 251 follow-ups. Ranking would not help, because the inputs carry no signal: `score` is 1 and `confidence_source` is "structured" for every member. Showing groups on cards would mean building a second question renderer next to the one that already gets 71 of 77 answered. Precedent: the Needs Attention design kept card questions out of this store on purpose, and the two outcomes in the table above are the result.

### B. Make everything a card question

File follow-ups, notices and signals as questions so that everything is on a card with buttons.

Not chosen. A card question parks its task, and 242 of 251 follow-up groups are on tasks that are finished, so there is nothing to park. At the December inflow (80 groups in nine days) this adds roughly nine cards a day to a column that holds three. It also breaks the rule in [Owner answers](../owner-answers.md) that a question on the board is a decision and never a to-do: a follow-up is a suggestion with nothing waiting on it.

### C. One inbox that lists everything

Keep the stores and add a single window that lists requests, signals and candidates together.

Not chosen. It is the Notifications window again. The property that failed there is detachment from context, not the lack of a list. An index already exists and is kept: the navigator Attention slot lists what needs the owner and opens the subject. A second place to act is what this design removes.

### D. Follow-ups as task rows

Create each proposed follow-up as a task that does not start on its own, or add a `candidate` task status or a fifth board column.

Not chosen. A task row counts as open work everywhere: `schedule_project_postmortem` in `engine/work-db/src/project_postmortem.rs` requires zero open tasks, and `engine/work-db/src/stuck_report.rs` reports a todo that will not start on its own as `S21_manual_start`. Most suggestions are declined (588 dismissed against 49 acted on), so most such rows would be created only to be cancelled. A new status or column would have to be taught to every status-aware surface.

Two pieces of existing practice had to be checked against this. First, the auto-populate design rejected a `proposed` status because `autostart = false` was enough for staged tasks. That reasoning does not transfer: staged tasks come from an approved design and nearly all are released, while follow-ups are unrequested and mostly declined. Second, since mono#4498 the background reviewer's Accept already creates a parked task for the proposals it accepts (`GatekeeperFollowupAction::Accept`). That is this alternative in use for a subset. This design splits it in two: Keep leaves the proposal a candidate, and Start creates a task that runs on its own, for the few candidates that are obvious and strong (section 11). The tasks Accept has already created stay tasks (see Risks).

### E. Let the background reviewer write to the coordinator chat

Lift the denial of `CoordinatorChat` so the reviewer can message the interactive coordinator directly.

Not chosen. The reviewer reads worker-authored text, which is untrusted and fenced in its prompt for that reason. A write channel from that session into the one session that acts with the owner's authority is a path from any worker's output to the coordinator. The receiving session could not tell a genuine message from an induced one. The chosen path keeps the denial and has the engine write and verify the message.

### F. Escalate on engine thresholds alone

Skip the reviewer; the engine messages the coordinator when a condition has lasted long enough.

Not chosen as the only key. A threshold cannot tell a quiet evening from stalled CI, or a planned change from an outage, without reading context, and the owner asked for a guard that can make that call. It is kept as the fallback at a higher threshold, because the reviewer needs the same network and model service that an outage may have taken away.

### G. Raise the escalation as a card question

Not chosen. A fleet condition has no work item as its subject and no options: "the endpoint is unreachable" is state. It fails the admission test below, and a card does not interrupt anyone.

### H. Design questions as comment threads only

Turn every manifest question into a comment thread at its anchor.

Not chosen as the whole answer. A thread has replies, not choices: no consequence per option, no recommendation, no bound answer, and nothing that lists it under what needs the owner. Answer agents reply to threads, which is the wrong actor for a decision that belongs to the owner. The part that fits is kept: free-text questions become threads.

### I. Keep design questions as attention groups and add anchoring

Finish the original plan: leave the storage alone and place the existing sidebar items at their anchors.

Not chosen. It fixes placement and leaves the rest: no rule for an abandoned design, no requirement for a recommendation, and a second renderer and answer path beside the card component.

## Chosen approach

### 1. Five classes, one of which asks

| Class           | What it is                                                       | Where it lives                                                                                                 | Does it ask?  |
| --------------- | ---------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- | ------------- |
| Request         | A decision only the owner can make, with something waiting on it | On its subject: the kanban card or the passage of the design document. Indexed by the navigator Attention slot | Yes           |
| State           | A condition the engine can describe, with a known remedy         | The card's status row and popover, the project header, or the health banner, with the remedy as a button       | No            |
| Candidate       | Optional work nobody is waiting on                               | The Candidates tray of its product, with a chip on the card that proposed it                                   | No            |
| Notice          | Something that happened and needs no decision                    | The record of the thing that happened                                                                          | No            |
| Fleet emergency | An engine-verified condition that stops work across the fleet    | Health banner and system notification; rarely, a message to the interactive coordinator                        | It interrupts |

The older rule from [Dispatch halt state vs attention items](dispatch-halt-state-vs-attention-items.md) still decides between the first two: if every open instance vanished, would the board still show what is going on? If yes, it is state.

### 2. The admission test

A request is admitted only when all five hold.

1. **Something concrete waits on it:** a work item, a PR, a staged batch of tasks, or a design.
2. **The engine and its agents cannot settle it.** Either the automatic remedies were tried and are recorded as exhausted, or the action is on the human-only list.
3. **It can be put as two to six concrete options**, each with what happens next, and with a recommendation.
4. **It has a subject the owner can open.**
5. **It has at least one premise the engine can check.**

What does not qualify, and where it goes instead:

| What an agent might raise                                                     | Why it is not a request                      | What happens instead                                                                    |
| ----------------------------------------------------------------------------- | -------------------------------------------- | --------------------------------------------------------------------------------------- |
| A CI build failed with no failed job                                          | The engine can settle it                     | Automatic retry (mono#4541). If retries run out it is state on the card                 |
| "Please review the whole PR"                                                  | No narrowed thing to look at                 | Refused at admission. The producer names the files, findings or checks, or does not ask |
| AI review reached its cycle limit                                             | State with a known remedy                    | Card status with a Start review button (mono#4549)                                      |
| "This task will wait for PR X"                                                | Nothing to decide                            | Dependency state on the card (mono#4257)                                                |
| "Say how many questions a drill retry repeats"                                | Nothing waits                                | Candidate, which the background reviewer may reject as too small                        |
| "If the repo owner accepts that recommendation, set ..." filed as a follow-up | It is a request in the wrong class           | The background reviewer raises it as a decision with options                            |
| A design question with four options and no recommendation                     | Fails rule 3                                 | Refused until it carries a recommendation or says why none can be given                 |
| "Planner run interrupted by engine restart. Investigate and re-run."          | The engine can settle it                     | The engine re-runs the planner once                                                     |
| "Possible duplicate of task X" from an automation                             | Nothing to decide                            | The suppression record                                                                  |
| "Infrastructure is unreachable"                                               | No options                                   | Fleet emergency                                                                         |
| "Auto-populated 8 staged tasks. Review them, then run `boss project release`" | It qualifies, and is filed in the wrong form | A request on the project with Release and Undo buttons                                  |

### 3. The content contract

The contract is a set of typed fields stored beside the question and checked by one function. The fields are a value of their own, written to a new nullable column `request_json` on `operator_questions`. They are not added to `OperatorQuestion` in `tools/boss/protocol/src/types/proposal.rs`, and the reason is checkable: on the baseline that type is built by struct literal at 160 places in 58 files (37 of them test files) and it rejects unknown keys, so one more field on it is a mechanical sweep across three PRs that delivers nothing by itself. What workers and the background reviewer send therefore keeps its shape, the admission function derives the fields from it (below), and the board projection `OperatorQuestionView`, which is constructed only through its builder, gains one optional field that carries them to the app without touching a call site. Rows written before this change have no fields and stay readable. The subject alone is also written to two indexed columns (its kind and its key), so that the write path that ends a subject can find the requests that depend on it (section 6).

| Field          | Rule                                                                                                                                                                                                                                       |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Subject        | A work item (with its PR when one is bound), a project, or a document path with an anchor. Set by the engine from the caller's context. Never free text                                                                                    |
| Reason         | One of a closed set: an action only the owner may take; a choice that changes what gets built; automatic remedies exhausted; instructions that conflict; a release held for confirmation. Plus at most two plain sentences on why this one |
| Look at        | One to five typed pointers: a PR file with a line range, a CI job, a review finding, a document anchor, a work item, a staged batch. Or an explicit "nothing to inspect" with a reason. A bare PR link is not a pointer                    |
| Choices        | Two to six. Each has a label, one sentence on what the engine does next, and the bound action it already has today                                                                                                                         |
| Recommendation | A choice and a one-line reason, or an explicit "no recommendation" with the reason                                                                                                                                                         |
| Details        | Free text, collapsed. Technical evidence, symbols and links belong here and nowhere else                                                                                                                                                   |
| Premises       | At least one. The engine derives the default set from the subject; a producer may add more                                                                                                                                                 |
| Producer       | Which kind of producer raised it. Used for measurement. Never rendered                                                                                                                                                                     |

**Why the fields are typed.** The four principles the owner stated map to structure, not to wording advice. "Why am I seeing this" is the reason class, and the component renders a fixed phrase for each class, so that line cannot carry process narrative. "Exactly what to look at" is the pointer list, and each pointer opens the exact place. "Choices must be obvious" is one button per choice with its consequence beneath and the recommendation marked inside its own button, read from the field instead of parsed out of prose. "About the decision, never how it reached them" is the producer field being stored and not shown.

**Lints on the owner-visible fields.** The existing checks are reused where they live today: `question_internal_id_error` and `owner_voiced_label` in `tools/boss/protocol/src/types/answer_actions.rs`, and `OperatorQuestion::validate_no_cli_instructions`. Two are added: a reference to content that is not there ("above", "below", "attached", "the changes") when no pointer is present, and process vocabulary ("forwarded", "relied on", the names of internal roles) outside Details. Word lists can be evaded and are only a backstop. The typed subject, the typed pointers and the fixed reason phrase are what carry the property.

**One function, one insert.** The admission function lives in `tools/boss/engine/proposal-validation`, which `work-db` already depends on. It returns an admitted value that only it can construct, and the single insert function for `operator_questions` accepts nothing else. The five statements that write new question text (the shared insert, the two decision-card inserts, the progression ladder and the review-scope gate) become calls to it. The other four do not author text. Three promote a waiting linked question by copying JSON that was stored earlier, so the link row is admitted when it is written. One records a question that was answered before it was shown. A test that scans the non-test `work-db` sources asserts that the only `INSERT INTO operator_questions` statements are the admitted insert and those four named statements, so a new writer cannot bypass the contract.

**Workers do not need a new format on day one.** The labelled explanation maps to the fields one to one: `Context:` to the reason sentences, `Yes:` and `No:` to the two consequences, `Recommendation:` to the recommendation, `Details:` to details. The admission function parses the labels the CLI already requires into the fields. That is the only place prose is parsed: a failure there can still be returned to whoever wrote the text, and the app reads fields for every row that has them instead of parsing labels a second time. The CLI gains `--why <reason class>` and a repeatable `--look-at <pointer>`, writes them as two more labelled sections (`Why:` and `Look at:`, one pointer per line in a fixed form), and checks its own output with the same parser before sending. The parser sits in `tools/boss/protocol` beside the label definitions, because the CLI does not depend on the engine's validation crate. The worker instructions in `tools/boss/engine/worker-settings/src/operator_question.rs` gain the pointer rule.

**Engine producers use templates.** Each engine-authored question (finding decisions, prerequisite edges, the review-scope gate, the file-count split, the progression ladder) gets a static template that passes the contract, and a test asserts that every template does. When text written by an agent fails admission, the refusal is returned to that agent once as a typed error. If the second attempt fails, the engine files its own template for that trigger and places the agent's text under Details. A refusal therefore never drops a decision and never shows unvetted text above the fold.

**Shadow first.** The validator ships counting what it would refuse, by rule and by producer, and admits everything. Enforcement is the flag `request_admission_enforce`. This study validates one option; it does not choose between options. The criterion for turning the flag on is that engine producers show zero would-refuse for seven days. A high would-refuse rate for workers is fixed in the worker instructions, not by relaxing the contract.

### 4. Where a request appears

| Subject                                                                                        | Where the owner sees it                                                                                                                                                                 |
| ---------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A work item that can be parked                                                                 | On its own card in Doing, Needs Attention. This is today's behaviour                                                                                                                    |
| A work item that cannot be parked (in review, finished, held for another reason), or a project | A decision card in Needs Attention whose header names the subject and its PR, plus a chip on the subject's own card that opens it                                                       |
| A design document                                                                              | In the document margin at its anchor, plus one decision card for the document ("3 questions on the design for ...") with an Open document button, plus a chip on the design task's card |

The decision card is not new machinery. The background reviewer's `RaiseCard` resolution and its follow-up Forward action already create a parked decision-card item, and mono#4390 gives such cards a subject header. This design makes that the rule for every subject that cannot hold the question itself.

This deliberately replaces a current rule. Today a question from a task already in review is stored as withdrawn and appears only in Notifications (mono#4384), and on 2026-12-09 the owner chose to keep it in mono#4390. It was right while Notifications was the only other place to put it. Under the flag `decision_cards_for_unparkable` the question goes to a decision card instead, and the task itself stays in review exactly as it does today.

The navigator Attention slot stays as the index: it counts open requests and opens their subject. The `work.decisions` feed and the "Decision needed" system notification stay, and the feed's query in `tools/boss/engine/app/src/app/decision_notifications.rs` is widened to include decision cards and document subjects. Nothing is mirrored to GitHub.

### 5. How a request is answered

One component renders every request, in this order: the reason line, the pointers, one button per choice with its consequence, the recommendation inside its button with its reason, the age, and a collapsed Details. That component is in flight as a separate change; this design supplies its fields and does not build a second one. Answers go through the existing answer verb. No new verb is needed.

**"None of these" always exists, and it leads somewhere.** Every request offers it, and it requires a note. Today it maps to `DismissOperatorQuestion`, which leaves the task blocked as `question_dismissed` with nothing reading the note. Under the flag `none_of_these_guidance`, the note goes back to whoever asked:

| Who asked                                        | What the note does                                                                                                                                                    |
| ------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A run that is waiting or can be dispatched again | The item is dispatched again with the note as guidance from the owner, through the existing restart-after-answer path                                                 |
| The background reviewer, through a decision card | A new reviewer event carries the original question and the note. The reviewer re-briefs the item or raises a rewritten request                                        |
| The engine, from a template                      | The template declares the outcome. The default is that the condition stays visible as state with its buttons and the request is not raised again for the same premise |

This also closes the gap the Needs Attention design left open (no free-text answer). A loop of asking and declining is bounded by the reviewer's existing cap of four events per item per hour and by the progression ladder. With the flag off, dismissal behaves as it does today.

### 6. Lifecycle: premises the engine checks

A premise is a typed fact. A request stays open while all of its premises hold and is withdrawn the moment one does not. The withdrawal records which premise failed.

| Premise                         | True while                                                                               | The write path that owns the trigger                                                    |
| ------------------------------- | ---------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| Work item open                  | The item is not done, deleted or archived                                                | The status, delete and archive writers in `work-db`                                     |
| PR open                         | The PR is neither merged nor closed                                                      | The PR transition in `tools/boss/engine/completion/src/pr_transition.rs`                |
| Asking run waiting              | The run that asked is still parked on this question                                      | Execution terminal and restart paths                                                    |
| Check failing                   | The named check is red on the PR's current head                                          | CI watch in `tools/boss/engine/merge-poller/src/ci_watch.rs`, on head change or success |
| Dependency unmet                | The prerequisite is not done                                                             | `tools/boss/engine/work-db/src/prerequisite_edge_resolution.rs`                         |
| Finding open                    | The finding has no disposition                                                           | `tools/boss/engine/work-db/src/finding_decision.rs`                                     |
| In the manifest, design PR open | The question is in the manifest at the PR's head and the PR is open                      | Manifest ingestion on head change; the PR transition                                    |
| Staged batch unreleased         | The planner run's tasks are still staged and the project is not archived                 | The release, unpopulate and archive handlers                                            |
| Planner run still latest        | The failed planner run is still the project's latest run and the project is not archived | The planner run writers and the archive handler                                         |
| Producer reconciles             | The producer's own check says so                                                         | The named producer. An escape hatch, counted separately                                 |

**Inline first, reconcile second.** The write path that changes the fact withdraws dependent requests in the same transaction. There is precedent: the SQL trigger `operator_questions_task_override` already withdraws a question when its own task is deleted or its status is edited. Premises extend that to subjects other than the row's own item (a decision card about another task, a document, a staged batch) and to facts the trigger cannot see (a check, a finding, a dependency). A generic pass in the existing five-minute `attention_reconcile_sweep` evaluates every open request's premises and withdraws any that are false. Each withdrawal made by the sweep is counted as a missed inline owner. That count is a defect measure with a target of zero, which is what makes "stale is the engine's defect" checkable.

**No accumulation.** The engine-derived default premise for every subject is bounded by the life of that subject: the work item is open, the PR is open, the design PR is open, the batch is unreleased. A request cannot outlive its subject. A subject that stays open for months is visible as "open beyond N days" in the report.

**No timers on decisions.** Time never answers or withdraws a request. Age is shown on the request, the existing `remind_after` re-notifies, and the report counts requests open beyond three and seven days.

**Existing withdrawal rules move one at a time.** The hand-written rules (about ten distinct `withdrawn_reason` values today: dedup supersession, linked-item dismissal, work resumed and so on) are restated as premises one by one and stay in place until each is covered. What a parked item does when its question is withdrawn is unchanged.

**The risk is a wrong withdrawal.** A bug in a premise evaluator could withdraw a live decision. A withdrawal is a status change that records the premise that failed; the row is never deleted. The report lists every premise withdrawal, and the flag `request_premise_withdrawal` ships off in a mode that records what it would withdraw. This study validates one option. The criterion for turning the flag on is seven days of would-withdraw records with none judged wrong.

### 7. Engine signals: every kind gets an owner for its clearing

Engine signals stay state. They are not rendered as questions and this design does not put them on cards. What changes is that the clearing contract becomes complete.

- **Every kind is a registered constant.** `pr_review_cycle_bound` becomes a constant with a lifecycle entry, and a test fails when a string literal is passed as a kind to the filing function.
- **`pr_review_cycle_bound` clears exactly when the hold ends:** a review run started after the signal was filed, the PR merged or closed, or the item ended. Because `engine/work-db/src/unscheduled_wait.rs` reads the open row as the hold on the card, clearing at those moments keeps the wait projection correct. The owner's decision point is the Start review button from mono#4549.
- **`ci_remediation_exhausted` clears on the owner's retry** (`retry_ci_remediation_in_tx`), on green required checks for the PR's current head, or when the item ends. The registry's stated reason is corrected: the budget is `tasks.ci_attempts_used`, so resolving the signal grants nothing.
- **`pr_review_batch_stale` is filed already resolved.** It is a record of a batch that was reaped. The record is kept and nothing stays open.
- **Signals end with their item.** The registry gains a per-kind "ends with its item" property, on by default. When an item becomes done, deleted or archived, its open signals resolve with that reason. The transition that ends the item is the positive evidence.
- **A kind that waits for the owner must say where the owner decides.** Each of the 42 kinds declared `HumanDecision` names its decision point: a card question, a card button or a command. A test asserts that the named action resolves the kind. A kind with no decision point is a finding, and the audit either gives it one or changes its clearing shape.
- **Stale kinds are reported.** The report lists kinds whose open items are older than seven days with no resolution of that kind in thirty days. That is the runtime check that the registry alone could not provide: all three of the dominant kinds would have appeared on it.

These clears change what the wait projection reports, so they sit behind the flag `attention_signal_clears`.

### 8. Status popovers are state with a button

A status popover (CI, AI review, merge, worker, revision) describes state. It follows four rules.

1. Its text is written by the engine from typed fields. Model output appears only inside a labelled, collapsed Details.
2. If the state names something the owner can do, the popover carries that action as a button from the shared component.
3. It never refers to content it does not show.
4. It says who acts next (mono#4502 does this for merge states).

A table-driven test over every status kind and state builds the popover model and asserts all four rules. For rule 4 it asserts that the model names who acts next, which mono#4502 supplies for merge states and this change supplies for the other kinds. The merge popover model is built in `tools/boss/engine/work-db/src/merge_popover.rs` and the rest in `tools/boss/app-macos/Sources/WorkCardStatus.swift`, so the test has an engine half and an app half. This lands after mono#4549 and mono#4502 so that it pins their behaviour instead of racing it.

### 9. Who may raise what, and who filters

| Producer                                  | May propose                                                                                                        | What stands between it and the owner                                                                                                                                                                                                                                                                                                                  |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Worker (implementation, design, revision) | A question when blocked; follow-up proposals; a deferred-scope declaration; an effort escalation                   | The background reviewer sees every one first and may answer, push back, re-brief, rewrite and forward, or raise a card. A worker never writes to the owner directly. `boss propose attention`, which files an engine signal with free text today, is rerouted to the reviewer as a live blocker report, the path `boss propose blocked` already takes |
| Design worker                             | Questions in the manifest beside the design                                                                        | The same admission function, run when the worker declares done (so it can fix a refusal) and again at ingestion                                                                                                                                                                                                                                       |
| Background reviewer                       | Answers, rewritten questions, decision cards, keep, start or reject on follow-ups, a request for urgent escalation | Its text passes the same admission. One retry, then the engine's template                                                                                                                                                                                                                                                                             |
| Progression agents                        | Questions through the same insert                                                                                  | Admission                                                                                                                                                                                                                                                                                                                                             |
| Engine components                         | Templated requests                                                                                                 | Admission at build time: a test runs every template through the validator                                                                                                                                                                                                                                                                             |
| Interactive coordinator                   | Nothing to the owner; it is already talking to them                                                                | Not applicable                                                                                                                                                                                                                                                                                                                                        |

**The bar for workers.** Ask only when blocked and when the answer changes what happens next. Name what to look at. Never ask for a review of a whole PR. Propose a follow-up only when a maintainer would schedule it. The bar is enforced by the filter, not by the wording: the current instructions already say "only include genuine, actionable proposals", and inflow still rose from 6 groups in June to 80 in the first nine days of December.

**Failing open.** When the reviewer times out or hits its cap, a question is promoted as it stands, which under enforcement means it already passed admission when it was submitted. A follow-up proposal goes into the tray marked unreviewed. Neither is dropped.

### 10. Design-document questions

**The manifest keeps its name and gains fields.** The sibling `<doc>.attentions.json` is kept so that the 27 existing manifests and the design-worker instructions stay valid. Each entry may now carry `quote` (the exact passage, used with the heading `anchor` to locate it), `why`, a consequence per choice, and `recommendation`. The design worker's done declaration validates the manifest with the admission function and, under `request_admission_enforce`, refuses with a typed error while the worker can still fix it. In shadow it records what it would refuse. The check reads the manifest beside the document in the run's workspace. The manifest entry type, private to `tools/boss/engine/core/src/attentions_detector.rs` today, moves into `tools/boss/protocol` so that the done check and the detector read one definition.

**Ingestion makes requests.** Under the flag `design_doc_requests`, the detector in `tools/boss/engine/core/src/attentions_detector.rs` stops creating an attention group and creates requests whose subject is the document and anchor, resolved through the existing `comment_anchor` crate. An entry whose passage cannot be found falls back to its heading, and failing that is listed in an "Unanchored questions" strip. An entry that fails admission is not shown as a request; the design task's card says how many could not be shown and why.

**Storage.** `operator_questions` allows one open row per work item (the unique index `operator_questions_one_open_per_item`), and a document usually has several open questions. Document requests are therefore stored against the document's decision-card item with subject kind "document" and the document path as subject key, and the unique index is narrowed to rows whose subject is a work item. The decision card lists its document's open requests and completes when the last one is answered or withdrawn. Every reader that assumes one open question per item is audited in the same change.

**Free-text questions become threads.** An entry of type `prompt` has no choices, so it becomes a comment thread at the same anchor, opened by the engine. The owner replies in the thread and the existing comment-triggered revision flow takes it from there. Questions and threads therefore share anchors and the margin and sit side by side. They are not one record type, because a choice has a bound answer and a thread has replies.

**In the document.** Both viewer paths (the document read from disk and the document read from the PR) show a marker in the margin at each anchor, using the comment layer's anchor map. Opening a marker shows the request in the shared component. The flat sidebar in `DesignRendererQuestionsPanel.swift` shrinks to the unanchored strip.

**Applying answers.** The existing behaviour is kept: the answered set produces one revision of the document (today's `build_qa_brief` and the task it creates, "Apply answered questions to ..."). It is dispatched when the last open question is answered or when the owner presses Apply answers on the document's decision card. Apply answers is one new engine request, because the verb that does this today acts on an attention group; answering a question still needs no new verb. The manifest at the PR's head is the source of truth for which questions are live, so a revision that removes a question withdraws it by premise.

**Abandoned designs.** One rule per way a design can stop.

| What happened to the design                           | What happens to its open questions                                                                                                                                                                                                                                                                  |
| ----------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| PR merged                                             | Closed as merged (today's rule), and counted as "closed unanswered by merge"                                                                                                                                                                                                                        |
| PR closed without merging                             | Withdrawn: the premise "design PR open" is false                                                                                                                                                                                                                                                    |
| Design task deleted or archived, or project archived  | Withdrawn                                                                                                                                                                                                                                                                                           |
| Design task parked                                    | Hidden with the parked task and shown again with it                                                                                                                                                                                                                                                 |
| PR open with no commit, comment or answer for 21 days | The engine raises one request on the design: keep it open, or shelve it. Shelving archives the design task and withdraws its questions; the engine does not close pull requests, so the PR is left as it is. Asked once per idle window, and withdrawn by the idle check itself if activity resumes |

The last row is what would have handled the 138-day question. It is consistent with "no timers on decisions": time raises a question and never answers one.

### 11. Follow-ups as candidates

**A candidate is a proposal row, not a task.** It has a name, a description, a required rationale, an effort and kind, and one or more origins. Each origin is the work item and PR that proposed it, set by the engine. Candidates get their own tables. Reusing the attention member rows was considered and not chosen: those rows carry the proposal fields, but they have one group and no review date, so a migration is needed either way, and keeping them would keep every reader of the attention tables filtering by kind indefinitely.

**How one arrives.** Workers keep calling `boss propose followup-task` with a name, description and rationale. Under the flag `candidate_tasks` the proposal becomes a candidate awaiting review instead of a member of a follow-up group, and the existing follow-up trigger asks the background reviewer for one of four verdicts:

- **Keep:** it appears in the tray.
- **Start:** it is obvious and strong, so the reviewer accepts it and the task starts on its own (below).
- **Reject**, with a reason from a closed set: duplicate, already done, too small, not actionable, outside the product.
- **Raise as a decision:** it is really a request, and goes to a decision card.

Keep and Start replace the reviewer's current Accept, which creates a parked task. If the reviewer times out, the candidate appears in the tray marked unreviewed.

**Start, for obvious and strong candidates.** The reviewer chooses Start only when a maintainer would schedule the work without discussion: the scope is unambiguous, the rationale names concrete evidence (a failing check, a reproduced bug, a missing test for code that just changed), and the work is worth doing now. The engine then checks what it can: the effort is trivial or small, the kind is not a project, intake found no duplicate, the product is active, and the candidate was not proposed by a task the reviewer itself started, so started work cannot start more work. A Start that fails a check is recorded as Keep with the failed check as its reason. A started candidate becomes an ordinary task linked to its origins, labelled as created by the background reviewer (mono#4553), and dispatched like any other task. It asks the owner nothing, shows on the board as work in progress, and can be stopped like any task. It reuses the path today's Accept takes, with autostart on. Start is the flag `candidate_reviewer_start`, which ships off. With it off, a Start verdict is recorded as would-start and the candidate is kept in the tray, so the owner's own accept or reject on it is the evidence. The criterion for turning the flag on is two weeks in which the owner accepted at least nine in ten of the would-start candidates they decided.

**Project postmortem follow-ups arrive the same way.** Today `reconcile_postmortem_followups` in `tools/boss/engine/completion/src/postmortem_followups.rs` turns each entry the postmortem worker writes (a name, a description and the evidence) straight into a project task, labelled by its creator (mono#4553). Under `candidate_tasks` each entry becomes a candidate instead. Its origin is the postmortem task and its PR, its rationale is the evidence, and it goes through the same intake dedup and reviewer verdicts. Accepting or starting one creates the task in the postmortem's project, as the direct path does today. The artifact rule is unchanged: a missing or malformed artifact is still an error recorded on the postmortem task. With the flag off, postmortem follow-ups are created as tasks as they are today.

**Dedup at intake.** The existing fingerprint in `tools/boss/engine/automation-dedup` is compared against three sets: open tasks in the product (reject as duplicate, with a link), open candidates (merge as an additional origin, shown as "proposed by 3 tasks", which is itself a signal of value), and candidates the owner rejected in the last 90 days (reject as previously declined, so a "no" is remembered).

**Where they live.** Each product's Backlog column ends in one collapsed strip, "Candidates · N". It has no colour and no badge, it does not count toward the navigator Attention slot, and it sends no notification. Expanded, each row shows the name, a chip for its origin that opens the origin card and PR, the rationale, the effort, the age, and Accept and Reject. The card that proposed a candidate shows a "2 follow-ups" chip that opens the tray filtered to them.

**One click.** Accept creates an ordinary Backlog task linked to its origins, as if the owner had added it. Reject closes the candidate, with an optional reason. Apart from Start, the background reviewer cannot accept; workers cannot accept or reject.

**Expiry and relevance.** Nothing waits on a candidate, so candidates are the one place where time may close something. This is a named exception to positive evidence only, and it is safe because a lapsed candidate strands no work, stays listed and can be restored.

| Event                                                         | What happens                                                                                                                                                   |
| ------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Accepted or rejected by the owner, or started by the reviewer | Closed                                                                                                                                                         |
| A task with the same fingerprint is created                   | Closed as duplicate, linked to the task                                                                                                                        |
| Origin item deleted, or product archived                      | Lapsed, with that reason                                                                                                                                       |
| Origin PR closed without merging                              | The reviewer re-checks relevance now                                                                                                                           |
| 14 days in the tray                                           | The reviewer re-checks against current `main` and open tasks. It renews for 30 days with a reason, or lapses the candidate with a reason. At most two renewals |
| Reviewer unavailable at the review date                       | Lapsed as unreviewed                                                                                                                                           |

A candidate therefore spends at most 74 days in the tray. The re-check is the flag `candidate_relevance_review`.

**What stays a task.** Deferred scope already recorded stays a gated, linked task (mono#4399), because it is work the original task was asked to do. Nothing reclassifies or migrates those historical rows. The report counts automation-created tasks that have not started after 14 days, which covers the tasks created before candidates existed.

**Deferred scope is classified, not inferred.** Live `boss propose deferred-scope` submissions and `[deferred-scope]` markers must explicitly classify each declaration as `later` or `blocked`; declarations without a category are rejected with a typed validation error. The engine never guesses a classification from the reason text, and a reason that mentions missing access, credentials, hardware, or an owner decision does not by itself create a gap or a question. Recording a review finding's `scope_disposition` alone also creates no unclassified task; workers must submit an explicit classified `deferred-scope` declaration naming `--finding <id>`. Historical deferrals are untouched: the gated follow-up tasks and migrated attentions created before classification stay as they are, with no backfill and no reclassification.

`later` is coherent work a worker can do after this PR. It goes through candidate intake (`candidate_tasks`) and background-reviewer triage (`candidate_reviews`: `Keep`, `Reject` with a closed-set reason, or `Raise` as a compact decision on the origin) before any task can be created, with its origin and finding provenance preserved. Unreviewed deferral candidates cannot be accepted directly into tasks, and when a `kept` deferral candidate is accepted into a task it automatically receives `blocks` dependency edges onto any unfinished origin PR chain root. `blocked` is work that cannot proceed until something outside the worker changes. It becomes a durable origin-gap record (`origin_gaps`), never a task, candidate, or execution. Each record carries a blocker kind from a closed set (`access`, `credentials`, `hardware_environment`, `owner_decision`, `other`), a required summary, reason and unblock condition, the origin task and chain root, execution and proposal provenance, and an optional review-finding id. A stable source key makes repeated intake idempotent. The gap is appended to the origin's history in the same transaction, so the origin shows what was blocked even when no work item exists. Queries read gaps by origin and aggregate current gaps across a product by blocker kind; there is no new report or RPC surface.

An `owner_decision` gap reuses the operator-question machinery. The caller must supply one meaningful structured decision with real alternatives; the engine does not synthesize one from the reason text. At most one origin-gap decision is open on an origin at a time, and it occupies its own question kind so it never overwrites a worker question or a candidate raise. Additional owner-decision gaps stay pending and are promoted one at a time as the current decision is answered or dismissed. Answering or dismissing records the outcome durably without restarting, dispatching, or archiving the origin. Completing the origin does not withdraw the request. Deleting the origin closes the gap and its question while keeping the record; deleting a revision moves its gaps to a live chain root instead. A blocked gap never creates a work item, candidate, or execution.

### 12. Engine notices

| Notice filed today                                                         | Class                                               | What it becomes                                                                                                                                                                                                                                                                                                                                         |
| -------------------------------------------------------------------------- | --------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Auto-populate: "review and release staged tasks"                           | Request                                             | A templated request on the project: "Release the 8 tasks planned from the design for ...?". It points at the staged batch, offers Release (recommended, because the plan passed validation) and Undo, and holds the premise "staged batch unreleased". It is shown as a decision card with the project in its header                                    |
| Auto-populate: "skipped, project already has tasks"                        | Notice                                              | The planner run record only, visible in the project header's inspector and in `boss project plan-runs`                                                                                                                                                                                                                                                  |
| Auto-populate: no breakdown found, malformed graph, too many tasks, failed | State, and a request because the project is waiting | The failed tint on the project header (it exists) gains a Run again button, backed by the existing manual populate request. One templated request states the failure in plain words and offers the remedies that fit it: run again, run again with the task limit raised for this run (the request already takes a cap), or leave the project unplanned |
| "Planner run interrupted by engine restart"                                | Neither                                             | Startup recovery runs the planner again once. If that fails it is a failure as in the row above                                                                                                                                                                                                                                                         |
| Automation duplicate suppression                                           | Notice                                              | The suppression record, already listable through `ListAutomationDedupSuppressions`. Nothing is filed                                                                                                                                                                                                                                                    |

All three writers stop filing follow-up groups. Release, Undo and Run again are new bound actions on a choice; every other choice in this design reuses an action that exists today. Because the automatic re-run creates staged tasks without being asked, the whole of this section sits behind the flag `planner_outcome_requests`. With it off, today's notices are filed as before.

### 13. Urgent escalation to the interactive coordinator

**Two keys.** The background reviewer may request an escalation. The engine decides whether one is delivered, and the engine writes it.

**A closed list of conditions.** Each is something the engine observes itself. The times are initial values held in configuration.

| Condition                  | The engine's own evidence                                                                                                                                                                  | Reviewer is asked at | Escalation allowed from | Engine alone delivers at |
| -------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------- | ----------------------- | ------------------------ |
| Infrastructure unreachable | The `infrastructure_outage` health issue is active and at least one work item is waiting on that endpoint                                                                                  | 10 min               | 30 min                  | 60 min                   |
| CI not moving              | A new detector: at least three PRs have required checks pending (not counting checks that wait for a person) and no check or job on any of them has changed state, after automatic retries | 30 min               | 45 min                  | 90 min                   |
| Merge detection stalled    | The merge poller's detection-stall issue is active                                                                                                                                         | 15 min               | 30 min                  | 60 min                   |

Driver quota and credential conditions are left off the list on purpose. They already have a banner and a known remedy, and quota exhaustion is routine. The list changes only by a design change.

**The path.**

1. When a condition reaches its first threshold, the engine opens an episode record and, while `fleet_episode_review` is on, gives the background reviewer an event carrying the engine's typed evidence. No worker text is involved. The reviewer's event table is keyed by a work item (`gatekeeper_events.work_item_id` is `NOT NULL`, with one active event per item), so fleet episodes get their own small table and the reviewer's dispatcher reads both.
2. The reviewer may apply a remedy it is already allowed (its CI verbs), wait, or call a new request-escalation verb with the episode id and a short note. That verb is the only new thing the background session may call, and it refuses as disabled while `fleet_episode_review` is off.
3. The engine checks the request against its own data at that moment: the episode is active and on the list, the persistence and impact floors are met, this episode has not already been escalated, and the rate caps allow it. Otherwise it refuses with a typed reason, and the refusal is counted. A request that passes is delivered when the flag `coordinator_urgent_escalation` is on, and is recorded as would-have-fired when it is off.
4. The engine writes the message from a fixed template: what is down, since when, what is waiting, what was already retried automatically, the escalation id, and the instruction to verify. The reviewer's note is included only as fenced untrusted text, the same treatment worker evidence gets in the reviewer's own prompt.
5. Delivery uses the engine prompt queue of the coordinator chat (`queue_engine_prompt`, origin `Engine`), which goes ahead of queued owner messages and never interrupts a turn. At the same moment the engine raises a critical issue on the health banner and a system notification, so the owner is reached even if no model session can run.
6. The message itself tells the coordinator to run `boss escalation verify <id>` before acting, as the reset-handoff message does for `boss handoff verify`, and the session-start brief states the same rule. The verb returns the engine's current record: the condition, whether it is still active, the evidence and the delivery time. The coordinator acts only if it is active.

**Why the coordinator can trust it.** Two properties, both checkable. The message arrives on the engine's queue, not as a message from another session, so the existing refusal to act on unverified cross-session messages is untouched and `background_confinement.rs` keeps denying `CoordinatorChat`. And the id resolves against engine state through a verb, the same pattern as `boss handoff verify`. A message that claims urgency and carries no verifiable id is ignored.

**Staying rare.**

- **Dedup:** one escalation per episode. The same episode may be raised again only after six hours of continued activity.
- **Rate caps:** two in any 24 hours and four in any seven days, across all conditions.
- **Clearing:** if the condition clears while the message is still queued, the message is withdrawn (the queue already supports withdrawing queued prompts). No "all clear" message is sent; the banner clears and `verify` reports it.
- **No session:** if no interactive session is running, the record says so, the banner and notification still fire, and the next session-start brief carries the active episode.

A cap is acceptable here although the task-persistence design rejected one for questions. A suppressed question is a lost decision. A suppressed interrupt loses only the interrupt, because the condition stays on the banner.

**Failing open.** During an outage the reviewer may be unable to run at all. If the episode has no completed reviewer remedy (including when reviewer events are disabled) and the condition reaches the last column's threshold, the engine delivers the escalation itself, marked as raised without the reviewer. The caps and dedup still apply.

**Shipped off, validated in shadow.** `ci_stall_detection` gates the new detector. `coordinator_urgent_escalation` gates delivery, both on a request and by the engine alone. Episode recording is passive. The separate `fleet_episode_review` flag gates all fleet-reviewer event emission and dispatch, including infrastructure and merge stalls, and the request-escalation verb. With that flag off, no fleet episode starts reviewer work; queued events are suppressed at dispatch and request calls return a typed disabled response without writing a would-have-fired record. Turning it on considers only episodes still active at their thresholds. With `fleet_episode_review` on and `coordinator_urgent_escalation` off, the reviewer may request and the engine records what it would have delivered. The engine-alone delivery path still depends only on `coordinator_urgent_escalation`, so disabling reviewer load does not disable the outage fallback. While `coordinator_urgent_escalation` is off, this path sends no coordinator message, escalation banner or notification. The study tunes thresholds; it does not choose between designs. The criterion for enabling delivery is at most one would-have-fired per week for two weeks, each judged genuine by the owner in the report.

### 14. Feature flags

Every behaviour that can block, gate, reroute or refuse work is behind a runtime flag. A flag is one new file under `tools/boss/engine/feature-flags/src/flags/` (the build collects the directory, so no shared file is edited) and is toggled at runtime with `bossctl flags set` and `unset`. All fourteen ship off, although the crate's convention is that a flag defaults on unless it is known to be risky: each of these changes where a question or a piece of work goes. Turning one on is the repo owner's action, and each implementation PR says so.

| Flag                            | Gates                                                                                                 | When off                                                                                           |
| ------------------------------- | ----------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------- |
| `request_admission_enforce`     | Refusing a request that fails the contract                                                            | Would-refuse is counted and the request is admitted                                                |
| `request_premise_withdrawal`    | Withdrawing a request whose premise is false                                                          | Would-withdraw is counted                                                                          |
| `attention_signal_clears`       | The new signal resolvers and "ends with its item"                                                     | Signals behave as today                                                                            |
| `decision_cards_for_unparkable` | Decision cards for questions from items that cannot be parked; attention proposals go to the reviewer | Today's rules: the question is stored withdrawn, and an attention proposal files a signal directly |
| `none_of_these_guidance`        | Sending the note back to the asker                                                                    | Today's dismissal                                                                                  |
| `candidate_tasks`               | Follow-up proposals and project postmortem follow-ups become candidates; the tray is shown            | Follow-up groups and postmortem tasks as today                                                     |
| `candidate_reviewer_start`      | The reviewer starting obvious, strong candidates itself                                               | A Start verdict is recorded as would-start and the candidate is kept                               |
| `attention_backlog_conversion`  | Converting the open attention groups (section 16), only while `candidate_tasks` is on                 | The report shows what the conversion would do. Nothing is written                                  |
| `candidate_relevance_review`    | The reviewer's re-check and lapse                                                                     | Candidates stay until the owner decides                                                            |
| `design_doc_requests`           | Manifest questions as anchored requests; the idle-design request                                      | Attention groups as today                                                                          |
| `planner_outcome_requests`      | The release request, the automatic re-run, no notices                                                 | Notices as today                                                                                   |
| `ci_stall_detection`            | The CI-not-moving detector                                                                            | No detector                                                                                        |
| `fleet_episode_review`          | Fleet-reviewer event emission and dispatch, and request-escalation calls                              | Episodes are recorded only; queued events are suppressed and calls return disabled                 |
| `coordinator_urgent_escalation` | Delivering an escalation to the coordinator, on a request or by the engine alone                      | Enabled review requests are checked and recorded as would-have-fired. Nothing is delivered         |

The popover rule and the report need no flag: they render or read and cannot block, gate, reroute or refuse anything. The flags `notification_dedup`, `notification_dedup_sensibility` and `notification_dedup_taxonomy` are removed with the unwired scorer they were written for. `attentions_questions_backstop` stays with the legacy path it belongs to; under `design_doc_requests` it has no effect, because ingestion reads only the manifest.

### 15. Measurement

One report, read through one verb, `boss report attention [--since <window>] [--json]`, and shown in one pane, "Attention health", in the Gatekeeper Digest window, which is where the owner already reviews what the background reviewer did.

| Area                     | What is reported                                                                                                                                                                                            |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Requests                 | Opened per week by producer; shares answered, answered "none of these", withdrawn by premise, withdrawn by the sweep, dismissed; median and 90th-percentile time to answer; open beyond 3 and 7 days        |
| Admission                | Refusals and would-refuse by rule and producer; share of worker questions the reviewer settled without the owner                                                                                            |
| Candidates               | Proposed, kept, rejected by reason, accepted, lapsed; started by the reviewer and would-start, and how started tasks ended; open count and oldest per product; share of shown candidates that were accepted |
| Engine signals           | Open by kind; older than 7 days; stale kinds                                                                                                                                                                |
| Escalations              | Requested, refused by reason, delivered, would-have-fired, per week                                                                                                                                         |
| Design questions         | Open by document with age; closed unanswered by merge                                                                                                                                                       |
| Automation-created tasks | Not started after 14 days                                                                                                                                                                                   |

Baselines from the 2026-12-09 inventory: 71 of 77 card questions answered; about 8% of closed attention groups acted on; 262 engine signals older than seven days. Time to answer here is the owner's time, from created to answered. It is not the click-to-clear latency covered in [Operator answer latency](../operator-answer-latency.md).

The report lands first, before any behaviour changes, so the baseline and the result are measured by the same instrument. Target lines on the pane are markers to revisit after four weeks, not gates on any change.

### 16. The existing backlog

**Attention groups (256 open).** An idempotent engine job converts open groups in bounded batches and closes each with a recorded reason. It runs behind its own flag, `attention_backlog_conversion`, and only while `candidate_tasks` is on. While that flag is off the same classification is shown as a read-only preview section in the report, so the owner sees the counts from the real database before any write, and the conversion starts only when they turn it on. A preview that landed in the same change as an unconditional job would have no authority over it. Rules, in order:

1. Engine notices (the 39 auto-populate groups, planner-restart notices, automation duplicate notices) are closed as retired notices. Where a batch is still staged on a live project, the release request appears through the planner rules above.
2. Follow-ups whose product is archived are closed with that reason.
3. Members whose fingerprint matches an existing task are closed as duplicates, linked to the task.
4. Members that match each other become one candidate with several origins.
5. Everything else becomes a candidate awaiting review. These are not counted in the tray's number. The relevance review drains them at a bounded rate, and they lapse at their review date if the reviewer is off.

The review is a one-time cost of roughly 200 to 350 evaluations. At the reviewer's observed cost of about $0.20 to $0.25 per evaluation that is an estimated $50 to $100.

The five open question groups: the three design questions are ingested as requests if their design PR is open (the idle-design rule then asks about the 138-day one) and closed otherwise. A legacy entry with no recommendation is admitted only through this path, marked as such. The two worker-transcript questions go through the reviewer if their task is still open and are closed with the reason recorded otherwise.

**Engine signals (306 open).** There is no data migration. The lifecycle changes and the reconcile sweep drain them: the 30 batch-stale records resolve at once, and the cycle-limit and CI-exhausted signals resolve wherever a later review ran, the checks are green, or the item ended. Those that remain are real holds with a button. The report shows the count before and after.

**Card questions.** No migration. Rows without the new fields are rendered by the existing prose parsing until they close.

Nothing is deleted. The attention tables and their read verbs stay as history.

**The Notifications window.** Its toolbar button is shown only while an attention group is open. It therefore disappears when the conversion finishes, and it comes back if a flag is turned off and the legacy path files a group again, so the flag-off state never writes to a store the owner cannot see. Retirement is a later owner decision, not an implementation row in this plan. After four weeks with the replacement flags on and no legacy writes in the report, the owner can commission removal of the legacy question and signal paths, then the attention-group writers and completed conversion job, then the Notifications window and legacy sidebar. Any such deletion must be sized under the same file and line limits as other changes; hand-written file deletions have no exception. The attention tables and read verbs remain history. Flags with no legacy path behind them (`candidate_reviewer_start`, `candidate_relevance_review` and the three escalation flags) stay as switches.

### 17. What this changes in earlier designs, and the tests that pin them

| Earlier decision                                                                                                                                   | Status under this design                                                                                                                                                                                                                |
| -------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Attentions](attentions.md): one store and window for questions and follow-ups                                                                     | Superseded as a surface. The document gets a superseded note                                                                                                                                                                            |
| [Notification dedup scoring](notification-dedup-scoring.md)                                                                                        | Superseded. It was never wired                                                                                                                                                                                                          |
| Needs Attention: card questions kept separate from attentions; no timeouts                                                                         | Stands. Its "no free-text answer" gap is closed by the "None of these" note                                                                                                                                                             |
| Gatekeeper non-goals: no posting into the coordinator chat, no new alert channel                                                                   | Amended for one class only: engine-verified fleet conditions. Everything else stands                                                                                                                                                    |
| Gatekeeper Alternative 4: no fleet banner inferred from several workers' blockers                                                                  | Stands. This design uses conditions the engine observes, not inference from worker questions                                                                                                                                            |
| Gatekeeper follow-up triage: Accept creates a parked task                                                                                          | Replaced by Keep under `candidate_tasks`, and by Start, which creates a task that runs on its own, under `candidate_reviewer_start`                                                                                                     |
| Project postmortems: each follow-up is created as a project task without review                                                                    | Replaced by candidates under `candidate_tasks`                                                                                                                                                                                          |
| mono#4384, kept in mono#4390 by the owner on 2026-12-09: a question from a task in review is stored as withdrawn and appears only in Notifications | Replaced under `decision_cards_for_unparkable`                                                                                                                                                                                          |
| [Worker escalation that reaches the human](worker-escalation-that-reaches-the-human-without-killing-the-run.md) (superseded, never built)          | Its concerns about a coordinator channel are answered for fleet conditions only: the banner covers "no session", the engine-written text and `verify` cover trust, the caps cover noise. Worker-to-coordinator escalation stays unbuilt |
| [Attention lifecycle](../attention-lifecycle.md)                                                                                                   | Extended: registered constants only, ends with its item, a decision point for every `HumanDecision` kind                                                                                                                                |
| Task persistence: no per-day cap on questions                                                                                                      | Stands, and is the reason the only cap here is on an interrupt                                                                                                                                                                          |

Tests that assert the old premises are changed in the same PR as the behaviour, so that a green suite cannot keep certifying the old rule: `followup_gating_tests.rs` and `attention_group_closure_reason_tests.rs` (follow-ups never close), `gatekeeper_routing_tests.rs` (unparkable questions go to Notifications), the tests in `postmortem_followups.rs` (each postmortem entry becomes a task), the lifecycle registry tests (CI-exhausted is `HumanDecision` with no resolver), and the six test files that file `pr_review_cycle_bound` as a string literal.

### 18. How each part is validated

- **Each study says what it decides.** The admission shadow, the premise shadow, the escalation shadow and the would-start record for the reviewer's Start verdict each validate one option against a stated criterion. None of them chooses between options.
- **Checks sit inside the change they judge.** Each implementation task carries its own end-to-end check. There is no final verification task, because a gate at the end has no authority over the tasks before it.
- **Integration is checked on a real engine.** Three paths cross enough components that a hand-built fixture cannot find their bugs: a decision card for an in-review item is answered and the item proceeds; a design question answered in the margin dispatches one revision; an escalation is delivered and verified. Each is exercised on an isolated engine using the recipe in `.claude/CLAUDE.md`, in the task that builds it.
- **App changes are checked by screenshot** through the quiet `--capture-to` path, with what was and was not verified stated in the PR.

## Risks / open questions

This section and the inventory figures above are the perishable part of the document. They were true on 2026-12-09. The report in section 15 is where current numbers live, and a figure here that disagrees with the report is out of date, not a second source.

### Risks

- **A premise check withdraws a decision that was still live.** The withdrawal ships off and records what it would have done. A withdrawn row is never deleted, the report lists every premise withdrawal with its premise, and the flag is turned on only after seven days in which none was judged wrong.
- **A word-list rule refuses good text, or is evaded.** The two added lints are a backstop behind the typed fields, not the contract. In shadow the report counts would-refuse by rule, and a rule that produces false positives is fixed or dropped before enforcement, never enforced as it stands. Evasion costs nothing structural: the subject, the pointers and the choices are fields, and no wording gets a request past a missing field.
- **Enforcement stalls a worker.** A producer gets one typed refusal naming the rule. A second failure is not a second refusal: the engine files its own template for that decision and puts the agent's text under Details. A decision is never dropped by admission.
- **Agent text is parsed into fields.** The parse happens once, at admission, where a failure can still be returned to the writer. A parse failure is a would-refuse count in shadow. Engine producers build the fields directly and never go through the parser.
- **The background reviewer is unavailable or expensive.** Worker questions already promote as they stand when it times out, and that stays. New candidates then appear unreviewed and are marked so. A candidate lapses without review only while `candidate_relevance_review` is on. The one-time backlog review is estimated at $50 to $100 and runs in bounded batches.
- **A flag is off and the legacy path files into the old store.** The Notifications button is shown whenever an attention group is open, so the flag-off state never writes somewhere the owner cannot see.
- **Narrowing the one-open-question index breaks a reader.** The index still holds for work-item subjects, which is every row that exists today. The change that narrows it carries the audit of every reader that assumes one open question per item.
- **Decision cards add volume to Needs Attention.** The questions they carry are filed today as withdrawn rows and attention groups, so the volume is moved and made visible, not created. The report counts requests by producer, and the background reviewer still settles what it can first.
- **Signal clears change what the board says a card is waiting for.** `engine/work-db/src/unscheduled_wait.rs` reads the open `pr_review_cycle_bound` row as the hold. The clears fire only at the moments that hold ends, sit behind `attention_signal_clears`, and the six tests that pin the literal move in the same change.
- **A candidate lapses that was worth doing.** A lapsed candidate stays listed and can be restored. Before it lapses the reviewer has looked at it up to three times against current `main`, a candidate proposed by more than one task says so, and nothing lapses while `candidate_relevance_review` is off.
- **The reviewer starts work the owner would not have chosen.** Start is limited to trivial and small work that is not a project and has no duplicate. It ships recording would-start, and is turned on only after the owner's own decisions on those candidates agree with it. Started work cannot start more work, each started task names its origins and its creator, and the report shows how started tasks ended.
- **Escalation thresholds are first guesses.** They are configuration, the path runs in shadow first, and the criterion for turning it on is stated in section 13.
- **The engine delivers an escalation alone during an outage.** That happens only for a condition the engine observes itself, with a fixed template, under the same caps and dedup. The health banner shows the condition whether or not a message is delivered.
- **"CI not moving" fires on a quiet day.** It needs at least three PRs pending on the same CI, excludes human-gated checks, and is studied in shadow before it can request anything.
- **Work in flight lands differently from what this assumes.** Entries are sequenced after the capability, not after a PR number. No open PR for the unified choice component was found by title on the baseline, so the entry that renders the fields names that capability as its prerequisite. mono#3901 and mono#4380 change how questions are withdrawn; the premise entries forward-port onto whichever has landed. mono#4575 touches the merge popover. mono#3855 extends the scorer that this design removes.
- **Tasks the reviewer's Accept or a postmortem already created stay tasks.** They are not converted back. The report counts automation-created tasks not started after 14 days, which is where they show if they pile up.
- **Old manifests have no recommendation.** A manifest entry written before this design is admitted only through the backlog conversion, marked as a legacy entry. New manifests are held to the contract when the design worker declares done.

### Open questions

Each of these is undecided, and each names what will decide it. None blocks an entry in the breakdown.

- **Are the escalation thresholds and caps right?** The two-week shadow study in section 13 decides.
- **Are 21 idle days for a design, and 14 and 30 days for a candidate review, the right windows?** They are configuration. Revisit with the report's lapse and restore counts.
- **Do the 33 kinds declared `ProducerReconciles` need the audit the 42 `HumanDecision` kinds get?** The stale-kinds report decides: a kind that appears there has a producer that is not reconciling.
- **When should legacy code be retired?** The owner can commission retirement separately. The report shows readiness: the legacy path it deletes has written nothing for four weeks with its flags on.

### Decisions most worth the owner's review

Four choices here change something the owner uses or decided earlier. The design review is the decision point for each, and each one either ships behind a flag that starts off or is sequenced last, so approving the document does not switch any of them on.

1. The Notifications window leaves the owner's view once the backlog has drained.
2. Today a question from a task already in review is stored as withdrawn and appears only in Notifications (mono#4384). On 2026-12-09 the owner chose to keep that rule in mono#4390. This design shows the question as a decision card instead.
3. The engine delivers an urgent escalation alone when the background reviewer cannot run.
4. Candidates lapse by time. This is the one place the design lets time, not evidence, close something, and section 11 says why.

No questions manifest accompanies this document. A manifest is for a decision the design cannot proceed without, and none of the four is that.

## Proposed implementation task breakdown

Breakdown size: 30 in-scope entries. Candidate triage, task creation through reviewer Start, and relevance review are separate capabilities. Owner Accept and reviewer Start share one candidate-to-task transaction entry; answered and idle designs share one design-progression entry. These two cohesive groupings keep the plan within the planner limit without removing behaviour. Legacy retirement remains prose in section 16, not a speculative task.

**Reading the entries.**

- Each estimate includes the tests, the flag file and the documentation the entry names. None is above 25 files or 1,500 changed lines, including hand-written deletions. The repository limit is 30 files per PR.
- `(new)` marks a file the entry creates, and `(deleted)` a file it removes. A file created by an earlier entry is listed without the mark.
- A new engine request costs the same seven files every time: `tools/boss/protocol/src/wire/requests.rs`, `tools/boss/protocol/src/wire/events.rs`, `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`, `tools/boss/protocol/src/request_contract.rs`, `tools/boss/protocol/src/request_contract_tests.rs`, `tools/boss/engine/app/src/app/dispatch.rs` and `tools/boss/engine/app/src/app/background_confinement.rs`. Entries 1, 16, 23 and 29 each pay that cost.
- A flag is one new file under `tools/boss/engine/feature-flags/src/flags/`. All fourteen ship off. The PR that adds one says that the change ships inert, that `bossctl flags set <flag>` makes it live, and that turning it on is the repo owner's action.
- No entry adds a crate. The new units are storage modules over tables that already live in `tools/boss/engine/work-db`, sweeps in `tools/boss/engine/core`, a detector inside the merge poller, and one validator that joins the existing `tools/boss/engine/proposal-validation` crate. None has a vocabulary of its own and several consumers, which is the repository's bar for a crate. The parser for labelled explanation sections goes in `tools/boss/protocol`, because the CLI and the engine both depend on it already.
- An entry that changes behaviour carries its own end-to-end check, and section 18 names the three that run on an isolated engine. There is no closing verification entry.
- This work was requested by the repo owner on 2026-12-09. A PR that cites the request says that and nothing more.

**The planner's limit.**

The planner creates at most 30 tasks from one design. Removing the three retirement rows and splitting candidate review into three capabilities would produce 32 entries. Sharing candidate task creation between owner Accept and reviewer Start removes one row; grouping answered and idle design progression removes another. Both combined entries remain at or below 25 files, 1,500 changed lines and three major deliverables. The resulting 30-entry plan needs no cap override.

**Work in flight (state on 2026-12-10).**

- Merged, and assumed by the entries: mono#4540 (process narrative hidden on question cards), mono#4541 (incomplete CI builds retried as infrastructure failures), mono#4542 (merge repair reviews without raw model replies), mono#4553 (creating automations shown on cards and in review guides), mono#4548 (card-question storage in its own module, `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`) and mono#4384 (withdrawn reviewer questions retired).
- Open, and waited for by name: mono#4390 (actionable cards for questions the reviewer passes through, with the subject header) before entry 7; mono#4549 (Start review on the cycle-limit popover) and mono#4502 (who acts next on every merge status) before entry 13.
- Not found as a PR: the single question and choice component. Entry 7 starts after it lands. If no PR for it exists when entry 7 is reached, the worker declares it as a prerequisite and does not build a second component.
- Open, and touching files these entries change: mono#3901 and mono#4380 (question withdrawal; entries 9 and 10), mono#4333 (session rules for requests; entries 1, 16, 23 and 29), mono#4575 and mono#4257 (card status popovers; entry 13), mono#4525 (follow-up proposals; entry 14), and mono#3854 and mono#3855 (the scorer that entry 26 removes). An entry forward-ports over whichever of these has landed and keeps its changes. Historical follow-up tasks created by mono#4399 stay untouched, while live deferred-scope declarations now classify work as `later` candidates or `blocked` origin gaps as described in section 11.

**Order and parallelism.**

The table gives each entry a number so that the notes below can refer to it. Entries appear in dependency order.

| #   | Entry                                                                              | Section | Depends on         | Flag it adds                    |
| --- | ---------------------------------------------------------------------------------- | ------- | ------------------ | ------------------------------- |
| 1   | Report attention health from the engine                                            | 15      | none               | none                            |
| 2   | Show attention health in the app                                                   | 15      | 1                  | none                            |
| 3   | Add request fields and the admission check in shadow mode                          | 3       | none               | none                            |
| 4   | Have workers and design workers supply the request fields                          | 3, 10   | 3                  | none                            |
| 5   | Route every card-question writer through the admitted insert                       | 3       | 3                  | none                            |
| 6   | Refuse a request that fails the contract once then use the engine template         | 3       | 1, 4, 5            | `request_admission_enforce`     |
| 7   | Render request fields in the shared question component                             | 3, 4    | 3                  | none                            |
| 8   | Send the note on a declined request back to whoever asked                          | 5       | 5, 7               | `none_of_these_guidance`        |
| 9   | Give every request premises and check them in the reconcile sweep                  | 6       | 1, 5               | `request_premise_withdrawal`    |
| 10  | Withdraw requests inline where the premise changes                                 | 6       | 9                  | none                            |
| 11  | Give the three dominant engine signals a clearing owner                            | 7       | 1                  | `attention_signal_clears`       |
| 12  | End signals with their item and name a decision point for every owner-decided kind | 7       | 11                 | none                            |
| 13  | Hold every status popover to the state-with-a-button rule                          | 8       | none               | none                            |
| 14  | Store candidates with origins and intake dedup                                     | 11      | 1                  | `candidate_tasks`               |
| 15  | Have the background reviewer triage follow-up proposals into candidates            | 11      | 14                 | none                            |
| 16  | List candidates and decide whether to create a task                                | 11      | 15                 | `candidate_reviewer_start`      |
| 17  | Recheck candidate relevance and lapse expired candidates                           | 11      | 15                 | `candidate_relevance_review`    |
| 18  | Show the Candidates tray on the board                                              | 11      | 16                 | none                            |
| 19  | Raise questions about unparkable work as decision cards                            | 4, 9    | 5, 9               | `decision_cards_for_unparkable` |
| 20  | Replace planner notices with a release request and automatic re-runs               | 12      | 19                 | `planner_outcome_requests`      |
| 21  | Allow several open requests on one document                                        | 10      | 19                 | none                            |
| 22  | Ingest design-document questions as anchored requests                              | 10      | 4, 21              | `design_doc_requests`           |
| 23  | Progress answered and idle designs                                                 | 10      | 22                 | none                            |
| 24  | Show design questions in the document margin and on the document card              | 10      | 7, 22, 23          | none                            |
| 25  | Convert the attention backlog and hide the empty Notifications window              | 16      | 14, 15, 17, 20, 22 | `attention_backlog_conversion`  |
| 26  | Remove the unwired notification scoring                                            | 17      | none               | none                            |
| 27  | Detect CI that is not moving                                                       | 13      | none               | `ci_stall_detection`            |
| 28  | Open fleet-condition episodes and ask the background reviewer                      | 13      | 27                 | `fleet_episode_review`          |
| 29  | Check and record escalation requests and let a session verify one                  | 13      | 1, 28              | none                            |
| 30  | Deliver a verified escalation to the interactive coordinator                       | 13      | 29                 | `coordinator_urgent_escalation` |

Entries at the same depth have no dependency between them and may run in parallel:

- Depth 0: 1, 3, 13, 26, 27.
- Depth 1: 2, 4, 5, 7, 11, 14, 28.
- Depth 2: 6, 8, 9, 12, 15, 29.
- Depth 3: 10, 16, 17, 19, 30.
- Depth 4: 18, 20, 21.
- Depth 5: 22.
- Depth 6: 23, 25.
- Depth 7: 24.

The longest chain is 3, 5, 9, 19, 21, 22, 23, 24. Candidate triage (15), task creation including Start (16), and relevance review (17) are separate entries; backlog conversion (25) waits for relevance review so converted candidates have a bounded review path.

**Files several entries touch.**

When entries share a file without a dependency between them, the intended landing order is by number. Whichever lands second forward-ports over the first and keeps its changes. Registration files receive each entry's own module, migration, command or parser additions; keep both sides when resolving concurrent additions. The table lists shared files outside a single dependency chain, derived from the likely-file lists.

| Entries, in landing order                         | Files                                                                                                                                                                                                                                                                                                                                                         |
| ------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1, 3, 4, 16, 29                                   | `tools/boss/protocol/src/types.rs`                                                                                                                                                                                                                                                                                                                            |
| 1, 3, 5, 9, 14, 21, 22, 23, 25, 28                | `tools/boss/engine/work-db/src/lib.rs`                                                                                                                                                                                                                                                                                                                        |
| 1, 5, 6, 8, 9, 10, 12, 14, 20, 21, 22, 23, 25, 28 | `tools/boss/engine/work-db/src/tests.rs`                                                                                                                                                                                                                                                                                                                      |
| 1, 6, 9, 14, 16, 22, 25, 29                       | `tools/boss/engine/work-db/src/attention_report.rs`, `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`                                                                                                                                                                                                                                          |
| 1, 16, 23, 29                                     | `tools/boss/protocol/src/wire/requests.rs`, `tools/boss/protocol/src/wire/events.rs`, `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`, `tools/boss/protocol/src/request_contract.rs`, `tools/boss/protocol/src/request_contract_tests.rs`, `tools/boss/engine/app/src/app/dispatch.rs`, `tools/boss/engine/app/src/app/background_confinement.rs` |
| 1, 16, 26, 29                                     | `tools/boss/engine/app/src/app.rs`                                                                                                                                                                                                                                                                                                                            |
| 2, 7, 18                                          | `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`                                                                                                                                                                                                                                                                                                     |
| 2, 18                                             | `tools/boss/app-macos/Sources/EngineEvent.swift`, `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`                                                                                                                                                                                                                                            |
| 2, 18, 24                                         | `tools/boss/app-macos/Sources/EngineClient+Requests.swift`                                                                                                                                                                                                                                                                                                    |
| 3, 5, 6, 9, 19, 21, 22                            | `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`                                                                                                                                                                                                                                                                                                 |
| 3, 5, 8, 15, 19                                   | `tools/boss/engine/work-db/src/gatekeeper.rs`                                                                                                                                                                                                                                                                                                                 |
| 3, 14, 21, 28                                     | `tools/boss/engine/work-db/src/schema_init.rs`, `tools/boss/engine/work-db/src/schema_migration_registry.rs`, `tools/boss/engine/work-db/src/schema_migration_tests.rs`                                                                                                                                                                                       |
| 4, 6, 11                                          | `tools/boss/engine/completion/src/run_done_declaration.rs`                                                                                                                                                                                                                                                                                                    |
| 4, 8                                              | `tools/boss/engine/worker-settings/src/operator_question.rs`                                                                                                                                                                                                                                                                                                  |
| 5, 6, 8, 9, 20, 22, 23                            | `tools/boss/engine/work-db/src/request_templates.rs`                                                                                                                                                                                                                                                                                                          |
| 5, 6, 8, 15, 16, 19                               | `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`                                                                                                                                                                                                                                                                                                      |
| 6, 8, 15, 16, 19, 28                              | `tools/boss/protocol/src/types/gatekeeper.rs`                                                                                                                                                                                                                                                                                                                 |
| 6, 14, 19                                         | `tools/boss/engine/work-db/src/proposal_apply.rs`                                                                                                                                                                                                                                                                                                             |
| 6, 15                                             | `tools/boss/engine/app/src/app/gatekeeper.rs`                                                                                                                                                                                                                                                                                                                 |
| 6, 15, 16, 19, 28, 29                             | `tools/boss/cli/src/gatekeeper.rs`                                                                                                                                                                                                                                                                                                                            |
| 7, 8, 24                                          | `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`                                                                                                                                                                                                                                                                                            |
| 7, 19                                             | `tools/boss/app-macos/Sources/Models+OperatorQuestion.swift`                                                                                                                                                                                                                                                                                                  |
| 8, 15, 16, 17, 28, 29                             | `tools/boss/engine/core/src/bg_coordinator/prompt.rs`                                                                                                                                                                                                                                                                                                         |
| 8, 19                                             | `tools/boss/app-macos/Tests/BossTests/OperatorQuestionKanbanTests.swift`                                                                                                                                                                                                                                                                                      |
| 8, 20, 23                                         | `tools/boss/engine/app/src/app/work_items.rs`                                                                                                                                                                                                                                                                                                                 |
| 9, 10, 20, 22, 23                                 | `tools/boss/engine/work-db/src/request_premises.rs`                                                                                                                                                                                                                                                                                                           |
| 9, 11, 12                                         | `tools/boss/engine/work-db/src/attention_reconcile.rs`, `tools/boss/docs/attention-lifecycle.md`                                                                                                                                                                                                                                                              |
| 10, 11                                            | `tools/boss/engine/completion/src/pr_transition.rs`                                                                                                                                                                                                                                                                                                           |
| 10, 11, 27                                        | `tools/boss/engine/merge-poller/src/ci_watch.rs`                                                                                                                                                                                                                                                                                                              |
| 10, 12                                            | `tools/boss/engine/work-db/src/workitems.rs`, `tools/boss/engine/work-db/src/done_sections.rs`                                                                                                                                                                                                                                                                |
| 10, 19                                            | `tools/boss/engine/work-db/src/pr_flow.rs`, `tools/boss/engine/work-db/src/tests/gatekeeper_withdrawal_tests.rs`                                                                                                                                                                                                                                              |
| 11, 19, 21                                        | `tools/boss/engine/work-db/src/navigator_projection.rs`                                                                                                                                                                                                                                                                                                       |
| 14, 15, 16, 17, 25                                | `tools/boss/engine/work-db/src/candidate_tasks.rs`                                                                                                                                                                                                                                                                                                            |
| 14, 16, 17                                        | `tools/boss/engine/work-db/src/tests/candidate_tasks_tests.rs`                                                                                                                                                                                                                                                                                                |
| 15, 16, 17, 28, 29                                | `tools/boss/engine/core/src/bg_coordinator/environment.rs`                                                                                                                                                                                                                                                                                                    |
| 15, 17, 28                                        | `tools/boss/engine/core/src/bg_coordinator/tests.rs`                                                                                                                                                                                                                                                                                                          |
| 16, 29                                            | `tools/boss/cli/src/lib.rs`, `tools/boss/cli/src/commands.rs`                                                                                                                                                                                                                                                                                                 |
| 17, 23, 26, 28                                    | `tools/boss/engine/core/src/lib.rs`                                                                                                                                                                                                                                                                                                                           |
| 17, 23, 28                                        | `tools/boss/engine/app/src/app/server.rs`                                                                                                                                                                                                                                                                                                                     |
| 18, 19                                            | `tools/boss/app-macos/Sources/WorkBoardCardBadgeStrip.swift`                                                                                                                                                                                                                                                                                                  |

### Report attention health from the engine

Adds the read-only report that every later entry is measured by, before any behaviour changes (section 15). One engine request returns a list of titled sections, each a list of labelled values, so a later entry adds a section in the storage query without touching the wire or the app. The first sections are computed from data that exists today. Card questions: opened, answered, withdrawn and dismissed, median and 90th-percentile time to answer, and open beyond 3 and 7 days. Attention groups: open by kind and source, age bands, and the acted-on share of closed groups. Engine signals: open by kind, older than 7 days, and kinds with no clearing owner. Automation-created tasks: not started after 14 days. `boss report attention [--since <window>] [--json]` prints it, which also closes the gap that engine signals have no list or aggregate verb. No flag, because it only reads.

Major deliverables:

1. The report request and its result type, classified as a read in the request contract.
2. The four baseline sections computed in one storage module, with tests over a seeded database that reproduce each number.
3. `boss report attention` with text and JSON output, and an operational page for the report listed in the docs index.

Likely changed files:

- `tools/boss/protocol/src/types/attention_report.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/work-db/src/attention_report.rs` (new)
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/rpc-reporting/src/attention_report.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/cli/src/report.rs`
- `tools/boss/cli/src/output.rs`
- `tools/boss/docs/attention-report.md` (new)
- `tools/boss/docs/operational-docs.md`

Estimated size: ~19 files / ~1,200 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Show attention health in the app

Adds the pane "Attention health" to the Gatekeeper Digest window, where the owner already reviews what the background reviewer did (section 15). The pane renders whatever sections the report returns, so a section added by a later entry appears without an app change. Target lines are drawn as markers to revisit and gate nothing. The pane is covered by the window's quiet capture path so it can be checked by screenshot.

Major deliverables:

1. The pane and its entry in the Gatekeeper Digest window, loading the report for a chosen window of 7, 28 or 90 days.
2. Generic section rendering, with a decoding test against a recorded report payload.
3. A capture mode for the pane in the existing digest capture, with the screenshot attached to the run.

Likely changed files:

- `tools/boss/app-macos/Sources/AttentionHealthModels.swift` (new)
- `tools/boss/app-macos/Sources/AttentionHealthPane.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel+AttentionHealth.swift` (new)
- `tools/boss/app-macos/Sources/GatekeeperDigestWindow.swift`
- `tools/boss/app-macos/Sources/GatekeeperDigestToolbar.swift`
- `tools/boss/app-macos/Sources/BossGatekeeperDigestCapture.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Tests/BossTests/AttentionHealthTests.swift` (new)

Estimated size: ~11 files / ~700 changed lines

Effort hint: medium

Dependencies: Report attention health from the engine

Scope: in-scope

### Add request fields and the admission check in shadow mode

Introduces the typed content contract (section 3) without changing what the owner sees. A request-fields value holds the subject, the reason class, the look-at pointers, a consequence per choice, the recommendation, details, premises and the producer. It is stored in a new nullable `request_json` column on `operator_questions`, with indexed `subject_kind` and `subject_key` columns backfilled for existing rows as subject kind "work item". `OperatorQuestion` does not change, and `OperatorQuestionView` gains one optional `request` field, so no construction site changes. The admission function lives in `tools/boss/engine/proposal-validation`, reuses the existing lints, adds two (a reference to content that is not shown, and process vocabulary), and returns an admitted value that only it can construct. In this entry it runs at the worker and reviewer insert, never refuses, and stores its verdict inside `request_json`.

Major deliverables:

1. The request-fields types, the shared parser that maps the labelled sections of an explanation (`Context:`, `Yes:`, `No:`, `Recommendation:`, `Details:`, `Why:`, `Look at:`) to fields, and the two added lints, with unit tests.
2. The migration (three columns, one index, backfill) with an upgrade test, the row mapper, and the optional `request` field on the view.
3. The admission function and its shadow verdict at the worker and reviewer insert, with a test that a failing question is still admitted and its verdict stored.

Likely changed files:

- `tools/boss/protocol/src/types/request_fields.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/types/proposal.rs`
- `tools/boss/protocol/src/types/answer_actions.rs`
- `tools/boss/protocol/src/types/tests.rs`
- `tools/boss/engine/proposal-validation/src/admission.rs` (new)
- `tools/boss/engine/proposal-validation/src/lib.rs`
- `tools/boss/engine/proposal-validation/src/tests.rs`
- `tools/boss/engine/work-db/src/schema_request_fields.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/mappers.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`

Estimated size: ~16 files / ~1,200 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Have workers and design workers supply the request fields

Gives the agents that write questions the means to meet the contract (sections 3 and 10). The question flags on `boss propose done` gain `--why <reason class>` and a repeatable `--look-at <pointer>`, written into the explanation as `Why:` and `Look at:` sections and checked locally with the shared parser, so a worker sees a problem before the engine does. The worker rules gain the pointer rule: name the file, the lines, the check or the PR section, because "review the PR" will be refused. The design-question manifest entry type moves from the detector into `tools/boss/protocol` and gains the optional fields `quote`, `why`, a consequence per choice and `recommendation`; manifests in today's shape still parse. The design worker's done declaration validates the manifest beside the document in the run's workspace and, in this entry, only records what it would refuse. Refusing arrives with the enforcement entry.

Major deliverables:

1. `--why` and `--look-at` on the question flags with local validation, the worker rules and the owner-answers page updated, and the tests that pin the rules text updated with them.
2. The manifest entry type in `protocol` with the new optional fields, read by the detector and described in the design-worker prompt, with tests for a manifest in today's shape and one with every new field.
3. The done declaration's manifest check in shadow, with a test for a manifest that would be refused.

Likely changed files:

- `tools/boss/cli/src/propose/explanation.rs`
- `tools/boss/cli/src/propose.rs`
- `tools/boss/cli/src/propose_tests.rs`
- `tools/boss/cli/src/operator_question_text.rs`
- `tools/boss/engine/worker-settings/src/operator_question.rs`
- `tools/boss/engine/worker-settings/src/workspace_files/tests/claude_md.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/tests.rs`
- `tools/boss/docs/owner-answers.md`
- `tools/boss/protocol/src/types/question_manifest.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/core/src/attentions_detector.rs`
- `tools/boss/engine/proposal-validation/src/admission.rs`
- `tools/boss/engine/proposal-validation/src/tests.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/tests/manifest_check_tests.rs` (new)
- `tools/boss/engine/completion/src/tests.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/design.rs`

Estimated size: ~17 files / ~1,300 changed lines

Effort hint: large

Dependencies: Add request fields and the admission check in shadow mode

Scope: in-scope

### Route every card-question writer through the admitted insert

Makes the admission function the only way question text reaches the table, still in shadow (section 3). Nine statements insert into `operator_questions` today. The five that write text (the shared insert, the two decision-card inserts, the progression ladder and the review-scope gate) become calls to one insert that takes an admitted value. The other four author no text (three promote a waiting linked question, one records a question that was answered before it was shown) and stay as they are, named in a source-scan test that fails when an insert statement appears anywhere else. Engine-authored questions move to templates that fill the fields from typed data: finding decisions, prerequisite edges, the review-scope gate, the file-count split and the progression ladder.

Major deliverables:

1. One admitted-insert function, used by all five text-writing statements.
2. Engine templates for the five engine-authored question kinds, each with a test asserting a subject, a reason class, at least one pointer or an explicit "nothing to inspect", a consequence per choice and a recommendation.
3. A source-scan test that names the four permitted non-authoring inserts and fails on any other.

Likely changed files:

- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/progression_ladder.rs`
- `tools/boss/engine/work-db/src/review_scope_gate.rs`
- `tools/boss/engine/work-db/src/prerequisite_edge_resolution.rs`
- `tools/boss/engine/work-db/src/prerequisite_question.rs`
- `tools/boss/engine/work-db/src/finding_decision.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/request_templates.rs` (new)
- `tools/boss/engine/work-db/src/tests/request_templates_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests/question_insert_scan_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/BUILD.bazel`

Estimated size: ~14 files / ~1,000 changed lines

Effort hint: large

Dependencies: Add request fields and the admission check in shadow mode

Scope: in-scope

### Refuse a request that fails the contract once then use the engine template

Turns the shadow verdict into behaviour, behind the flag `request_admission_enforce`, which ships off (section 3). With it on, a worker's question, a card the background reviewer forwards or raises, and a design worker's manifest that fail admission are refused once, with a typed error naming the rule and the field, while the author can still fix it. A second failure for the same question is not refused: the engine posts its template for that kind of question with the agent's text under Details, so a decision is never lost to a lint. The report gains the Admission section: refusals and would-refuse by rule and producer, and the share of worker questions the reviewer settled without the owner. The criterion for turning the flag on is that engine producers show zero would-refuse for seven days.

Major deliverables:

1. The flag and the refuse-once path for workers, the reviewer and the design done declaration, with the typed error printed by the CLI.
2. The second-failure fallback to the engine template, with a test that the question still reaches the card.
3. The Admission section in the report.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/request_admission_enforce.rs` (new)
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/proposal_apply.rs`
- `tools/boss/engine/work-db/src/request_templates.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/work-db/src/tests/request_admission_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`

Estimated size: ~13 files / ~750 changed lines

Effort hint: medium

Dependencies: Have workers and design workers supply the request fields; Route every card-question writer through the admitted insert; Report attention health from the engine

Scope: in-scope

### Render request fields in the shared question component

Shows the typed fields wherever a question is rendered (sections 3 and 4). This entry starts after the unified question and choice component and the subject header of mono#4390 have landed, and it extends that one component instead of adding another. When a row carries request fields, the component renders the subject header, the reason line ("Why you are seeing this"), the look-at pointers as links that open the file, PR section, check or document anchor, each choice with its consequence under its button, the recommendation inside its button, and Details collapsed. A row without the fields renders through today's prose parser, which stays as the fallback until old rows close.

Major deliverables:

1. Decoding of the optional `request` field and a typed model for pointers.
2. The component rendering each field, with render tests for a full request, a request with "nothing to inspect", and a row without the fields.
3. Screenshots of the three cases through the existing question capture mode.

Likely changed files:

- `tools/boss/app-macos/Sources/Models+OperatorQuestion.swift`
- `tools/boss/app-macos/Sources/OperatorQuestionDecisionContent.swift`
- `tools/boss/app-macos/Sources/OperatorQuestionExplanation.swift`
- `tools/boss/app-macos/Sources/OperatorQuestionItemViews.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/OperatorQuestionLookAt.swift` (new)
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/BossOperatorQuestionCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/OperatorQuestionCardRenderTests.swift`
- `tools/boss/app-macos/Tests/BossTests/OperatorQuestionExplanationTests.swift`

Estimated size: ~10 files / ~800 changed lines

Effort hint: medium

Dependencies: Add request fields and the admission check in shadow mode

Scope: in-scope

### Send the note on a declined request back to whoever asked

Closes the "no free-text answer" gap (section 5), behind the flag `none_of_these_guidance`, which ships off. With it on, every request offers "None of these", which requires a short note. The note is routed by producer: to the waiting run through the existing restart-after-answer path, to the background reviewer as a new event kind when the reviewer wrote the card, and to the outcome the engine template names when the engine asked. With the flag off, dismissing a question behaves as it does today.

Major deliverables:

1. The flag, the note stored with the dismissal, and the three routes, with a test for each.
2. The reviewer's new event kind and prompt section, and the worker rules telling a restarted run how to read the note.
3. The "None of these" control with its required note in the shared component, with a render test.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/none_of_these_guidance.rs` (new)
- `tools/boss/engine/work-db/src/question_dismissal.rs`
- `tools/boss/engine/work-db/src/question_restart.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/request_templates.rs`
- `tools/boss/engine/work-db/src/tests/question_decline_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/engine/worker-settings/src/operator_question.rs`
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+OperatorQuestions.swift`
- `tools/boss/app-macos/Tests/BossTests/OperatorQuestionKanbanTests.swift`

Estimated size: ~15 files / ~1,000 changed lines

Effort hint: medium

Dependencies: Route every card-question writer through the admitted insert; Render request fields in the shared question component

Scope: in-scope

### Give every request premises and check them in the reconcile sweep

Makes "why this is still true" part of the request (section 6). Each engine template and each agent-authored kind declares premises from the closed set: work item open, PR open, asking run waiting, check failing, dependency unmet, finding open, and producer reconciles. Later entries add the manifest, staged-batch and planner-run premises. One evaluator answers whether a premise holds, from engine data only. The five-minute attention reconcile sweep evaluates every open request and, behind the flag `request_premise_withdrawal`, which ships off, withdraws a request whose premise is false with that premise as the recorded reason. With the flag off it counts what it would withdraw. Premises live in `request_json`, so there is no migration. The report gains the shares withdrawn by premise and withdrawn by the sweep. The criterion for turning the flag on is seven days of would-withdraw records with none judged wrong.

Major deliverables:

1. The premise set and its evaluator with a test per premise, and premises declared by every engine template.
2. The sweep pass with the flag and would-withdraw counting, with a test that a request on a merged PR is withdrawn with the flag on and only counted with it off.
3. The withdrawal shares in the report, and the premise table added to the attention lifecycle page.

Likely changed files:

- `tools/boss/engine/work-db/src/request_premises.rs` (new)
- `tools/boss/engine/work-db/src/tests/request_premises_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/request_templates.rs`
- `tools/boss/engine/work-db/src/attention_reconcile.rs`
- `tools/boss/engine/core/src/attention_reconcile_sweep.rs`
- `tools/boss/engine/feature-flags/src/flags/request_premise_withdrawal.rs` (new)
- `tools/boss/protocol/src/types/request_fields.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/docs/attention-lifecycle.md`

Estimated size: ~13 files / ~1,100 changed lines

Effort hint: large

Dependencies: Route every card-question writer through the admitted insert; Report attention health from the engine

Scope: in-scope

### Withdraw requests inline where the premise changes

Gives each premise an owner at the place its truth changes, so that the sweep is a backstop and not the mechanism (section 6). The transitions that end a work item, close or merge a PR, settle a prerequisite edge, close a finding, end the asking run, or turn a failing check green evaluate the premises of the requests on that subject in the same transaction. The withdrawal rules that are written by hand today are restated as premises. Once every owner is in place, a request the sweep withdraws means a transition was forgotten, which is what the report's sweep share measures. Behaviour stays under `request_premise_withdrawal`. If mono#3901 or mono#4380 has merged, this entry forward-ports over its withdrawal changes and keeps them.

Major deliverables:

1. Inline evaluation at the six transitions, each with a test that the request is withdrawn in the same transaction.
2. Today's hand-written withdrawal rules expressed as premises, with the existing withdrawal tests still passing.
3. A test that, with every inline owner in place, the sweep finds nothing left to withdraw across the same six scenarios.

Likely changed files:

- `tools/boss/engine/work-db/src/workitems.rs`
- `tools/boss/engine/work-db/src/done_sections.rs`
- `tools/boss/engine/work-db/src/prerequisite_edge_resolution.rs`
- `tools/boss/engine/work-db/src/finding_decision.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/work-db/src/request_premises.rs`
- `tools/boss/engine/completion/src/pr_transition.rs`
- `tools/boss/engine/merge-poller/src/ci_watch.rs`
- `tools/boss/engine/work-db/src/tests/request_inline_withdrawal_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_withdrawal_tests.rs`

Estimated size: ~11 files / ~800 changed lines

Effort hint: medium

Dependencies: Give every request premises and check them in the reconcile sweep

Scope: in-scope

### Give the three dominant engine signals a clearing owner

Addresses the three kinds that make up 283 of the 306 open engine signals (section 7), behind the flag `attention_signal_clears`, which ships off. `pr_review_cycle_bound` becomes a registered constant in the lifecycle registry, a test fails when a signal is filed under a kind that is not registered, and the four source files and six test files that use the string literal move to the constant in this entry. With the flag on, that signal clears when a later review runs, when the PR merges or closes, or when the item ends. `ci_remediation_exhausted` gains resolvers at the manual retry, at green required checks and at the end of the item, and its registry reason is corrected, because the budget is the per-task attempts counter. `pr_review_batch_stale` is filed already resolved, since it records a fact and asks nothing. The Start review button that the cycle-limit hold needs is mono#4549.

Major deliverables:

1. The registered constant, the test that rejects an unregistered kind, and every literal site moved to the constant.
2. Resolvers for the cycle-limit and CI-exhausted kinds behind the flag, each with a test, and batch-stale filed as resolved.
3. The attention lifecycle page updated for the three kinds.

Likely changed files:

- `tools/boss/engine/storage-values/src/attention_kinds.rs`
- `tools/boss/engine/storage-values/src/attention_lifecycle.rs`
- `tools/boss/engine/storage-values/src/tests.rs`
- `tools/boss/engine/completion/src/pr_transition.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/work-db/src/unscheduled_wait.rs`
- `tools/boss/engine/work-db/src/navigator_projection.rs`
- `tools/boss/engine/work-db/src/attention_reconcile.rs`
- `tools/boss/engine/work-db/src/attention_filing.rs`
- `tools/boss/engine/work-db/src/review_batches.rs`
- `tools/boss/engine/work-db/src/blocking.rs`
- `tools/boss/engine/merge-poller/src/ci_watch.rs`
- `tools/boss/engine/work-db/src/tests/wait_scale_fixture.rs`
- `tools/boss/engine/work-db/src/tests/review_skip_settlement_tests.rs`
- `tools/boss/engine/work-db/src/tests/navigator_projection_tests.rs`
- `tools/boss/engine/work-db/src/tests/queued_wait_tests.rs`
- `tools/boss/engine/completion/src/tests/*.rs` (~2 files)
- `tools/boss/engine/feature-flags/src/flags/attention_signal_clears.rs` (new)
- `tools/boss/docs/attention-lifecycle.md`

Estimated size: ~20 files / ~1,000 changed lines

Effort hint: large

Dependencies: Report attention health from the engine

Scope: in-scope

### End signals with their item and name a decision point for every owner-decided kind

Completes the signal lifecycle (section 7), under the same flag `attention_signal_clears`. A signal ends when its work item is done, deleted or archived, whatever its kind, applied where items end. Each of the 42 kinds whose clearing shape is "the owner decides" gets a named decision point, meaning the existing button or bound action that clears it, and a table-driven test fails for a kind that has none. A kind with no real decision point today has its clearing shape changed to one the engine owns. This entry adds no buttons.

Major deliverables:

1. "Ends with its item" at the transitions that end an item, with a test per transition.
2. The decision-point table for every owner-decided kind, and the test that enforces it.
3. The attention lifecycle page extended with the decision point for each kind.

Likely changed files:

- `tools/boss/engine/storage-values/src/attention_lifecycle.rs`
- `tools/boss/engine/storage-values/src/tests.rs`
- `tools/boss/engine/work-db/src/workitems.rs`
- `tools/boss/engine/work-db/src/done_sections.rs`
- `tools/boss/engine/work-db/src/attention_filing.rs`
- `tools/boss/engine/work-db/src/attention_reconcile.rs`
- `tools/boss/engine/work-db/src/tests/signal_decision_point_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/docs/attention-lifecycle.md`

Estimated size: ~9 files / ~900 changed lines

Effort hint: large

Dependencies: Give the three dominant engine signals a clearing owner

Scope: in-scope

### Hold every status popover to the state-with-a-button rule

Applies the four popover rules (section 8) to every card status popover: its text is written by the engine from typed fields, with model output only inside a collapsed Details; an action the state names is a button in the popover; it never refers to content it does not show; and it says who acts next, which mono#4502 supplies for merge states and this entry supplies for the other kinds. The rules are enforced by a table-driven test with an engine half, over the merge popover's builder, and an app half, over the status model, so a popover state cannot be added without a row. This entry starts after mono#4549 and mono#4502 have landed and extends them; mono#4575 and mono#4257 touch nearby code. No flag, because it changes rendering only.

Major deliverables:

1. The engine-side table test over every merge popover state, with a fix for each state that fails it.
2. The app-side table test over every status kind (CI, AI review, merge, worker, revision), with a fix for each that fails it.
3. Screenshots of the changed popovers through the card-status capture mode.

Likely changed files:

- `tools/boss/engine/work-db/src/merge_popover.rs`
- `tools/boss/engine/work-db/src/merge_popover_tests.rs`
- `tools/boss/app-macos/Sources/WorkCardStatus.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardStatusRow.swift`
- `tools/boss/app-macos/Sources/WorkCardPopover.swift`
- `tools/boss/app-macos/Tests/BossTests/WorkCardStatusTests.swift`
- `tools/boss/app-macos/Sources/BossCardStatusCapture.swift`

Estimated size: ~7 files / ~600 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Store candidates with origins and intake dedup

Creates the candidate store (section 11), behind the flag `candidate_tasks`, which ships off. Candidates and their origins get their own tables. With the flag on, `boss propose followup-task` writes a candidate awaiting review, with the origin work item and PR set by the engine, in place of a member of a follow-up group. Project postmortem follow-ups take the same intake: `reconcile_postmortem_followups` writes each entry as a candidate whose origin is the postmortem task and its PR and whose rationale is the entry's evidence, and accepting one later creates the task in the postmortem's project. A missing or malformed postmortem artifact is still an error on the postmortem task. With the flag off, the follow-up group and the postmortem tasks are written as today. Intake compares the existing fingerprint against three sets: open tasks in the product (rejected as a duplicate, with a link), open candidates (merged as an additional origin), and candidates the owner rejected in the last 90 days (rejected as previously declined). The closures that need no reviewer are included: a task with the same fingerprint is created, the origin item is deleted, or the product is archived. Until the reviewer entry lands, a candidate is stored as unreviewed. The report gains the Candidates section. If mono#4525 has merged, intake forward-ports over its changes to follow-up proposals.

Major deliverables:

1. The two tables with their migration and upgrade test, and the candidate storage module.
2. Intake under the flag with the three dedup comparisons and the automatic closures, each tested, the follow-up gating tests extended to cover the flag-on path, and the postmortem follow-up tests extended so that the flag-on path writes candidates and the flag-off path still writes tasks.
3. The Candidates section in the report.

Likely changed files:

- `tools/boss/engine/work-db/src/schema_candidate_tasks.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/candidate_tasks.rs` (new)
- `tools/boss/engine/work-db/src/tests/candidate_tasks_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/proposal_apply.rs`
- `tools/boss/engine/automation-dedup/src/lib.rs`
- `tools/boss/engine/feature-flags/src/flags/candidate_tasks.rs` (new)
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/work-db/src/tests/followup_gating_tests.rs`
- `tools/boss/engine/completion/src/postmortem_followups.rs`

Estimated size: ~15 files / ~1,200 changed lines

Effort hint: large

Dependencies: Report attention health from the engine

Scope: in-scope

### Have the background reviewer triage follow-up proposals into candidates

Puts the reviewer in front of the tray (section 11). Under `candidate_tasks`, the existing follow-up trigger asks for Keep, Reject with a reason from the closed set, or Raise as a decision through the existing forward path. Keep replaces Accept, which creates a parked task today; with the flag off, Accept behaves as before. A timeout leaves the candidate visible and marked unreviewed. Task creation and periodic relevance review have separate entries.

Major deliverables:

1. Keep, Reject and Raise verdicts with the reviewer prompt and environment text, including the closed reject reasons.
2. Verdict application and timeout handling, with the follow-up gating tests proving that Keep creates no task and the flag-off path still creates a parked task.

Likely changed files:

- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/candidate_tasks.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/engine/work-db/src/tests/followup_gating_tests.rs`

Estimated size: ~10 files / ~600 changed lines

Effort hint: medium

Dependencies: Store candidates with origins and intake dedup

Scope: in-scope

### List candidates and decide whether to create a task

Adds the requests the owner decides with (section 11). Listing returns a product's candidates with their origins, rationale, effort, age and state. Accept creates an ordinary Backlog task linked to its origins through the existing task-creation path; a candidate from a project postmortem is created in that project. Reject closes the candidate with an optional reason from the closed set. Restore reopens a lapsed or rejected candidate. Accept and reject are refused for the background session and for worker sessions; the reviewer's Start uses a separate verdict, not the owner's accept request. `boss candidate list`, `accept`, `reject` and `restore` drive them. If mono#4333 has merged, the session-rule edit forward-ports over it. This entry adds Start to the triage verdicts behind `candidate_reviewer_start`, which ships off. The common candidate-to-task transaction checks for an active product and duplicates; Start additionally requires trivial or small effort, non-project work, and an origin not started by the reviewer. A failed check keeps the candidate with its reason. With the flag off, a passing Start records would-start and keeps the candidate. With it on, Start creates the linked task with autostart on and the reviewer as creator. The Candidates report records would-start, started and how started tasks ended.

Major deliverables:

1. The list, accept, reject and restore requests and CLI commands, with tests that owner-only actions are refused for background and worker sessions.
2. One atomic candidate-to-task path for owner Accept and reviewer Start, preserving project and origin links, with tests for repeated acceptance, each Start eligibility check and prevention of recursive starts.
3. The Start verdict, reviewer instructions, flag and report counts, with tests that flag-off records would-start without creating a task and flag-on starts the linked task.

Likely changed files:

- `tools/boss/protocol/src/types/candidate.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/candidates.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/work-db/src/candidate_tasks.rs`
- `tools/boss/engine/work-db/src/tests/candidate_tasks_tests.rs`
- `tools/boss/cli/src/candidate_commands.rs` (new)
- `tools/boss/cli/src/lib.rs`
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/output.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/feature-flags/src/flags/candidate_reviewer_start.rs` (new)
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`

Estimated size: ~25 files / ~1,500 changed lines

Effort hint: large

Dependencies: Have the background reviewer triage follow-up proposals into candidates

Scope: in-scope

### Recheck candidate relevance and lapse expired candidates

Implements the expiry table in section 11 behind `candidate_relevance_review`, which ships off. A bounded sweep asks the reviewer to check a candidate again at 14 days and when its origin PR closes without merging. The reviewer renews it for 30 days with a reason, at most twice, or lapses it. A candidate whose review date passes while the reviewer is unavailable lapses as unreviewed. With the flag off, neither the sweep nor lapse runs and candidates stay until the owner decides.

Major deliverables:

1. The flagged sweep, review trigger and reviewer instructions, with tests for age and closed-origin triggers and for no review while disabled.
2. Renewal and lapse transitions with tests for every row of the expiry table, the two-renewal bound and reviewer unavailability.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/candidate_relevance_review.rs` (new)
- `tools/boss/engine/core/src/candidate_review_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/work-db/src/candidate_tasks.rs`
- `tools/boss/engine/work-db/src/tests/candidate_tasks_tests.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`

Estimated size: ~9 files / ~600 changed lines

Effort hint: medium

Dependencies: Have the background reviewer triage follow-up proposals into candidates

Scope: in-scope

### Show the Candidates tray on the board

Adds the one place candidates are seen (section 11). Each product's Backlog column ends in a collapsed strip, "Candidates · N", with no colour and no badge. It does not count toward the navigator Attention slot and sends no notification. Expanded, each row shows the name, an origin chip that opens the origin card and PR, the rationale, the effort, the age, and Accept and Reject. The card that proposed a candidate shows a follow-ups chip with the count, which opens the tray filtered to them. The strip is absent while `candidate_tasks` is off or the product has no candidates.

Major deliverables:

1. The tray strip and its rows, with Accept, Reject and the reject-reason menu wired to the candidate requests.
2. The follow-ups chip on the proposing card, opening the tray filtered to that card.
3. Render tests for the collapsed, expanded and empty states, and a capture mode with screenshots of each.

Likely changed files:

- `tools/boss/app-macos/Sources/CandidateTray.swift` (new)
- `tools/boss/app-macos/Sources/CandidateModels.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel+Candidates.swift` (new)
- `tools/boss/app-macos/Sources/BossCandidateTrayCapture.swift` (new)
- `tools/boss/app-macos/Tests/BossTests/CandidateTrayTests.swift` (new)
- `tools/boss/app-macos/Sources/WorkBoardColumnScrollView.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+WorkBoardSections.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardBadgeStrip.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`

Estimated size: ~12 files / ~900 changed lines

Effort hint: medium

Dependencies: List candidates and decide whether to create a task

Scope: in-scope

### Raise questions about unparkable work as decision cards

Removes the path by which a question lands in the Notifications window (sections 4 and 9), behind the flag `decision_cards_for_unparkable`, which ships off. Today a question from an item that cannot be parked, meaning one in review or a project, is stored withdrawn and filed again as an attention. With the flag on it becomes a decision card whose subject is that item or project, admitted like any other request, with a chip on the subject's own card that opens it, and the feed of pending decisions includes it. `boss propose attention` is rerouted under the same flag: the proposal goes to the background reviewer as a live blocker report, and the reviewer answers it, pushes back or raises a card. The check for this entry runs on an isolated engine: a decision card for an in-review item is answered and the item proceeds.

Major deliverables:

1. The flag and the decision-card path for in-review items and projects, with the routing and withdrawal tests that pin today's rule changed in the same PR.
2. The attention-proposal reroute to the reviewer, with a test that no attention is filed while the flag is on.
3. The chip on the subject's card and the widened decisions feed, with the isolated-engine check described in the PR.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/decision_cards_for_unparkable.rs` (new)
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/proposal_apply.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/navigator_projection.rs`
- `tools/boss/engine/work-db/src/attentions/worker_questions.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/app/src/app/decision_notifications.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_routing_tests.rs`
- `tools/boss/engine/work-db/src/tests/gatekeeper_withdrawal_tests.rs`
- `tools/boss/app-macos/Sources/WorkBoardCardBadgeStrip.swift`
- `tools/boss/app-macos/Sources/Models+OperatorQuestion.swift`
- `tools/boss/app-macos/Tests/BossTests/OperatorQuestionKanbanTests.swift`

Estimated size: ~16 files / ~1,300 changed lines

Effort hint: large

Dependencies: Route every card-question writer through the admitted insert; Give every request premises and check them in the reconcile sweep

Scope: in-scope

### Replace planner notices with a release request and automatic re-runs

Replaces the engine notices that are filed as follow-ups today (section 12), behind the flag `planner_outcome_requests`, which ships off. After a successful plan the engine raises one templated request on the project, "Release the N tasks planned from the design for ...?", which points at the staged batch, offers Release (recommended) and Undo, and holds the premise "staged batch unreleased". A failed plan raises one request that states the failure in plain words and offers the remedies that fit it (run again, run again with the task limit raised for this run, or leave the project unplanned), holding the premise "planner run still latest", and the failed project header gains a Run again button. A run interrupted by an engine restart is run again once at startup. A skipped plan and a suppressed duplicate automation file nothing, because their existing records are the notice. Release, Undo and Run again are new bound actions on a choice, and each calls an operation that exists today.

Major deliverables:

1. The release request with the Release and Undo bound actions and its premise, with a test that releasing by any route withdraws it.
2. The failure request with the Run again bound action, the header button, and the single automatic re-run at startup, each tested.
3. The three notice writers filing nothing while the flag is on, with a test that no follow-up group is created.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/planner_outcome_requests.rs` (new)
- `tools/boss/engine/core/src/populator.rs`
- `tools/boss/engine/app/src/app/server/startup_attentions.rs`
- `tools/boss/engine/app/src/app/planner_ops.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/engine/work-db/src/automations.rs`
- `tools/boss/engine/work-db/src/request_templates.rs`
- `tools/boss/engine/work-db/src/request_premises.rs`
- `tools/boss/protocol/src/types/proposal.rs`
- `tools/boss/engine/work-db/src/answer_actions.rs`
- `tools/boss/engine/work-db/src/operator_disposition.rs`
- `tools/boss/engine/work-db/src/attentions/worker_questions.rs`
- `tools/boss/engine/work-db/src/progression_ladder.rs`
- `tools/boss/engine/work-db/src/tests/planner_outcome_request_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/app-macos/Sources/PlannerAffordances.swift`
- `tools/boss/app-macos/Tests/BossTests/PlannerFailureRenderingTests.swift`

Estimated size: ~17 files / ~1,300 changed lines

Effort hint: large

Dependencies: Raise questions about unparkable work as decision cards

Scope: in-scope

### Allow several open requests on one document

Prepares storage for design-document questions (section 10). `operator_questions` allows one open row per work item through the unique index `operator_questions_one_open_per_item`, and a document usually has several open questions. A migration narrows that index to rows whose subject is a work item. A request with subject kind "document" is stored against the document's decision-card item, keyed by the document path, and that card lists its open requests and completes when the last one is answered or withdrawn. Every reader that assumes one open question per item (the row mapper, the navigator projection, question dedup and the question reads) is audited and changed here. Nothing creates a document request until the ingestion entry, so this entry changes no behaviour and needs no flag.

Major deliverables:

1. The index migration, with an upgrade test proving that a work-item subject still allows only one open row.
2. The document subject kind, and the document decision card that holds several requests and completes on the last.
3. The reader audit, with a test per reader over an item that holds three open document requests.

Likely changed files:

- `tools/boss/engine/work-db/src/schema_document_requests.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/mappers.rs`
- `tools/boss/engine/work-db/src/navigator_projection.rs`
- `tools/boss/engine/work-db/src/question_dedup.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/protocol/src/types/request_fields.rs`
- `tools/boss/engine/work-db/src/tests/document_requests_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`

Estimated size: ~12 files / ~800 changed lines

Effort hint: medium

Dependencies: Raise questions about unparkable work as decision cards

Scope: in-scope

### Ingest design-document questions as anchored requests

Moves design questions out of attention groups (section 10), behind the flag `design_doc_requests`, which ships off. With it on, the detector creates one request per manifest entry, with the document as its subject and an anchor resolved from the entry's `quote` and heading through the existing `comment_anchor` crate. An entry whose passage cannot be found falls back to its heading and, failing that, is marked unanchored. An entry of type `prompt` has no choices, so it becomes a comment thread opened by the engine at the same anchor. An entry that fails admission is not shown as a request, and the design task's card says how many could not be shown and why. Each request holds the premise "in the manifest at the PR head, and the design PR open", so a revision that removes a question, a merge and a close each withdraw it. The report gains the Design questions section.

Major deliverables:

1. Ingestion under the flag with anchor resolution and its two fallbacks, with tests for a found passage, a heading-only match and an unanchored entry.
2. `prompt` entries opened as engine comment threads, and the manifest premise with tests for removal, merge and close.
3. The Design questions section in the report.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/design_doc_requests.rs` (new)
- `tools/boss/engine/core/src/attentions_detector.rs`
- `tools/boss/engine/core/src/design_detector.rs`
- `tools/boss/engine/work-db/src/design_requests.rs` (new)
- `tools/boss/engine/work-db/src/tests/design_requests_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/comments.rs`
- `tools/boss/engine/work-db/src/request_premises.rs`
- `tools/boss/engine/work-db/src/request_templates.rs`
- `tools/boss/engine/work-db/src/pr_flow/operator_questions.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`

Estimated size: ~13 files / ~1,000 changed lines

Effort hint: large

Dependencies: Have workers and design workers supply the request fields; Allow several open requests on one document

Scope: in-scope

### Progress answered and idle designs

Keeps today's behaviour, one revision of the document from the answered set, on the new store (section 10). The verb that does this today acts on an attention group, so this entry adds one engine request that takes a document's decision card, builds the brief from its answered requests with the existing brief builder, and dispatches one revision task. The same path runs by itself when the last open request on a document is answered. The CLI gains the matching command. Answering a question needs no new verb.

Adds the rule for an abandoned design that no premise covers (section 10), under `design_doc_requests`. A sweep finds design PRs that are open with no commit, comment or answer for 21 days and raises one templated request on the design: keep it open, or shelve it. Shelve uses the existing archive action on the design task, which withdraws the document's open questions by premise. The engine does not close pull requests, so the PR is left as it is. The request is asked once per idle window and is withdrawn by the idle check itself if activity resumes. The other rows of the abandoned-design table (PR closed, task deleted or archived, task parked) are premises that exist by this point, and each gets a test here.

Major deliverables:

1. The apply-answers request and CLI command, refusing empty or already-applied answers, with automatic dispatch on the last answer and a test that exactly one revision is created.
2. The idle-design sweep and templated keep-or-shelve request, withdrawn when activity resumes, with a test that shelving archives the task and withdraws its questions.
3. Behaviour tests for each row of the abandoned-design table, including closed PRs, deleted or archived tasks and parked tasks.

Likely changed files:

- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/work-db/src/design_answers.rs` (new)
- `tools/boss/engine/work-db/src/tests/design_answers_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/attentions.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/cli/src/work_cmds.rs`
- `tools/boss/engine/core/src/idle_design_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/work-db/src/request_templates.rs`
- `tools/boss/engine/work-db/src/request_premises.rs`
- `tools/boss/engine/work-db/src/design_requests.rs`
- `tools/boss/engine/work-db/src/tests/design_requests_tests.rs`
- `tools/boss/engine/work-db/src/tests/idle_design_tests.rs` (new)

Estimated size: ~22 files / ~1,500 changed lines

Effort hint: large

Dependencies: Ingest design-document questions as anchored requests

Scope: in-scope

### Show design questions in the document margin and on the document card

Puts each question where its passage is (section 10). Both viewer paths, the document read from disk and the document read from the PR, show a marker in the margin at each anchored request, using the comment layer's anchor map, beside comment threads. Opening a marker shows the request in the shared question component and answers it in place. The flat sidebar shrinks to an "Unanchored questions" strip. The document's decision card on the board lists its open requests and carries the Apply answers button. With `design_doc_requests` off, the sidebar behaves as it does today. The check for this entry runs on an isolated engine: a design question answered in the margin dispatches one revision.

Major deliverables:

1. Margin markers in both viewer paths that open the shared component, with tests for marker placement against the anchor map.
2. The unanchored strip, and the document card listing several requests with Apply answers.
3. Screenshots through the quiet capture path, and the isolated-engine check described in the PR.

Likely changed files:

- `tools/boss/app-macos/Sources/DesignRendererQuestionsPanel.swift`
- `tools/boss/app-macos/Sources/DesignRendererView.swift`
- `tools/boss/app-macos/Sources/DesignsView.swift`
- `tools/boss/app-macos/Sources/MarkdownDocumentChrome.swift`
- `tools/boss/app-macos/Sources/Comments/MarkdownCommentAnchorMap.swift`
- `tools/boss/app-macos/Sources/Comments/CommentLayer.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+DesignDocs.swift`
- `tools/boss/app-macos/Sources/Models+DesignDocs.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardOperatorQuestion.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Tests/BossTests/DesignsTests.swift`
- `tools/boss/app-macos/Tests/BossTests/MarkdownDocumentChromeTests.swift`

Estimated size: ~13 files / ~1,100 changed lines

Effort hint: large

Dependencies: Ingest design-document questions as anchored requests; Render request fields in the shared question component; Progress answered and idle designs

Scope: in-scope

### Convert the attention backlog and hide the empty Notifications window

Deals with the 256 open attention groups (section 16), behind the flag `attention_backlog_conversion`, which ships off and acts only while `candidate_tasks` is on. With the flag off, the report shows a read-only preview of what the conversion would do, computed from the real database, so the owner sees the counts before any write. With it on, an idempotent job converts open groups in bounded batches, one batch per pass of the existing reconcile sweep, and closes each group with a recorded reason. It applies the five rules in order: retired engine notices; follow-ups whose product is archived; members whose fingerprint matches an existing task; members that match each other, merged into one candidate; and everything else as a candidate awaiting review, not counted in the tray's number. The five open question groups follow the rule in section 16. Nothing is deleted. The Notifications toolbar button and menu entry are shown only while an attention group is open. The navigator Attention slot does not change.

Major deliverables:

1. One classification shared by the preview section and the job, with a test per rule.
2. The conversion job under the flag, with tests that it is idempotent, bounded per pass and writes nothing while the flag is off, and the group-closure tests changed for the new reasons.
3. The toolbar button and menu entry shown only while a group is open, with an app test, and the superseded note on the attentions design.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/attention_backlog_conversion.rs` (new)
- `tools/boss/engine/work-db/src/backlog_conversion.rs` (new)
- `tools/boss/engine/work-db/src/tests/backlog_conversion_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/candidate_tasks.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`
- `tools/boss/engine/work-db/src/tests/attention_group_closure_reason_tests.rs`
- `tools/boss/engine/core/src/attention_reconcile_sweep.rs`
- `tools/boss/app-macos/Sources/ContentViewChrome.swift`
- `tools/boss/app-macos/Sources/BossMacApp.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+Attentions.swift`
- `tools/boss/app-macos/Tests/BossTests/AttentionsTests.swift`
- `tools/boss/docs/designs/attentions.md`

Estimated size: ~16 files / ~1,100 changed lines

Effort hint: large

Dependencies: Store candidates with origins and intake dedup; Have the background reviewer triage follow-up proposals into candidates; Recheck candidate relevance and lapse expired candidates; Replace planner notices with a release request and automatic re-runs; Ingest design-document questions as anchored requests

Scope: in-scope

### Remove the unwired notification scoring

Deletes the scorer that was designed for attention dedup and never wired (section 17). Its two modules have no caller beyond two flag-gated blocks that do nothing, and its three flags gate nothing else. This entry removes the modules, the two blocks, the three flag files and their names from the flag-order test, and adds a superseded note to the design that proposed it. It also confirms how a stored override for a removed flag is handled, and adds a test if none exists. The `score` field on attention members stays, because the wire and the app read it. The planner fixtures that are named after that design are not touched. If mono#3854 or mono#3855 has merged, the removal includes what it added.

Major deliverables:

1. The two modules and their call sites removed, with the build and the existing tests passing.
2. The three flags removed, the flag-order test updated, and a stored override for a removed flag shown to be harmless.
3. The superseded note on the notification dedup scoring design.

Likely changed files:

- `tools/boss/engine/core/src/dedup.rs`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/protocol/src/dedup.rs`
- `tools/boss/protocol/src/lib.rs`
- `tools/boss/engine/app/src/app/attentions.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/feature-flags/src/flags/notification_dedup.rs`
- `tools/boss/engine/feature-flags/src/flags/notification_dedup_sensibility.rs`
- `tools/boss/engine/feature-flags/src/flags/notification_dedup_taxonomy.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/docs/designs/notification-dedup-scoring.md`

Estimated size: ~11 files / ~1,300 changed lines

Effort hint: small

Dependencies: none

Scope: in-scope

### Detect CI that is not moving

Adds the one fleet condition the engine cannot see today (section 13), behind the flag `ci_stall_detection`, which ships off. The merge poller already observes the checks of every open PR. The detector reports a stall when at least three PRs have required checks pending, not counting checks that wait for a person, and no check or job on any of them has changed state for the configured time, after automatic retries. With the flag on it raises a health issue that says how many PRs are waiting and since when, and clears it when any check moves. The times are named values in one place. Nothing is asked or rerouted in this entry.

Major deliverables:

1. The detector over the poller's observations, with tests for the three-PR floor, person-gated checks, and a state change that resets the clock.
2. The flag, and the health issue raised and cleared, recorded in the pass trace.
3. The health issue on the wire and on the existing banner, with a wire test.

Likely changed files:

- `tools/boss/engine/merge-poller/src/ci_stall.rs` (new)
- `tools/boss/engine/merge-poller/src/ci_watch.rs`
- `tools/boss/engine/merge-poller/src/lib.rs`
- `tools/boss/engine/merge-poller/src/pass_trace.rs`
- `tools/boss/engine/feature-flags/src/flags/ci_stall_detection.rs` (new)
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/handler_helpers.rs`
- `tools/boss/engine/merge-poller/src/tests/ci_stall_tests.rs` (new)
- `tools/boss/engine/merge-poller/src/tests.rs`

Estimated size: ~10 files / ~700 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Open fleet-condition episodes and ask the background reviewer

Gives fleet conditions a record and puts them in front of the reviewer (section 13, step 1). A sweep watches the three conditions on the closed list (infrastructure unreachable with work waiting, CI not moving, and merge detection stalled), opens an episode when one reaches its first threshold, and closes it when the condition clears. Episodes get their own small table, because the reviewer's event table is keyed by a work item. The reviewer's dispatcher reads open episodes as events that carry the engine's typed evidence and no worker text, and the reviewer may apply a remedy it is already allowed, or wait. The new `fleet_episode_review` flag ships off and gates event emission and dispatch for all three conditions. Passive episode open/close recording continues while off. Dispatch suppresses queued events after disabling; enabling queues only still-active eligible episodes. The CI condition appears only while `ci_stall_detection` is on.

Major deliverables:

1. The episode table with its migration and upgrade test, and the storage module with open, close and list.
2. The sweep that opens and closes episodes for the three conditions, with a test per condition and threshold.
3. The review flag and events, prompt and environment text, with dispatcher tests for disabled emission, disabling with queued events, re-enabling after a condition clears, and enabled delivery.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/fleet_episode_review.rs` (new)
- `tools/boss/engine/work-db/src/schema_fleet_episodes.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/fleet_episodes.rs` (new)
- `tools/boss/engine/work-db/src/tests/fleet_episodes_tests.rs` (new)
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/core/src/fleet_condition_sweep.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`

Estimated size: ~18 files / ~1,300 changed lines

Effort hint: large

Dependencies: Detect CI that is not moving

Scope: in-scope

### Check and record escalation requests and let a session verify one

Adds the two keys without the delivery (section 13, steps 2, 3 and 6). The request-escalation verb takes an episode id and a short note, and it is the only new call the background session is allowed. The engine checks each request against its own data at that moment: the episode is active and on the list, the persistence and impact floors are met, the episode has not been escalated in the last six hours, and the caps of two in 24 hours and four in seven days allow it. A request that fails is refused with a typed reason and counted. A request that passes is recorded as would-have-fired. The request path is gated by `fleet_episode_review` from the episode entry: with it off, return a typed disabled response before any escalation record is written. Verify remains a read available regardless of the flag. The read-only verify verb and `boss escalation verify <id>` return the engine's current record of an escalation: the condition, whether it is still active, the evidence and the delivery time. The report gains the Escalations section.

Major deliverables:

1. The request-escalation verb with its checks, typed refusals and would-have-fired record, allowed to the background session, with a test per refusal reason, including disabled calls that write no record.
2. The verify verb and `boss escalation verify`, with a test that an unknown id and a cleared episode each say so.
3. The Escalations section in the report.

Likely changed files:

- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/protocol/src/types/escalation.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/app/src/app/escalation.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/work-db/src/fleet_episodes.rs`
- `tools/boss/engine/work-db/src/tests/fleet_episodes_tests.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/cli/src/escalation.rs` (new)
- `tools/boss/cli/src/lib.rs`
- `tools/boss/cli/src/commands.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/work-db/src/attention_report.rs`
- `tools/boss/engine/work-db/src/tests/attention_report_tests.rs`

Estimated size: ~21 files / ~1,400 changed lines

Effort hint: large

Dependencies: Open fleet-condition episodes and ask the background reviewer; Report attention health from the engine

Scope: in-scope

### Deliver a verified escalation to the interactive coordinator

Turns a would-have-fired record into a delivery (section 13, steps 4 and 5), behind the flag `coordinator_urgent_escalation`, which ships off. With it on, the engine writes the message from a fixed template: what is down, since when, what is waiting, what was already retried, the escalation id, and the instruction to run `boss escalation verify <id>` before acting. The reviewer's note is included only as fenced untrusted text. The message is queued on the coordinator chat's engine prompt queue, which goes ahead of queued owner messages and never interrupts a turn, and at the same moment the engine raises a critical health issue and a system notification. If the condition clears while the message is queued, the message is withdrawn. If the episode has no completed reviewer remedy at the last threshold (including when reviewer events are disabled), the engine delivers alone, marked as raised without the reviewer, under the same caps. With no interactive session running, the record says so, and the next session-start brief carries the active episode and the verify rule. The check for this entry runs on an isolated engine: an escalation is delivered and verified.

Major deliverables:

1. The flag, the fixed-template message and its delivery through the engine prompt queue with withdrawal on clear, covered by queue tests.
2. Delivery by the engine alone at the last threshold, the critical health issue and the system notification.
3. The session-start brief and the coordinator handoff page stating the verify rule, with the isolated-engine check described in the PR.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/coordinator_urgent_escalation.rs` (new)
- `tools/boss/engine/coordinator-chat/src/queue.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/engine/coordinator-chat/src/queue_tests.rs`
- `tools/boss/engine/core/src/coordinator_tmux/chat_delivery.rs`
- `tools/boss/engine/core/src/fleet_condition_sweep.rs`
- `tools/boss/engine/work-db/src/fleet_episodes.rs`
- `tools/boss/engine/app/src/app/escalation.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/handler_helpers.rs`
- `tools/boss/engine/core/src/coordinator_handoff.rs`
- `tools/boss/app-macos/Sources/ReviewNotificationCenter.swift`
- `tools/boss/app-macos/Tests/BossTests/EngineHealthBannerTests.swift`
- `tools/boss/docs/coordinator-session-handoff.md`

Estimated size: ~14 files / ~1,000 changed lines

Effort hint: large

Dependencies: Check and record escalation requests and let a session verify one

Scope: in-scope
