# Move bossctl to the engine's client API

`bossctl` opens the engine's database itself and links the engine's code, so almost every engine change recompiles it last and it cannot talk to an engine on another machine. This design makes it an ordinary client of the engine's typed network API (`boss.client.v1`) and moves the few commands that must work with a dead engine into a small helper program. Operators keep the same commands, output and exit codes; the build stops waiting on `bossctl`, and a running engine becomes the only program that opens its own database.

## Scope vs. the ask

1. **What was asked** — Project goal: "bossctl works through the engine's typed client API instead of opening the engine's database and linking its code." Project description: "Move bossctl's direct database and engine-code access onto the boss.client.v1 API, keeping offline diagnostics working." The brief asks for seven things: an inventory of every command; the service each moved command belongs to, with typed messages; what keeps working when the engine is down or stuck; how the engine decides what a caller may do; behaviour across versions with no command left on two implementations; the order of work, when `engine_lib` is dropped and a check that keeps it out; and the build effect, from measurement.

2. **What this design solves** — All seven. `bossctl` ends with no dependency on the engine's code or database crate, every engine-facing command goes through `boss.client.v1` over the local socket `engine.grpc.sock`, and the offline commands live in a helper executable that never talks to the engine. Thirteen PR-sized tasks deliver it; the first eight remove all direct database and engine-code access and deliver all of the build gain.

