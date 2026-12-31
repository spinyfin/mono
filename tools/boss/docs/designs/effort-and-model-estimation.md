# Boss: Effort-Level Taxonomy and Dispatch Semantics

## Problem

Every Boss worker spawns the same way today. `engine/src/runner.rs:279` writes `claude "$(cat .claude/initial-prompt.txt)"` into the worker pane's pty regardless of work item — no `--model`, no env overrides, no per-task tuning. The shell falls through to whatever the human's `~/.claude/settings.json` defaults to (currently Opus 4.7) with the full default token budget and no per-task hint about how thorough to be.

That uniformity is wrong in both directions. A scan of the last few weeks of chores in this product (see Appendix A) shows two persistent failure modes:

- **Trivial chores running on Opus.** "Apply PR #357 resize-cursor fix to the left nav bar divider," "Clear search filter when switching from Fencers to Results," "macOS: add bottom padding under kanban swimlanes to match top padding," and "boss CLI: infer --product from globally-unique ids" are all single-file, near-mechanical edits. Spawning Opus for them burns budget and adds latency a Haiku spawn would not. Several of these chores land in well under five minutes of human time; the cost differential between Haiku 4.5 and Opus 4.7 for those runs is the difference between rounding-error and meaningful.
- **Genuinely large investigations getting the same defaults as the trivials.** "Investigate: isolated test instance of Boss + engine (separate DB, logging, sockets; cube shared OK)" is a 6.5 KB description that explicitly names "investigate" twice and spans backend + CLI + ops surfaces. "Engine WorkerPool releases slot before pane is torn down" is 8.4 KB and asks the worker to chase a race condition across the engine/app boundary. There is currently no way to bias these toward more thorough effort (longer planning step, bigger reasoning budget, willingness to fan out to subagents). They get the same defaults as the one-line CSS tweaks.

This document pins down the _effort-level taxonomy_, the _dispatch knobs each level controls_, the _model_override_ contract, and the _heuristic_ the Boss coordinator (this session) uses to attach an estimate to chores and tasks as it files them.

Three sibling tasks consume this design:

- `task_18aebf113fe16d20_e` — schema + CLI surface for `effort_level` and `model_override`.
- `task_18aebf12c23f1ff0_f` — dispatcher: honour both at worker spawn.
- `task_18aebf144b365660_10` — Boss coordinator: attach estimates at creation time.

This doc is the contract those three tasks implement against.

## Goals

- A four-value `effort_level` enum that maps cleanly onto observed work distribution.
- A small, well-motivated set of dispatch knobs each level controls — no invented levers.
- A `model_override` field with a defined slug shape and a precedence rule.
- A deterministic, human-auditable heuristic for the coordinator to apply at creation time.
- A non-blocking escalation path for "this is bigger than estimated" that workers can take in a later increment.
- A first version that ships against today's runner (`engine/src/runner.rs`) — no rewrite of the spawn flow.

## Non-Goals

- **Learned / ML-based estimation.** The first cut is a heuristic plus explicit `--effort` and `--model` flags. Whether to replace the heuristic with a learned classifier is a follow-up, not v1.
- **Mid-task model swapping.** The estimate is fixed at spawn. A worker that discovers it is bigger than estimated can flag for re-classification, but the _current_ run keeps the model it started with.
- **Per-product cost budgets or quotas.** No "this product has $X/day to spend" logic. The dispatcher just honours the level on the row and moves on.
- **Per-stage models inside one worker run.** No "Haiku for planning, Opus for execution" — one worker, one model.
- **Replacing the engine's existing defaults for non-effort-tagged rows.** Existing rows with no `effort_level` continue to dispatch exactly as they do today. Migration is a no-op.
- **Scoring projects.** `effort_level` lives on rows that get dispatched (tasks, chores, `project_task`), not on projects. A project is implicitly the union of its tasks.

## Naming

- New column: **`effort_level`** on the `tasks` table. Enum: `trivial | small | medium | large | max`. Stored as TEXT for legibility in `sqlite3` dumps; constrained in code, not by a `CHECK`. `trivial`–`large` are the four scope-flavored values the coordinator's heuristic emits; `max` is an explicit escape-hatch the heuristic never assigns (Q1).
- New column: **`model_override`** on the `tasks` table. Nullable TEXT containing a _model slug_. Empty / NULL means "no override."
- Model slugs are the same strings `claude --model` accepts: `claude-opus-4-7`, `claude-sonnet-4-6`, `claude-haiku-4-5-20251001`, and the short aliases `opus`, `sonnet`, `haiku`. The dispatcher does not invent new slugs; the worker is what consumes them and `claude` is the source of truth on what resolves.
- CLI flags: `--effort {trivial|small|medium|large|max}` and `--model <slug>` on `boss chore create`, `boss task create`, and the chore/task `edit` verbs.
- Heuristic output type (in the coordinator): **`EffortEstimate { level, confidence, reasons }`**. `reasons` is a short list of strings ("description length > 4 KB", "matches `investigate` marker") so the coordinator can explain its choice in the chore's creation message.

---

## Design Question 1 — The `effort_level` Enum Values

### Options

- **(a) Three values: `small | medium | large`.** Matches t-shirt sizing. Concise.
- **(b) Four scope-flavored values plus a max escape hatch: `trivial | small | medium | large | max`.** Four levels the coordinator can pick from based on scope; `max` reserved for explicit human override.
- **(c) Adopt Claude's effort vocabulary directly: `low | medium | high | xhigh | max`.** Removes any translation layer; the column stores exactly what `claude --effort` expects.
- **(d) Numeric 1–5.** Maximum flexibility, zero memorability.

