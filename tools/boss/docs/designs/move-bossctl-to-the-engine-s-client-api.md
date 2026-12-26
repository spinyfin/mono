# Move bossctl to the engine's client API

`bossctl` opens the engine's database itself and links the engine's code, so almost every engine change recompiles it last and it cannot talk to an engine on another machine. This design makes it an ordinary client of the engine's typed network API (`boss.client.v1`) and moves the few commands that must work with a dead engine into a small helper program. Operators keep the same commands, output and exit codes; the build stops waiting on `bossctl`, and a running engine becomes the only program that opens its own database.

## Scope vs. the ask

1. **What was asked** — Project goal: "bossctl works through the engine's typed client API instead of opening the engine's database and linking its code." Project description: "Move bossctl's direct database and engine-code access onto the boss.client.v1 API, keeping offline diagnostics working." The brief asks for seven things: an inventory of every command; the service each moved command belongs to, with typed messages; what keeps working when the engine is down or stuck; how the engine decides what a caller may do; behaviour across versions with no command left on two implementations; the order of work, when `engine_lib` is dropped and a check that keeps it out; and the build effect, from measurement.

2. **What this design solves** — All seven. `bossctl` ends with no dependency on the engine's code or database crate, every engine-facing command goes through `boss.client.v1` over the local socket `engine.grpc.sock`, and the offline commands live in a helper executable that never talks to the engine. Twelve PR-sized tasks deliver it; the first seven remove all direct database and engine-code access and deliver all of the build gain.

3. **Scope changes** —
   1. **Decision S1 (twelve PRs, above the usual ten).** About 70 operations move (24 that read the database directly today, 46 that use the older socket). At the 1,500-line limit that is twelve PRs; fewer would break the limit. PRs 1–7 are the part the build needs. PRs 8–12 finish the move to one API and add no build gain. Every PR leaves each command with exactly one implementation, so the work can stop after any PR. Recommendation: approve all twelve, and treat PR 7 as the checkpoint.
   2. **Decision S2 (commands that lose "works while the engine is stuck").** `comments`, `work executions`, `work proposals`, `work project-plan`, `review show|batches|report|live-batches|stats`, `hosts`, `metrics list|show|github|host`, `attachments list` and the retention sweeps read or write the database directly today, so they work with the engine stopped or wedged. After this change they need an engine that answers. A stopped engine is started automatically, as it already is for `bossctl agents`. A wedged engine makes them fail after the usual wait. What stays available with no engine: `logs`, `dispatch tail|stats|diagnose|ghost-active`, `dispatch state --history`, `doctor tmux` and `enrollment`. This is the unavoidable cost of the goal; keeping a database fallback would leave two implementations.
   3. **Decision S3 (a second executable, `bossctl-offline`).** The offline commands move to a helper that `bossctl` runs for those subcommands. Command names, output and exit codes do not change, but the app bundle and installer carry one more binary.
   4. **Decision S4 (the engine runs host provisioning).** `bossctl hosts add` and `hosts probe` run `ssh`/`scp` from the terminal today. The engine will run them instead, as it already does at first dispatch. The `version` value in `hosts add --json` becomes the engine's wrapper version rather than `bossctl`'s, and a host that needs an interactive SSH prompt can no longer be added this way.

4. **Not delivered** — This run delivers this document and its task breakdown, with no code changes. Out of scope, by request: moving the `boss` CLI or the Mac app to the new API, using `bossctl` from another machine, and renaming commands. The engine's handlers for the older socket stay; the Mac app and `boss` still use them.

Success is measured by four things that are all false today: (a) a Bazel dependency test proves `//tools/boss/bossctl:bossctl` cannot reach `engine/core:engine_lib`, `engine/core:runtime`, `engine/app:app` or `engine/work-db`; (b) `bossctl`'s first-party dependency closure is at most 30 packages (159 today); (c) in a Bazel profile of a full build, `bossctl_lib` starts compiling before `engine/app` metadata finishes (today it cannot start until after); (d) `bossctl` sources contain no database open and no older-socket request.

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

**Build effect.** Measured on `main` over the 891 commits since 2026-12-12:

|                                           |      Today | After PR 7 | After PR 12 |
| :---------------------------------------- | ---------: | ---------: | ----------: |
| First-party packages `bossctl` depends on |        159 |         28 |          28 |
| Rust source lines in those packages       | ~1,561,000 |   ~120,000 |    ~120,000 |
| Commits that force `bossctl` to rebuild   |        71% |        47% |         47% |
| Must wait for `engine/app` to compile     |        yes |         no |          no |

