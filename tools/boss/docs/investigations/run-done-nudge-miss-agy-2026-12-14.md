# Run-done nudge never reached an agy worker that opened a PR (2026-12-14)

## Summary

An Antigravity (`agy`, Gemini) chore worker, execution `exec_18f1332242b53ca8_156b`, opened spinyfin/mono#4925 and wrote its PR-URL artifact. It ended its last turn at 21:12Z without running `boss propose done`. For 79 minutes the engine asked it nothing, filed no attention and reaped nothing, and the worker kept its slot. The run ended at 22:31:54Z, sixteen seconds after an operator typed "please use the boss propose command as instructed" into the pane.

The run-done backstop did see the run. It asks only at a driver-reported turn boundary with no tool in flight, and it treats an in-flight tool as continuous activity. Neither rule has a time limit. An `agy` worker whose last command became a background task matches both: the call's `PreToolUse` stays unbalanced, and the parent's `Stop{fullyIdle:false}` is not a boundary. The backstop therefore returned `HoldingUntilStop` on every merge-poller pass. The two other detectors that could have spoken, the stale-worker sweep and the hung diagnostic, also treat an in-flight tool as healthy.

The fix bounds that wait. It is behind `run_done_stuck_run_backstop`, which defaults to on.

## Timeline (UTC)

| Time     | Event                                                                                                                    | Source                                   |
| -------- | ------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------- |
| 18:46    | Execution dispatched on `agy`, model `gemini-4-carbon-high`                                                              | `boss task show`                         |
| 19:03:39 | Engine types the produce-a-PR nudge into the pane; agy logs `HandleUserInput`                                            | agy CLI log (`control/agy.log`)          |
| 19:55:20 | Commit `af28537a` pushed                                                                                                 | GitHub                                   |
| 19:55:33 | PR #4925 created                                                                                                         | GitHub                                   |
| 19:55:47 | `pr-url.json` written                                                                                                    | artifact mtime                           |
| 20:06:14 | agy invokes itself without user input (a background task finished)                                                       | agy CLI log, new invocation thread       |
| 20:24:15 | agy invokes itself again                                                                                                 | agy CLI log                              |
| 20:25:43 | Last required check completes; CI green                                                                                  | GitHub checks                            |
| 20:43:54 | Model call                                                                                                               | agy CLI log                              |
| 21:11:51 | `Run: attempt 1 failed (request failed ... read tcp ...)`, then success at 21:12:04; no further model call or invocation | agy CLI log                              |
| 21:12 →  | No engine-typed input of any kind; no attention filed                                                                    | agy CLI log; task has no attention items |
| 22:31:38 | Operator types "please use the boss propose command as instructed"                                                       | agy CLI log                              |
| 22:31:54 | Run completes; task moves to review                                                                                      | `boss task show`                         |

The agy CLI writes `HandleUserInput called with text: ...` for every message submitted from the composer. That covers engine probes, as the 19:03:39 nudge shows, and operator input. Between 21:12:04 and 22:31:38 the log has no such line. The engine therefore never delivered a completion question, a hung-wait probe or any other message in that window.

## What the engine did

1. **The run stayed in the recheck set.** `list_executions_pending_pr_detection` (`work-db/src/pr_flow.rs:1145`) lists running executions whose task is active with no PR bound. Each merge-poller pass called `recheck_for_pr`.
2. **The artifact reached the declaration gate.** `recheck_for_pr` stages the artifact URL (`completion/src/recheck.rs:136`). The staging is armed for finalization (`stop.rs:507`) and branch-verified. Because no `delivered` declaration exists, the poller calls `await_run_done_declaration` (`recheck.rs:211`) instead of finalizing. The artifact is correctly not treated as a declaration.
3. **The gate holds until a Stop.** `await_run_done_declaration` reads `declaration_activity_for_run`. That reports `at_turn_boundary` only when the turn condition is `Ended` and the tool condition is `Idle` (`live-worker-state/src/declaration_activity.rs:37`). `run_done_backstop::decide` then returns `HoldingUntilStop` whenever `!at_turn_boundary || tool_in_flight` (`run_done_backstop.rs:206` on main). It also pins the silence clock to "now" while a tool is in flight (`:200`). The gate's `HoldingUntilStop` arm (`run_done_gate.rs:143` on main) returns `AwaitingRunDoneDeclaration` with no probe, no breaker strike and no attention. No path out of this state exists other than a new driver event.
4. **Nothing else spoke.** The stale-worker sweep treats a tool condition of `in_flight` as healthy "unconditionally, however old the checkpoint" (`core/src/stale_worker_sweep.rs:69`). The hung diagnostic returns `None` while `current_tool` is set (`core/src/hung_worker.rs:47`). With a `Stop` seen but a tool still in flight, the slot would read `Idle`, and both detectors skip non-`Working` slots.