### Decision

**(b) — `trivial | small | medium | large | max`.**

Three is too few: the `trivial` cases (one-line CSS fixes, dependency bumps, apply-the-same-fix-elsewhere chores) are common enough and cheap enough that conflating them with `small` loses the very signal we are introducing the enum to capture. The Haiku-vs-Sonnet decision happens right at the `trivial`/`small` boundary; collapsing them removes the boundary.

Adopting Claude's vocabulary directly (option c) is genuinely attractive — it removes the level-to-effort translation layer in the dispatcher and keeps the column legible against `claude --help`. We reject it for one specific reason: the coordinator's heuristic in Q4 is fundamentally _scope-classifying_ ("description ≥ 4 KB → large", "matches `investigate` marker → large"). The labels `trivial / small / medium / large` carry that scope meaning faithfully; `low / medium / high / xhigh` carry token-spend meaning, which is one inference away from scope. Keeping the column scope-flavored makes the heuristic's reasons strings ("estimated `large` — investigate marker matched") read naturally to a human reviewing a chore. The mapping to Claude's effort values is a single small table in the dispatcher (Q2); we pay that cost once.

`max` is added as a fifth value with a deliberately different naming pattern: it is _not_ a scope description, it is an escape hatch. The coordinator's heuristic in Q4 never emits `max` — only humans set it, via `--effort max` on the CLI. Use cases: "this is genuinely frontier work and the cost is justified," or "the human evaluated this carefully and wants Opus 4.7 at maximum effort regardless of what the markers suggest." Reserving `max` here (rather than only as a `--model`-side override) keeps the effort axis self-contained: humans don't have to think about model overrides when what they really want is more reasoning depth.

Numeric is rejected on legibility grounds — `effort_level = 'small'` in a SQLite dump is self-documenting; `effort_level = 2` is not.

### Concrete examples per level (drawn from real chores)

`trivial` — minutes of work, single file, no design judgement:

- "Apply PR #357 resize-cursor fix to the left nav bar divider."
- "macOS: add bottom padding under kanban swimlanes to match top padding."
- "Fix excess gap below kanban lanes — match nav bar gap."
- "Clear search filter when switching from Fencers to Results."

`small` — a self-contained PR, one to a few files, no architectural judgement:

- "Picard header avatar: render as bare sprite, not circle-cropped giant head."
- "boss CLI: infer --product from globally-unique ids instead of requiring the flag."
- "macOS: Product picker shows archived products — filter status != archived."
- "Kanban: hide per-card project badge when grouping by project."
- "Resolve merge conflicts on mono#326."

`medium` — multi-file change with real design judgement, but well-scoped:

- "Add created_via provenance to chore/task creates."
- "macOS: hide sidebar-toggle on Agents tab + flush tab selector to the left after window decorations."
- "Live status: transcript_path never set on slots — fix events-socket → set_run_transcript_path_if_unset path."
- "PR #361: replace AppKit cursor overlay with .pointerStyle(.frameResize) (macOS 15+)."

`large` — investigation, architectural decision, or work that explicitly spans multiple subsystems:

- "Investigate: isolated test instance of Boss + engine (separate DB, logging, sockets; cube shared OK)."
- "Engine WorkerPool releases slot before pane is torn down → engine/app drift → SpawnWorkerPane returns SlotBusy on slot reuse."
- "Audit macOS app for simplifications enabled by raising deployment target."
- "Drag-to-Doing dispatch — read existing JSONL stream, land deferred reader verbs, analyze the two real failure modes."
- "Instrument live_status pipeline end-to-end — diagnostics, not another speculative fix."

`design`-kind tasks (per [`design-producing-tasks`](design-producing-tasks.md)) are implicitly `large` — a design doc is an investigation by definition. The coordinator may still attach an explicit `effort_level = 'large'` for clarity, but the dispatcher treats unset-on-design as `large`.

`max` deliberately has no example list. By construction it is reached only via explicit `--effort max` on the CLI; if you find yourself wanting an example of "a `max` chore," you almost certainly want `large` and trust the dispatcher to pick `xhigh` effort. Use `max` when the human's evaluation says the chore is worth Claude's absolute-maximum reasoning depth — frontier debugging across many subsystems, design synthesis under unusual ambiguity, the kind of case where the doc on Claude's `effort` parameter says "reserve for genuinely frontier problems."

---

## Design Question 2 — What Each Level Controls at Dispatch Time

### The candidate knob list

The project description names five candidates: default model, per-execution token cap, default subagent depth, whether the worker plans before executing, default timeout. We add one more: a small per-level prompt addendum.

For v1, we keep **only the knobs whose configuration the dispatcher actually has a clean path to set today** — and we prefer Claude's native controls to anything we'd reinvent. Anything that requires a new RPC to the worker, or a new claude-side feature, is filed as a follow-up.

### Use Claude's native effort parameter, not env-var token caps

