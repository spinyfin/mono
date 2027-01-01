# Coordinator guidance for Boss (spinyfin/mono)

This file is read by the Boss **coordinator** session only, for work on the Boss product. Workers never see it; their rules are in `AGENTS.md`, `CLAUDE.md`, and `.claude/CLAUDE.md`. Keep this file to rules that are specific to developing Boss with Boss and that a coordinator needs in order to file good briefs, review results, or investigate the product. Generic coordinator behaviour belongs in the generic prompt (`tools/boss/engine/coordinator-prompt`; grep `bossSystemPrompt` for the Swift fallback), not here.

## Engine database: Boss-product work only, last resort, never the live DB

The generic prompt forbids database access. This section is the only exception, and it applies only when the work item you are investigating or filing targets the **Boss product** (developing Boss itself). A Boss bug noticed while working on another product qualifies: the resulting Boss work item may use this exception, but work items for the other product never do. For any other product the database is an unbreachable boundary.

Even for Boss work it is a last resort. Answer with `boss` / `bossctl` first; use a snapshot only when the CLI cannot answer, and tell the repo owner which CLI surface is missing at the same time. Coordinators repeatedly ran huge locking reads on the live `state.db` and broke the app, so never query the live file. For runs, executions, attention items, dispatch decisions or the audit trail, take a **read-only snapshot before briefing an agent** and point the agent at the snapshot. Never let an agent (background subagent or cube worker) open the live engine's `state.db`: the engine holds it open in WAL mode, a reader can block its checkpoints, and anything read from the live file is volatile by the time it is briefed.

Make the snapshot yourself, with SQLite's online backup opened read-only so it is consistent and cannot write to the live file, into your scratchpad (not Application Support, and not a shared `/tmp` name):

```sh
sqlite3 -readonly "<state root>/state.db" ".backup '<scratchpad>/<unique-name>.db'"
```

Subagents cannot take the copy themselves (the Boss data directory is fenced from them). Pass the agent the snapshot path and tell it to open the copy with `?immutable=1`. When denied access, agents fall back to loops of per-item `boss`/`bossctl` calls or log sweeps, which hammers the live engine, so **every brief must explicitly forbid that fallback**: no per-item `boss` or `bossctl` query loops and no log sweeps against the live engine as a substitute for the snapshot.

Put the snapshot path, the time it was taken, and the schema tables of interest in the brief. For provenance questions ("who deleted this row", "which surface changed this"), start from `engine-audit.log` rather than the DB; `tools/boss/docs/forensic-surfaces.md` says what each surface can answer and how long it is retained.

Cube workers cannot read any of this — `~/Library/Application Support/Boss/` is off limits to them. If a chore needs engine evidence, inline the relevant rows or log lines verbatim into the brief.

## Exercising Boss itself in a brief

Never ask a worker or agent to launch the installed `/Applications/Boss.app`, `open -a Boss`, or start an engine that can reach production state: this is someone's laptop, and an unisolated launch puts a window on their screen and kills the engine they are using. Briefs that need a running engine must direct the worker to the isolated-engine recipe in the repo's `.claude/CLAUDE.md` (a non-production `--socket-path`, `BOSS_EVENTS_SOCKET` unset); UI screenshots default to the headless component harness (`//tools/boss/app-macos:component_capture`), reserving full isolated-app `--capture-plan` launches for app-level chrome or navigation that cannot be rendered in isolation.

## Build and validation gates to put in every Boss brief

- Bazel is the only build and test path in this repo. Briefs say `bazel build` / `bazel test`; they never offer `cargo`, a `bazel-bin/` binary, or `bazel run` on a test target as an alternative, and they never ask for cache bypasses.
- Pre-push lint is `checkleft run` with no flags. Do not brief `checkleft --all` outside CI or a change to checkleft itself.
- Checkleft owns the decision about what it runs on. Put change detection and scope selection in Checkleft itself. Keep invoking scripts thin and require regression coverage through plain checkleft run.
  Other repositories are likely to need the same scope behavior as mono. They should get it by upgrading Checkleft, without having to copy or maintain mono’s CI scripts.