### Why the turn boundary was never observed

On `agy`, only a parent `Stop` with `fullyIdle=true` is a turn boundary. `normalize_stop` drops the rest (`driver/src/agy/turn_boundary.rs:17`). The pane-viability study ([ghostty-agy-pane-viability.md](ghostty-agy-pane-viability.md), "`fullyIdle` decides whether a `Stop` is a boundary") shows the shape. A `run_command` that outlives the wait the model picks (5 or 10 seconds) becomes a background task. `Stop{fullyIdle:false}` fires, and the command's `PostToolUse` arrives only when the command exits. A CI watch, a build or a test run all take this path, and so does any background command left running at the end of a turn. Meanwhile the engine holds an unbalanced `PreToolUse`: tool condition `InFlight`, turn condition `InTurn`. A child conversation's `PreToolUse` that lands after the parent's idle `Stop` produces the same in-flight state with the turn ended. Tool hooks from child conversations still update the open-call set (`live-worker-state/src/hook_events.rs:319`).

### What the evidence rules out

- **The ask was made but not delivered.** Engine-typed text reaches this pane: the 19:03:39 nudge was logged. A delivered declaration question would have produced a `HandleUserInput` line. An undelivered one is bounded too: probes expire after 5 minutes (interrupting) or 30 minutes (queued, non-interrupting), per `app/src/app/probe_deadline.rs:5-10`. A queued ask that never got written would also have been retried on every pass.
- **An idle boundary was observed.** In that state the backstop asks once 20 minutes of silence have passed, at about 21:32. That would have been logged.
- **Live delegated children held the run.** The production background-activity probe always reports "indeterminate", so `descendant_count` is 0 (`core/src/background_children.rs:37`).
- **No Stop, but no tool open either.** In that state the hung diagnostic warns after 15 minutes and queues a wait probe. The stale-worker sweep raises `stale_worker` at 30 minutes and auto-reaps. Neither left a trace, and the slot was not reaped.

The evidence cannot exclude a worker-declared `boss propose wait` longer than 79 minutes, which suppresses asks by design. The engine log and the agy transcript live under the engine's private state directory and were not read. The engine log's `run_done backstop` lines for this execution id would settle the turn and tool state directly. Nothing in the agy log suggests a wait was declared.

## Fix

The new flag `run_done_stuck_run_backstop` defaults to on. Off restores the unbounded Stop wait exactly.

- **Bound the wait for a Stop** (`completion/src/run_done_backstop.rs`, `STUCK_RUN_HORIZON_SECS` and `stuck_silence_secs`). The clock measures how long the driver has sent no hook at all, using the time of the last driver-originated hook, Stop and Notification excluded. An in-flight tool does not refresh it, but tool completions, polls, model progress and child-conversation hooks do. With a tool in flight the bound is 45 minutes, the same bound the engine already uses for a narrated build wait or a delegated child (`DEFAULT_BUILD_WAIT_HORIZON_SECS`). It exceeds every kind's declaration window. When the last tool completed but no Stop arrived, the bound is 20 minutes, leaving five minutes for delivery before parking. With the switch on, the stale sweep skips runs stamped `run_undeclared_at`, so the parked pane and lease survive its 30-minute deadline.
- **Ask without the boundary** (`completion/src/run_done_stuck.rs`). Past the bound, `HoldingUntilStop` and `HoldingWorkerActive` no longer hold the question. A boundary-only question still queued is withdrawn and its strike refunded. The engine then queues `PROBE_DECLARE_DONE` through `ProbeQueuer::queue_probe_without_turn_boundary`. The probe is non-interrupting and not gated on a boundary, and the pane posture guard decides whether to write it now: a parked prompt and a buffering composer (`agy`, Claude) take it immediately, and a driver that rejects mid-turn input keeps it queued for its next boundary. The adapter refuses when another probe is queued or an unconfirmed or human probe owns the reply slot (`app/src/app/probes.rs`). A confirmed declaration ask can yield to a later ask while preserving its reply record. The ask is a normal strike on `run_done_undeclared:<id>`, so the three-ask cap spans both paths.
- **No silent pass.** Three outcomes park the run with `waiting_human`, `run_undeclared_at` and a `run_undeclared` attention titled "Worker went silent without declaring itself done":
  - the driver sends nothing back within `NUDGE_DELIVERY_DEADLINE` (5 minutes) of the ask;
  - the question could not be queued or confirmed within five minutes, after retrying transient refusals without charging strikes;
  - the breaker has already tripped.

  The attention body says which happened. The lease and pane stay attached, and a late declaration clears the stamp and attention as before. This path never closes the run into review, because closing requires the idle boundary that is missing. Declared waits, operator holds and unresolved blocker attentions still suppress the ask.