An earlier draft of this doc set `CLAUDE_CODE_MAX_OUTPUT_TOKENS` and `MAX_THINKING_TOKENS` env vars on the worker subprocess to bound spend per level. That was reinventing something Claude already exposes natively: the **`output_config.effort`** API parameter, documented at <https://platform.claude.com/docs/en/build-with-claude/effort>. The accepted values are `low | medium | high | xhigh | max`. Crucially, effort affects _all_ output tokens — text, tool calls, and (for adaptive-thinking models) extended thinking — without us having to hand-roll separate token caps. The Claude docs explicitly recommend effort as the replacement for `budget_tokens` on Opus 4.6 / Sonnet 4.6, and as the canonical control on Opus 4.7's adaptive thinking.

The `claude` CLI (Claude Code) exposes this as `--effort <level>` with the same five values (`claude --help`). Today's spawn line, `claude "$(cat .claude/initial-prompt.txt)"` at `engine/src/runner.rs:279`, becomes `claude --model <slug> --effort <level> "$(cat .claude/initial-prompt.txt)"`. One CLI flag, one API parameter, no env-var token caps anywhere in the dispatch path.

### What the dispatcher wires per level

Two knobs come out of `effort_level`, plus one independent knob from `model_override`:

| Knob                | Source                                                                              | How the dispatcher applies it                                            |
| ------------------- | ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| **Claude effort**   | `effort_level` (Q1 enum) → Claude effort value via the mapping table below          | `claude --effort <claude-value>`                                         |
| **Model**           | Q3 precedence: `model_override` → effort default → product default → engine default | `claude --model <slug>`                                                  |
| **Prompt addendum** | `effort_level` (Q1 enum)                                                            | Appended to `.claude/initial-prompt.txt` before the existing prompt body |

The prompt addendum is explicitly **additive and secondary** to the native effort signal. Claude's `--effort` does the heavy lifting on how thoroughly the worker reasons and how many tokens it spends; the addendum is a light nudge on _behaviour_ — "sketch a plan first" — that complements but does not replace the native control. If a level's addendum is `none`, the prompt is unchanged from today.

### The chosen mapping

| Level     | Default model       | `claude --effort` | Prompt addendum                                                                             |
| --------- | ------------------- | ----------------- | ------------------------------------------------------------------------------------------- |
| `trivial` | `claude-sonnet-4-6` | `low`             | none — direct execution                                                                     |
| `small`   | `claude-sonnet-4-6` | `medium`          | none                                                                                        |
| `medium`  | `claude-sonnet-4-6` | `high`            | "Sketch a brief plan before you start editing."                                             |
| `large`   | `claude-opus-4-7`   | `xhigh`           | `LARGE_EFFORT_PROMPT_ADDENDUM` (`tools/boss/engine/driver/src/lib.rs`) — see the note below |
| `max`     | `claude-opus-4-7`   | `max`             | same as `large` (`LARGE_EFFORT_PROMPT_ADDENDUM`)                                            |

A few notes on the table:

- **The effort mapping follows Claude's published guidance.** The Claude docs recommend `medium` as the Sonnet 4.6 default and `xhigh` as the Opus 4.7 starting point for coding/agentic work; the table aligns with that. `trivial → low` keeps the spend floor low even though the model is now Sonnet.
- **Model defaults bracket the price/latency curve.** Sonnet from `trivial` through `medium`, Opus for `large` and `max`. `trivial` originally mapped to Haiku, but Haiku on some CLI builds doesn't honour `--permission-mode auto` / `--dangerously-skip-permissions`, so the dispatcher prompted for every individual tool call. Sonnet is the cheapest model that runs unattended through the worker dispatcher; the cheap one-sentence summarizer (`live_status.rs`) still uses Haiku because it's a direct API call, not a worker spawn. The boundary between `trivial`/`small`/`medium` lives in `--effort` and the prompt addendum, not in model class.
- **`max` and `large` share a model and prompt addendum** — they diverge only on the effort value. That captures the intent of `max`: "treat this as a `large` row but explicitly authorize Claude to spend up to its maximum reasoning depth."
- **`large`/`max` use `LARGE_EFFORT_PROMPT_ADDENDUM`, not a copy of its text.** The shipped wording is a self-directed plan-and-check: the worker writes a plan, checks it against the work item itself, and if a decision is genuinely open picks the option consistent with the project's design, states which and why, and continues. It does not ask a human to confirm. Quote the constant rather than duplicating the sentence here so this spec cannot drift from the prompt every driver actually prepends.
- **Prompt addenda are concatenated to the existing spawn prompt** in the path that writes `.claude/initial-prompt.txt` (currently `runner.rs:272`). They are not template-replacements of the existing prompt — the existing prompt's task-implementation framing stays. If a level's addendum is `none`, the prompt is byte-identical to today.

### Knobs explicitly _not_ in v1

- **Per-level env-var token caps** (`CLAUDE_CODE_MAX_OUTPUT_TOKENS`, `MAX_THINKING_TOKENS`). Superseded by `--effort`. Claude's effort parameter already affects all output tokens including extended thinking; the env vars would either fight the effort signal or be redundant with it. If we ever observe a level whose `--effort` setting gives the wrong shape of spend, raise it as a re-tune of the table above, not as a parallel cap mechanism.
- **Default timeout.** The engine already has a worker-watchdog story (independent of effort); a separate per-level timeout adds a second escape hatch we do not need. Re-evaluate after we have data from a few weeks of `large` runs.
- **Default subagent depth.** Claude already lets the worker spawn subagents at its own discretion, and the effort parameter already biases the model toward fewer tool/subagent calls at lower levels. The right additional knob would be an explicit _budget_ on subagent spawns, not a depth limit, and we do not have that surface yet. Filed as a follow-up.
- **Per-execution wall-clock cost cap.** Out of scope for v1; this is the per-product budget non-goal.