3. **Scope changes** —
   1. **Decision S1 (thirteen PRs, above the usual ten).** About 70 operations move (24 that read the database directly today, 46 that use the older socket). At the 1,500-line limit that is eleven PRs that move commands and two that delete the previous code. The two deletion PRs exist because the repo requires an off switch that brings the previous behaviour back at runtime: each moved command keeps its previous code, used only when its switch is off, until PR 7 (database code) or PR 13 (older-socket code) deletes it. Deleting the previous code in each move PR instead would save one PR and about 1,900 lines, but then turning a switch off could only disable commands. PRs 1–8 are the part the build needs. PRs 9–13 finish the move to one API and add no build gain. The work can stop after PR 8 with every command on exactly one implementation. Recommendation: approve all thirteen, and treat PR 8 as the checkpoint.
   2. **Decision S2 (commands that lose "works while the engine is stuck").** `comments`, `work executions`, `work proposals`, `work project-plan`, `review show|batches|report|live-batches|stats`, `hosts`, `metrics list|show|github|host`, `attachments list` and the retention sweeps read or write the database directly today, so they work with the engine stopped or wedged. After this change they need an engine that answers. A stopped engine is started automatically, as it already is for `bossctl agents`. A wedged engine makes them fail after the usual wait. What stays available with no engine: `logs`, `dispatch tail|stats|diagnose|ghost-active`, `dispatch state --history`, `doctor tmux` and `enrollment`. This is the unavoidable cost of the goal. The previous database code that stays until PR 7 runs only when a kill switch is off, never because the engine failed to answer.
   3. **Decision S3 (a second executable, `bossctl-offline`).** The offline commands move to a helper that `bossctl` runs for those subcommands. Command names, output and exit codes do not change, but the app bundle and installer carry one more binary.
   4. **Decision S4 (the engine runs host provisioning).** `bossctl hosts add` and `hosts probe` run `ssh`/`scp` from the terminal today. The engine will run them instead, as it already does at first dispatch. The `version` value in `hosts add --json` becomes the engine's wrapper version rather than `bossctl`'s, and a host that needs an interactive SSH prompt can no longer be added this way. Until PR 7, turning `operator_host_provisioning` off puts both commands back in the terminal.
   5. **Decision S5 (if the engine's API socket fails to start, `bossctl` cannot control the engine).** The engine opens its older socket first and its API socket second. If the second step fails, the engine logs the error and keeps running (`tools/boss/engine/app/src/app/server.rs:892-898`: "client gRPC server failed to start; continuing with legacy sockets"). Today that state breaks only `bossctl devices`. By the end of this project it breaks every `bossctl` command that needs the engine, including `pause`, `dispatch pause`, `agents stop` and `flags set`, which work over the older socket today. They say what is wrong and exit 1. The kill switches do not help here, because `bossctl` learns that a switch is off from the same API socket. What an operator can still use in that state: the Mac app's controls, which stay on the older socket (pause dispatch, pause automation, set a flag, stop a run, start work: `tools/boss/app-macos/Sources/EngineClient+Requests.swift:189,200,469,524,963`); the `bossctl-offline` diagnostics; and restarting the engine with `boss engine stop` and `boss engine start` (`tools/boss/cli/src/engine_cmds.rs:98,112`), which tries the API socket again. This design does not make that startup failure fatal or raise a health warning for it, because either changes engine startup for every user and was not asked for. Recommendation: accept.

4. **Not delivered** — This run delivers this document and its task breakdown, with no code changes. Out of scope, by request: moving the `boss` CLI or the Mac app to the new API, using `bossctl` from another machine, and renaming commands. The engine's handlers for the older socket stay; the Mac app and `boss` still use them.

Success is measured by four things that are all false today: (a) the `bazel-forbidden-deps` checkleft rules prove `//tools/boss/bossctl:bossctl` cannot reach `engine/core:engine_lib`, `engine/core:runtime`, `engine/app:app` or `engine/work-db`; (b) `bossctl`'s first-party dependency closure is at most 30 packages (159 today); (c) the build that follows a one-line edit in `engine/app` does not recompile `bossctl` (today it recompiles `bossctl_lib` and the `bossctl` binary, last); (d) `bossctl` sources contain no database open and no older-socket request.

## Design context

- **Date:** 2026-12-26
- **Status:** Proposed design for review
- **Scope:** `tools/boss/bossctl`, `tools/boss/bossctl-offline` (new), `tools/boss/bossctl-offline-args` (new), `tools/boss/engine/client-operator` (new), `tools/boss/protocol-client-convert` (new), `tools/boss/protocol-client`, `tools/boss/engine/client-grpc`, thin wiring in `tools/boss/engine/app`, packaging lists
- **Source baseline:** `spinyfin/mono` `1a82fd9a` on `main`
- **Starts from:** [Engine as a Service](engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md), item L11 and its service map. Departures are listed in [Departures from the baseline design](#departures-from-the-baseline-design).
- **Related:** [Shorten the Boss engine's Rust build critical path](shorten-the-boss-engine-s-rust-build-critical-path.md)

## Verdict

**What changes.** Three things, in this order.

1. The commands that open `state.db` themselves call new typed operations on the engine instead. The engine reads its own database and returns typed messages. `bossctl` renders them exactly as before.
2. `bossctl` stops linking the engine (`engine_lib`). A Bazel test then fails the build if that link, or a link to the database crate, ever comes back.
3. The commands that use the older socket (`engine.sock`) move to the same typed API, service by service.

**What stays offline.** The commands whose whole purpose is to inspect a dead or stuck engine move, unchanged, into `bossctl-offline`. It reads log and event files and opens the database read-only. `bossctl` runs it for those subcommands and passes through its output and exit code.

**Who may call what.** Workers are refused on the new socket for every operation, with no flag involved. A coordinator session gets exactly what the older socket gives it today, because the same rule table decides. A paired phone is refused every operation this project adds: remote callers are denied unless an operation is explicitly marked as available to devices, and none of the new ones are.

**Turning it off.** Each moved command keeps its previous code in `bossctl`, used only when the kill switch `client_operator_api` is off, until a named PR deletes it: PR 7 for the database code, PR 13 for the older-socket code. After those PRs each command has one implementation and the only way back is a release rollback.

**Build effect.** Measured on `main` over the 891 commits since 2026-12-12:

|                                           |      Today | After PR 8 | After PR 13 |
| :---------------------------------------- | ---------: | ---------: | ----------: |
| First-party packages `bossctl` depends on |        159 |         28 |          28 |
| Rust source lines in those packages       | ~1,561,000 |   ~120,000 |    ~120,000 |
| Commits that force `bossctl` to rebuild   |        71% |        47% |         47% |
| Must wait for `engine/app` to compile     |        yes |         no |          no |

Today `bossctl` cannot start compiling until `engine/app` metadata exists, and in eleven recorded builds it finished a median of about 112 seconds after that point (range 19–280 s). After PR 8 it compiles alongside the engine, and an edit to `engine/app` no longer rebuilds it. The rebuild rate only falls to 47% because two shared crates remain underneath it: `feature-flags` (reached through the shared `boss-client` connection code) and the older protocol crate, which `bossctl` keeps for its output types. Cutting the `feature-flags` edge would bring the rate to about 28%; that edge is shared with the `boss` CLI and belongs to the separate work on `boss`. The second half of this project (PRs 9–13) gives **no further build gain**. Wall-clock saving for a full build is not proven; see [Build effect](#build-effect).

**Cost.** Thirteen PRs, roughly 16,400 changed lines in total, about 10,000 of them in the first eight.

**Decisions needed.** S1–S5 above. S2 and S5 are the ones with a user-visible cost.

## Goals

- `bossctl` never opens `state.db` and never links `engine_lib`, the engine runtime, `engine/app` or the database crate. A build-time test enforces it.
- Every command that needs the engine uses `boss.client.v1` on `engine.grpc.sock`. No command has two implementations at the end. Until the PR that deletes it, a moved command's previous code runs only when its kill switch is off.
- `logs`, `doctor tmux`, `dispatch diagnose` and the other file-based diagnostics work with no engine running, with the same output as today.
- Workers gain nothing. Paired devices gain nothing by default. Coordinator sessions keep exactly what they have.
- Output and exit codes do not change, apart from the single field named in Decision S4.
- The API additions are domain operations on the services the baseline design already planned, not a copy of database tables or of the command line.

## Non-goals

- Moving the `boss` CLI or the Mac app to the new API; running `bossctl` against a remote engine; renaming commands. (One line each, as requested.)
- Removing the older socket or any of its engine-side handlers.
- Changing what a command prints, fixing existing output quirks, or changing retention policy.
- Reducing the remaining `feature-flags` and protocol-crate edges under `bossctl`. They are measured here and left to the `boss` separation work, because both CLIs share them.

## Inventory

All citations are to `tools/boss/bossctl/src/` at `1a82fd9a` unless a path is given. `bossctl` is 25,322 source lines.

### A. Opens the database or engine files directly

These call `WorkDb` methods through `open_state_db` / `open_state_db_read_only` (`lib.rs:2265-2275`) or open it inline (`lib.rs:2483`, `lib.rs:2696`). None issues raw SQL.

| Command                                                                                             | Code                                      | What it does directly                                                                                                                                                                 |
| :-------------------------------------------------------------------------------------------------- | :---------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `comments list`, `show`, `runs`                                                                     | `comments.rs:126,252,378`                 | Reads comments, thread entries and answer-agent runs                                                                                                                                  |
| `work executions`                                                                                   | `work_executions.rs:8`                    | Reads executions, runs and the reconciliation audit                                                                                                                                   |
| `work proposals list`, `show`                                                                       | `proposals.rs:24,86`                      | Reads worker proposals                                                                                                                                                                |
| `work project-plan`                                                                                 | `proposals.rs:100`                        | Reads the stored plan for a design task                                                                                                                                               |
| `review show`, `batches`, `report`, `live-batches`, `stats`                                         | `review.rs:176,396,464,478,539`           | Reads PR status snapshots, verdicts, batches, finding outcomes and scope statistics                                                                                                   |
| `hosts list`, `show`, `tag add`, `tag remove`, `enable`, `disable`, `remove`                        | `hosts.rs:275-389`                        | Reads and writes host rows                                                                                                                                                            |
| `hosts add`, `hosts probe`                                                                          | `hosts.rs:126,275`                        | Runs `ssh`/`scp` through the engine's `host_provisioning` code, then writes host rows                                                                                                 |
| `metrics list`, `show`                                                                              | `lib.rs:2531,2562`                        | Reads stored metric rows                                                                                                                                                              |
| `metrics github`, `metrics host`                                                                    | `lib.rs:2694`, `host_load.rs:49`          | Reads GitHub API usage and host load samples                                                                                                                                          |
| `attachments list`                                                                                  | `lib.rs:2329`                             | Reads attachment rows                                                                                                                                                                 |
| `executions prune`, `attachments sweep`, `codex-homes sweep`, `grok-homes sweep`, `agy-homes sweep` | `lib.rs:2282,2377`, `homes.rs:87,122,158` | Runs the engine's retention code in the `bossctl` process and writes the database and disk. The engine already runs all five passes hourly (`engine/app/src/app/server.rs:2118-2182`) |

`bossctl` also links engine code that is not database access, and each use blocks dropping `engine_lib`: transcript parsing and rendering (`agents.rs:1741-1833`), feature-flag definitions (`flags.rs:185,258,283`), a CI signature constant (`ci.rs:111`), a dispatch-failure headline (`agents.rs:12`), the tmux preflight (`doctor.rs:27`), retention defaults (`homes.rs:22-74`), a credentials-directory constant (`enrollment.rs`), and test fixtures in `tests/review_reports.rs`, `tests/review_start.rs`, `tests/dispatch_stuck.rs` and `doctor_tests.rs`.

### B. Uses the older `engine.sock` requests

About 61 request types, all sent through `connect` (`lib.rs:2181-2187`).

| Area                     | Commands                                                                                                                                                                                                           | Code                                                                                                            |
| :----------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :-------------------------------------------------------------------------------------------------------------- |
| Workers and runs         | `agents status`, `list`, `attach`, `stop`, `hold`, `release-hold`, `focus`, `send`, `interrupt`, `transcript`, `reap`, `pools`, `retire-pane`, `launch`, `prompt`; `probe`; `live-status debug`; workspace summary | `agents.rs:408-1948`, `agents_experiments.rs:403`, `probe.rs:95,376`, `lib.rs:2189,2863`                        |
| Work dispatch            | `work start`, `work cancel`, `work wait`, `work clear-predecessor`, `executions cancel`, `reveal`, `open`                                                                                                          | `agents.rs:1146-1551,2384`, `work_wait.rs:259`                                                                  |
| Dispatch controls        | `pause`, `resume`, `state`, `conditions`, `dispatch pause\|resume\|state`, automation, `focus`, dispatch concurrency, stuck report, selected product                                                               | `pause.rs:329-964`, `focus.rs:230`, `dispatch_concurrency.rs:87`, `stuck_report.rs:4`, `selected_product.rs:21` |
| Flags and driver traffic | `flags list\|set\|unset`, traffic split and level, pacing, Bedrock concurrency                                                                                                                                     | `flags.rs:69-96`, `traffic_split.rs:440,476`, `bedrock_concurrency.rs:91`                                       |
| Review and CI            | `review start`, `review drivers`, `ci log`, `ci retry`, merge clicks                                                                                                                                               | `review.rs:1088,1203`, `ci.rs:50,63`, `merge_clicks.rs:25`                                                      |
| Metrics and settings     | `metrics show --live`, `metrics reset`, `devices enable-listener\|disable-listener`                                                                                                                                | `lib.rs:2610,2810`, `devices.rs:105-126`                                                                        |

Already on the new API: `devices pair`, `list`, `revoke` (`devices.rs:157,182,198`).

### C. Must work with no engine running

| Command                                                       | Code                                                  | Reads                                                                                                                                                                                                    |
| :------------------------------------------------------------ | :---------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `logs`                                                        | `logs.rs:130,160`                                     | Log files only                                                                                                                                                                                           |
| `dispatch tail`, `dispatch stats`, `dispatch state --history` | `lib.rs:1954`, `dispatch_stats.rs:62`, `pause.rs:862` | Dispatch event files only                                                                                                                                                                                |
| `dispatch diagnose`                                           | `lib.rs:1988`, `doctor.rs:1936`                       | Event files and the engine trace, plus the database when it can be opened: current state, dispatch focus, progression clauses, wait snapshot, attempt number, friendly-id lookup                         |
| `dispatch ghost-active`                                       | `lib.rs:2023`                                         | Event files, plus the database to check whether the bound item is closed                                                                                                                                 |
| `doctor tmux`                                                 | `doctor.rs:27`                                        | The tmux server and log files; no database                                                                                                                                                               |
| `enrollment token`, `list`, `revoke`                          | `enrollment.rs:107,154,188`                           | Reads and writes the hub's host-credential directory through `host-enrollment`; never `state.db`. Its header comment says it is direct "so they work while the engine is stopped" (`enrollment.rs:4-10`) |

Any command that reads dispatch event files can exit with code 3 when records were unreadable (`stream_integrity.rs:59,70-74`, returned at `lib.rs:1396`). That signal is computed in the process that reads the files, which matters for where those commands live.

## Alternatives considered

### Alternative 1: one generic "send this older request" operation on the new API

Add a single operation that carries the older JSON request and returns the older JSON reply. It would be one PR.

Rejected. It is not a typed API: the `proto/breaking` check (`CHECKS.yaml:138-144`) would see one opaque bytes field and protect nothing. It does nothing for commands in group A, which have no older request to carry. And it leaves `bossctl` tied to the full older protocol crate for its transport, which 196 of the last 891 commits changed. Check: `tools/boss/protocol-client/README.md:73-79` lists the schema rules the API is held to; an opaque payload meets none of them.

### Alternative 2: keep everything in one binary and ask the engine for the database facts in `dispatch diagnose`

`dispatch diagnose` would read files locally and call the API for state, focus, progression and wait facts, falling back to files only when the engine does not answer.

Rejected. The command exists for the moment the engine does not answer, and that is exactly when it would lose its state, focus, progression and wait sections, the two signatures that depend on database facts, and friendly-id lookup (`doctor.rs:1936-2275` already prints "current state unavailable (state database unavailable)" when it has no database). The brief requires the same output. Check: run `dispatch diagnose` against a state root with the database removed and compare.

### Alternative 3: keep the offline code in `bossctl`, linked to the database crate but not to `engine_lib`

Rejected, narrowly. It removes the wait on `engine/app`, but `bossctl` would still link `engine/work-db`: its closure stays at 76 packages and about 820,000 lines, 63% of commits still rebuild it, and the database crate's metadata (median about 66 s when executed) stays on its path. More important, "bossctl does not open the database" could not be enforced, because any command could call the linked crate again. This is the fallback if a second executable proves hard to package.

### Alternative 4: make the offline commands a subcommand of the engine binary

The engine binary already links the database crate, so no new executable would be needed.

Rejected. `engine/core/src/main.rs:154` is a plain `main` with no subcommand parsing. A new `bossctl` running an older engine binary with `diagnose` arguments would start a second engine against the live state root. Check: read that `main`.

### Alternative 5: have `bossctl` read `state.db` with its own SQL

Rejected. It keeps a second reader of the database that the engine cannot see, and it copies the schema into a second place that every migration would have to keep in step.

### Alternative 6: leave the older-socket commands where they are (stop after PR 8)

Not rejected as a stopping point: Decision S1 allows it. Rejected as the design's end state because the goal is one typed API, and because the older socket's authorisation of workers depends on a flag that is off by default (`feature-flags/src/flags/worker_rpc_tier.rs:20`), while the new socket refuses workers unconditionally.

### Alternative 7: delete each command's previous code in the PR that moves it

Every PR boundary would then have exactly one implementation per command, and the plan would be twelve PRs and about 14,500 lines.

Rejected. A kill switch could then only disable the moved commands; getting the previous behaviour back would need a release rollback. The repo's rule for engine changes is a switch that restores the previous behaviour at runtime, with no code change or restart. Keeping the previous code until two named deletion PRs costs one more PR and about 1,900 lines, and still ends with one implementation per command.

## Chosen approach

```mermaid
flowchart LR
  B[bossctl] -- "boss.client.v1 on engine.grpc.sock" --> G[engine: client-grpc + client-operator]
  G --> O[existing request owners and WorkDb reads]
  B -- "exec for offline subcommands" --> H[bossctl-offline]
  H -- "reads files; state.db read-only" --> S[(state root: logs, event files, state.db)]
  O --> S
```

### Load-bearing rules

These are the properties the rest of the design depends on. Each has a check.

1. **`bossctl` never touches the state root; `bossctl-offline` never talks to the engine.** Checked by the `bazel-forbidden-deps` rules in [The guard](#the-guard) and by the helper having no client dependency.
2. **One implementation per command at the end; until then the previous code is reachable only through its kill switch.** A PR that moves a command leaves its previous code in place and makes one thing select it: the engine reporting that the switch is off. PR 7 and PR 13 delete it. Nothing else selects it: not an unknown operation, not a missing socket, not an engine that fails to answer.
3. **The engine has one owner for each behaviour.** A new operation calls the same engine code the older request calls. No handler is written twice.
4. **Remote callers are denied unless an operation is marked for devices.** A new operation is local-only until someone marks it otherwise.
5. **Output is produced by the same rendering code from equal values.** Where a command prints a type today, it prints the same type after the move, filled from the typed reply.

### Where each command goes

New operations extend the services the baseline design planned. The five new `.proto` files are `merge_review.proto`, `attention.proto`, `runs.proto`, `work_catalog.proto` and `settings.proto`, all in package `boss.client.v1`. Operations marked _new_ have no older request; the rest carry an existing engine request in typed form.

| Service              | Operations                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | Serves                                                                                                                                                            |
| :------------------- | :-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `MergeReviewService` | `GetReviewSummary`, `ListReviewBatches`, `GetReviewerReport`, `GetReviewScopeStats` (all _new_); `TriggerPrReview`, `GetReviewDrivers`, `SetReviewDrivers`, `ReadCiJobLog`, `RetryCiJob`, `ListMergeClicks`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   | `review *`, `ci *`, merge clicks                                                                                                                                  |
| `AttentionService`   | `ListComments`, `GetComment`, `ListCommentAnswerRuns` (all _new_)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | `comments *`                                                                                                                                                      |
| `RunsService`        | `ListExecutions` (with runs and audit, _new_ detail), `ListWorkerProposals`, `GetWorkerProposal` (_new_), `GetExecutionTranscript` (_new_: parsed by the engine); `ListLiveWorkers`, `ListWorkerPanes`, `GetExecution`, `GetRun`, `ListRuns`, `GetTaskRuntime`, `GetPoolSummaries`, `GetLaunchPrompt`, `GetProbeStatus`, `GetLiveStatusDiagnostics`; `RequestExecution`, `CancelExecution`, `ClearPredecessor`, `StopRun`, `HoldRun`, `ReleaseHoldRun`, `ReapRun`, `ProbeRun`, `FocusWorkerPane`, `SendWorkerInput`, `InterruptWorker`, `RetirePane`                                                                                                                                                                                          | `agents *`, `probe`, `work start\|cancel\|wait\|clear-predecessor\|executions\|proposals`, `executions cancel`, `live-status debug`                               |
| `WorkCatalogService` | `GetProjectPlan` (_new_); `RevealWorkItem`, `OpenDocument`, `GetSelectedProduct`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              | `work project-plan`, `reveal`, `open`, selected product                                                                                                           |
| `BoardService`       | `ListAttachments` (_new_: across items); existing `GetWorkItem`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | `attachments list`, item lookups                                                                                                                                  |
| `SettingsService`    | Hosts: `ListHosts`, `GetHost`, `AddHost`, `ProbeHost` (_new_), `RemoveHost`, `SetHostEnabled`, `UpdateHostTags`. Metrics: `ListMetrics` (stored or live), `ResetMetrics`, `GetGithubApiUsage`, `GetHostLoad` (the last two _new_). Retention: `RunRetentionPass` (_new_). Dispatch: `GetDispatchState`, `SetDispatchPaused`, `SetAutomationPaused`, `UpdateDispatchFocus`, `SetDispatchConcurrency`, `GetConditions`, `GetStuckReport`. Flags and traffic: `ListFeatureFlags`, `SetFeatureFlag`, `UnsetFeatureFlag`, `GetDriverTraffic`, `SetDriverTrafficLevel`, `SetDriverTrafficSplit`, `SetDriverPacingOverride`, `SetBedrockMaxWorkers`, `SetOpenRouterWeeklyBudget`, `SetBedrockMonthlyBudget`, `SetOpenRouterMaxWorkers`. `SetSetting` | `hosts *`, `metrics *`, sweeps and prune, `pause`, `resume`, `state`, `conditions`, `focus`, `flags *`, traffic, pacing, budgets and concurrency, listener on/off |

The messages are domain values, not rows or flags. Three examples show the level:

```proto
// merge_review.proto
message GetReviewSummaryRequest { string work_item = 1; }   // id or friendly id
message ReviewSummary {
  WorkItemRef work_item = 1;
  optional PrStatusSnapshot pr_status = 2;
  repeated ReviewVerdict verdicts = 3;         // newest first
  repeated ReviewBatch batches = 4;            // for the item's review cycle
  repeated ReviewFindingOutcome finding_outcomes = 5;
}

// settings.proto
enum RetentionTarget {
  RETENTION_TARGET_UNSPECIFIED = 0;
  RETENTION_TARGET_EXECUTIONS = 1;
  RETENTION_TARGET_ATTACHMENTS = 2;
  RETENTION_TARGET_CODEX_HOMES = 3;
  RETENTION_TARGET_GROK_HOMES = 4;
  RETENTION_TARGET_AGY_HOMES = 5;
}
message RunRetentionPassRequest {
  RetentionTarget target = 1;
  optional RetentionPolicy policy = 2;         // absent = the engine's hourly policy
  bool dry_run = 3;
}
message RunRetentionPassResponse { RetentionReport report = 1; }

message ProbeHostRequest { string host = 1; bool skip_wrapper_push = 2; }
message ProbeHostResponse { Host host = 1; WrapperPushOutcome wrapper_push = 2; }
```

`ReviewSummary` is one read for `review show`, not five table reads. `RunRetentionPass` is one operation for five commands because the engine already has one retention pass per target; running it in the engine also stops a `bossctl` sweep racing the hourly pass over the same rows. `AddHost` and `ProbeHost` return the wrapper-push outcome `bossctl` prints, which the older `AddHost` request does not.

Each read operation is marked `option idempotency_level = NO_SIDE_EFFECTS;` and each repeat-safe mutation `IDEMPOTENT`, using the standard protobuf method option. `bossctl` reads the option from the generated descriptor to decide whether a call may be resent. The marks follow the existing `ReplayContract` for the request each operation carries (`tools/boss/protocol/src/request_contract.rs:124-132`), so the resend behaviour of every command is unchanged, including the "outcome unknown" error for mutations that must not be resent.

Replies that could exceed the default 4 MiB message limit (`GetExecutionTranscript`, `ReadCiJobLog`) are bounded by the same tail and excerpt limits the commands already apply; neither becomes a stream.

### Engine side

Handlers go in a new focused crate, `tools/boss/engine/client-operator`. `client-grpc` (4,580 lines) keeps transport, caller identity and the router and gains only the caller policy below. `engine/app` gains construction wiring, as it has for `CoordinatorRuntime` and `BoardRuntime` (`engine/app/src/app/server/client_grpc.rs:369-383`). The operator crate does not depend on `engine/app`: it reaches the admission check and the dispatch entry point through a small trait that `engine/app` implements, the pattern `CoordinatorRuntime` already uses (`engine/client-grpc/src/coordinator_service.rs:39-67`).

There are two kinds of handler:

- **Database reads with no older request (the _new_ operations).** The handler calls the same `WorkDb` methods `bossctl` calls today, on a read connection, and converts the result. These do not queue behind the engine's ordered request lane.
- **Operations that carry an existing request.** The handler converts the typed message into the engine's existing internal request, runs the same admission check the older socket runs, and calls the same dispatch entry point (`engine/app/src/app/dispatch.rs:5`) with a one-shot reply sink, then converts the reply. The engine already calls that entry point in-process this way (`done_history.rs:52`, `cost_runtime.rs:226`). The older request type is an internal representation here; it never appears on the wire.

The five new `.proto` files go in their own `proto_library`, separate from the three files the iPhone app compiles (`tools/boss/protocol-client/BUILD.bazel`). This keeps the iOS Swift target unchanged until it needs one of these services, and keeps the operator stubs out of the phone app.

Three kill switches, all default **on**. Each one brings the previous behaviour back at runtime for as long as `bossctl` still contains it, and each has a named PR that removes it.

| Switch                       | Covers                                                                                            | Off means                                                                                                                                           | Goes in                                                           |
| :--------------------------- | :------------------------------------------------------------------------------------------------ | :-------------------------------------------------------------------------------------------------------------------------------------------------- | :---------------------------------------------------------------- |
| `client_operator_api`        | Every operation this project adds, for as long as `bossctl` still has the command's previous code | The engine reports the operation as disabled and `bossctl` runs the command's previous code: the database for group A, the older socket for group B | Group A operations leave it in PR 7. The flag is deleted in PR 13 |
| `operator_host_provisioning` | The engine running `ssh`/`scp` for `AddHost` and `ProbeHost`                                      | `hosts add` and `hosts probe` run `ssh`/`scp` from the terminal and write the host rows, as today                                                   | PR 7                                                              |
| `operator_retention_pass`    | On-demand `RunRetentionPass`                                                                      | `executions prune` and the four sweeps run the retention code in `bossctl`, as today                                                                | PR 7                                                              |

**How a switch selects the previous code.** Each operation's caller-policy entry names the switch that covers it, or none. `client-grpc` checks it after the refusals that need no handler (workers, and remote callers on operations not marked for devices) and before the handler. A disabled operation returns `FAILED_PRECONDITION` with the flag's name in a response trailer. The shared client in `bossctl` turns that into a distinct outcome, and the command then calls the function it called before the move. That outcome is the only thing that selects the previous code. An engine that does not answer, a missing API socket, `UNIMPLEMENTED` and every other error are reported as errors, so Decision S2 holds whether a switch is on or off. `bossctl flags` needs no exemption: while `client_operator_api` exists, `flags set` with the switch off goes over the older socket like any other moved command, so the switch can always be turned back on. A test pins that.

**What deleting the previous code means.** After PR 7 the group A commands, and after PR 13 all commands, have one implementation and no switch. A defect found after that is fixed forward or by rolling the release back. That is the brief's end state, reached in two named steps and not in every PR. A switch is removed in the same PR as the code it selects, so no switch is ever left that can only disable a command.

**While both exist.** The previous code is the code that is there today, unchanged. For each moved command, a test runs it against one fixture with the switch on and with it off and requires the same output and exit code. The deleting PR removes the off half of each test and keeps the on half.

### What a caller may do

The new socket identifies a local caller by kernel peer credentials and classifies the process once per connection (`engine/client-grpc/src/transport.rs:66-89`). A remote caller is a paired device with a bearer token. Today each handler calls its own check and there is no per-operation table. Two facts in the current code would be wrong for this project:

- The operator check passes any paired device (`engine/client-grpc/src/auth_interceptor.rs:130-139`), so a new operation guarded the same way would be callable from a phone.
- The same check refuses coordinator sessions, and `bossctl` is the coordinator's command surface (`engine/worker-settings/src/workspace_files.rs:593`), so moved commands would break there.

The rules after this change:

| Caller                                         | Rule                                                                                          | Mechanism                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| :--------------------------------------------- | :-------------------------------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Worker or progression session                  | Refused for every operation on this socket                                                    | Unchanged: `authorize` refuses them before any handler (`auth_interceptor.rs:58-60`). Stricter than the older socket, where refusal depends on the `worker_rpc_tier` flag                                                                                                                                                                                                                                                                                                                                   |
| Paired device                                  | Refused unless the operation is marked device-allowed. No operation in this project is marked | New: a per-operation policy applied by `client-grpc` before the handler. Each service declares its entries beside its handlers and the router composes them, so there is no single file every PR edits. An operation with no entry is refused for remote callers. A test walks the generated service descriptor and fails if any operation has no entry                                                                                                                                                     |
| Coordinator session, interactive or background | The same answer the older socket gives                                                        | For an operation that carries an existing request: the handler calls the same denial function the older socket calls (`engine/app/src/app/frontend_connection.rs:205-215`, which applies `request_contract()`), with the caller's pid. The human-only and interactive-only classes carry over without being restated. For a _new_ operation: the policy table entry names a `CoordinatorAccess` class. All _new_ reads are `Allow`; `RunRetentionPass` is `Allow`, matching what a coordinator can do today |
| Human at a terminal, or the Mac app            | Allowed                                                                                       | Unchanged                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |

To make this work the connection keeps the caller's pid alongside its class, so the existing function can tell an interactive coordinator from a background one. Existing device-reachable operations (`SessionService`, `CoordinatorService`, `BoardService.WatchNavigator` and `GetWorkItem`) are entered in the table as they behave today; this project does not change what a phone can already do.

### Offline commands

Everything in inventory group C moves to `tools/boss/bossctl-offline`: `logs`, `dispatch tail`, `dispatch stats`, `dispatch state --history`, `dispatch diagnose`, `dispatch ghost-active`, `doctor tmux` and `enrollment`. The files move with their tests (`doctor.rs`, `doctor_tests.rs`, `doctor_spawn.rs`, `stream_integrity.rs`, `dispatch_stats.rs`, `logs.rs`, `enrollment.rs`, `progression.rs`, and the diagnosis half of `focus.rs`). The helper links the database crate, opened read-only, and the file readers. `enrollment` keeps writing the host-credential directory as it does today (minting and revoking tokens); that directory is not the engine's database, and the engine already picks up those changes by re-reading it. The helper does not link `engine_lib`, the runtime, `engine/app` or any client crate.

`bossctl` keeps the subcommands in its own command tree and, when one is chosen, replaces itself with the helper (`exec`), passing the original arguments. Output, signals and the exit code, including code 3 for unreadable records, are therefore the helper's own. The argument definitions for these subcommands live in a small crate with no engine dependencies, `tools/boss/bossctl-offline-args`, that both programs use, so there is one definition and `--help` is unchanged.

`bossctl` finds the helper beside its own executable, where the bundle and installer place it (`tools/boss/engine/core/bundled_binaries.bzl:30`, `tools/boss/installer/BUILD.bazel:267,281`, `tools/boss/app-macos/BUILD.bazel:938`), or at `BOSSCTL_OFFLINE_BIN` for tests. If it is missing, `bossctl` prints where it looked and exits 1.

Two small pieces of engine code move down so the helper does not need the runtime: the tmux preflight (`engine/core/src/tmux_preflight.rs`, 199 lines) into its own small crate, and the credentials-directory constant (`engine/core/src/hub.rs:23`) into `host-enrollment`.

### `bossctl` side

One shared client module replaces the private helpers in `devices.rs:139-250`. It must keep what the older client gives every command today:

- Socket discovery from `--socket-path`, `BOSS_SOCKET_PATH` and the default, by reusing `Discovery` from `boss-client` (`tools/boss/client/src/lib.rs:87-163`) and deriving the sibling `engine.grpc.sock`.
- Starting a stopped engine and waiting through an app upgrade, by reusing `ensure_engine_running` (`client/src/lib.rs:716-840`). Never from a worker session.
- The wait budget: `--engine-max-wait`, `BOSS_ENGINE_MAX_WAIT_SECS` and `--no-retry`. `devices` ignores the first two today; after this change every command honours them.
- Resending only when the operation is marked safe, otherwise reporting that the outcome is unknown.
- The same error text: cannot reach the engine; permission denied ("Run this from your own terminal, not from a Boss worker or coordinator session." is kept for operations a coordinator may not call); engine older than this `bossctl`.

If the engine is up but its API socket is missing (API startup failure is logged and not fatal, `engine/app/src/app/server.rs:892-898`), `bossctl` says so and exits 1. It does not fall back, whatever the switches say (Decision S5).

**Output parity.** Rendering code is not rewritten. Where a command prints a type from the older protocol crate, the conversion to and from the typed message lives in one crate used by both sides (`tools/boss/protocol-client-convert`, new), with a round-trip test (`from(to(x)) == x`), so the renderer receives an equal value. Where a command prints a type from the database crate (most of group A), the type either already comes from the protocol crate or gets a small `bossctl`-owned view filled from the typed message; for those, a test recorded from the current binary's output on a fixture database is added before the switch and must still pass after it. The switch-on and switch-off test described under [Engine side](#engine-side) checks the same thing from the other direction while both paths exist.

### Working across versions

`bossctl` and the engine ship in the same bundle, so a mismatch happens between an app upgrade and the engine restart, with a stale binary on `PATH`, or in development.

- **New `bossctl`, older engine.** The engine does not know the operation and answers `UNIMPLEMENTED`. `bossctl` prints the existing message, "the running engine is older than this bossctl; restart it" (`devices.rs:218`), and exits 1. It does not try the database or the older socket. A test pins that an unknown operation produces this status.
- **Older `bossctl`, new engine.** It keeps working exactly as it does today: the engine still serves every older request, and the database is still where it was. Nothing in this project removes an engine-side handler.
- **Kill switch off on an engine from before PR 7 or PR 13, `bossctl` from after it.** The engine reports the operation as disabled, and this `bossctl` no longer has the previous code. It prints the flag's name and the command that turns it on, and exits 1.
- **Wire epoch.** Every call carries the epoch header as `devices` does today; a mismatch is `FAILED_PRECONDITION` with a message saying which side is older.
- **Capabilities.** The handshake's capability list stays empty (`engine/client-grpc/src/session_service.rs:122`). The client protocol README says to add "capability-gated operations" (`tools/boss/protocol-client/README.md:78`); this design does not gate the new operations on a capability, because `bossctl` makes one call per run and a handshake first would double its round trips, and because a missing operation is already distinguishable by its status. PR 1 amends that README line to say so: a whole new operation needs no capability; a change in what an existing operation accepts or returns does.
- **Schema rules.** The new files are covered by `proto/breaking` and the README rules; nothing here needs an exception.

What happens to each old path:

| Old path                                         | Still reachable, with its switch off, from | Deleted in | What remains                                                               |
| :----------------------------------------------- | :----------------------------------------- | :--------- | :------------------------------------------------------------------------- |
| A direct database call in `bossctl`              | The PR that moves the command (PRs 1, 3–6) | PR 7       | Nothing in `bossctl`. The helper keeps read-only access for diagnosis only |
| Host provisioning run from the terminal          | PR 5                                       | PR 7       | The engine's provisioning, one implementation                              |
| Engine retention code run by `bossctl`           | PR 6                                       | PR 7       | The engine's hourly pass and `RunRetentionPass`, one implementation        |
| Transcript parsing with engine code in `bossctl` | PR 4                                       | PR 7       | The engine's parsing, returned by `GetExecutionTranscript`                 |
| Other engine code linked into `bossctl`          | Not switched; it is not a command path     | PR 8       | Nothing; the guard keeps it out                                            |
| An older-socket call in `bossctl`                | The PR that moves the command (PRs 9–12)   | PR 13      | The engine-side handler, which the new operation and the Mac app both use  |
| `bossctl`'s older-socket client code             | Used by the calls above                    | PR 13      | A source check that `bossctl` contains no older request                    |

### The guard

Added in PR 8 for `bossctl` and in PR 2 for the helper as `bazel-forbidden-deps` rules in the root `CHECKS.yaml`, alongside the `boss` and offline-helper rules:

- `bossctl-lib-no-engine` starts at `//tools/boss/bossctl:bossctl_lib`; `bossctl-bin-no-engine` starts at `//tools/boss/bossctl:bossctl`. Both forbid `engine/core:engine_lib`, `engine/core:engine_lib_test`, `engine/core:runtime`, `engine/core:runtime_test_support`, `engine/app:app`, `engine/work-db:work-db` and `engine/work-db:work_db_test_support`. Forbidding only `engine_lib` would not be enough: the database crate can be linked directly.
- Each bossctl rule requires real compile inputs: its own source file plus `boss-client` for the library, and `bossctl_lib` plus `boss-client` for the binary. The check also rejects configured targets that its query does not find, replacing the old positive control. It follows only compile-input edges, so the binary's intentional `data` edge to `bossctl-offline` stays out.
- The helper's `bossctl-offline-lib-no-engine` and `bossctl-offline-bin-no-engine` rules forbid the engine core, runtime, app and `boss-client`, and require their own source plus the database crate. The helper may link the database crate but may not talk to the engine. The helper is created without those links, so this half lands with it in PR 2.
- `//tools/boss/bossctl:__pkg__` is removed from the visibility of `engine_lib` (`engine/core/BUILD.bazel:60-65`) and of the database fixtures.

PR 13 adds a source scan, in the style of `tmux_only_surface_test` (`engine/core/BUILD.bazel:1561-1578`), that fails if `bossctl` sources mention the older request type.

### Order of work

1. **PR 1** builds the caller policy, the shared client, the operator crate and the switch mechanism, and moves one command (`work project-plan`) end to end to prove the path. **PR 2** (the offline helper) has no dependency on it and can run in parallel.
2. **PRs 3–6** move the rest of group A, each leaving the previous code behind its switch. They depend only on PR 1 and can run in parallel, with overlap in `bossctl/src/lib.rs` and `bossctl/BUILD.bazel`, except that PR 6 follows PR 5 because PR 5 creates `settings.proto` and PR 6 adds to it. PR 4 also moves transcript parsing to the engine, because that is the largest use of engine code in `bossctl` that is not database access.
3. **PR 7** deletes the previous code PRs 1 and 3–6 left behind, and the two narrow switches. It needs PRs 3, 4 and 6, and through them PRs 1 and 5. It is nearly all deletions.
4. **PR 8** removes the last engine-code links, drops `engine_lib`, adds the guard and records the before-and-after build profiles. It needs PR 2 and PR 7, because each removes uses that would otherwise fail the guard. **This is the point at which `engine_lib` is dropped.**
5. **PRs 9–12** move group B by service, each leaving the older-socket call behind the switch. They come after PR 8 because the brief puts direct database access first and because they touch the same files. PR 10 follows PR 9 (same proto file and shared run types); PRs 11 and 12 can run beside them, with overlap in `settings.proto` and `merge_review.proto`.
6. **PR 13** deletes every older-socket call and the older-socket client code from `bossctl`, removes `client_operator_api` and adds the source scan. It needs PRs 10–12.

## Build effect

`Verdict: unproven — bossctl stops waiting on engine/app (structural, checkable by query); the wall-clock saving for a full build has not been measured like-for-like.`

**Method.** Dependency closures come from `bazel query` over first-party Rust targets at `1a82fd9a`. Rebuild rate counts the commits on `main` since 2026-12-12 (891 commits) that touch `src/`, `proto/` or `BUILD.bazel` of any package in the closure. Compile times come from 243 Bazel profiles of ordinary builds already on the shared build machine; they are wall-clock action times including remote queueing, under uncontrolled load.

**What `bossctl` costs today.**

- Closure: 159 packages, about 1,561,000 source lines. 632 of 891 commits (71%) rebuild it. Largest causes: `engine/app` 353 commits, the database crate 341, `engine/core` 291, `feature-flags` 278, the older protocol crate 196. Only 44 commits touched `bossctl` itself.
- It sits at the very end of the build: `bossctl_lib` cannot start until `engine/app` metadata exists. In eleven builds where both were compiled, the `bossctl` binary finished a median of about 112 s after that point (range 19–280 s).
- When executed on 2026-12-26: `bossctl_lib` 25–96 s, the `bossctl` binary 34–135 s. For comparison, `engine/app` took 97–301 s.

**What it would cost afterwards.**

| State                                              | Packages | Source lines | Commits that rebuild it | Largest remaining causes                    |
| :------------------------------------------------- | -------: | -----------: | ----------------------: | :------------------------------------------ |
| Today                                              |      159 |   ~1,561,000 |                     71% | `engine/app`, database crate, `engine/core` |
| After PR 8 (and after PR 13)                       |       28 |     ~120,000 |                     47% | `feature-flags` 278, protocol crate 196     |
| If `boss-client` no longer reached `feature-flags` |       25 |     ~101,000 |                     28% | protocol crate 196                          |
| Alternative 3 (database crate kept)                |       76 |     ~820,000 |                     63% | database crate 341                          |
| `bossctl-offline`                                  |       68 |     ~779,000 |                     62% | database crate 341                          |

- The closure shrinks about 13-fold by source lines and `bossctl` moves from the end of the build to alongside the engine. Its own compile time should not change much: it is the same 25,000 lines, less the code that moves to the helper.
- The rebuild rate falls only from 71% to 47%. `feature-flags` arrives through `boss-client` → `engine-handoff` (`tools/boss/engine-handoff/src/lib.rs:37,169-170`). That is a small gain, and the design says so: the win is in when `bossctl` compiles, not in how often.
- `bossctl-offline` is rebuilt about as often as `bossctl` is today, but it depends on the database crate, not on `engine/app`, so it also compiles in parallel with the engine and nothing waits on it.
- PRs 9–13 change none of these numbers.

**Generated API code.** `bossctl` already depends on the generated client crate, for `devices`. The existing three files are 463 lines of proto; the one executed sample of the generated Rust library took 130 s, with 61 s of code generation, under load. The five new files add an estimated 2,000 lines of proto in a second generated library. Its compile time is not known and should not be extrapolated from a single loaded sample. It sits below both `bossctl` and the engine's operator crate, compiles in parallel with the rest of the engine, and is rebuilt only when a proto changes (6 of 891 commits touched the client protocol package). PR 1 creates the library and reports its measured time.

**Engine side.** The new operator crate adds roughly 5,000 lines to the engine build as a sibling of `client-grpc`, which `engine/app` already waits for. It is not expected to lengthen the critical path; that is an expectation, not a measurement.

**Why this is unproven, and what will prove it.** A fair before-and-after needs the same machine class, commands and cache state for both sides, and the after side does not exist until PR 8's branch does. Producing it earlier would mean prototyping the change. PR 8 therefore carries the measurement, taken **before it merges**:

- Two Bazel profiles, one at the PR's base commit and one at the PR's branch, on the same machine class and with the same commands. Each is taken straight after a complete build of that commit, so both start from the same cache state.
- The build profiled on each side is the case this project is about: the build that follows a one-line comment edit in an `engine/app` source file. The edit is made locally and never committed. No cache is disabled or bypassed; the edit is an ordinary source change.
- The PR body records, for both sides, whether `bossctl_lib` and the `bossctl` binary were rebuilt, the wall-clock time of the build, and the time from `engine/app` metadata to the end of the build. It states the result plainly, including "no gain" if that is what the numbers show, or `unproven` with the reason if comparable conditions could not be had.

The `bazel-forbidden-deps` rules are the pass-or-fail half and land in the same PR. A profile of a later release build is a follow-up check, not part of that PR.

## Departures from the baseline design

1. **L11 said `bossctl` stays local in v1 and its online commands move "when remote `bossctl` is added later".** They move now, for build and coupling reasons, and stay local-only. Remote use is still later work.
2. **The baseline kept `engine.sock` "until every local consumer has migrated".** Still true. `bossctl` leaves it; the Mac app, `boss` and workers remain.
3. **The baseline planned the five Phase 2 services to be defined as the Mac app migrates.** `bossctl` defines the operator part of them first. The Mac app's migration reuses and extends them.
4. **The baseline's operator check admits paired devices.** This design adds a per-operation policy with remote callers denied by default.
5. **The baseline treated offline recovery as commands that "remain local-only by nature" inside `bossctl`.** They move to a helper executable so that `bossctl` itself has no database access.
6. **The baseline has one generated library for all client protos.** The new files get their own so the iPhone app does not compile them.
7. **The baseline planned capability-gated additions.** This design adds only new operations and leaves the capability list empty.

## Risks / open questions

- **Stuck-engine inspection gets narrower (Decision S2).** The README says the diagnostic commands "read the engine's `state.db` … directly, bypassing RPC. This is intentional: an operator needs to inspect a stuck engine" (`tools/boss/bossctl/README.md:19-31`). After this change that is true only of the helper's commands. The new reads use a read connection and do not queue behind the ordered request lane, so they answer when dispatch is stuck but not when the whole process is. The README and the affected help texts are corrected in the PRs that move each command.
- **SSH from the engine (Decision S4).** The engine may run with a different SSH agent and environment than a terminal. It already reaches hosts at dispatch, so a host that works for dispatch works here, but a first-time host that needs a prompt will fail with the SSH error. Until PR 7, turning `operator_host_provisioning` off puts provisioning back in the terminal. After PR 7 that code is gone and such a host is added by fixing its SSH setup or by rolling the release back.
- **Engine up, API socket absent (Decision S5).** Today that only affects `devices`. After this change it disables every online `bossctl` command, and no kill switch helps. The error message says what is wrong; the Mac app's controls, the offline diagnostics and an engine restart remain. Making API startup failure fatal or raising a health warning is the first thing to revisit if this state is ever seen in practice.
- **Two code paths for a while.** Between a PR that moves a command and the PR that deletes its previous code, both exist. The previous code runs only with a switch off, so in normal use only the parity test exercises it. The window closes at PR 7 for the database and at PR 13 for the older socket. If PR 7 is not merged, PR 8 cannot be, and none of the build gain arrives. How long to leave a moved command in use before merging its deletion PR is the owner's call at merge time; the plan's order only guarantees that every move it covers has merged first.
- **Output drift.** The largest practical risk. Mitigated by keeping the renderers and by the round-trip and recorded-output tests described above. Any field a renderer reads must be in the typed message; a missing one shows up as a failed test, not as silently blank output.
- **`--dry-run` on the home sweeps writes the database today** (a transcript-path backfill). The engine-run pass keeps that behaviour unchanged; fixing it is not part of this work.
- **Estimates.** Per-operation cost is estimated from the three existing services, not measured. If PR 3 or PR 9 comes in well over its estimate, later entries of the same kind should be re-split before they start. PR 7 is sized at the limit; if it goes over, it splits by command group (review and comments; everything else) at the same place in the order.
- **Tests that run the `bossctl` binary** (`BOSSCTL_TEST_BINARY` in `engine/app`) need the helper in their data once a test uses an offline subcommand.

## Proposed implementation task breakdown

Breakdown size: 13 entries (13 in-scope, 0 deferred) — about 70 engine operations move off two old paths (24 that open the database from bossctl, 46 that use the older socket) plus one mechanical move of the offline commands, and at the 1,500-line limit that is one foundation PR, one offline-helper PR, four PRs for the database commands, one PR that deletes the previous database code those PRs keep behind their kill switches, one PR that drops the engine link and adds the guard, four PRs for the older-socket commands grouped by service and one PR that deletes the older-socket code and the last kill switch; entries 1-8 deliver all of the build gain, and success is measured by the four checks in the design doc's Scope section, none of which holds today.

### Operator API foundation: caller policy, operator service crate, shared bossctl client

Build the path every later entry uses, and prove it with one command. Delivers the first step of "bossctl works through the engine's typed client API": after this, `bossctl work project-plan` and `bossctl devices` go through one shared API client, the engine has a place for operator operations, and the rule for who may call them is in force. Paired devices are refused every operation that is not explicitly marked for devices; workers stay refused; coordinator sessions get the answer the older socket gives. Kill switch: `client_operator_api`, default on; with it off, `bossctl work project-plan` reads the database as it does today.

Task kind: project_task

Major deliverables:

1. Per-operation caller policy in client-grpc: remote callers denied unless an operation is marked for devices, local callers decided by the same admission function the older socket uses (extracted from frontend_connection.rs), the connection keeps the caller's pid, existing operations entered as they behave today, and a test that walks the generated service descriptor and fails when an operation has no policy
2. New engine crate tools/boss/engine/client-operator with its runtime trait implemented in engine/app, a separate operator proto library (not compiled by the iPhone app), the new tools/boss/protocol-client-convert crate, and WorkCatalogService.GetProjectPlan served end to end; the client_operator_api kill switch, named per operation in the caller policy and checked before the handler, answering a covered operation with a disabled-by-flag status that names the flag
3. Shared bossctl API client module (socket discovery, engine autostart, wait budget flags, resend decided from the method idempotency option, existing error text, clear error when the API socket is absent, and a distinct outcome for disabled-by-flag) with devices and work project-plan moved onto it; the previous database read for project-plan kept and reached only through that outcome, with a test that runs the command with the switch on and off against one fixture and requires identical output; a test pinning that an unknown operation returns UNIMPLEMENTED and does not select the previous code; README capability line amended

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/work_catalog.proto`
- `tools/boss/protocol-client/BUILD.bazel`
- `tools/boss/protocol-client/README.md`
- `tools/boss/protocol-client-convert/BUILD.bazel`
- `tools/boss/protocol-client-convert/Cargo.toml`
- `tools/boss/protocol-client-convert/src/lib.rs`
- `tools/boss/engine/client-grpc/src/auth_interceptor.rs`
- `tools/boss/engine/client-grpc/src/method_policy.rs`
- `tools/boss/engine/client-grpc/src/transport.rs`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/client-grpc/tests/method_policy_coverage.rs`
- `tools/boss/engine/client-grpc/BUILD.bazel`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/engine/client-operator/Cargo.toml`
- `tools/boss/engine/client-operator/src/lib.rs`
- `tools/boss/engine/client-operator/src/runtime.rs`
- `tools/boss/engine/client-operator/src/work_catalog_service.rs`
- `tools/boss/engine/app/src/app/server/client_grpc.rs`
- `tools/boss/engine/app/src/app/frontend_connection.rs`
- `tools/boss/engine/app/src/app/operator_runtime.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/feature-flags/src/flags/client_operator_api.rs`
- `tools/boss/bossctl/src/api_client.rs`
- `tools/boss/bossctl/src/devices.rs`
- `tools/boss/bossctl/src/proposals.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/BUILD.bazel`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~30 files / ~1450 changed lines

Reasoning: Three pieces that only make sense together: no operation can ship before the caller policy exists (the current operator check admits any paired device and refuses coordinators), the policy cannot be tested without an operation, and bossctl cannot call one without the client. One real command is included so the PR is a complete capability and not scaffolding, and so the switch-back mechanism every later entry relies on is proved once. It also reports the measured compile time of the new generated library.

Scope: in-scope

Effort: large

Dependencies: none

### Offline diagnostics helper: bossctl-offline

Move the commands that must work with no engine running into a separate helper executable that bossctl runs for those subcommands. Delivers "keeping offline diagnostics working" from the project description while letting bossctl itself stop "opening the engine's database": `logs`, `dispatch tail|stats|diagnose|ghost-active`, `dispatch state --history`, `doctor tmux` and `enrollment` behave exactly as before, including exit code 3 for unreadable records. Mostly a mechanical move of about 6,000 lines with their tests.

Task kind: project_task

Major deliverables:

1. New tools/boss/bossctl-offline executable holding the offline commands and their tests, built without engine_lib, the engine runtime or engine/app, with `bazel-forbidden-deps` checkleft rules and required compile inputs that keep those out; new tools/boss/bossctl-offline-args crate holding the argument definitions both programs use
2. bossctl replaces itself with the helper for those subcommands (found beside its own executable or at BOSSCTL_OFFLINE_BIN; a missing helper is an exit-1 error naming where it looked), with tests that output, --help and exit codes are unchanged
3. The tmux preflight moved out of engine/core into its own small crate and the credentials-directory constant moved to host-enrollment; the helper added to the app bundle, installer and bundled-binaries list

Likely changed files:

- `CHECKS.yaml`
- `tools/boss/bossctl-offline/BUILD.bazel`
- `tools/boss/bossctl-offline/Cargo.toml`
- `tools/boss/bossctl-offline/src/main.rs`
- `tools/boss/bossctl-offline/src/lib.rs`
- `tools/boss/bossctl-offline/src/doctor.rs`
- `tools/boss/bossctl-offline/src/doctor_tests.rs`
- `tools/boss/bossctl-offline/src/doctor_spawn.rs`
- `tools/boss/bossctl-offline/src/stream_integrity.rs`
- `tools/boss/bossctl-offline/src/dispatch_stats.rs`
- `tools/boss/bossctl-offline/src/logs.rs`
- `tools/boss/bossctl-offline/src/enrollment.rs`
- `tools/boss/bossctl-offline/src/enrollment_tests.rs`
- `tools/boss/bossctl-offline/src/progression.rs`
- `tools/boss/bossctl-offline/src/focus_diagnosis.rs`
- `tools/boss/bossctl-offline/src/pause_history.rs`
- `tools/boss/bossctl-offline/tests/dispatch_stuck.rs`
- `tools/boss/bossctl-offline-args/BUILD.bazel`
- `tools/boss/bossctl-offline-args/Cargo.toml`
- `tools/boss/bossctl-offline-args/src/lib.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/offline_exec.rs`
- `tools/boss/bossctl/src/focus.rs`
- `tools/boss/bossctl/src/pause.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/README.md`
- `tools/boss/engine/tmux-preflight/BUILD.bazel`
- `tools/boss/engine/tmux-preflight/Cargo.toml`
- `tools/boss/engine/tmux-preflight/src/lib.rs`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/hub.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/host-enrollment/src/lib.rs`
- `tools/boss/engine/core/bundled_binaries.bzl`
- `tools/boss/installer/BUILD.bazel`
- `tools/boss/app-macos/BUILD.bazel`
- `Cargo.toml`
- `Cargo.lock`

Estimated size: ~39 files / ~1400 changed lines

Reasoning: One entry because the move, the exec shim and the packaging are useless apart: moving the files without the shim removes commands, and the shim without packaging breaks installed copies. Independent of the foundation entry, so it can run beside it. The line estimate counts changed lines only; about 6,000 further lines move unchanged. If the moved-file count pushes the PR past the 45-file check, this is the documented case: BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: offline diagnostics moved from bossctl to bossctl-offline.

Scope: in-scope

Effort: large

Dependencies: none

### Review and comment reads over the API

Move `bossctl review show|batches|report|live-batches|stats` and `bossctl comments list|show|runs` from direct database reads to typed operations. Delivers "instead of opening the engine's database" for the review and comment commands, with the same output. From this PR these commands need an engine that answers (design doc, Decision S2). Kill switch: `client_operator_api`, default on; with it off these commands read the database as they do today.

Task kind: project_task

Major deliverables:

1. merge_review.proto with GetReviewSummary, ListReviewBatches, GetReviewerReport and GetReviewScopeStats, and their handlers in client-operator reading through the same WorkDb methods bossctl calls today
2. attention.proto with ListComments, GetComment and ListCommentAnswerRuns, and their handlers
3. bossctl review and comments commands switched to the API; their previous database code kept and reached only when the engine reports the switch off (the retire entry deletes it); a switch-on and switch-off test per command on one fixture requiring identical output; fixture tests of the reads moved to the engine handlers

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/merge_review.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/attention.proto`
- `tools/boss/protocol-client/BUILD.bazel`
- `tools/boss/protocol-client/src/lib.rs`
- `tools/boss/engine/client-operator/src/lib.rs`
- `tools/boss/engine/client-operator/src/merge_review_service.rs`
- `tools/boss/engine/client-operator/src/attention_service.rs`
- `tools/boss/engine/client-operator/tests/merge_review_reads.rs`
- `tools/boss/engine/client-operator/tests/attention_reads.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/engine/app/src/app/server/client_grpc.rs`
- `tools/boss/bossctl/src/review.rs`
- `tools/boss/bossctl/src/review_views.rs`
- `tools/boss/bossctl/src/comments.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/tests/review_reports.rs`
- `tools/boss/bossctl/tests/snapshots/review_show.txt`
- `tools/boss/bossctl/tests/snapshots/comments_list.txt`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/README.md`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~21 files / ~1400 changed lines

Reasoning: Seven read operations across two services that share nothing with the other database commands. Kept as one entry because both are read-only and small; the existing fixture tests in bossctl seed a database and are re-homed as engine handler tests, which is most of the line count. If the review half alone approaches the limit, comments split off cleanly.

Scope: in-scope

Effort: large

Dependencies: Operator API foundation: caller policy, operator service crate, shared bossctl client

### Execution, proposal, attachment and transcript records over the API

Move `bossctl work executions`, `work proposals list|show`, `attachments list` and `agents transcript` to typed operations. Delivers "instead of opening the engine's database and linking its code" for the work-record commands, with the same output: the engine reads its own records, and it parses and normalises transcripts itself so bossctl stops doing that with engine code. Kill switch: `client_operator_api`, default on; with it off these commands run as they do today.

Task kind: project_task

Major deliverables:

1. runs.proto with ListExecutions (returning runs and the reconciliation audit), ListWorkerProposals, GetWorkerProposal and GetExecutionTranscript (engine-parsed transcript events bounded by the existing tail limit), and their handlers in client-operator
2. BoardService.ListAttachments across work items, with its handler and caller policy entry (local only)
3. bossctl work executions, work proposals, attachments list and agents transcript switched to the API; their previous code (database reads, and client-side transcript and driver parsing) kept and reached only when the engine reports the switch off (the retire entry deletes it); a switch-on and switch-off test per command on one fixture requiring identical output

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/runs.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/board.proto`
- `tools/boss/protocol-client/BUILD.bazel`
- `tools/boss/engine/client-operator/src/lib.rs`
- `tools/boss/engine/client-operator/src/runs_service.rs`
- `tools/boss/engine/client-operator/tests/runs_reads.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/engine/client-grpc/src/board_service.rs`
- `tools/boss/engine/app/src/app/server/client_grpc.rs`
- `tools/boss/bossctl/src/work_executions.rs`
- `tools/boss/bossctl/src/proposals.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/tests/snapshots/work_executions.txt`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/engine/client-operator/src/transcript.rs`
- `tools/boss/engine/client-operator/tests/transcript.rs`
- `tools/boss/bossctl/src/agents.rs`
- `tools/boss/bossctl/src/agents_tests.rs`
- `tools/boss/bossctl/src/api_client.rs`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~21 files / ~1300 changed lines

Reasoning: Four record reads with small renderers, plus the transcript read. The transcript operation is here and not with the worker entries because client-side transcript parsing is the largest use of engine code in bossctl that is not database access, so it has to move, and its previous code has to be deleted, before the engine link can be dropped. Creates runs.proto, which the worker entries extend later. Parallel with the review and hosts entries; the only overlap is bossctl/src/lib.rs and bossctl/BUILD.bazel.

Scope: in-scope

Effort: large

Dependencies: Operator API foundation: caller policy, operator service crate, shared bossctl client

### Hosts over the API, with provisioning run by the engine

Move every `bossctl hosts` command to typed operations and make the engine the owner of host rows and of the ssh/scp provisioning step. Delivers "instead of opening the engine's database and linking its code" for hosts. Visible change (design doc, Decision S4): the `version` value in `hosts add --json` becomes the engine's wrapper version, and a host that needs an interactive SSH prompt cannot be added this way. Kill switches, both default on: `operator_host_provisioning` (off: `hosts add` and `hosts probe` run ssh/scp from the terminal as they do today) and `client_operator_api` (off: every hosts command runs as it does today).

Task kind: project_task

Major deliverables:

1. settings.proto with ListHosts, GetHost, AddHost, ProbeHost, RemoveHost, SetHostEnabled and UpdateHostTags; handlers that carry the existing host requests in typed form, plus the new probe operation and the wrapper-push outcome on add
2. Engine-side provisioning for AddHost and ProbeHost using the existing host_provisioning code, behind the operator_host_provisioning kill switch; with that switch off the two operations answer disabled-by-flag and bossctl provisions from the terminal as today
3. bossctl hosts commands switched to the API; their previous database and provisioning code kept and reached only when the engine reports a switch off (the retire entry deletes it); a switch-on and switch-off test per command; host conversions with round-trip tests in protocol-client-convert

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/settings.proto`
- `tools/boss/protocol-client/BUILD.bazel`
- `tools/boss/protocol-client-convert/src/hosts.rs`
- `tools/boss/protocol-client-convert/src/lib.rs`
- `tools/boss/engine/client-operator/src/lib.rs`
- `tools/boss/engine/client-operator/src/settings_hosts.rs`
- `tools/boss/engine/client-operator/tests/hosts.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/engine/app/src/app/hosts.rs`
- `tools/boss/engine/app/src/app/operator_runtime.rs`
- `tools/boss/engine/app/src/app/server/client_grpc.rs`
- `tools/boss/engine/feature-flags/src/flags/operator_host_provisioning.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/bossctl/src/hosts.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/README.md`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~19 files / ~1200 changed lines

Reasoning: Hosts is the one database command group that also writes and runs external commands, so it carries the only real behaviour change in the first half and gets its own entry and its own kill switch. Creates settings.proto, which the metrics, dispatch and flags entries extend.

Scope: in-scope

Effort: large

Dependencies: Operator API foundation: caller policy, operator service crate, shared bossctl client

### Metrics reads and on-demand retention over the API

Move `bossctl metrics list|show|github|host|reset`, `executions prune`, `attachments sweep` and the three home sweeps to typed operations. Delivers "instead of opening the engine's database and linking its code" for metrics and retention: the engine runs each retention pass itself, serialised with its hourly pass. Kill switches, both default on: `operator_retention_pass` (off: prune and the sweeps run in bossctl as they do today) and `client_operator_api` (off: every command here runs as it does today).

Task kind: project_task

Major deliverables:

1. SettingsService metrics operations: ListMetrics (stored or live), ResetMetrics, GetGithubApiUsage and GetHostLoad, with handlers
2. SettingsService.RunRetentionPass for the five retention targets with policy and dry-run, sharing one lock with the hourly passes, behind the operator_retention_pass kill switch (off: the operation answers disabled-by-flag and bossctl runs the pass itself as today); retention default constants moved to a leaf value crate so bossctl --help still prints them
3. bossctl metrics, prune and sweep commands switched to the API; their previous database and retention code kept and reached only when the engine reports a switch off (the retire entry deletes it); a switch-on and switch-off test per command

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/settings.proto`
- `tools/boss/protocol-client-convert/src/metrics.rs`
- `tools/boss/protocol-client-convert/src/lib.rs`
- `tools/boss/engine/client-operator/src/lib.rs`
- `tools/boss/engine/client-operator/src/settings_metrics.rs`
- `tools/boss/engine/client-operator/src/settings_retention.rs`
- `tools/boss/engine/client-operator/tests/metrics.rs`
- `tools/boss/engine/client-operator/tests/retention.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/engine/app/src/app/server.rs`
- `tools/boss/engine/app/src/app/operator_runtime.rs`
- `tools/boss/engine/feature-flags/src/flags/operator_retention_pass.rs`
- `tools/boss/engine/storage-values/src/retention_defaults.rs`
- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/homes.rs`
- `tools/boss/bossctl/src/host_load.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/README.md`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~21 files / ~1150 changed lines

Reasoning: The last commands that open the database from bossctl. Retention is one operation for five commands because the engine already has one pass per target. Follows the hosts entry because that entry creates settings.proto.

Scope: in-scope

Effort: large

Dependencies: Hosts over the API, with provisioning run by the engine

### Delete bossctl's previous database and engine-code paths

Delete the previous code that the foundation entry and the four database entries left behind their kill switches, so each of those commands has exactly one implementation. Delivers "instead of opening the engine's database": after this PR no bossctl source opens `state.db`, runs host provisioning, runs retention or parses transcripts with engine code. From this PR those commands have no runtime way back to the previous behaviour; a defect is fixed forward or by rolling the release back. Nearly all deletions.

Task kind: project_task

Major deliverables:

1. Previous database code deleted from bossctl for comments, the review reads, work executions, proposals, project-plan, attachments list, hosts, metrics and the retention commands, together with open_state_db and its callers; terminal-run host provisioning and client-side transcript and driver parsing deleted
2. The operator_host_provisioning and operator_retention_pass flags removed and the database-command operations taken out from under client_operator_api in the caller policy, so no switch is left that could only disable a command; bossctl prints the flag name and the command that turns it on, and exits 1, if an older engine still reports one of these operations disabled
3. The switch-off halves of the parity tests deleted and the switch-on halves kept as recorded-output tests; README and help text updated to say these commands need a responding engine

Likely changed files:

- `tools/boss/bossctl/src/review.rs`
- `tools/boss/bossctl/src/comments.rs`
- `tools/boss/bossctl/src/hosts.rs`
- `tools/boss/bossctl/src/proposals.rs`
- `tools/boss/bossctl/src/work_executions.rs`
- `tools/boss/bossctl/src/host_load.rs`
- `tools/boss/bossctl/src/homes.rs`
- `tools/boss/bossctl/src/agents.rs`
- `tools/boss/bossctl/src/agents_tests.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/tests/switch_parity.rs`
- `tools/boss/bossctl/tests/review_reports.rs`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/README.md`
- `tools/boss/engine/feature-flags/src/flags/operator_host_provisioning.rs`
- `tools/boss/engine/feature-flags/src/flags/operator_retention_pass.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/client-operator/src/merge_review_service.rs`
- `tools/boss/engine/client-operator/src/attention_service.rs`
- `tools/boss/engine/client-operator/src/runs_service.rs`
- `tools/boss/engine/client-operator/src/work_catalog_service.rs`
- `tools/boss/engine/client-operator/src/settings_hosts.rs`
- `tools/boss/engine/client-operator/src/settings_metrics.rs`
- `tools/boss/engine/client-operator/src/settings_retention.rs`
- `tools/boss/engine/client-grpc/src/board_service.rs`

Estimated size: ~26 files / ~1500 changed lines

Reasoning: Separate from the move entries so that each move ships with a runtime way back, which the repo kill-switch rule requires, and separate from the engine-link entry so that entry stays small and its build measurement is of one change. Needs every database move to have landed. Sized at the limit: if it goes over 1,500 lines, split by command group (review and comments; everything else) at the same place in the order.

Scope: in-scope

Effort: medium

Dependencies: Execution, proposal, attachment and transcript records over the API, Metrics reads and on-demand retention over the API, Review and comment reads over the API

### Drop the engine link from bossctl and guard it

Remove bossctl's dependency on the engine's code and make the build fail if it returns. Delivers "instead of ... linking its code": the last engine-code uses in bossctl move to leaf crates and engine_lib comes out of bossctl's build. This is the entry that delivers the build gain (closure 159 to about 28 packages; an engine change no longer rebuilds bossctl).

Task kind: project_task

Major deliverables:

1. Remaining engine-code uses removed from bossctl: flag definitions, the CI signature compare (typed result on the CI reply path), the dispatch-failure headline moved beside its type, and bossctl tests moved off engine fixtures
2. engine_lib removed from bossctl deps; `bazel-forbidden-deps` checkleft rules for `bossctl_lib` and the `bossctl` binary, with required compile inputs, forbidding engine_lib, the engine runtime, engine/app and the database crate; bossctl removed from engine_lib and database-fixture visibility; the stamped-provenance query updated
3. Before and after Bazel profiles taken before merge, one at the PR's base commit and one at the PR's branch, under comparable conditions (same machine class, same commands, same cache state: each taken straight after a complete build of that commit, profiling the build that follows the same one-line uncommitted comment edit in an engine/app source file) and without disabling or bypassing any cache, recorded in the PR body with a plain statement if there is no gain, or `unproven` with the reason if comparable conditions could not be had

Likely changed files:

- `CHECKS.yaml`
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/work-db/src/guard_reasons.rs`
- `tools/boss/cli/src/output.rs`
- `tools/boss/bossctl/src/agents.rs`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/bossctl/src/ci.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/tests/review_start.rs`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/Cargo.toml`
- `tools/boss/bossctl/README.md`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/work-db-fixtures/BUILD.bazel`
- `Cargo.lock`

Estimated size: ~15 files / ~600 changed lines

Reasoning: Needs the offline entry and the retire entry, because each removes uses that would otherwise fail the guard. The guard forbids the database crate as well as engine_lib, since the database can be linked directly. Kept small so the before and after profiles measure one change. A profile of a later release build is a follow-up check, not a deliverable of this entry.

Scope: in-scope

Effort: medium

Dependencies: Delete bossctl's previous database and engine-code paths, Offline diagnostics helper: bossctl-offline

### Worker and run inspection over the API

Move the read-only worker commands (`agents status|list|attach|pools|prompt`, `probe status`, `live-status debug`, the workspace summary) from the older socket to typed operations. Delivers "works through the engine's typed client API" for worker inspection, with the same output. Kill switch: `client_operator_api`, default on; with it off these commands use the older socket as they do today. No build gain; see the design doc.

Task kind: project_task

Major deliverables:

1. RunsService read operations carrying the existing requests in typed form: ListLiveWorkers, ListWorkerPanes, GetExecution, GetRun, ListRuns, GetTaskRuntime, GetPoolSummaries, GetLaunchPrompt, GetProbeStatus and GetLiveStatusDiagnostics, each admitted by the shared admission function
2. Run, execution and live-worker conversions with round-trip tests in protocol-client-convert
3. bossctl worker inspection commands switched to the API; their older-socket calls kept and reached only when the engine reports client_operator_api off (the final entry deletes them); a switch-on and switch-off test per command

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/runs.proto`
- `tools/boss/protocol-client-convert/src/runs.rs`
- `tools/boss/protocol-client-convert/src/lib.rs`
- `tools/boss/engine/client-operator/src/runs_service.rs`
- `tools/boss/engine/client-operator/src/runs_inspection.rs`
- `tools/boss/engine/client-operator/tests/runs_inspection.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/bossctl/src/agents.rs`
- `tools/boss/bossctl/src/agents_tests.rs`
- `tools/boss/bossctl/src/agents_experiments.rs`
- `tools/boss/bossctl/src/agents_experiments_tests.rs`
- `tools/boss/bossctl/src/probe.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~15 files / ~1400 changed lines

Reasoning: Ten read operations over the largest value types on the older socket (live worker state, runs, executions); the conversions are most of the cost and the control entry reuses them. After the engine-link entry because the brief puts database access first and both touch agents.rs.

Scope: in-scope

Effort: large

Dependencies: Drop the engine link from bossctl and guard it

### Worker control and work dispatch over the API

Move the commands that act on workers and work (`agents stop|hold|release-hold|reap|focus|send|interrupt|retire-pane|launch`, `probe`, `work start|cancel|wait|clear-predecessor`, `executions cancel`, `reveal`, `open`) from the older socket to typed operations. Delivers "works through the engine's typed client API" for worker control, with the same output, exit codes (including the `work wait` codes) and the same refusal of callers the older socket refuses. Kill switch: `client_operator_api`, default on; with it off these commands use the older socket as they do today.

Task kind: project_task

Major deliverables:

1. RunsService control operations: RequestExecution, CancelExecution, ClearPredecessor, StopRun, HoldRun, ReleaseHoldRun, ReapRun, ProbeRun, FocusWorkerPane, SendWorkerInput, InterruptWorker and RetirePane, with resend marks that follow each request's existing replay contract
2. WorkCatalogService RevealWorkItem and OpenDocument
3. bossctl control and work-dispatch commands switched to the API; their older-socket calls kept and reached only when the engine reports client_operator_api off (the final entry deletes them); a switch-on and switch-off test per command; tests that a coordinator session is refused exactly the operations the older socket refuses

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/runs.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/work_catalog.proto`
- `tools/boss/protocol-client-convert/src/runs.rs`
- `tools/boss/engine/client-operator/src/runs_control.rs`
- `tools/boss/engine/client-operator/src/runs_service.rs`
- `tools/boss/engine/client-operator/src/work_catalog_service.rs`
- `tools/boss/engine/client-operator/tests/runs_control.rs`
- `tools/boss/engine/client-operator/tests/admission_parity.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/bossctl/src/agents.rs`
- `tools/boss/bossctl/src/agents_tests.rs`
- `tools/boss/bossctl/src/probe.rs`
- `tools/boss/bossctl/src/work_wait.rs`
- `tools/boss/bossctl/src/work_wait_tests.rs`
- `tools/boss/bossctl/tests/work_wait.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~17 files / ~1400 changed lines

Reasoning: The mutating half of the worker surface, where admission and resend rules matter most, so the parity tests for refused callers live here. Follows the inspection entry: same proto file, same bossctl file and it reuses that entry's conversions.

Scope: in-scope

Effort: large

Dependencies: Worker and run inspection over the API

### Dispatch controls and CI job actions over the API

Move `bossctl pause|resume|state|conditions`, `dispatch pause|resume|state`, automation pause, `focus`, dispatch concurrency, the stuck report, selected product, the device-listener setting, `ci log` and `ci retry` from the older socket to typed operations. Delivers "works through the engine's typed client API" for the controls used when dispatch or CI is stuck, with the same output. Kill switch: `client_operator_api`, default on; with it off these commands use the older socket as they do today.

Task kind: project_task

Major deliverables:

1. SettingsService dispatch operations: GetDispatchState (one composed read replacing five older requests), SetDispatchPaused, SetAutomationPaused, UpdateDispatchFocus, SetDispatchConcurrency, GetConditions, GetStuckReport and SetSetting; WorkCatalogService.GetSelectedProduct; MergeReviewService.ReadCiJobLog (bounded excerpt) and RetryCiJob
2. Dispatch state, focus, condition and CI job conversions with round-trip tests in protocol-client-convert
3. bossctl dispatch control, devices listener on/off and ci commands switched to the API; their older-socket calls kept and reached only when the engine reports client_operator_api off (the final entry deletes them); a switch-on and switch-off test per command

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/settings.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/work_catalog.proto`
- `tools/boss/protocol-client-convert/src/dispatch.rs`
- `tools/boss/protocol-client-convert/src/lib.rs`
- `tools/boss/engine/client-operator/src/settings_dispatch.rs`
- `tools/boss/engine/client-operator/src/work_catalog_service.rs`
- `tools/boss/engine/client-operator/tests/settings_dispatch.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/bossctl/src/pause.rs`
- `tools/boss/bossctl/src/focus.rs`
- `tools/boss/bossctl/src/dispatch_concurrency.rs`
- `tools/boss/bossctl/src/stuck_report.rs`
- `tools/boss/bossctl/src/selected_product.rs`
- `tools/boss/bossctl/src/devices.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/protocol-client/proto/boss/client/v1/merge_review.proto`
- `tools/boss/engine/client-operator/src/merge_review_actions.rs`
- `tools/boss/engine/client-operator/tests/merge_review_actions.rs`
- `tools/boss/bossctl/src/ci.rs`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~21 files / ~1350 changed lines

Reasoning: One concern (is work moving, and why not) across pause.rs and its neighbours, with the two CI job actions carried here so the final entry can be deletions only and stay inside the line limit. Can run beside the worker entries; it shares settings.proto and merge_review.proto with the flags entry.

Scope: in-scope

Effort: large

Dependencies: Drop the engine link from bossctl and guard it

### Flags, driver traffic and review actions over the API

Move `bossctl flags list|set|unset`, driver traffic split and level, pacing override, Bedrock concurrency, `review start`, `review drivers` and merge clicks from the older socket to typed operations. Delivers "works through the engine's typed client API" for the last older-socket commands, including the runtime switches used in an incident, with the same output. Kill switch: `client_operator_api`, default on; with it off these commands, `flags set` included, use the older socket as they do today.

Task kind: project_task

Major deliverables:

1. SettingsService operations: ListFeatureFlags, SetFeatureFlag, UnsetFeatureFlag, GetDriverTraffic, SetDriverTrafficLevel, SetDriverTrafficSplit, SetDriverPacingOverride and SetBedrockMaxWorkers; MergeReviewService operations: TriggerPrReview, GetReviewDrivers, SetReviewDrivers and ListMergeClicks
2. Flag, traffic and review-driver conversions with round-trip tests in protocol-client-convert
3. bossctl flags, traffic, review start, review drivers and merge-click commands switched to the API; their older-socket calls kept and reached only when the engine reports client_operator_api off (the final entry deletes them); a switch-on and switch-off test per command, including one that turns client_operator_api back on with bossctl flags while it is off

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/settings.proto`
- `tools/boss/protocol-client-convert/src/flags.rs`
- `tools/boss/protocol-client-convert/src/lib.rs`
- `tools/boss/engine/client-operator/src/settings_flags.rs`
- `tools/boss/engine/client-operator/src/settings_traffic.rs`
- `tools/boss/engine/client-operator/tests/settings_flags.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/bossctl/src/traffic_split.rs`
- `tools/boss/bossctl/src/bedrock_concurrency.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/protocol-client/proto/boss/client/v1/merge_review.proto`
- `tools/boss/protocol-client-convert/src/review.rs`
- `tools/boss/engine/client-operator/src/merge_review_actions.rs`
- `tools/boss/engine/client-operator/tests/merge_review_actions.rs`
- `tools/boss/bossctl/src/review.rs`
- `tools/boss/bossctl/src/merge_clicks.rs`
- `tools/boss/bossctl/tests/review_start.rs`
- `tools/boss/bossctl/tests/switch_parity.rs`

Estimated size: ~20 files / ~1300 changed lines

Reasoning: Flag toggling is the kill-switch path for everything else, so it moves late, once the path has carried the other commands. The switch that turns the operator surface off stays reachable while it is off, because flags then goes over the older socket like every other moved command; a test pins that. The review actions ride here so the final entry can be deletions only.

Scope: in-scope

Effort: large

Dependencies: Drop the engine link from bossctl and guard it

### OpenRouter and Bedrock budgets and OpenRouter concurrency over the API

Move `bossctl dispatch openrouter-budget`, `bossctl dispatch bedrock-budget` and `bossctl dispatch openrouter-concurrency` from the older socket to typed `SettingsService` operations returning `DriverTrafficResponse`. Reading reuses `GetDriverTraffic`. Kill switch: `client_operator_api`, default on; with it off these commands use the older socket as they do today.

Task kind: project_task

Major deliverables:

1. SettingsService operations returning DriverTrafficResponse: SetOpenRouterWeeklyBudget, SetBedrockMonthlyBudget and SetOpenRouterMaxWorkers, with handlers and policies in `settings_traffic.rs` gated by `client_operator_api`
2. `bossctl dispatch openrouter-budget`, `bedrock-budget` and `openrouter-concurrency` switched to the API for both reading and setting; their older-socket calls kept and reached only when the engine reports `client_operator_api` off (the final entry deletes them)
3. Service tests covering the three setters including out-of-range refusals, and switch-on/switch-off parity tests for reading and setting each command

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/settings.proto`
- `tools/boss/engine/client-operator/src/settings_traffic.rs`
- `tools/boss/engine/client-operator/src/settings_hosts.rs`
- `tools/boss/engine/client-operator/tests/settings_flags.rs`
- `tools/boss/bossctl/src/traffic_split.rs`
- `tools/boss/bossctl/src/openrouter_concurrency.rs`
- `tools/boss/bossctl/tests/flags_traffic_review_parity.rs`
- `tools/boss/bossctl/tests/support/engine.rs`

Estimated size: ~10 files / ~300 changed lines

Reasoning: These three commands were not assigned to the flags and traffic entry (`#5995`) and must move before the final deletion entry removes bossctl's older-socket paths.

Scope: in-scope

Effort: small

Dependencies: Flags, driver traffic and review actions over the API

### Delete bossctl's older-socket paths and the operator kill switch

Delete the older-socket code that the four older-socket entries left behind the kill switch, and the switch itself. Completes the goal "bossctl works through the engine's typed client API": after this PR bossctl has one way to talk to the engine, every command has one implementation, and a source check keeps the older request type out. From this PR there is no runtime way back to the older socket for bossctl; a defect is fixed forward or by rolling the release back. Nearly all deletions.

Task kind: project_task

Major deliverables:

1. Every older-socket call deleted from bossctl along with its connect and request code, keeping only socket discovery and engine autostart from boss-client; the switch-off halves of the parity tests deleted and the switch-on halves kept
2. The client_operator_api flag and its check removed from the engine and the per-operation switch field removed from the caller policy; bossctl prints the flag name and the command that turns it on, and exits 1, if an older engine still reports an operation disabled
3. A source scan test that fails if bossctl sources mention the older request type; bossctl README rewritten to describe the single API path and the offline helper

Likely changed files:

- `tools/boss/bossctl/src/agents.rs`
- `tools/boss/bossctl/src/agents_experiments.rs`
- `tools/boss/bossctl/src/probe.rs`
- `tools/boss/bossctl/src/work_wait.rs`
- `tools/boss/bossctl/src/pause.rs`
- `tools/boss/bossctl/src/focus.rs`
- `tools/boss/bossctl/src/dispatch_concurrency.rs`
- `tools/boss/bossctl/src/stuck_report.rs`
- `tools/boss/bossctl/src/selected_product.rs`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/bossctl/src/traffic_split.rs`
- `tools/boss/bossctl/src/bedrock_concurrency.rs`
- `tools/boss/bossctl/src/review.rs`
- `tools/boss/bossctl/src/ci.rs`
- `tools/boss/bossctl/src/merge_clicks.rs`
- `tools/boss/bossctl/src/devices.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/api_client.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/tests/switch_parity.rs`
- `tools/boss/bossctl/tests/no_legacy_requests_test.py`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/README.md`
- `tools/boss/engine/feature-flags/src/flags/client_operator_api.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/client-grpc/src/method_policy.rs`
- `tools/boss/engine/client-grpc/src/auth_interceptor.rs`
- `tools/boss/engine/client-grpc/tests/method_policy_coverage.rs`

Estimated size: ~28 files / ~950 changed lines

Reasoning: Last because the source scan can only pass once every older-socket entry has landed, and because removing the switch is only correct when no command has previous code left for it to select.

Scope: in-scope

Effort: medium

Dependencies: Dispatch controls and CI job actions over the API, Flags, driver traffic and review actions over the API, Worker control and work dispatch over the API

Non-blocking merge-order hints:

- Operator API foundation: caller policy, operator service crate, shared bossctl client / Offline diagnostics helper: bossctl-offline: Independent, but both edit tools/boss/bossctl/src/lib.rs and tools/boss/bossctl/BUILD.bazel; whichever merges second rebases.
- Review and comment reads over the API / Execution, proposal, attachment and transcript records over the API: Both register a service in tools/boss/engine/client-operator/src/lib.rs and edit tools/boss/bossctl/src/lib.rs and tools/boss/bossctl/BUILD.bazel.
- Execution, proposal, attachment and transcript records over the API / Hosts over the API, with provisioning run by the engine: Both register a service in tools/boss/engine/client-operator/src/lib.rs and edit tools/boss/bossctl/src/lib.rs.
- Dispatch controls and CI job actions over the API / Flags, driver traffic and review actions over the API: Both add operations to tools/boss/protocol-client/proto/boss/client/v1/settings.proto and tools/boss/protocol-client/proto/boss/client/v1/merge_review.proto, and conversions to tools/boss/protocol-client-convert/src/lib.rs.
- Worker control and work dispatch over the API / Dispatch controls and CI job actions over the API: Both add operations to tools/boss/protocol-client/proto/boss/client/v1/work_catalog.proto and edit tools/boss/bossctl/src/lib.rs.