- **Telemetry.** The new counter `run_done.backstop_asked_without_stop` counts these asks. The park reuses `run_done.backstop_parked`.

For this incident, the engine would have asked at about 21:57Z and, absent an answer, parked the run with an attention at about 22:02Z. The completion channel is unchanged: only `boss propose done` finishes a run, and neither the artifact nor any transcript text is read as a declaration.

## Regression tests

`completion/src/tests/run_done_stuck.rs` reproduces the incident. The PR is opened, `pr-url.json` is written, and an `agy` live state is left with an unbalanced `PreToolUse` and no idle `Stop`. Each pass is driven through `recheck_for_pr`, the merge-poller path. The tests cover:

- the switch off: the run is held with no question, strike or attention, which is the incident behaviour;
- the switch on: no ask inside the bound, one non-boundary ask past it, a wait of one delivery deadline, then a visible park with the PR still unbound;
- driver activity after the ask keeps the run working and unparked;
- a question that cannot be queued still ends in a visible park;
- a declared wait still suppresses the ask.

## Second instance: mono#4936 and the Antigravity instructions

The second reported Antigravity instance, mono#4936, also opened a PR and ended without declaring done. The source trace distinguishes instruction delivery from the missing automatic question; it does not establish which text the model retained or why that particular model ignored it. No private transcript or engine state was accessed to reconstruct that instance.

`execution-runner/src/runner/prompt.rs::pr_terminal_directive` is shared by drivers. With `worker_proposals` and `run_done_proposals_seam` enabled, it explicitly says to finish the work, push the PR, then call `boss propose done` as the last tool call. Both the slim and full prompt branches include it. The flag-off branch instead says that PR creation is terminal, so the instruction is conditional on those seams; the reported production configuration enables them. Antigravity has no special branch that removes the terminal directive.

The agy driver descriptor (`driver/src/agy.rs`, `AGY_DESCRIPTOR`) uses `initial-prompt.txt` for the initial prompt and `AGENTS.md` for agent rules. Its `agent_rules_path` routes those rules to the per-run `rules-root/AGENTS.md`; it does not depend on Claude's rules filename. `worker-settings/src/worker_prompt.rs` renders the shared worker rules, including `worker_rules_sections::PR_URL_AND_CONFIRM_BULLETS`, into that file.

There was a concrete ambiguity in the shared rules: they said to print the URL “as the last thing in your final response”, while the prompt made the done command the last tool call and warned it could end the pane before a response. A final summary could look like the terminal step. The shared rule removes the final-response URL instruction, explicitly puts verification before the terminal done call and says a final response alone does not declare completion. This clarification reaches agy through its AGENTS.md rules as well as the other drivers.

`worker_setup.rs::with_compact_instructions_for_driver` adds a `Compact Instructions` block only for Claude, whose CLAUDE.md format documents that heading. Antigravity therefore lacks that extra reminder to preserve the command in a compaction summary. The source does not establish that agy supports Claude's heading or that compaction caused mono#4936, so adding the Claude-only block to agy would not demonstrate a fix. The done directive is already present in agy's initial prompt and shared rules; the clarification removes the concrete competing final-response instruction, and the backstop covers a worker that still stops without declaring.

## Queue and suppression regressions

A core integration test covers a balanced tool call with no Stop: ask at 20 minutes, park at 25, then run the real stale sweep past 30 minutes and verify the execution, pane, slot and lease survive; disabling the switch restores reaping. The completion tests also cover a queued ask surviving the next pass and reaching delivery with exactly one strike, a transient refusal that recovers without a strike, and a hold lifted after an old ask deadline. App tests exercise the real `ServerStateProbeQueuer`: pending and in-flight refusals, immediate non-interrupting delivery, confirmed declaration reply-slot yielding without Stop, posture refusal and retry, withdrawal on parking, and an accepted wait that suppresses a queued ask while preserving human input. Pending questions are withdrawn on park, waits reset the ask ledger, and execution teardown, holds and unresolved escalations forget old ask debt.