---

## Design Question 3 — `model_override` Shape and Precedence

### Shape

`model_override` is a nullable string. Allowed values are slugs `claude --model` accepts. We do **not** validate slugs at write time — claude's accepted set changes as new models ship and we do not want the engine to be the bottleneck on adopting a new model. The dispatcher passes the slug through to `claude --model <slug>` and surfaces whatever error claude returns if the slug is bad.

Concretely, today the accepted slugs are:

- Full IDs: `claude-opus-4-7`, `claude-sonnet-4-6`, `claude-haiku-4-5-20251001`.
- Short aliases: `opus`, `sonnet`, `haiku`.

The CLI surface autocompletes against the short aliases; the column stores whatever the user passed.

### Precedence

> **Amended.** Step 2 below was the model lever for the life of this design, and it was the wrong one — see "Amendment: `reasoning`, the capability axis" at the end of this document. It survives only as the fall-through for rows created before `tasks.reasoning` existed. The list here is preserved as written; the amendment states the current precedence in full.

When the dispatcher picks the model for a worker, it resolves in this order, taking the first non-empty value:

1. **`tasks.model_override`** — explicit per-row override.
2. **Effort-level default** — `trivial / small / medium → sonnet`, `large / max → opus` (per Q2). (Trivial originally mapped to Haiku; superseded because Haiku in the worker CLI prompts for every tool call.)
3. **Product default** — `products.default_model` (new column, nullable). Lets a product owner say "default everything on this product to Sonnet."
4. **Engine default** — whatever `claude` resolves to with no `--model` flag (currently Opus 4.7).

The effort value and the prompt addendum follow `effort_level` _only_; `model_override` does not change them. The rationale: a user who overrides to Haiku on a `medium` row is asking "use Haiku for this one," not "treat this as a trivial." If they want a `trivial`-shaped run (Haiku at `low` effort, no addendum), they set `effort_level = 'trivial'`.

### What lives where

| Field            | Table      | Set by                                                                                    |
| ---------------- | ---------- | ----------------------------------------------------------------------------------------- |
| `effort_level`   | `tasks`    | Coordinator at creation; CLI `--effort` at create / edit.                                 |
| `model_override` | `tasks`    | CLI `--model` at create / edit. The coordinator does **not** set this from the heuristic. |
| `default_model`  | `products` | CLI `boss product set-default-model <slug>`.                                              |

The coordinator does not write `model_override` because the model decision is a _property of the level_, and the coordinator's job is to estimate the level. Writing both would couple them. If a chore should run on a cheaper model, that is because it is `trivial` or `small` (both floor to Sonnet — see #746, no worker dispatches on Haiku); the heuristic should reach that conclusion via the level, not by setting `model_override` directly.

---

## Design Question 4 — The Coordinator's Estimation Heuristic

### Inputs

The coordinator has access to, at chore/task creation time:

- The **title** (`tasks.name`).
- The **description** (`tasks.description`).
- The **kind** (`chore`, `task`, `project_task`, `design`).
- The **parent project's description**, if any (for `project_task` rows).
- Implicit knowledge of the product the row belongs to.

It does **not** have access to repo structure, file paths the work might touch, or historical run data. The heuristic is text-only.

### Outputs

`EffortEstimate { level, confidence: low | medium | high, reasons: Vec<String> }`. The coordinator stores `level` on the row and posts `reasons` as a short message into the chore's transcript when it files it ("Estimated `small` — single-file marker matched; description under 1.5 KB; no investigation marker.").

The heuristic emits only `trivial | small | medium | large`. It never assigns `max`; that level is reserved for explicit human invocation via `--effort max` (per Q1). If the coordinator believes a chore warrants more effort than `large`, the right action is to surface that recommendation in the reasons string and let the human upgrade to `max`, not to make the call automatically.

### The rules

Evaluated top-to-bottom; first matching rule wins:

1. **Design-kind rows → `large`.** Confidence high. Reason: "design kind."
2. **Title or description matches an `investigate` family marker** → `large`. Confidence high. Markers: `investigate`, `audit`, `instrument`, `diagnose`, `end-to-end`, `root cause`, `architect`, `redesign`, `migrate`, `rearchitect`. Reason: lists the matched markers.
3. **Description ≥ 4 KB** → `large`. Confidence medium. Long descriptions are almost always projects in disguise. Reason: "description size N KB."
4. **Title or description names a multi-file or multi-subsystem hint** → `medium`. Confidence medium. Hints: `+` between subsystems ("engine/src/ + cli/"), "across", "spans", multiple module names from the same path-prefix vocabulary (`engine`, `cli`, `protocol`, `app-macos`, `cube`, `bossctl`). Reason: lists the matched hint.
5. **Title matches a mechanical-edit marker** → `trivial`. Confidence high. Markers (full word, case-insensitive): `rename`, `apply`, `revert`, `bump`, `move`, `delete`, `remove`, `hide`, `show`, `pad`, `align`, `re-export`, `gap`, `cursor`, `badge`, `tooltip`. Reason: lists the matched marker. (These markers were chosen by scanning the chore corpus in Appendix A; they correlate strongly with one-file edits.)
6. **Description < 500 bytes and title is one clause** → `trivial`. Confidence low. Reason: "short description, single-clause title."
7. **Description < 1500 bytes and no other rule fired** → `small`. Confidence low. Reason: "short description, no large/medium markers."
8. **Otherwise** → `medium`. Confidence low. Reason: "fallback."