Today `bossctl` cannot start compiling until `engine/app` metadata exists, and in eleven recorded builds it finished a median of about 112 seconds after that point (range 19–280 s). After PR 7 it compiles alongside the engine. The rebuild rate only falls to 47% because two shared crates remain underneath it: `feature-flags` (reached through the shared `boss-client` connection code) and the older protocol crate, which `bossctl` keeps for its output types. Cutting the `feature-flags` edge would bring the rate to about 28%; that edge is shared with the `boss` CLI and belongs to the separate work on `boss`. The second half of this project (PRs 8–12) gives **no further build gain**. Wall-clock saving for a full build is not proven; see [Build effect](#build-effect).

**Cost.** Twelve PRs, roughly 14,500 changed lines in total, about 8,650 of them in the first seven.

**Decisions needed.** S1–S4 above. S2 is the one with a user-visible cost.

## Goals

- `bossctl` never opens `state.db` and never links `engine_lib`, the engine runtime, `engine/app` or the database crate. A build-time test enforces it.
- Every command that needs the engine uses `boss.client.v1` on `engine.grpc.sock`. No command has two implementations at the end, or at any PR boundary.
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

### Alternative 6: leave the older-socket commands where they are (stop after PR 7)

Not rejected as a stopping point: Decision S1 allows it. Rejected as the design's end state because the goal is one typed API, and because the older socket's authorisation of workers depends on a flag that is off by default (`feature-flags/src/flags/worker_rpc_tier.rs:20`), while the new socket refuses workers unconditionally.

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

1. **`bossctl` never touches the state root; `bossctl-offline` never talks to the engine.** Checked by the dependency test in [The guard](#the-guard) and by the helper having no client dependency.
2. **One implementation per command at every PR boundary.** The PR that moves a command deletes its old path. There is no fallback from the API to the database or to the older socket, at any version.
3. **The engine has one owner for each behaviour.** A new operation calls the same engine code the older request calls. No handler is written twice.
4. **Remote callers are denied unless an operation is marked for devices.** A new operation is local-only until someone marks it otherwise.
5. **Output is produced by the same rendering code from equal values.** Where a command prints a type today, it prints the same type after the move, filled from the typed reply.

### Where each command goes

New operations extend the services the baseline design planned. The five new `.proto` files are `merge_review.proto`, `attention.proto`, `runs.proto`, `work_catalog.proto` and `settings.proto`, all in package `boss.client.v1`. Operations marked _new_ have no older request; the rest carry an existing engine request in typed form.

| Service              | Operations                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 | Serves                                                                                                                                      |
| :------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------ |
| `MergeReviewService` | `GetReviewSummary`, `ListReviewBatches`, `GetReviewerReport`, `GetReviewScopeStats` (all _new_); `TriggerPrReview`, `GetReviewDrivers`, `SetReviewDrivers`, `ReadCiJobLog`, `RetryCiJob`, `ListMergeClicks`                                                                                                                                                                                                                                                                                                                                                                                                                                                | `review *`, `ci *`, merge clicks                                                                                                            |
| `AttentionService`   | `ListComments`, `GetComment`, `ListCommentAnswerRuns` (all _new_)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          | `comments *`                                                                                                                                |
| `RunsService`        | `ListExecutions` (with runs and audit, _new_ detail), `ListWorkerProposals`, `GetWorkerProposal` (_new_), `GetExecutionTranscript` (_new_: parsed by the engine); `ListLiveWorkers`, `ListWorkerPanes`, `GetExecution`, `GetRun`, `ListRuns`, `GetTaskRuntime`, `GetPoolSummaries`, `GetLaunchPrompt`, `GetProbeStatus`, `GetLiveStatusDiagnostics`; `RequestExecution`, `CancelExecution`, `ClearPredecessor`, `StopRun`, `HoldRun`, `ReleaseHoldRun`, `ReapRun`, `ProbeRun`, `FocusWorkerPane`, `SendWorkerInput`, `InterruptWorker`, `RetirePane`                                                                                                       | `agents *`, `probe`, `work start\|cancel\|wait\|clear-predecessor\|executions\|proposals`, `executions cancel`, `live-status debug`         |
| `WorkCatalogService` | `GetProjectPlan` (_new_); `RevealWorkItem`, `OpenDocument`, `GetSelectedProduct`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | `work project-plan`, `reveal`, `open`, selected product                                                                                     |
| `BoardService`       | `ListAttachments` (_new_: across items); existing `GetWorkItem`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | `attachments list`, item lookups                                                                                                            |
| `SettingsService`    | Hosts: `ListHosts`, `GetHost`, `AddHost`, `ProbeHost` (_new_), `RemoveHost`, `SetHostEnabled`, `UpdateHostTags`. Metrics: `ListMetrics` (stored or live), `ResetMetrics`, `GetGithubApiUsage`, `GetHostLoad` (the last two _new_). Retention: `RunRetentionPass` (_new_). Dispatch: `GetDispatchState`, `SetDispatchPaused`, `SetAutomationPaused`, `UpdateDispatchFocus`, `SetDispatchConcurrency`, `GetConditions`, `GetStuckReport`. Flags and traffic: `ListFeatureFlags`, `SetFeatureFlag`, `UnsetFeatureFlag`, `GetDriverTraffic`, `SetDriverTrafficLevel`, `SetDriverTrafficSplit`, `SetDriverPacingOverride`, `SetBedrockMaxWorkers`. `SetSetting` | `hosts *`, `metrics *`, sweeps and prune, `pause`, `resume`, `state`, `conditions`, `focus`, `flags *`, traffic and pacing, listener on/off |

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

Three kill switches, all default **on**:

- `client_operator_api` — the whole new operation surface. Off: every operation in `client-operator` returns an error naming the flag.
- `operator_host_provisioning` — the engine running `ssh`/`scp` for `AddHost` and `ProbeHost`.
- `operator_retention_pass` — on-demand `RunRetentionPass`.

Turning a switch off disables the affected commands; it does not bring back direct database access, because that would be a second implementation. Rolling back a broken release is the way to restore the old path. The three flag operations (`ListFeatureFlags`, `SetFeatureFlag`, `UnsetFeatureFlag`) are exempt from `client_operator_api`, so once `bossctl flags` itself uses the API the switch can still be turned back on; a test pins that.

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

If the engine is up but its API socket is missing (API startup failure is logged and not fatal, `engine/app/src/app/server.rs:892-898`), `bossctl` says so and exits 1. It does not fall back.

**Output parity.** Rendering code is not rewritten. Where a command prints a type from the older protocol crate, the conversion to and from the typed message lives in one crate used by both sides (`tools/boss/protocol-client-convert`, new), with a round-trip test (`from(to(x)) == x`), so the renderer receives an equal value. Where a command prints a type from the database crate (most of group A), the type either already comes from the protocol crate or gets a small `bossctl`-owned view filled from the typed message; for those, a test recorded from the current binary's output on a fixture database is added before the switch and must still pass after it.

### Working across versions

`bossctl` and the engine ship in the same bundle, so a mismatch happens between an app upgrade and the engine restart, with a stale binary on `PATH`, or in development.

- **New `bossctl`, older engine.** The engine does not know the operation and answers `UNIMPLEMENTED`. `bossctl` prints the existing message, "the running engine is older than this bossctl; restart it" (`devices.rs:218`), and exits 1. It does not try the database or the older socket. A test pins that an unknown operation produces this status.
- **Older `bossctl`, new engine.** It keeps working exactly as it does today: the engine still serves every older request, and the database is still where it was. Nothing in this project removes an engine-side handler.
- **Wire epoch.** Every call carries the epoch header as `devices` does today; a mismatch is `FAILED_PRECONDITION` with a message saying which side is older.
- **Capabilities.** The handshake's capability list stays empty (`engine/client-grpc/src/session_service.rs:122`). The client protocol README says to add "capability-gated operations" (`tools/boss/protocol-client/README.md:78`); this design does not gate the new operations on a capability, because `bossctl` makes one call per run and a handshake first would double its round trips, and because a missing operation is already distinguishable by its status. PR 1 amends that README line to say so: a whole new operation needs no capability; a change in what an existing operation accepts or returns does.
- **Schema rules.** The new files are covered by `proto/breaking` and the README rules; nothing here needs an exception.

What happens to each old path:

| Old path                               | When it goes                      | What remains                                                               |
| :------------------------------------- | :-------------------------------- | :------------------------------------------------------------------------- |
| A direct database call in `bossctl`    | In the PR that moves that command | Nothing in `bossctl`. The helper keeps read-only access for diagnosis only |
| Engine code linked into `bossctl`      | PR 7                              | Nothing; the guard keeps it out                                            |
| An older-socket call in `bossctl`      | In the PR that moves that command | The engine-side handler, which the new operation and the Mac app both use  |
| `bossctl`'s older-socket client code   | PR 12                             | A source check that `bossctl` contains no older request                    |
| Engine retention code run by `bossctl` | PR 6                              | The engine's hourly pass and `RunRetentionPass`, one implementation        |

### The guard

Added in PR 7 for `bossctl` and in PR 2 for the helper, modelled on `//tools/boss/engine/live-status-runtime:dependency_boundary_test` and `stamped_provenance_isolation_test` (`tools/boss/engine/core/BUILD.bazel:1580-1658`):

- A `genquery` over the dependencies of `//tools/boss/bossctl:bossctl` and `:bossctl_lib`, and a test that fails if the result contains `engine/core:engine_lib`, `engine/core:runtime`, `engine/app:app` or `engine/work-db`. Forbidding only `engine_lib` would not be enough: the database crate can be linked directly.
- A positive control: the same query over a target that does depend on `engine_lib` must be non-empty, so the test cannot pass because the query is broken.
- A second query for `bossctl-offline` forbidding `engine_lib`, the runtime and `engine/app` (it may link the database crate). The helper is created without those links, so this half lands with it in PR 2.
- `//tools/boss/bossctl:__pkg__` is removed from the visibility of `engine_lib` (`engine/core/BUILD.bazel:60-65`) and of the database fixtures.

PR 12 adds a source scan, in the style of `tmux_only_surface_test` (`engine/core/BUILD.bazel:1561-1578`), that fails if `bossctl` sources mention the older request type.

### Order of work

1. **PR 1** builds the caller policy, the shared client and the operator crate, and moves one command (`work project-plan`) end to end to prove the path. **PR 2** (the offline helper) has no dependency on it and can run in parallel.
2. **PRs 3–6** move the rest of group A. They depend only on PR 1 and can run in parallel, with overlap in `bossctl/src/lib.rs` and `bossctl/BUILD.bazel`, except that PR 6 follows PR 5 because PR 5 creates `settings.proto` and PR 6 adds to it.
3. **PR 7** moves transcript parsing to the engine, removes the last engine-code links, drops `engine_lib` and adds the guard. It needs PRs 2–6 because each of them removes uses that would otherwise fail the guard. **This is the point at which `engine_lib` is dropped.**
4. **PRs 8–11** move group B by service. They come after PR 7 because the brief puts direct database access first and because they touch the same files. PR 9 follows PR 8 (same proto file and shared run types); PRs 10 and 11 can run beside them, with overlap in `settings.proto`.
5. **PR 12** moves the last group-B commands, deletes `bossctl`'s older-socket client code and adds the source scan. It needs PRs 8–11.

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
| After PR 7 (and after PR 12)                       |       28 |     ~120,000 |                     47% | `feature-flags` 278, protocol crate 196     |
| If `boss-client` no longer reached `feature-flags` |       25 |     ~101,000 |                     28% | protocol crate 196                          |
| Alternative 3 (database crate kept)                |       76 |     ~820,000 |                     63% | database crate 341                          |
| `bossctl-offline`                                  |       68 |     ~779,000 |                     62% | database crate 341                          |

- The closure shrinks about 13-fold by source lines and `bossctl` moves from the end of the build to alongside the engine. Its own compile time should not change much: it is the same 25,000 lines, less the code that moves to the helper.
- The rebuild rate falls only from 71% to 47%. `feature-flags` arrives through `boss-client` → `engine-handoff` (`tools/boss/engine-handoff/src/lib.rs:37,169-170`). That is a small gain, and the design says so: the win is in when `bossctl` compiles, not in how often.
- `bossctl-offline` is rebuilt about as often as `bossctl` is today, but it depends on the database crate, not on `engine/app`, so it also compiles in parallel with the engine and nothing waits on it.
- PRs 8–12 change none of these numbers.

**Generated API code.** `bossctl` already depends on the generated client crate, for `devices`. The existing three files are 463 lines of proto; the one executed sample of the generated Rust library took 130 s, with 61 s of code generation, under load. The five new files add an estimated 2,000 lines of proto in a second generated library. Its compile time is not known and should not be extrapolated from a single loaded sample. It sits below both `bossctl` and the engine's operator crate, compiles in parallel with the rest of the engine, and is rebuilt only when a proto changes (6 of 891 commits touched the client protocol package). PR 1 creates the library and reports its measured time.

**Engine side.** The new operator crate adds roughly 5,000 lines to the engine build as a sibling of `client-grpc`, which `engine/app` already waits for. It is not expected to lengthen the critical path; that is an expectation, not a measurement.

**Why this is unproven, and what will prove it.** A fair before-and-after needs the same machine, cache state and load for both sides, and the after side does not exist yet. Producing it early would mean prototyping the change or defeating the build cache, and neither is acceptable here. After PR 7 merges, two things measure it: the dependency test (pass or fail), and a Bazel profile of a clean release build in which `bossctl_lib` starts before `engine/app` metadata finishes and the time from `engine/app` metadata to the end of the build no longer includes `bossctl`.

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
- **SSH from the engine (Decision S4).** The engine may run with a different SSH agent and environment than a terminal. It already reaches hosts at dispatch, so a host that works for dispatch works here, but a first-time host that needs a prompt will fail with the SSH error. The kill switch disables the operation; it cannot restore terminal provisioning.
- **Engine up, API socket absent.** Today that only affects `devices`. After this change it disables `bossctl`. The error message says what is wrong; nothing in this plan makes API startup failure fatal or raises a health warning, because that changes engine startup for every user and was not asked for. It is the first thing to revisit if this state is ever seen in practice.
- **Output drift.** The largest practical risk. Mitigated by keeping the renderers and by the round-trip and recorded-output tests described above. Any field a renderer reads must be in the typed message; a missing one shows up as a failed test, not as silently blank output.
- **`--dry-run` on the home sweeps writes the database today** (a transcript-path backfill). The engine-run pass keeps that behaviour unchanged; fixing it is not part of this work.
- **Estimates.** Per-operation cost is estimated from the three existing services, not measured. If PR 3 or PR 8 comes in well over its estimate, later entries of the same kind should be re-split before they start.
- **Tests that run the `bossctl` binary** (`BOSSCTL_TEST_BINARY` in `engine/app`) need the helper in their data once a test uses an offline subcommand.

## Proposed implementation task breakdown

Breakdown size: 12 entries (12 in-scope, 0 deferred) — about 70 engine operations move off two old paths (24 that open the database from bossctl, 46 that use the older socket) plus one mechanical move of the offline commands, and at the 1,500-line limit that is one foundation PR, one offline-helper PR, four PRs for the database commands, one PR that drops the engine link and adds the guard, and five PRs for the older-socket commands grouped by service; entries 1-7 deliver all of the build gain, every entry deletes the old path it replaces so the work can stop at any entry boundary, and success is measured by the four checks in the design doc's Scope section, none of which holds today.

### Operator API foundation: caller policy, operator service crate, shared bossctl client

Build the path every later entry uses, and prove it with one command. Delivers the first step of "bossctl works through the engine's typed client API": after this, `bossctl work project-plan` and `bossctl devices` go through one shared API client, the engine has a place for operator operations, and the rule for who may call them is in force. Paired devices are refused every operation that is not explicitly marked for devices; workers stay refused; coordinator sessions get the answer the older socket gives. Kill switch: `client_operator_api`, default on.

Task kind: project_task

Major deliverables:

1. Per-operation caller policy in client-grpc: remote callers denied unless an operation is marked for devices, local callers decided by the same admission function the older socket uses (extracted from frontend_connection.rs), the connection keeps the caller's pid, existing operations entered as they behave today, and a test that walks the generated service descriptor and fails when an operation has no policy
2. New engine crate tools/boss/engine/client-operator with its runtime trait implemented in engine/app, a separate operator proto library (not compiled by the iPhone app), the new tools/boss/protocol-client-convert crate, the client_operator_api kill switch, and WorkCatalogService.GetProjectPlan served end to end
3. Shared bossctl API client module (socket discovery, engine autostart, wait budget flags, resend decided from the method idempotency option, existing error text, clear error when the API socket is absent) with devices and work project-plan moved onto it and the direct database read for project-plan deleted; a test pinning that an unknown operation returns UNIMPLEMENTED; README capability line amended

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

Estimated size: ~30 files / ~1400 changed lines

Reasoning: Three pieces that only make sense together: no operation can ship before the caller policy exists (the current operator check admits any paired device and refuses coordinators), the policy cannot be tested without an operation, and bossctl cannot call one without the client. One real command is included so the PR is a complete capability and not scaffolding. It also reports the measured compile time of the new generated library.

Scope: in-scope

Effort: large

Dependencies: none

### Offline diagnostics helper: bossctl-offline

Move the commands that must work with no engine running into a separate helper executable that bossctl runs for those subcommands. Delivers "keeping offline diagnostics working" from the project description while letting bossctl itself stop "opening the engine's database": `logs`, `dispatch tail|stats|diagnose|ghost-active`, `dispatch state --history`, `doctor tmux` and `enrollment` behave exactly as before, including exit code 3 for unreadable records. Mostly a mechanical move of about 6,000 lines with their tests.

Task kind: project_task

Major deliverables:

1. New tools/boss/bossctl-offline executable holding the offline commands and their tests, built without engine_lib, the engine runtime or engine/app, with a Bazel dependency test (and positive control) that keeps those out; new tools/boss/bossctl-offline-args crate holding the argument definitions both programs use
2. bossctl replaces itself with the helper for those subcommands (found beside its own executable or at BOSSCTL_OFFLINE_BIN; a missing helper is an exit-1 error naming where it looked), with tests that output, --help and exit codes are unchanged
3. The tmux preflight moved out of engine/core into its own small crate and the credentials-directory constant moved to host-enrollment; the helper added to the app bundle, installer and bundled-binaries list

Likely changed files:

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
- `tools/boss/bossctl-offline/tests/dependency_boundary_test.py`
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

Move `bossctl review show|batches|report|live-batches|stats` and `bossctl comments list|show|runs` from direct database reads to typed operations. Delivers "instead of opening the engine's database" for the review and comment commands, with the same output. From this PR these commands need an engine that answers (design doc, Decision S2).

Task kind: project_task

Major deliverables:

1. merge_review.proto with GetReviewSummary, ListReviewBatches, GetReviewerReport and GetReviewScopeStats, and their handlers in client-operator reading through the same WorkDb methods bossctl calls today
2. attention.proto with ListComments, GetComment and ListCommentAnswerRuns, and their handlers
3. bossctl review and comments commands switched to the API with their direct database code deleted; output tests recorded from the current binary before the switch; fixture tests moved to the engine handlers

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

Estimated size: ~22 files / ~1500 changed lines

Reasoning: Seven read operations across two services that share nothing with the other database commands. Kept as one entry because both are read-only and small; the existing fixture tests in bossctl seed a database and must be re-homed as engine handler tests plus bossctl rendering tests, which is most of the line count. If the review half alone approaches the limit, comments split off cleanly.

Scope: in-scope

Effort: large

Dependencies: Operator API foundation: caller policy, operator service crate, shared bossctl client

### Execution, proposal and attachment records over the API

Move `bossctl work executions`, `work proposals list|show` and `attachments list` from direct database reads to typed operations. Delivers "instead of opening the engine's database" for the work-record commands, with the same output.

Task kind: project_task

Major deliverables:

1. runs.proto with ListExecutions (returning runs and the reconciliation audit), ListWorkerProposals and GetWorkerProposal, and their handlers in client-operator
2. BoardService.ListAttachments across work items, with its handler and caller policy entry (local only)
3. bossctl work executions, work proposals and attachments list switched to the API with their direct database code deleted and recorded-output tests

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

Estimated size: ~16 files / ~900 changed lines

Reasoning: Four read operations with small renderers. Creates runs.proto, which the transcript and worker entries extend later. Parallel with the review and hosts entries; the only overlap is bossctl/src/lib.rs and bossctl/BUILD.bazel.

Scope: in-scope

Effort: medium

Dependencies: Operator API foundation: caller policy, operator service crate, shared bossctl client

### Hosts over the API, with provisioning run by the engine

Move every `bossctl hosts` command to typed operations and make the engine the only owner of host rows and of the ssh/scp provisioning step. Delivers "instead of opening the engine's database and linking its code" for hosts. Visible change (design doc, Decision S4): the `version` value in `hosts add --json` becomes the engine's wrapper version, and a host that needs an interactive SSH prompt cannot be added this way. Kill switch: `operator_host_provisioning`, default on.

Task kind: project_task

Major deliverables:

1. settings.proto with ListHosts, GetHost, AddHost, ProbeHost, RemoveHost, SetHostEnabled and UpdateHostTags; handlers that carry the existing host requests in typed form, plus the new probe operation and the wrapper-push outcome on add
2. Engine-side provisioning for AddHost and ProbeHost behind the operator_host_provisioning kill switch, using the existing host_provisioning code
3. bossctl hosts commands switched to the API with the direct database and provisioning code deleted; host conversions with round-trip tests in protocol-client-convert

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

Estimated size: ~19 files / ~1250 changed lines

Reasoning: Hosts is the one database command group that also writes and runs external commands, so it carries the only real behaviour change in the first half and gets its own entry and its own kill switch. Creates settings.proto, which the metrics, dispatch and flags entries extend.

Scope: in-scope

Effort: large

Dependencies: Operator API foundation: caller policy, operator service crate, shared bossctl client

### Metrics reads and on-demand retention over the API

Move `bossctl metrics list|show|github|host|reset`, `executions prune`, `attachments sweep` and the three home sweeps to typed operations. Delivers "instead of opening the engine's database and linking its code" for metrics and retention: the engine runs each retention pass itself, serialised with its hourly pass, so bossctl no longer runs engine retention code in its own process. Kill switch: `operator_retention_pass`, default on.

Task kind: project_task

Major deliverables:

1. SettingsService metrics operations: ListMetrics (stored or live), ResetMetrics, GetGithubApiUsage and GetHostLoad, with handlers
2. SettingsService.RunRetentionPass for the five retention targets with policy and dry-run, behind the operator_retention_pass kill switch, sharing one lock with the hourly passes; retention default constants moved to a leaf value crate so bossctl --help still prints them
3. bossctl metrics, prune and sweep commands switched to the API with the direct database and retention code deleted and recorded-output tests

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

Estimated size: ~21 files / ~1200 changed lines

Reasoning: The last commands that open the database from bossctl. Retention is one operation for five commands because the engine already has one pass per target. Follows the hosts entry because that entry creates settings.proto.

Scope: in-scope

Effort: large

Dependencies: Hosts over the API, with provisioning run by the engine

### Drop the engine link from bossctl and guard it

Remove bossctl's dependency on the engine's code and make the build fail if it returns. Delivers "instead of ... linking its code": the engine parses and normalises transcripts for `agents transcript`, the last engine-code uses in bossctl move to leaf crates, and engine_lib comes out of bossctl's build. This is the entry that delivers the build gain (closure 159 to about 28 packages; bossctl no longer waits on engine/app).

Task kind: project_task

Major deliverables:

1. RunsService.GetExecutionTranscript returning engine-parsed transcript events bounded by the existing tail limit, with bossctl agents transcript switched to it and client-side transcript and driver parsing deleted
2. Remaining engine-code uses removed from bossctl: flag definitions, the CI signature compare (typed result on the CI reply path), the dispatch-failure headline moved beside its type, and bossctl tests moved off engine fixtures
3. engine_lib removed from bossctl deps; Bazel dependency test with positive control forbidding engine_lib, the engine runtime, engine/app and the database crate for bossctl; bossctl removed from engine_lib and database-fixture visibility; the stamped-provenance query updated; a post-merge build profile recorded in the PR

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/runs.proto`
- `tools/boss/engine/client-operator/src/runs_service.rs`
- `tools/boss/engine/client-operator/src/transcript.rs`
- `tools/boss/engine/client-operator/tests/transcript.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/work-db/src/guard_reasons.rs`
- `tools/boss/cli/src/output.rs`
- `tools/boss/bossctl/src/agents.rs`
- `tools/boss/bossctl/src/agents_tests.rs`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/bossctl/src/ci.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/tests/review_start.rs`
- `tools/boss/bossctl/tests/dependency_boundary_test.py`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/Cargo.toml`
- `tools/boss/bossctl/README.md`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/work-db-fixtures/BUILD.bazel`
- `Cargo.lock`

Estimated size: ~22 files / ~1000 changed lines

Reasoning: Needs every database entry and the offline entry to have landed, because each removes uses that would otherwise fail the guard. The guard forbids the database crate as well as engine_lib, since the database can be linked directly. The transcript operation is here and not with the worker entries because transcript parsing is the largest remaining engine-code use.

Scope: in-scope

Effort: large

Dependencies: Execution, proposal and attachment records over the API, Metrics reads and on-demand retention over the API, Offline diagnostics helper: bossctl-offline, Review and comment reads over the API

### Worker and run inspection over the API

Move the read-only worker commands (`agents status|list|attach|pools|prompt`, `probe status`, `live-status debug`, the workspace summary) from the older socket to typed operations. Delivers "works through the engine's typed client API" for worker inspection, with the same output. No build gain; see the design doc.

Task kind: project_task

Major deliverables:

1. RunsService read operations carrying the existing requests in typed form: ListLiveWorkers, ListWorkerPanes, GetExecution, GetRun, ListRuns, GetTaskRuntime, GetPoolSummaries, GetLaunchPrompt, GetProbeStatus and GetLiveStatusDiagnostics, each admitted by the shared admission function
2. Run, execution and live-worker conversions with round-trip tests in protocol-client-convert
3. bossctl worker inspection commands switched to the API with their older-socket calls deleted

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

Estimated size: ~16 files / ~1400 changed lines

Reasoning: Ten read operations over the largest value types on the older socket (live worker state, runs, executions); the conversions are most of the cost and the control entry reuses them. After the engine-link entry because the brief puts database access first and both touch agents.rs.

Scope: in-scope

Effort: large

Dependencies: Drop the engine link from bossctl and guard it

### Worker control and work dispatch over the API

Move the commands that act on workers and work (`agents stop|hold|release-hold|reap|focus|send|interrupt|retire-pane|launch`, `probe`, `work start|cancel|wait|clear-predecessor`, `executions cancel`, `reveal`, `open`) from the older socket to typed operations. Delivers "works through the engine's typed client API" for worker control, with the same output, exit codes (including the `work wait` codes) and the same refusal of callers the older socket refuses.

Task kind: project_task

Major deliverables:

1. RunsService control operations: RequestExecution, CancelExecution, ClearPredecessor, StopRun, HoldRun, ReleaseHoldRun, ReapRun, ProbeRun, FocusWorkerPane, SendWorkerInput, InterruptWorker and RetirePane, with resend marks that follow each request's existing replay contract
2. WorkCatalogService RevealWorkItem and OpenDocument
3. bossctl control and work-dispatch commands switched to the API with their older-socket calls deleted; tests that a coordinator session is refused exactly the operations the older socket refuses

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

Estimated size: ~17 files / ~1400 changed lines

Reasoning: The mutating half of the worker surface, where admission and resend rules matter most, so the parity tests for refused callers live here. Follows the inspection entry: same proto file, same bossctl file and it reuses that entry's conversions.

Scope: in-scope

Effort: large

Dependencies: Worker and run inspection over the API

### Dispatch state and controls over the API

Move `bossctl pause|resume|state|conditions`, `dispatch pause|resume|state`, automation pause, `focus`, dispatch concurrency, the stuck report, selected product and the device-listener setting from the older socket to typed operations. Delivers "works through the engine's typed client API" for dispatch controls, with the same output.

Task kind: project_task

Major deliverables:

1. SettingsService dispatch operations: GetDispatchState (one composed read replacing five older requests), SetDispatchPaused, SetAutomationPaused, UpdateDispatchFocus, SetDispatchConcurrency, GetConditions, GetStuckReport and SetSetting; WorkCatalogService.GetSelectedProduct
2. Dispatch state, focus and condition conversions with round-trip tests in protocol-client-convert
3. bossctl dispatch control commands and devices listener on/off switched to the API with their older-socket calls deleted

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

Estimated size: ~17 files / ~1050 changed lines

Reasoning: One operator concern (is dispatch running, and why not) and one bossctl area (pause.rs and friends). Can run beside the worker entries; it shares settings.proto with the flags entry.

Scope: in-scope

Effort: medium

Dependencies: Drop the engine link from bossctl and guard it

### Feature flags and driver traffic over the API

Move `bossctl flags list|set|unset`, driver traffic split and level, pacing override and Bedrock concurrency from the older socket to typed operations. Delivers "works through the engine's typed client API" for the runtime switches operators use in an incident, with the same output.

Task kind: project_task

Major deliverables:

1. SettingsService operations: ListFeatureFlags, SetFeatureFlag, UnsetFeatureFlag, GetDriverTraffic, SetDriverTrafficLevel, SetDriverTrafficSplit, SetDriverPacingOverride and SetBedrockMaxWorkers
2. Flag and traffic conversions with round-trip tests in protocol-client-convert
3. bossctl flags and traffic commands switched to the API with their older-socket calls deleted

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

Estimated size: ~13 files / ~900 changed lines

Reasoning: Flag toggling is the kill-switch path for everything else, so it moves on its own and late, once the path has carried the other commands. The flag that disables the operator surface must still be reachable when it is off: the kill-switch check exempts the flag operations, and a test pins that.

Scope: in-scope

Effort: medium

Dependencies: Drop the engine link from bossctl and guard it

### Review and CI actions over the API; retire bossctl's older-socket client

Move the last older-socket commands (`review start`, `review drivers`, `ci log`, `ci retry`, merge clicks) and remove the older-socket client from bossctl. Completes the goal "bossctl works through the engine's typed client API": after this PR bossctl has one way to talk to the engine, and a source check keeps the older request type out.

Task kind: project_task

Major deliverables:

1. MergeReviewService operations: TriggerPrReview, GetReviewDrivers, SetReviewDrivers, ReadCiJobLog (bounded excerpt), RetryCiJob and ListMergeClicks
2. bossctl review and CI action commands switched to the API; bossctl's older-socket connect and request code deleted, keeping only socket discovery and engine autostart from boss-client
3. A source scan test that fails if bossctl sources mention the older request type; bossctl README rewritten to describe the single API path and the offline helper

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/merge_review.proto`
- `tools/boss/protocol-client-convert/src/review.rs`
- `tools/boss/protocol-client-convert/src/lib.rs`
- `tools/boss/engine/client-operator/src/merge_review_service.rs`
- `tools/boss/engine/client-operator/src/merge_review_actions.rs`
- `tools/boss/engine/client-operator/tests/merge_review_actions.rs`
- `tools/boss/engine/client-operator/BUILD.bazel`
- `tools/boss/bossctl/src/review.rs`
- `tools/boss/bossctl/src/ci.rs`
- `tools/boss/bossctl/src/merge_clicks.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/api_client.rs`
- `tools/boss/bossctl/src/tests.rs`
- `tools/boss/bossctl/tests/review_start.rs`
- `tools/boss/bossctl/tests/no_legacy_requests_test.py`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/README.md`

Estimated size: ~18 files / ~1100 changed lines

Reasoning: Last because the source scan can only pass once every other older-socket entry has landed. The review and CI actions ride with it so the final PR is a complete capability and not only a deletion.

Scope: in-scope

Effort: large

Dependencies: Dispatch state and controls over the API, Feature flags and driver traffic over the API, Worker control and work dispatch over the API

Non-blocking merge-order hints:

- Operator API foundation: caller policy, operator service crate, shared bossctl client / Offline diagnostics helper: bossctl-offline: Independent, but both edit tools/boss/bossctl/src/lib.rs and tools/boss/bossctl/BUILD.bazel; whichever merges second rebases.
- Review and comment reads over the API / Execution, proposal and attachment records over the API: Both register a service in tools/boss/engine/client-operator/src/lib.rs and edit tools/boss/bossctl/src/lib.rs and tools/boss/bossctl/BUILD.bazel.
- Execution, proposal and attachment records over the API / Hosts over the API, with provisioning run by the engine: Both register a service in tools/boss/engine/client-operator/src/lib.rs and edit tools/boss/bossctl/src/lib.rs.
- Dispatch state and controls over the API / Feature flags and driver traffic over the API: Both add operations to tools/boss/protocol-client/proto/boss/client/v1/settings.proto and conversions to tools/boss/protocol-client-convert/src/lib.rs.
- Worker control and work dispatch over the API / Dispatch state and controls over the API: Both add operations to tools/boss/protocol-client/proto/boss/client/v1/work_catalog.proto and edit tools/boss/bossctl/src/lib.rs.