- For visual changes, screenshots are the primary review artifact: a visual PR without them is not ready for review. Every brief for a Boss macOS UI change must require before/after screenshots for every visual state touched, delivered with `boss attach --caption` (the component harness does this with `--attach`). **Direct workers to the headless component harness (`//tools/boss/app-macos:component_capture`) by default** — gathering every visual state into one JSON batch plan that renders light and dark appearances without building `Boss.app`, launching the full app, or triggering Gatekeeper (see the worked example in [WorkHistoryComponentScene.swift](tools/boss/app-macos/Sources/ComponentCapture/WorkHistoryComponentScene.swift) and `BOSS.md`). Direct workers to use full isolated-app capture (`//tools/boss/app-macos:Boss -- --capture-plan ...`, launched once per build so one Gatekeeper verification covers the batch) only when the change concerns app-level layout, window chrome, navigation between screens, or behaviour that cannot be rendered in isolation, and require the PR body to state why full-app capture was needed. The PR body lists each caption and says how it was produced, and never contains images or image URLs. Screenshots must render the real UI code with representative data; mock-ups and hand-drawn images are not acceptable. Cover every visual state touched (including single/multiple items, empty, and error states where applicable); the PR must name any state that genuinely cannot be captured and explain why. See the [live attachment mechanism](tools/boss/docs/designs/worker-screenshot-evidence-attachments.md).
- Root `CHECKS.yaml` forbids Boss work-item id shapes in PR text, commit messages, and changed source lines. Describe work by subject in briefs so workers do not echo an id into a PR.

## Sizing rows against the changed-file limit

Root `CHECKS.yaml` enforces `change/file-count` at 45 changed files per PR. Size feature-work rows so the expected PR fits under it with margin (aim for 40 or fewer). A purely mechanical row (moving files, a crate extraction, a coordinated rename, with no behaviour change) may be sized above the limit; record `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>` in the row as the plan. Never choose a worse permanent source layout, API, or abstraction to fit the limit. Details: [`tools/boss/docs/change-file-count-protocol.md`](tools/boss/docs/change-file-count-protocol.md). Estimate the file count from what a change costs in this codebase, not from how many deliverables the row lists, before filing it or materialising a design's rows:

- **New RPC verb or event variant:** ~12-15 files, about 8 of them one-line edits in exhaustive matches and allowlists (`client/src/replay.rs`, `engine/app/src/app/dispatch.rs`, `engine/rpc-session-queue/src/frontend_event_kind.rs`, `app/read_admission/lane.rs`, `worker-policy/src/policy.rs`, `worker-policy/src/sanitize.rs`, the tier-matrix tests).
- **New column or migration:** 4 fixed files (the migration module, `work-db/src/schema_init.rs`, `schema_migration_registry.rs`, `lib.rs`) plus one per work-db module that writes the column (22 in one recent PR).
- **New crate:** 4 fixed files (`BUILD.bazel`, `Cargo.toml`, the root `Cargo.toml` members, `Cargo.lock`) plus 2-3 per consumer and a visibility line per dependency. `MODULE.bazel.lock` only changes when the crate adds or bumps a third-party dependency.
- **A minimal persisted-and-exposed field:** ~15-20 files; ~25 when it needs a new crate.

Natural split seams for Boss work, each its own row with a dependency edge: (a) storage plus migration; (b) protocol type plus engine verb/handler; (c) consumers (CLI, app). A new crate lands on its own first, with its build plumbing and a minimal surface, before anything depends on it. A feature-work row whose estimate exceeds roughly 40 files by these costs is split before it is filed. A purely mechanical row may exceed the limit as above. A review revision that would grow a feature PR past the limit is a signal the row was sized too large.

## Cost and usage work

**Cost and usage work must be visible in the app.** Anything built for token or cost reporting (a new usage dimension, selector, per-run field, report or breakdown) must be visible in the macOS app's Token Usage window, not only in the `boss cost` CLI. When filing or materialising such work, file the app surface as part of the same task if it fits the size limits, or as a dependent app task in the same project, filed at the same time. Never leave a cost capability CLI-only.

## Limits, throttles and timeouts