### Examples (from Appendix A)

| Row                                                                          | Matched rule                                  | Level     |
| ---------------------------------------------------------------------------- | --------------------------------------------- | --------- |
| "Apply PR #357 resize-cursor fix to the left nav bar divider." (1042 B desc) | Rule 5 (`apply`, `cursor`)                    | `trivial` |
| "Investigate: isolated test instance of Boss + engine ..." (6497 B desc)     | Rule 2 (`investigate`) → also Rule 3 backup   | `large`   |
| "boss CLI: infer --product from globally-unique ids" (1751 B desc)           | Rule 7                                        | `small`   |
| "Engine WorkerPool releases slot before pane is torn down..." (8442 B desc)  | Rule 3                                        | `large`   |
| "Add created_via provenance to chore/task creates."                          | Rule 4 (multi-surface: cli + engine + schema) | `medium`  |
| "Instrument live_status pipeline end-to-end..."                              | Rule 2 (`instrument`, `end-to-end`)           | `large`   |
| "Fix excess gap below kanban lanes — match nav bar gap."                     | Rule 5 (`gap`)                                | `trivial` |

The list is deliberately auditable: every level the coordinator picks comes with a one-line reason a human can review on the chore.

### Where it runs

The heuristic runs in the coordinator's chat handler — i.e. _here_, in this Boss session — at the moment the coordinator calls `boss chore create` or `boss task create`. It is **not** an engine-side computation. The engine just stores whatever the CLI tells it.

This matters because the heuristic is _prompt-driven_ (the coordinator can read the human's intent context) and not purely string-matching. The rules above are the _minimum_ the coordinator commits to; the coordinator may override its own match with explicit reasoning ("the description is under 1.5 KB but the human said 'this is going to be a big one,' so calling it `large`"). The explicit `--effort` flag on `boss chore create` is the override surface for the human; the coordinator-as-LLM is the override surface for nuance the rules miss.

### Edge cases

- **Re-classification at edit.** If the human edits the description and the row's `effort_level` is still `unset` or matches the prior heuristic, the coordinator re-runs the rules. If the level has been hand-set, edits do not silently re-classify.
- **Empty description.** Default to `small`. Confidence low. Reason: "empty description; safe default." (Not `trivial`, because we'd rather err toward Sonnet than Haiku on a row the human did not explain.)
- **`project_task` under a project.** Inherit hints from `projects.description` if the task's own description is short. Use the longer of (project description, task description) for the size checks.

---

## Design Question 5 — Escalation Path

A worker mid-run discovers the work is bigger than the estimate. What happens?

### Decision

**Synchronous `boss propose effort-escalation` command, no in-flight model swap.**

When a worker decides the work is bigger than estimated, it submits a typed proposal via the `boss` CLI:

```sh
"$BOSS_BIN" propose effort-escalation --level large --reason "ran into a multi-subsystem race; rule-3 missed because the description didn't mention engine/app boundary"
```

Submission is synchronous and validated immediately (`--level` must be one of `trivial|small|medium|large|max`; `--reason` is required), so a malformed call returns a typed error the worker can fix in-run.

With `auto_apply_effort_escalation` enabled (the default), task/chore proposals synchronously update effort with worker provenance and the verbatim reason, write an `effort_escalations` audit row, and release the run after acknowledging the result. Implementation runs queue a successor; review and remediation runs retain their role-specific recovery paths. The next dispatch uses the updated effort. Automatic application stops at `large`. A worker request for `max` is recorded (proposal row plus a prominent notice) but does not change stored effort or cancel the running execution; the worker is told only a human can set `max` and to continue at the current level. Humans still set `max` from the app or `--effort max`. If stored effort is already at or above the requested level while the run is below it (for example, a human raised it mid-run), stored effort and its provenance are kept and the run is still released so the successor dispatches at the stored level. The `worker_effort_escalation_caps_at_large` flag (default on) is the kill switch that restores honouring worker `max` and overwriting stored effort with the requested level. Background-coordinator ingress remains enabled for applied escalations when configured.

When automatic application is disabled, or the work item has no task/chore effort field, the engine files a `worker_escalation` attention item and pauses auto-nudges until acknowledgement. The exception is a `max` request while automatic application and the cap are both on: it records the non-pausing `effort_escalation_max_notice` instead. These attention-only outcomes leave effort and the current run unchanged.

Legacy `[effort-escalation]` text is never applied or filed as attention: a leftover marker in the final message receives corrective guidance to use the proposal command. New workers of every kind and driver are taught the command.

### Rationale

Synchronous validation lets workers fix malformed requests immediately. Persisting the applied result makes replay and recovery independent of later flag changes. The current run never swaps models in place; applied effort changes take effect on the next dispatch.

### Why not swap mid-flight

- A Claude session is bound to one model; a different model requires a new session.
- Frequent escalation indicates the estimation heuristic needs correction. The escalation signal also feeds back into that heuristic.
- Finishing on a too-small model has a bounded cost, while aborting loses the session's accumulated context and work. Attention-only outcomes therefore continue the current run; automatic application uses an explicit release and successor dispatch rather than swapping models in place.

### Out of scope for this design

- **The coordinator's handling of the worker_escalation attention item.** This is separate from synchronous proposal application.
- **Worker-emitted _de-escalation_ signals** ("this was easier than estimated, I'm done early"). Useful for the heuristic feedback loop but not load-bearing for v1. Filed as a follow-up.
- **Cross-row escalation** ("this medium chore is actually part of a large project I just realised existed"). Out of scope; the human files the project and re-parents.

---

## Open Questions

These are deliberately _not_ answered in v1, to keep the implementation tasks narrow.

1. **Do we expose `effort_level` on the kanban card?** Probably yes (a small badge), but the visual design is the macOS app's call. Filed against the existing kanban design surface.
2. **Is the Q2 effort mapping right per model?** `medium → high` on Sonnet and `large → xhigh` on Opus 4.7 follow Claude's published recommendations, but the mapping is a guess for our specific workload distribution. The dispatcher task should make the table trivial to tune without a schema change (e.g. read from a constants module). Re-evaluate after a few weeks of real runs by looking at which levels stall, escalate, or finish underspending.
3. **Does `effort_level` carry across when a worker spawns subagents?** The subagent inherits the worker's claude session and therefore its model and effort; we do not have a separate dispatch path for subagents. No action needed unless we add one.
4. **Should `model_override` accept a _list_ of fallbacks?** ("Try Sonnet; if it 5xxes, drop to Haiku.") Not needed today; `claude` has its own fallback logic via `--fallback-model`. Revisit if we see API-side outages biting in practice.
5. **Should we add a `boss product set-default-effort`?** Symmetric with `set-default-model`. Not in v1 because no product has yet asked for a default that disagrees with the heuristic. File if we see a product whose chores systematically classify wrong out of the box.

---

## Risks

**R1 — The heuristic is wrong for this product.** The marker lists in Q4 were derived from a few weeks of chores on `mono`. A new product (say `flunge`) may have a totally different vocabulary; "rename" on `flunge` may be a 12-file API migration rather than a one-file edit. Mitigation: the rules are auditable and the `--effort` flag exists. As we onboard new products, we add product-specific marker tables or accept that `--effort` will be hand-set more often for that product until the heuristic catches up.

**R2 — `model_override` slugs drift.** A row written today with `model_override = 'claude-opus-4-7'` becomes invalid the day Opus 4.8 ships and 4.7 retires. Mitigation: store the slug verbatim; on the day of retirement claude will surface an error; the human edits the row or clears the override. We do not silently rewrite stored slugs.

**R3 — Effort-level mistuning under-scopes legitimate work.** Claude's effort parameter is a behavioural signal, not a strict cap, but a worker spawned at `--effort low` will systematically explore less than the same chore at `--effort high`. If our `trivial → low` and `small → medium` defaults are too aggressive for some chore shape, the worker stops short. Mitigation: the dispatcher logs the effort value it set; the existing dispatch instrumentation ([`engine-dispatch-instrumentation`](engine-dispatch-instrumentation.md)) surfaces this on the live-status pane. If we see workers stalling at lower effort levels, retune the Q2 table or escalate via Q5.

**R4 — A "trivial" we labelled wrong is under-modelled.** A misclassified `trivial` runs at `--effort low`, which explores less than the same chore would at a higher effort. (The model floor is no longer a factor here: per #746 `trivial` runs on Sonnet, not Haiku — see Q2/Q3 — so the only mis-tuning lever left at the trivial tier is the effort value.) Mitigation: the `boss propose effort-escalation` path (Q5) covers this; the worker submits an escalation proposal, an attention item requests reclassification, and a later dispatch uses any approved effort change.

**R5 — Coordinator-side estimation is non-deterministic.** Because the heuristic runs inside an LLM session (this one), the same chore could in principle get a different level on different days. Mitigation: the _rules_ in Q4 are explicit and the coordinator commits to following them as the _minimum_; the reasons string makes the decision auditable. A human who disagrees overrides with `--effort`.

**R6 — Estimation surface adds friction at chore-creation time.** Asking the coordinator to attach an estimate to every new chore could slow chore creation by a few seconds of LLM time per call. Mitigation: the heuristic is cheap (string matching plus an LLM judgement call only when the rules don't decisively match); the cost is negligible compared to running the wrong-tier worker.

**R7 — Workers can lie on the escalation signal.** A `trivial` worker that decides it would rather run on Opus calls `boss propose effort-escalation` to request reclassification. Mitigation: a human or coordinator reviews the attention item before changing effort. If this becomes a pattern, add a rate limit per chore.

---

## Follow-up Implementation Chores (to enqueue once approved)

The three sibling tasks of this project are exactly the right granularity:

1. **Schema + CLI surface for `effort_level` and `model_override`** (`task_18aebf113fe16d20_e`). Adds `tasks.effort_level`, `tasks.model_override`, `products.default_model`. Adds `--effort` and `--model` flags to `boss chore create`, `boss task create`, and the `edit` verbs. Adds `boss product set-default-model`. Migration is a no-op for existing rows (level stays NULL; dispatcher treats NULL as "fall through to product/engine default" — see Q3).
2. **Dispatcher: honour `effort_level` and `model_override` at worker spawn** (`task_18aebf12c23f1ff0_f`). `engine/src/runner.rs:279` learns to read both fields and:
   - resolve the model per Q3's precedence,
   - construct `claude --model <slug> --effort <claude-value>` instead of bare `claude`, mapping `effort_level` → Claude effort value via Q2's table,
   - append the per-level prompt addendum to `.claude/initial-prompt.txt` when the level has one.
     No env vars are set on the worker process for token caps — Claude's `--effort` handles spend. Surfaces the chosen model, effort value, and level on the dispatch instrumentation stream so they are visible per-spawn.
3. **Boss coordinator: attach estimates at creation time** (`task_18aebf144b365660_10`). The coordinator runs the Q4 heuristic on every `boss chore create` / `boss task create` call it initiates and passes `--effort` accordingly. Posts the `reasons` string into the chore's transcript or initial comment. Does not write `model_override`.

After all three land, two follow-ups become natural:

- **Escalation handler** (the Q5 `boss propose effort-escalation` path). Cheap once (3) is in place.
- **Heuristic feedback loop.** Compare each row's original level against any escalation that fired; surface "marker X under-classified Y% of the time" as an audit report. Lets us tune the marker lists per Q4 without code changes.

---

## Appendix A — The Sampled Chore Corpus

The level examples in Q1 and the marker list in Q4 were derived from a scan of all `kind = 'chore'` rows in the local Boss state DB filed in the rolling four-week window leading up to this design (2026-04-12 → 2026-05-12). 40 chores total; the canonical names appear in Q1 grouped by the level the heuristic in Q4 assigns. A few short stats from that scan:

- 11 rows (28%) classify as `trivial`.
- 14 rows (35%) classify as `small`.
- 9 rows (22%) classify as `medium`.
- 6 rows (15%) classify as `large`.

The split is the rough validation that the four-level enum tracks real work distribution: `trivial` and `small` together are the majority, `large` is rare-but-real, and `medium` is the bin where a default-Sonnet decision is most load-bearing. If the distribution had been "85% small / 15% medium," we would have collapsed to a two-level enum and not bothered.

---

## Amendment: `reasoning`, the capability axis

This design gave `effort_level` two jobs, and the second one was never really its to do. Effort is a **size** estimate — how long, how many files, how many subsystems — and this document correctly derives the `--effort` value and the prompt addendum from it. It also derived the **model** from it, and that is a different question: not how big the work is, but what kind of thinking it needs.

The policy this amendment encodes:

> "I think sonnet is best for well articulated coding tasks (these should be the bulk of what boss does, but when some investigation is required, opus is usually better)."

Those two properties are independent. A small, well-specified change should run on Sonnet even if it touches several files. A _small_ investigate-and-fix chore should still run on Opus. Under the original design the only way to get the second one was to inflate its effort level, which lies about the size and distorts scheduling, timeouts, and every effort-based report — and the effort heuristic's own investigate-family marker rule (Q4 rule 2) exists precisely because investigation-ness had nowhere else to go. The rule is documented as affecting size only and explicitly "must not bias the kind decision"; the fact that it was nonetheless the only lever reaching model selection is the smell this amendment removes.

### The signal

`tasks.reasoning`, a nullable TEXT column holding `standard | investigation`.

- **`standard`** — well-articulated coding work: the brief already says what to change. Dispatches to the driver's standard tier (Sonnet on Claude) **regardless of size**.
- **`investigation`** — the worker has to diagnose, design, or root cause something before it can decide what to change. Dispatches to the driver's investigation tier (Opus on Claude) **regardless of size**.
- **`NULL`** — never classified. Load-bearing, not incidental: these rows resolve through the pre-amendment path below, unchanged.

Like the effort table, the tiers are per-driver data (`ModelMenu::model_for_reasoning`), so a non-Claude driver resolves against its own menu rather than being handed Claude slugs its CLI would reject.

### Amended precedence

1. **`tasks.model_override`** — explicit per-row override. Unchanged.
2. **Pool override** — only the review pool has a pool override (pinning its agents to Opus). Automation triage has no pool dispatch policy and resolves its model from `small` effort and `standard` reasoning on whichever driver the traffic split allocates.
3. **`tasks.reasoning`** — the capability lever, via the driver's `model_for_reasoning`. **This decides the model for every classified row**, and consults `effort_level` in neither direction.
4. **Design-family kind floor** → `opus`. _Unclassified rows only._
5. **Effort-level default** — the table above. _Unclassified rows only._
6. **Product default** — `products.default_model`. _Unclassified rows only._
7. **Engine default.**

Steps 4-6 are the original design, preserved verbatim so that landing the column re-models nothing already in flight. The separation now cuts both ways: `reasoning` moves the model without touching the worker's runway, and `effort_level` moves the runway without touching the model.

### Defaults

Every create path seeds a concrete value, so the signal is visible on the row (`boss task show`) rather than being an invisible fall-through. The seed runs once at insert time from `kind` + `effort_level`:

- `kind` in `design` / `investigation` / `design_postmortem` → `investigation`. The deliverable is the thinking; this reaches the same model the kind floor used to, through the capability lever instead of a kind special-case.
- `effort_level = max` → `investigation`. `max` is documented above as the human-only escape hatch for "Claude's maximum reasoning depth regardless of what the scope markers suggest" — its meaning was always about capability rather than size, so honouring it here preserves what `--effort max` has always bought.
- Everything else → `standard`. This is deliberately the common case.

Operator-filed revisions (`boss task create-revision` with no `--reasoning`) inherit the chain root's value. Revisions the engine mints for PR-review findings, merge-conflict resolution, and CI failures pin `standard` at create time — they hand the worker a described diff, not a diagnosis, so the chain root's mode is not evidence about their shape. Every other engine-side revision-creation path (`CommentsReviseDoc`, answered question groups) still inherits: those fire from a human acting against a design/investigation-owned doc, and the deliverable is design thinking, so the chain root's mode remains real evidence there. Only an explicit write changes an existing row; there is no backfill, and re-dispatch reads the current value exactly as it already does for `effort_level`.

### Surfaces

`--reasoning <mode>` on `boss task create` / `boss chore create` / `create-investigation` / `create-revision`; `--reasoning` / `--unset-reasoning` on `boss task update`. `boss task show` prints it; `boss task list` renders a `REASONING` column only when some row in the view is `investigation` (a column reading `standard` on nearly every row is noise). The kanban card carries an `INV` chip on the same condition. The `pane_spawned` dispatch event carries it alongside the resolved model, so `bossctl dispatch diagnose` can answer _why_ a given model was chosen — without it, an Opus spawn on a `small` row looks like a bug.

### What this deliberately does not do

There is no per-row `--model` for the coordinator. The operator's guidance is a _policy_ about kinds of work, so it lives in the model tables as policy rather than as per-row micromanagement; the coordinator classifies the work and the driver's menu decides the slug. `model_override` remains the human escape hatch it always was.

### Antigravity work-type mapping (updated December 2026)

Antigravity refines the standard tier using the driver-owned
`agy/model_menu.rs` tables. The default-on `agy_helium_default` engine feature
flag routes light, standard, and review work to Gemini Helium
(`gemini-helium-{low,medium,high,xhigh}`) while keeping Gemini 4 Carbon for
design and investigation. Turning `agy_helium_default` off restores the
previous Gemini 4 Hydrogen (light) + Gemini 4 Neon (standard/review) split
immediately at runtime without a restart. Other drivers retain their selection
policy.

Automatic design/investigation driver allocation includes every driver that
declares a dedicated design/investigation model (`claude`, `codex`, and `agy`;
`grok` has no tier model and remains excluded). Both allocated and explicit
Antigravity design/investigation runs use the Carbon mapping below.

| Work                                                                                              | Antigravity family (`agy_helium_default` on) | Legacy family (`agy_helium_default` off)                              |
| ------------------------------------------------------------------------------------------------- | -------------------------------------------- | --------------------------------------------------------------------- |
| Standard reasoning, trivial/small effort                                                          | Gemini Helium                                | Gemini 4 Hydrogen                                                     |
| Standard reasoning, medium/large/max effort; unclassified or unspecified default                  | Gemini Helium                                | Gemini 4 Neon (unclassified rows with effort use the same size table) |
| Progression, automation triage, quick answers                                                     | Gemini Helium                                | Gemini 4 Hydrogen                                                     |
| Merge-conflict and CI-remediation runs, including engine-minted revision retries                  | Gemini Helium                                | Gemini 4 Hydrogen                                                     |
| PR reviews, review-finding revisions                                                              | Gemini Helium                                | Gemini 4 Neon                                                         |
| Investigation reasoning; design/investigation rows; product/project design and investigation runs | Gemini 4 Carbon                              | Gemini 4 Carbon                                                       |

Generic pool automation defaults to Helium (Hydrogen when `agy_helium_default`
is off); named review and design runs use their respective roles. Execution
roles take precedence over the owning row and pool tier: progression and triage
stay on the light tier even for a design or investigation item. Revision
provenance distinguishes mechanical CI/conflict retries from review findings.
Ordinary revisions still follow the row's reasoning and effort. Existing explicit
model pins retain their precedence; progression already strips inherited pins.

The Antigravity review menu maps every review tier to Helium (Neon when
`agy_helium_default` is off). Its work-type table also names that family for
review guides, but the review-guide product route remains explicitly fixed to
Codex/Astra; this table does not change driver routing.

Thinking levels follow effort: trivial → low, small → medium, medium → high,
large/max → xhigh. Helium, Hydrogen, and Neon support xhigh; Carbon clamps to
high. The driver resolves one suffixed model ID and matching thinking level,
passes both to launch, and the existing launch-recording path saves that exact
model on the execution, run, and allocation decision.

The API reference pricing table includes Helium ($1.50/$7.50), Hydrogen
($1.50/$7.50), Neon ($3/$15), and Carbon ($4/$20) per million input/output
tokens. Carbon uses its regular price rather than the temporary introductory
offer. Unspecified cache rates remain unknown. Antigravity subscription runs
carry API-equivalent estimates labelled as subscription runs; measured token
views retain their Gemini model labels.

### Investigation model policy (2026-12-09)

The dedicated Claude tier for investigation reasoning now uses Opus at `trivial`, `small` and `medium` effort, and Fable at `large` and `max`. Unset effort retains Fable. This default applies to implementation, design, investigation writeup and user-filed revision executions; explicit model pins and pool overrides still win. Standard reasoning routing and driver traffic allocation are unchanged. Engine-minted revisions pin standard reasoning.

This supersedes the size-independent investigation mapping above. The driver's `design_investigation_model` menu receives reasoning and effort; other drivers keep their existing model mappings. The lower-effort default applied in every `investigation_routing` arm, including control, stopped and unenrolled families. Since 2026-12-23 the rest of that experiment is permanent too: on Claude, a `large` design or investigation run launches at `high` instead of `xhigh`, and a `small` or `medium` design run launches on Opus. An explicit design `xhigh` setting, model pins, pool tiers and CI-fix revisions are unaffected. Historical arm records remain readable.