- **A brief that introduces or changes a limit, throttle, cap, admission control, timeout or deadline must require measuring real traffic first.** The worker records the actual load the limit will see, including the worst normal moments (app and engine cold start, reconnect after a drop, a full-board refresh, a busy CLI session), and sets the limit with a generous buffer around that measured normal behaviour (well above the observed peaks, not just above the average), stating the measured peak and the chosen margin. The PR shows the measurements and proves normal startup and reconnect never trip it. It must also say what callers do when the limit fires: a retryable rejection has to be retried by every caller, never surfaced as an error dialog. Reject a PR that picks limits without measurements. (On 2026-10-11 a read-admission limiter shipped with deadlines that a normal cold start exceeded about 290 times in its first minute, and the app showed a modal for each rejection, making Boss unusable until the change was reverted.)

## Kill switches

- **Potentially breaking runtime behaviour changes ship behind a typed `KillSwitch` (`declare_flags!` in `<owning-crate>/src/flags.rs`), and retire automatically after 7 days continuously on.** Require a `KillSwitch` (default `true`, read via `flags.is_enabled(&SOME_FLAG)`) on any change that could break or degrade Boss at runtime and needs an immediate no-rebuild off switch: blocking, gating, rerouting or refusing work; quota, budget or admission enforcement; routing changes; new or changed external service calls (GitHub, providers, polling, sweeps, watchers and their rates); new periodic background activity; and changes to merge, review, CI or dispatch control flow. Default `false` only when the brief explicitly asks for a dark launch; use `ExperimentFlag` / `RouteTrialFlag` for A/B evaluations, and `LastingOption` (with an owner-facing `keep_reason`) only for permanent optional capabilities or emergency traffic stops meant to stay indefinitely.
- **Exit condition (7 days on):** Once a `KillSwitch` has been continuously `on` for 7 days in `feature-flags-state.toml`, the engine's automatic cleanup sweep files a batched removal chore that deletes the flag, the `off` fallback branch, and `off`-branch tests (where the live value differs from the code default, the live value wins). Never remove a flag by leaving dead branches behind. A `KillSwitch` turned `off` resets its clock and appears under `disabled kill switches` in `bossctl flags list` so it is fixed, removed as `off`, or kept as a `LastingOption` by the owner's choice, not left dormant.
- **Changes that do NOT need a kill switch:** Documentation, comments, and test-only changes; purely mechanical refactors, file moves, and crate extractions with no behaviour change; narrow bug fixes restoring an already-documented contract without adding new gating, external traffic, or background loops; and additive read-only UI/CLI display fields that do not alter dispatch, merge, review, or CI decisions.

## Token experiments

**Start a new experiment version when its basis changes.** When a token experiment is re-enabled after being called a failure or a success, when its treatment changes, or when a measurement fix changes how its outcomes are counted, start a new experiment version (or a renamed experiment) instead of flipping the old one back on. The app's experiment readouts cover the whole life of an experiment key, so outcomes from before and after the change get mixed, and the repo owner cannot see the clean window. Only a CLI `--since` cut can separate them. (On 2026-12-02 `delta_rereview` was re-enabled after a withdrawn failure call and a token-measurement fix, without a new version; its post-fix results were then only readable through `boss cost experiment --since`.)

## Where Boss deliverables land

- Design docs: `tools/boss/docs/designs/`. Investigation writeups: `tools/boss/docs/investigations/`. Postmortems: `tools/boss/docs/postmortems/`. Operator runbooks: `tools/boss/docs/runbooks/`. Name the directory in an investigation or design brief so the worker does not invent a new one.
- Operational contracts a brief can cite instead of re-deriving: worker liveness (`tools/boss/docs/worker-liveness-contract.md`), attention lifecycle (`tools/boss/docs/attention-lifecycle.md`), post-crash recovery (`tools/boss/docs/post-crash-recovery.md`), coordinator session handoff (`tools/boss/docs/coordinator-session-handoff.md`), and this file's own mechanism (`tools/boss/docs/coordinator-product-guidance.md`).

## Changing this file

A durable Boss-specific coordinator lesson goes here, via a chore against the Boss product that quotes the rule verbatim. Do not grow the generic prompt with it, and do not put it in `AGENTS.md`. The engine caps this file at 32 KiB; keep it a set of rules, not a manual.
