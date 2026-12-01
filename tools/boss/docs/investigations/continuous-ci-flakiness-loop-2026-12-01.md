# Continuous CI flakiness detection and automatic fix filing for mono

- **Date:** 2026-12-01
- **Scope:** Design investigation only (`spinyfin/mono` CI and Boss engine/app). No source code, build configuration, or work items were modified or filed.
- **Inputs:** 2026-12-01 30-day sweep of Buildkite `flunge/mono` (153 merge-queue ejections), repository state on `main` at `5a3d22b6`, `.buildkite/` pipeline scripts, and Boss engine/macOS app source under `tools/boss/`.
- **Related:** [mono#3242](https://github.com/spinyfin/mono/pull/3242) (per-PR transient CI retry and blocked-PR diagnosis), [`test-hangs-2026-11-21.md`](test-hangs-2026-11-21.md), [`token-consumption-reduction-2026-11-19.md`](token-consumption-reduction-2026-11-19.md), [`../designs/maintenance-tasks.md`](../designs/maintenance-tasks.md), [`../designs/token-usage-window.md`](../designs/token-usage-window.md), [`../work-db-read-volume.md`](../work-db-read-volume.md).

In the 30 days ending 2026-12-01, 137 of 153 merge-queue ejections (89.5%) on `spinyfin/mono` were caused by flaky tests or infrastructure faults rather than real regressions, yet fixes still rely on manual log sweeps and hand-filed work items. This investigation designs a continuous, closed-loop system inside Boss that ingests per-build test and failure telemetry, separates code flakes from infrastructure classes, files bounded root-cause fix chores automatically, and surfaces flakiness trends in the macOS app.

## Verdict

- **Aggregate in a deterministic engine sweep (`ci_health_sweep`), not a Buildkite webhook or an LLM-triaged `Automation`.** Boss runs behind NAT with no inbound webhook listener, and user-facing `automations` always spawn a full Claude session (~32–62k starting tokens per fire) with no cursor state. An in-engine 3-minute sweep over `bk api` high-water cursors plus an enriched per-step `flaky-tests.json` v2 artifact costs zero LLM tokens until a test crosses an actionable threshold.
- **Separate infrastructure failures before attributing any test failure, then key test health on `(target, test_case, host_class)`.** Remote-execution `Exit 34` (266 jobs), Mac-bound `lint/rust` wall-clock timeouts (92), `ci-env.sh` host setup errors (39), and Linux `rustc` OOM kills (13) must short-circuit into an infrastructure pipeline (`EngineHealthReport` banner for acute spikes; deduplicated product attentions for chronic classes) so they never masquerade as test flakes or burn worker slots on unfixable host faults.
- **Trigger fixes on a 7-day rolling rate with a strict multi-branch floor (`distinct_branch_keys >= 2`), routed into `automation_pool` under hard concurrency, daily-count, and token caps.** Calibrated against the Dec 1 data, firing at `>= 3` double-failed builds (`>= 0.5%` uncached rate across `>= 2` branches), `>= 2` merge-queue ejections across `>= 2` PRs, or `>= 5` pass-on-retry builds (`>= 2.0%` across `>= 3` branches) catches every top Dec 1 flaky target within hours to days while ignoring PR-local breaks and one-off noise.
- **Close the `mac-app-build` and XCTest reporting blind spots first, and surface the loop through a thin-client `Window ▸ CI Health` window.** Consolidating `mac-app-build.sh`'s test invocations under `--flaky_test_attempts=2` and teaching `report-flaky-tests.py` to parse XCTest, Swift Testing, and timeout stack logs gives full coverage without invalidating any Bazel test action cache keys.

## Problem baseline from the 2026-12-01 30-day sweep

The manual 30-day sweep of Buildkite `flunge/mono` established three structural facts that govern the design:

| Category | 30-day observed volume | 7-day equivalent | Operational meaning |
| --- | ---: | ---: | --- |
| Merge-queue ejections (total) | 153 | ~35.7 | ~5.1 ejections/day across `gh-readonly-queue/main/*` |
| Ejections from flakes or infra | 137 (89.5%) | ~32.0 | Nearly 9 in 10 queue rollbacks are false alarms |
| Ejections from real breaks | 16 (10.5%) | ~3.7 | ~0.5 real queue breaks/day |
| `//tools/boss/engine/core:engine_lib_test` | 64 failing builds | ~14.9 | Failed *both* attempts under `--flaky_test_attempts=2` |
| `//tools/boss/engine/app:app_test` | 60 failing builds | ~14.0 | Failed *both* attempts |
| `//tools/boss/engine/spoke-adapter:integration_test` | 52 failing builds | ~12.1 | Failed *both* attempts |
| `//tools/boss/engine/driver:driver_test` | 37 failing builds | ~8.6 | Failed *both* attempts |
| `//tools/cube:cube_lib_jj_046_test` | 29 failing builds | ~6.8 | Failed *both* attempts |
| `//tools/boss/engine/work-db:work_db_test` | 26 failing builds | ~6.1 | Failed *both* attempts |
| `checks` (`lint/rust` clippy wall-clock timeout) | 92 failing builds | ~21.5 | Mac-bound 10-minute deadline in `checkleft`, not a unit test |
| Remote execution `Exit 34` | 266 failed jobs | ~62.1 | Bazel `REMOTE_ERROR` against NativeLink scheduler/workers |
| Host setup (`ci-env.sh` / hooks) | 39 failed jobs | ~9.1 | Tag fetch, disk-cache mount/cap, stale Bazel lock, Mac volume stall |
| Linux `rustc` OOM (`SIGKILL`) | 13 failed jobs | ~3.0 | Worker cgroup/host memory exhaustion during compilation |

Two consequences follow immediately from these numbers:

1. **Double-failure counts understate underlying flake rates.** Because `bazel-build-test` already runs with `--flaky_test_attempts=2`, a target with independent per-attempt failure probability $p$ fails the build only with probability $p^2$ while silently passing on retry with probability $p(1 - p)$. Even when retry attempts correlate under host load, 26–64 failed builds in 30 days implies dozens more pass-on-retry warnings already present in `flaky-tests.json` before merge-queue ejections accumulate.
2. **Infrastructure jobs outnumber individual test targets.** `Exit 34` (266), Mac clippy wall-clock timeouts (92), host setup (39), and Linux OOMs (13) total 410 failed jobs. Any detector that feeds failed CI jobs straight into code-fix chores without an explicit infrastructure classifier will spend most of its budget asking Rust workers to fix NativeLink disconnects and macOS volume stalls.

## Existing inputs and engine surfaces

Every component needed to host this loop touches existing machinery in `.buildkite/` and `tools/boss/`. Verified baselines on `main` (`5a3d22b6`):

### Buildkite CI and flaky-test reporting

- **Pass-on-retry BEP collector (`.buildkite/steps/report-flaky-tests.py:16-181`, tested by `.buildkite/steps/tests/flaky_report_test.py:19-250`):** `bazel-build-test.sh` (`.buildkite/steps/bazel-build-test.sh:36-57`) runs `bazel test` with `--flaky_test_attempts=2`, `--remote_download_regex='.*testlogs/.*\.(log|xml)$'`, and `--build_event_json_file="${report_dir}/events.json"`. `report-flaky-tests.py` parses BEP `testResult` and `testSummary` events (`:71-81`), extracts failing test cases from JUnit `test.xml` (`:21-28`) or Rust `libtest` `^test (\S+) \.\.\. FAILED\s*$` lines (`:35-42`), distinguishes local-cache replays via `cachedLocally` (`:89-91, 122`), always uploads `flaky-tests.json` (`:148-150`), and when `tests` is non-empty uploads `flaky-logs/**/*` and posts a warning annotation under context `bazel-flaky-<BUILDKITE_JOB_ID>` (`:154-177`).
- **What `report-flaky-tests.py` omits today:** Line 79 filters strictly on `event.get('testSummary', {}).get('overallStatus') == 'FLAKY'`. Targets whose `overallStatus` is `FAILED` or `TIMEOUT` (failed both attempts), uncached passing target counts (the denominator), Buildkite agent/OS metadata, Swift/XCTest failure lines, and Rust timeout thread names are not written to `flaky-tests.json`.
- **`mac-app-build` gap (`.buildkite/steps/mac-app-build.sh:24-40`, `.buildkite/pipeline.yml:74-95`, `.buildkite/pipeline-mac-app-build.yml:15-35`):** Runs two separate `bazel_verify_only test --test_output=errors` commands (`//tools/boss/app-macos/...` at `:30` and `//tools/boss/installer/...` at `:38`) with no `--flaky_test_attempts=2`, no `--keep_going`, no BEP file, no `report-flaky-tests.py`, and `artifact_paths` containing only `bazel-execlogs/**/*` (`pipeline.yml:88-90`). Moreover, every `macos_unit_test` shard uses `//tools/test-sandbox:macos_direct_test_runner` (`tools/boss/app-macos/BUILD.bazel:238-443`, `tools/boss/app-macos/test_shards.bzl:42`), whose script (`tools/test-sandbox/macos_direct_test_runner.template.sh:39-45`) invokes `${MONO_TEST_XCODE_DEVELOPER_DIR}/usr/bin/xctest` directly without writing `XML_OUTPUT_FILE`.
- **Periodic full-repo build (`.buildkite/pipeline-integrity.yml:1-24`, `.buildkite/steps/integrity-bazel.sh:32-37`):** Runs `bazel build //...` and `bazel test --test_output=errors --keep_going //...` on `macos-arm64` every ~30 minutes on `main`, also without BEP or flaky-report artifact upload.
- **Remote execution, host setup, and clippy timeout markers:** `.buildkite/steps/ci-env.sh:6-57, 134-190` and `.buildkite/steps/remote-execution.sh:356-371` (`ci_remote_failure_reason`) already emit structured `[ci-env] error:` lines and `ci-remote-execution-failed-<job_id>` / `ci-remote-execution-timeout-<job_id>` annotations for `Exit 34` (`UNAVAILABLE`, lost workers, unschedulable actions, silent hub watchdog). The Mac-bound clippy timeout originates in `tools/checkleft/checks/lint/rust.yaml:7-8` (`timeout_ms: 600000` across target discovery, `--compilation_mode=opt` inherited from `.buildkite/steps/checks.sh:25`, and Bazel server-lock/Mac remote-worker queue wait).

### GitHub merge-queue timeline and Buildkite native queue builds

- **Merge-queue ejection polling (`tools/boss/engine/merge-poller/src/merge_queue.rs:16-22, 44-176, 348-519`):** `fetch_merge_queue_dequeue_events_batch` issues one batched GraphQL query per pass requesting `PULL_REQUEST_COMMIT`, `HEAD_REF_FORCE_PUSHED_EVENT`, and `REMOVED_FROM_MERGE_QUEUE_EVENT { reason createdAt beforeCommit { oid parents(first: 1) { nodes { oid } } } }`. `parse_dequeue_event_nodes` (`:141-176`) links each ejection to both the PR head (`pr_head_oid`) and the synthetic merge-group commit (`beforeCommit.oid`).
- **Native Buildkite merge-group builds (`.buildkite/merge-queue-provider-settings.json:1-6`, `.buildkite/README.md:44-63`):** `flunge/mono` builds `merge_group.checks_requested` on branches named `gh-readonly-queue/main/pr-<N>-<sha>` and cancels builds on `merge_group.destroyed`, so the synthetic `beforeCommit.oid` and PR number `<N>` match Buildkite's `commit` and `branch` 1:1.

### Boss engine CI, automation, attention, and UI surfaces

- **Buildkite CLI reader and transient classifier (`tools/boss/engine/ci-log-reader/src/lib.rs:70-148, 527-649, 785-870`; `src/transient.rs:41-344`):** `BuildkiteLogReader` wraps ambient-authenticated `bk job log` and `bk api /pipelines/<slug>/builds/<n>` (`fetch_buildkite_build`, `retry_buildkite_job`), with zero separate credential store needed on the engine host. `transient::classify_job` (`transient.rs:278-344`) classifies `AgentLost`, `CheckInputUnavailable` (checkleft exit 3), and `UpstreamUnavailable` (HTTP 5xx/DNS/TLS), but currently treats `FAILED: Build did NOT complete` (`:170`) and `ERROR: Build did NOT complete successfully` (`:183, 404`) as deterministic vetoes—which misclassifies Bazel `Exit 34` remote-execution failures and `rustc` OOM kills as code breaks. Neither `classify_job` nor `blocked-pr-diagnosis` (`tools/boss/engine/blocked-pr-diagnosis/src/lib.rs:13-14`) has production callers until `mono#3242` lands.
- **Per-PR `ci_watch` remediation (`tools/boss/engine/merge-poller/src/ci_watch.rs:69-81, 400-1106, 1223-1704`):** Scoped strictly to a single PR's failing required check (`ci_attempt_budget` default 3, `tools/boss/engine/work-db/src/blocking.rs:875-893`). When a flaky test fails on 10 unrelated PRs, `ci_watch` treats each PR in isolation, charging per-PR remediation budgets and spawning per-PR revision workers rather than filing one upstream fix against `main`.
- **Scheduled automations vs deterministic engine sweeps:**
  - User-facing `automations` (`tools/boss/engine/core/src/automation_scheduler.rs:353-780`, `automation_triage.rs:84-420`, `tools/boss/engine/work-db/src/automations.rs:48-130`) always lease a workspace and spawn a Claude `PoolModelTier::Strong` LLM triage session (`tools/boss/engine/storage-values/src/pool_policy.rs:97-105`), cap output at one task per cron fire (`../designs/maintenance-tasks.md`), and hold no structured time-series tables.
  - Conversely, `tools/boss/engine/app/src/app/server.rs:1561-2595` already hosts ~30 deterministic `spawn_sweep_loop` tasks (`tools/boss/engine/core/src/sweep_loop.rs:141-248`), including `project_postmortem_sweep` (`server.rs:2372`), which deterministically inserts tasks via `tools/boss/engine/work-db/src/task_insert.rs:33-141` with zero triage tokens.
  - Routing into the 8-slot `automation_pool` (`auto-worker-*`, with Lower Decks spillover and preemption by mainline work in `tools/boss/engine/dispatch/src/dispatch_spillover.rs`) is governed by `ExecutionCoordinator::execution_targets_automation_pool` (`tools/boss/engine/dispatch/src/coordinator.rs:794`, `scheduler.rs:1224`) and respects `SetAutomationPaused` (`scheduler.rs:1310`).
  - Paraphrase-robust task deduplication (`tools/boss/engine/automation-dedup/src/lib.rs:149-226`) and product-wide target-file overlap gating (`tools/boss/engine/work-db/src/task_targets.rs:22-53, 120-161`) already exist as reusable Rust APIs.
- **Attention and fleet-health surfaces:** `work_attention_items` requires `execution_id` XOR `work_item_id` (`tools/boss/engine/work-db/src/schema_init.rs:1750`) and an explicit `ClearedBy` rule in `tools/boss/engine/storage-values/src/attention_lifecycle.rs:71-129`. Fleet-wide/host-wide alerts that belong to no single task use `EngineHealthReport` (`tools/boss/engine/app/src/app/handler_helpers.rs:132-450`), rendered as a live top-of-window banner by `EngineHealthBanner` (`tools/boss/app-macos/Sources/ContentViewChrome.swift:254-320`), while actionable human proposals use product-scoped `attention_groups` (`tools/boss/engine/work-db/src/attentions.rs:467-534`, rendered in `AttentionsView.swift:13-180` with `×<score>` recurrence chips).
- **macOS app analytics precedent and SQLite read budgets:** `Window("Token Usage", id: "token-usage")` (`tools/boss/app-macos/Sources/BossMacApp.swift:199-203`, `TokenUsageWindow.swift:5-150`) and `Window("Metrics", id: "metrics")` (`BossMacApp.swift:193-197`, `MetricsViewer.swift:11-150`) establish the secondary-window pattern: thin SwiftUI + Swift Charts views over two `AdmissionLane::Bulk` read RPCs (one tree/rows verb, one bucketed series verb; `../designs/token-usage-window.md`), consolidated RPC registration in 4–5 Rust files (`tools/boss/protocol/src/request_contract.rs:1-160`, `../designs/cut-per-change-file-fan-out-in-the-boss-codebase.md`), and strict SQLite page-read budgets (`< 2,500` pages per recurring pass in `tools/boss/engine/work-db/src/tests/sweep_read_budget_tests.rs:137-360`, documented in `../work-db-read-volume.md`).

---

## 1. Detection: aggregation host, data model, and classification

### 1.1 Where the signal is aggregated

| Option | Pros | Cons / disqualifiers | Verdict |
| --- | --- | --- | --- |
| **Buildkite webhook consumer** | Sub-second push delivery on build finish | Boss runs on a developer Mac behind NAT with zero inbound HTTPS endpoints (`tools/boss/cli/README.md:81`; `spoke-hub` is mTLS gRPC for worker spokes only). Requires operating an external cloud relay/queue for a loop whose reaction SLA is minutes. | **Reject** |
| **Scheduled Boss `Automation` (`automation_triage`)** | Zero engine Rust code to start prototyping | Spawns a full Claude `Strong` worker in a leased workspace on every cron tick (~32–62k starting tokens per fire even when nothing flaked), holds no persistent high-water cursor or SQLite series for the macOS app, and caps output at 1 task per fire. | **Reject as detector** |
| **Deterministic engine sweep (`ci_health_sweep`) + enriched CI report artifact** | Zero LLM tokens for ingestion/math; shares `state.db`, `bk`, `gh`, `merge_poller` ejection records, `EngineHealthReport`, and app RPC socket; catches up cleanly after laptop sleep via Buildkite build-number cursor. | Requires one engine sweep + `work-db` migration (~25 files across two PRs). | **Adopt** |

**Ingestion flow (`ci_health_sweep`, every 180 seconds via `spawn_sweep_loop`):**

1. **High-water cursor (`ci_ingestion_cursors`):** Keyed by `pipeline_slug` (`flunge/mono`, and optionally `flunge/mono-integrity`). Stores `last_build_number` plus a bounded JSON list of `in_flight_build_numbers` that were `scheduled`/`running` on earlier passes. On cold start (or after a gap > 14 days), seeds the cursor at `now - 14 days` so startup never walks unbounded history.
2. **Incremental Buildkite poll:** Calls `bk api "/pipelines/mono/builds?per_page=50&page=<p>"` back to `last_build_number`, plus targeted `bk api "/pipelines/mono/builds/<n>"` for newly finished builds from `in_flight_build_numbers`. At ~100–160 mono builds/day (`transient.rs:28`), a 3-minute pass typically processes 0–1 newly completed builds (~1 API call when idle).
3. **Structured per-step artifact first, log tail only on pre-report failures:**
   - Extend `report-flaky-tests.py` (`flaky-tests.json` `schema_version: 2`) so every completed `bazel test` step uploads one compact JSON summary (~2–8 KiB) recording: job/agent/OS/remote-execution metadata, `executed_targets` (targets with at least one non-cached attempt), `cached_target_count`, and every `FLAKY`, `FAILED`, and `TIMEOUT` target with extracted `test_cases`, per-attempt status/duration, and `executionInfo` (`strategy`, remote worker `hostname`).
   - When a step passed or failed inside `bazel test`, `ci_health_sweep` downloads only that small `flaky-tests.json` artifact (`bk api` artifact download)—never the megabyte-scale raw job stdout.
   - Only when a job failed *before* producing `flaky-tests.json` (host setup in `ci-env.sh`, `bazel build` compile/remote failure, `checks` clippy timeout, `agent_stop`) does `ci_health_sweep` read build annotations plus `BuildkiteLogReader::read_log_tail(job_id, 5_000)` (`tools/boss/engine/ci-log-reader/src/lib.rs:116-119`).
4. **Merge-queue ejection join:** When `merge_poller` observes a `RemovedFromMergeQueueEvent` (`tools/boss/engine/merge-poller/src/merge_queue.rs:141-176`), it persists `(before_commit_sha, pr_number, pr_head_sha, reason, ejected_at)`. Additionally, when `ci_health_sweep` ingests any failed `gh-readonly-queue/main/pr-<N>-*` build not yet matched (covering human-authored PRs not tracked on the Boss board), it runs one `timelineItems(itemTypes: [REMOVED_FROM_MERGE_QUEUE_EVENT], last: 5)` lookup on PR `<N>` to confirm whether `beforeCommit.oid == build.commit` triggered a `FAILED_CHECKS` ejection versus being canceled behind an earlier queue group.

```mermaid
flowchart LR
    BK["Buildkite flunge/mono<br/>(flaky-tests.json v2 + job state)"] --> SWEEP["Engine ci_health_sweep<br/>(180s deterministic cursor)"]
    GH["GitHub Merge Queue<br/>(RemovedFromMergeQueueEvent)"] --> SWEEP
    SWEEP --> INFRA{"Stage 1:<br/>Infra / Host Fault?"}
    INFRA -- "Yes (Exit 34, OOM,<br/>setup, clippy wall timeout)" --> IROUTE["Infra Router:<br/>EngineHealthBanner (acute)<br/>+ Product Attention (chronic)"]
    INFRA -- "No (test action ran)" --> DB[("state.db<br/>ci_target_daily_runs<br/>ci_test_observations<br/>ci_flake_clusters")]
    DB --> THRESH{"Stage 2:<br/>7d Rate + >=2 Branches?"}
    THRESH -- "Crossed & under caps" --> CHORE["File Chore in automation_pool<br/>(evidence brief + anti-band-aid gates)"]
    DB --> UI["macOS Window: CI Health<br/>(Top Flakes / Trends / Infra)"]
```

### 1.2 SQLite data model (read-budget compliant)

To obey `tools/boss/docs/work-db-read-volume.md:5-11, 98-115` (2 MiB page cache, no overflow-chain text columns ahead of filter columns, `< 2,500` pages per recurring read), high-frequency denominators are stored as daily integer counters and verbose excerpts live in trailing/side columns:

1. **`ci_ingested_builds`** — one row per ingested Buildkite build (pruned at 60 days):
   - `pipeline_slug`, `build_number`, `build_id`, `commit_sha`, `branch`, `branch_key` (normalized: `'main'`, `'integrity'`, `'pr:<N>'` for both PR branch builds and `gh-readonly-queue/main/pr-<N>-*` builds, or `'branch:<name>'`), `branch_kind` (`'main' | 'merge_queue' | 'pr_branch' | 'integrity'`), `pr_number`, `state`, `ejected_merge_queue` (`0/1`), `created_at`, `finished_at`.
2. **`ci_target_daily_runs`** — exact uncached denominators without per-passing-test row explosion:
   - Primary key `(day_utc, target, host_class)`: `executed_runs`, `cached_runs`, `pass_on_retry_runs`, `failed_both_runs`, `timeout_both_runs`.
   - At ~230 targets × 2 remote host classes × 30 days = ~13,800 narrow integer rows (~120 4-KiB pages), giving exact per-target, per-host-class execution denominators (every test case in a Rust or XCTest binary executes whenever its target runs uncached). Skipped `mac-app-build-branch` jobs (`pipeline-mac-app-build-skipped.yml`) record zero executed targets and never dilute denominators.
3. **`ci_test_observations`** — one row *only* per non-clean test case occurrence (`pass_on_retry`, `failed_both`, `timeout_both`; ~5–30 rows/day, pruned at 60 days):
   - Indexed leading columns: `observed_at`, `target`, `test_case` (falling back to `'<target-timeout>'` or `'<binary-exit:<code>>'` when unnamed), `host_class` (`'macos-remote' | 'linux-remote' | 'macos-agent' | 'linux-agent'`), `worker_host` (BEP `executionInfo.hostname` when present, else Buildkite `job.agent.name`), `outcome`, `attempt_count`, `branch_key`, `branch_kind`, `build_number`, `caused_queue_ejection`, `signature_hash`.
   - Trailing diagnostic columns (never scanned during filtering): `job_id`, `commit_sha`, `artifact_log_path`, `failure_excerpt` (capped at 1 KiB).
4. **`ci_flake_clusters`** — durable lifecycle ledger per `(target, cluster_case_key)`:
   - `status` (`'watching' | 'queued_behind_cap' | 'filed' | 'fixed_monitoring' | 'regressed' | 'escalated_human'`), `first_seen_at`, `last_seen_at`, `dominant_host_class`, `active_task_id`, `last_fixed_at`, `last_fixed_main_build`, `last_fixed_pr_number`, `regression_count`, `consecutive_unmerged_attempts`.
5. **`ci_infra_observations`** — one row per job classified as infrastructure/capacity failure (pruned at 60 days):
   - `observed_at`, `infra_class`, `step_key`, `host_class`, `agent_host`, `worker_host`, `build_number`, `job_id`, `exit_status`, `caused_queue_ejection`, `detail_excerpt` (trailing, <= 512 B).

### 1.3 Separating flakes, real breaks, and host/infra failures

Classification runs as a deterministic two-stage funnel:

**Stage 1 — Infrastructure & host pre-filter (vetoes test-flake attribution):**

A job or target failure is routed to `ci_infra_observations`—and *excluded* from `ci_test_observations`—when any of these structured rules match:

| `infra_class` | Matching signal | Dec 1 sweep match |
| --- | --- | --- |
| `agent_lost` | Buildkite `signal_reason ∈ {agent_stop, agent_refused, process_run_error}` or `exit_status == -1` (`transient.rs:146-150`) | Infra / agent restarts |
| `remote_exec_exit_34` | BEP `buildFinished.exitCode.code == 34`, `ci-remote-execution-failed-*` / `ci-remote-execution-timeout-*` annotation (`ci-env.sh:176-189`), or `ci_remote_failure_reason` patterns (`Action cannot be scheduled`, `worker running this action was lost`, `attempted to execute too many times`, `(Exit 34)`, `Lost inputs no longer available remotely` in `remote-execution.sh:356-370`) | 266 failed jobs |
| `host_setup_*` | `[ci-env] error:` lines before Bazel test phase: tag sync (`ci-env.sh:10`), disk-cache mount/cap (`ci-env.sh:38`), stale Bazel server lock (`ci-env.sh:138`), Xcode version drift (`.ci.bazelrc:53`), missing `linux-sandbox` (`tools/test-sandbox/README.md:204`), or Mac `volume_agent_hook.py` stall rejection (`tools/remote-execution/README.md:108`) | 39 failed jobs |
| `linux_rustc_oom` | Build/compile action on `OSFamily=linux` killed with `signal: 9, SIGKILL` / exit `137` or `LLVM ERROR: out of memory` during `rustc` / `rust-lld` | 13 failed jobs |
| `check_wall_timeout` | `checkleft` check exceeding `limits.timeout_ms` (`tools/checkleft/checks/lint/rust.yaml:8` 600s deadline) or Buildkite step `timed_out` (`exit_status == 143`) with no single-target test hang | 92 Mac-bound clippy builds |
| `host_contention` | `>= 5` unrelated test targets all returning `TIMEOUT` in the *same* job on the *same* `worker_host` (worker CPU/IO starvation rather than 5 simultaneous new deadlocks) | Correlated timeout bursts |
| `upstream_unavailable` | `checkleft` exit 3 (`PR description surface: UNAVAILABLE`) or allowlisted HTTP 502/503/504, DNS, or TLS download errors (`transient.rs:154-163, 226-275`) | Transient network faults |

**Stage 2 — Distinguishing a test flake from a real break:**

For test observations that pass Stage 1:

1. **Single-PR real breaks fail the distinct-branch gate.** Normalizing both a PR's branch builds and its `gh-readonly-queue/main/pr-<N>-*` merge-queue builds to the same `branch_key = "pr:<N>"` guarantees that a developer or worker pushing 8 broken commits to one PR still has `COUNT(DISTINCT branch_key) == 1`. It never triggers global flake filing; per-PR `ci_watch` owns it.
2. **Unmerged nondeterminism introduced on a single PR also stays on that PR.** Even `pass_on_retry` (`FLAKY`, `replayed == false`) requires `distinct_branch_keys >= 2` before filing a repo-wide chore, because a race introduced inside an unmerged PR branch does not exist on `main` for a global worker to fix.
3. **Deterministic `main` breakages (`broken_main`) are separated from flakes via a pass witness.** If a `(target, test_case)` fails `failed_both` in `>= 3` consecutive uncached `main` / `merge_queue` / `integrity` builds with **zero passing attempts** at or after its first failing `main` commit, it is classified `broken_main` rather than `flaky`: it raises an immediate `EngineHealthIssue` and files a `high`-priority regression chore naming the exact `main` commit window where green runs stopped, instead of asking a worker to hunt for an intermittent race.
4. **Host-specific flakes use per-`host_class` denominators.** Every `(target, test_case)` rate is evaluated against `all` hosts *and* separately against `macos-remote` and `linux-remote` (plus single-`worker_host` concentration: if `>= 80%` of failures across `>= 4` runs come from one physical worker such as `anaplian` while sibling Macs pass, reclassify as `infra:single_worker_degraded:<host>` rather than filing a code chore).

---

## 2. Thresholds: proposed numbers and calibration against Dec 1 data

Evaluate each `(target, test_case)` over a **7-day rolling window (`168 h`)**, counting only non-replay (`replayed == false`) observations whose commit does not predate an already-merged fix (`last_fixed_main_build`). Require a minimum denominator of **`uncached_runs >= 20`** on the evaluated host slice (`all`, `macos-remote`, or `linux-remote`) and a pass witness (`>= 1` passing uncached run in the window so `broken_main` routes separately).

A test crosses the **Actionable Flake Threshold** as soon as **any one** of three rules holds:

| Rule | Rate floor (7d) | Count floor (7d) | Distinct `branch_key` floor | Target failure profile |
| --- | --- | --- | --- | --- |
| **T1 — Build-breaking flake** (`failed_both` / `timeout_both`) | `>= 0.5%` of uncached target runs | `>= 3` double-failed builds | `>= 2` distinct branches | Hard CI failures that break PRs and `main` despite `--flaky_test_attempts=2` |
| **T2 — Merge-queue fast path** (`caused_queue_ejection = 1`) | *(exempt from 20-run floor)* | `>= 2` merge-queue ejections | `>= 2` distinct ejected PRs | Acute merge-queue blockers (directly attacks the 137/153 ejection pool) |
| **T3 — Silent retry early warning** (`pass_on_retry` / `FLAKY`) | `>= 2.0%` of uncached target runs | `>= 5` `FLAKY` builds (`replayed = false`) | `>= 3` distinct branches | Rising flakes masked by retry before $p^2$ starts causing queue ejections |

*(Low-volume fallback for rarely touched targets with `< 20` uncached runs in 7 days: T1 still fires if `failed_both >= 3` across `>= 2` distinct branches.)*

### Justification from the 2026-12-01 sweep and pipeline volume

1. **Why 7 days:**Mono's measured build cadence is ~155 builds/day (`transient.rs:28`: 2,323 builds over 15 days; ~1,085 builds/7d). A 24-hour window drops below count floors over weekends for ~1/day flakes like `work_db_test` (26/30d = 0.87/day); a 30-day window dilutes newly introduced races against three weeks of clean history. Seven days holds ~400–900 uncached runs for core engine targets.
2. **Calibration of T1 against the six top Dec 1 flaky targets:**
   - Scaling the 30-day `failed_both` counts to 7 days yields **14.9** (`engine_lib_test`), **14.0** (`app_test`), **12.1** (`spoke-adapter:integration_test`), **8.6** (`driver_test`), **6.8** (`cube_lib_jj_046_test`), and **6.1** (`work_db_test`).
   - Even at ~700 uncached runs/7d, `work_db_test` (the 6th-ranked target) sits at `6.1 / 700 = 0.87%` and `6` double-failed builds—**2× the count floor (`3`) and 1.7× the rate floor (`0.5%`)**. Even if `engine_lib_test`'s 64 failures split evenly across four unrelated test cases in that crate (~16 failures/30d = 3.7/7d each), *each individual test case* still clears T1 within a single week, and the top offenders clear T1 within 24–48 hours.
3. **Calibration of T3 (`>= 2.0%` and `>= 5` `pass_on_retry`) from `--flaky_test_attempts=2` probability math:**
   - Under two independent attempts, a test with per-attempt failure rate $p = 4\%$ fails *both* attempts only $p^2 = 0.16\%$ of the time (~1 build in 600, missing T1 for weeks), yet produces `pass_on_retry` in $p(1 - p) = 3.84\%$ of uncached runs (~15–25 `FLAKY` builds/7d, easily clearing T3's `>= 2.0%` and `>= 5` floor).
   - Conversely, a genuine 1-in-1,000 environmental blip ($p = 0.1\%$) produces `< 1` `FLAKY` build/week (`0.1% < 2.0%`) and never triggers a worker.
4. **Calibration of `distinct_branch_keys >= 2` (T1/T2) and `>= 3` (T3):** Eliminates 100% of single-PR deterministic breaks and single-PR unmerged races regardless of how many commits or manual retries occur on that PR.

---

## 3. Action: automatic chore filing, anti-band-aid rules, dedupe, regressions, and budgets

### 3.1 Clustering unit: module/signature cluster within one Bazel target

`engine_lib_test` and `work_db_test` each compile over 2,000 tests (`test-hangs-2026-11-21.md:43`: 2,722 tests in `work_db_test`). Filing one chore per *target* lumps unrelated races into an oversized PR; filing strictly one chore per *leaf test function* spawns three colliding workers when three tests in `tests::startup_wait_tests::*` share one clock-sensitive fixture (`test-hangs-2026-11-21.md:20-21, 59`).

- **Recommended cluster key:** `(target, test_module_prefix)` (for Rust, stripping the leaf `::test_fn_name` to keep `tests::startup_wait_tests`; for XCTest/Swift, `Bundle.TestSuiteClass`), merged further within the same `target` only when two cases share an identical normalized `signature_hash` (panic `file:line` or `capture_stacks.py` blocked leaf frame).
- Unrelated modules inside `engine_lib_test` or `work_db_test` get separate clusters and separate chores, keeping each PR to ~1–5 files.

### 3.2 Chore creation, pool routing, and brief contract

When a cluster crosses T1, T2, or T3 and passes the dedupe and budget gates below, `ci_health_sweep` inserts a `chore` row via `task_insert.rs` (`tools/boss/engine/work-db/src/task_insert.rs:33-141`):

- **Fields:** `kind = "chore"`, `product_id = <mono>`, `project_id = None`, `autostart = true`, `created_via = "ci-flake-detector:<cluster_id>"`, `last_status_actor = "engine"`, `effort_level = "medium"` (`"large"` when `timeout_both` dominates), `reasoning = "investigation"`, and `priority = "high"` when `caused_queue_ejection >= 2` or `failed_both >= 10` else `"medium"` (never `"critical"`, respecting `critical_priority::authorize_priority_write` at `tools/boss/engine/work-db/src/insert_helpers.rs:160-166`). Populate `task_targets` with the owning Bazel package directory.
- **Pool routing:** Extend `ExecutionCoordinator::execution_targets_automation_pool` (`tools/boss/engine/dispatch/src/coordinator.rs:794`) to match `created_via LIKE 'ci-flake-detector:%'` alongside `source_automation_id IS NOT NULL`. Chores run in `automation_pool` (`auto-worker-*`), automatically yield to mainline tasks on spillover (`dispatch_spillover.rs`), and pause cleanly under `SetAutomationPaused` (`scheduler.rs:1310`) without needing to shoehorn non-cron rows into `AutomationsView`'s cron-specific `AutomationEditSheet` (`tools/boss/app-macos/Sources/AutomationsView.swift:110-128`).
- **Deterministic evidence brief:**
  - Exact Bazel target label, failing `test_cases` list, and trigger rule (T1/T2/T3) with 7-day counts (`failed_both`, `pass_on_retry`, `timeout_both`, uncached runs, failure rate, merge-queue ejections, distinct branch count).
  - Per-`host_class` and per-`worker_host` breakdown (for example, `macos-remote: 14/380 (3.7%) across anaplian, skaffen, determinist; linux-remote: 0/410 (0.0%)`) so platform-specific races are obvious up front.
  - Up to 5 sample occurrences (including at least one `main`/`merge_queue` build when present) with Buildkite build URLs, commit SHAs, job IDs, exact `bk job log --pipeline mono --build-number <n> <job-id>` / `bk artifact download` commands, and captured panic/stack-sample excerpts.
  - Prior fix provenance (`origin_pr_number`, summary of prior fix) whenever `status == 'regressed'`.
  - Mandatory verification recipe for the PR `## Evidence` section using standard cached Bazel flags (`bazel test --remote_download_outputs=minimal --test_filter=<filter> --runs_per_test=30 <target>`—never cache-disabling flags).
- **Anti-band-aid enforcement (brief + deterministic `CHECKS.yaml` rules):**
  - Brief explicitly forbids retries, `flaky = True`, `#[ignore]`, `XCTSkip`, test deletion, `tags = ["manual" | "exclusive"]` quarantine, arbitrary `sleep` padding, or bumping test `size`/`timeout` to mask hangs.
  - Pair the prompt rule with a deterministic `bazel-policies` / `text/forbidden-pattern` check in root `CHECKS.yaml` rejecting `flaky = True` / `flaky = 1` on `BUILD` / `BUILD.bazel` / `.bzl` files (in-repo checkleft catches band-aids before push, rather than relying on reviewer prose). Existing repository rules already guard `#[ignore]` and check exclusions.

### 3.3 Deduplication and regression lifecycle

```mermaid
stateDiagram-v2
    [*] --> Watching
    Watching --> QueuedBehindCap: Crosses T1/T2/T3, cap full
    Watching --> Filed: Crosses T1/T2/T3, under caps
    QueuedBehindCap --> Filed: Cap slot opens
    Filed --> FixedMonitoring: Fix PR merges (record main build & timestamp)
    Filed --> Watching: Chore archived/closed by human with no merge (7d cooldown)
    Filed --> EscalatedHuman: 2 consecutive unmerged/blocked attempts
    FixedMonitoring --> Watching: 30d clean post-fix
    FixedMonitoring --> Regressed: Crosses T1/T2/T3 on post-fix commits
    Regressed --> Filed: regression_count < 2 (files followup citing prior PR)
    Regressed --> EscalatedHuman: regression_count >= 2 (files Product Attention)
```

1. **Three-way dedupe before filing:**
   - **Exact cluster ledger:** Refuse if `ci_flake_clusters.active_task_id` references an open task (`status IN ('todo', 'active', 'in_review', 'blocked') AND deleted_at IS NULL`).
   - **Title/module fingerprint dedupe (`boss-automation-dedup`):** Run `boss_automation_dedup::fingerprint` (`tools/boss/engine/automation-dedup/src/lib.rs:163-225`) against *all* open non-deleted tasks/chores in the product—not just `ci-flake-detector` rows—so a human-filed chore like `"Fix flaky spoke-adapter integration_test"` suppresses duplicate auto-filing.
   - **Package target overlap (`task_targets`):** Run `find_duplicate_automation_task` (`tools/boss/engine/work-db/src/task_targets.rs:120-161`) against open automation chores touching the same files.
2. **Ancestry-aware post-fix filtering (avoiding false regressions from stale PR branches):**
   - When a fix chore merges (`tasks.status == 'done'`), record `last_fixed_at` and `last_fixed_main_build`.
   - Open PR branches created *before* that merge will continue failing on the old code until rebased. Post-fix regression math therefore counts **only** observations from `main` builds with `build_number > last_fixed_main_build`, `mono-integrity` builds after `last_fixed_at`, `gh-readonly-queue/main/*` builds created after `last_fixed_at` (which always merge current `main` into the group), and PR branches whose merge-base postdates `last_fixed_at`.
3. **Regression detection and churn circuit breaker:**
   - If post-fix observations alone cross T1/T2/T3 within 30 days, transition `FixedMonitoring -> Regressed`, increment `regression_count`, and file a chore setting `origin_task_short_id` and `origin_pr_number` to the earlier fix so the new worker inspects why the first fix was insufficient.
   - If `regression_count >= 2` within 30 days, or `consecutive_unmerged_attempts >= 2` (two workers blocked or failed without merging), transition to `EscalatedHuman` and file one product-scoped `AttentionGroup` instead of spawning a third blind attempt.

### 3.4 Rate limits, token budgets, and bad-CI-day storm protection

Four independent caps prevent a degraded CI afternoon from flooding the worker pool:

| Guardrail | Proposed value | Mechanism |
| --- | --- | --- |
| **Concurrent open flake chores** | `3` max open (`todo`, `active`, `in_review`, `blocked`) | Mirrors `automations.open_task_limit` (`automation_scheduler.rs:700-722`). Additional crossing clusters wait in `queued_behind_cap`, ranked by `queue_ejections DESC, failed_both_rate DESC`. |
| **Per-pass & rolling 24h filing cap** | `1` per sweep pass; `4` per rolling 24h | Hard count query over `tasks WHERE created_via LIKE 'ci-flake-detector:%' AND CAST(created_at AS INTEGER) >= now - 86400`. |
| **Rolling 24h token budget** | `250,000,000` net-equivalent tokens / 24h (~8–10 medium runs) | Today `run_budget_watch` (`tools/boss/engine/core/src/run_budget_watch.rs:27-35`) is per-run signal-only (`25M` tokens). Sum `work_runs` usage across `ci-flake-detector:%` tasks (plus their CI/review revisions) over 24h; hold new filings (`budget_held`) when exceeded without killing running workers. |
| **Correlated storm breaker** | `>= 8` distinct targets spiking in a 2h window on one `host_class` | Suppresses all new test-flake chore filings for that window and raises a single `ci_mass_failure_storm` `EngineHealthIssue`—an environmental brownout never fans out into per-target chores. |

---

## 4. Infrastructure failures: separate routing by horizon and remediability

Because a worker inside a cube checkout cannot restart NativeLink, answer a macOS TCC volume prompt (`tools/remote-execution/README.md:103`), or raise GCE cgroup memory limits, infrastructure failures route through two non-chore channels plus an upgrade to `transient.rs`:

1. **Acute fleet outage -> `EngineHealthReport` (`EngineHealthIssue` on `"engine.health"`):**
   - **Trigger:** `>= 3` jobs failing with the same `infra_class` within 30 minutes, OR `>= 2` consecutive jobs failing `host_setup_*` / `mac_volume_stall` / `agent_lost` on the same `agent_host` or `worker_host`.
   - **Surface:** Assembled in `current_engine_health` (`tools/boss/engine/app/src/app/handler_helpers.rs:132-450`) and shown immediately in the app's `EngineHealthBanner` (`tools/boss/app-macos/Sources/ContentViewChrome.swift:254-320`) with severity `error` (when merge-queue builds are failing) or `warning`, naming the `infra_class`, affected host(s), job count, latest Buildkite URL, and matching runbook (`tools/remote-execution/README.md` or `.buildkite/linux-agents-runbook.md`).
   - **Auto-lowering (`ProducerReconciles` semantics, `../attention-lifecycle.md`):** Clears automatically once `3` consecutive jobs on that host (or `5` jobs in that `host_class`) finish after the last fault with zero occurrences, or after 2 hours with no new occurrence.
2. **Chronic recurring infra class -> Single deduplicated `AttentionGroup` per `infra_class`:**
   - **Trigger:** `>= 5` failed jobs across `>= 2` distinct hours in 7 days (captures all four Dec 1 infra buckets: `Exit 34` at 266, Mac `lint/rust` timeout at 92, `host_setup` at 39, and `linux_rustc_oom` at 13).
   - **Surface:** Upsert one open `followup` card in `attention_groups` (`grouping_key = "ci-infra:<infra_class>"`, `tools/boss/engine/work-db/src/attentions.rs:467-513`), incrementing `attentions.score` (`×<score>` badge in `AttentionsView.swift:165-168`) and refreshing sample build links and host distribution in place instead of opening duplicate cards.
   - **Action on human approval:** Proposes `proposed_work_kind = "investigation"` (`tools/boss/docs/investigations/...`) for repo-diagnosable classes (`check_wall_timeout:lint/rust`, `linux_rustc_oom`, `host_setup_bazel_lock`), so the repo owner can one-click dispatch a read-only diagnostic writeup without ever letting an unattended worker mutate `.buildkite/` or host scripts.
3. **Per-PR auto-retry integration (`boss-ci-log-reader/src/transient.rs`):**
   - Promote `remote_exec_exit_34`, `host_setup_*`, `mac_volume_stall`, and `linux_rustc_oom` ahead of `LOADING_TERMINATOR` / `FAILED: Build did NOT complete` in `transient::classify_job` (`tools/boss/engine/ci-log-reader/src/transient.rs:278-344`), so `mono#3242`'s per-head retry budget (`TRANSIENT_RETRY_BUDGET_PER_HEAD = 2`) retries transient infra blips on PRs instead of spawning wasted CI-fix code revisions.

---

## 5. Visibility: macOS app `CI Health` window

Consistent with `Window("Token Usage", id: "token-usage")` (`BossMacApp.swift:199-203`, `TokenUsageWindow.swift:5-150`) and `Window("Metrics", id: "metrics")` (`BossMacApp.swift:193-197`), surface flakiness in a singleton secondary window **`Window("CI Health", id: "ci-health")`** toggled from **`Window ▸ CI Health` (`⌘⇧I`)**—a shortcut currently unused across `app-macos/Sources/`.

### Thin-client contract and RPC pair

Following `../designs/token-usage-window.md` ("the app never adds, divides or compares two counts") and `../designs/cut-per-change-file-fan-out-in-the-boss-codebase.md`:

- **`FrontendRequest::GetCiFlakinessRows(CiFlakinessRowsRequest)` (`AdmissionLane::Bulk`):** Returns pre-computed target -> test-case tree rows, per-row rates (`failed_both_rate_bps`, `pass_on_retry_rate_bps`), `uncached_runs`, `distinct_branches`, `queue_ejections`, `host_breakdown` (`macos-remote` vs `linux-remote` + top `worker_host`), cluster lifecycle status, linked `active_task_id` / `short_id` / `pr_url`, sample builds, and chronic `infra_classes` summary for the selected window (`24h | 7d | 30d | Custom`) and host/status filters.
- **`FrontendRequest::GetCiFlakinessSeries(CiFlakinessSeriesRequest)` (`AdmissionLane::Bulk`):** Returns bucketed time-series points (hourly for `24h`, daily for `7d`/`30d`) containing:
  1. Merge-queue ejections stacked by cause (`test_flake`, `infra_failure`, `real_break`);
  2. Overall uncached `failed_both` and `pass_on_retry` rates splitable by `host_class` or `step_key`;
  3. Active vs resolved flake-chore counts.

### Three-tab window layout and cross-links

1. **Top Flaky Tests tab:** Hierarchical SwiftUI `Table` (target expandable to test cases) sorted by `Queue Ejections` or `Failed Both` by default, paired with a right-hand detail inspector showing sample Buildkite links, failure excerpt, host skew bar, linked chore card (`Open in Work Navigator`), and non-modal inline actions (`File Fix Chore` when `Watching`, `Reset Baseline` when manually resolved—obeying `tools/boss/app-macos/AGENTS.md`'s ban on report-only modal alerts).
2. **Trends & Queue Ejections tab (`import Charts`):**
   - Primary chart: stacked bar chart of **Merge-Queue Ejections by Cause** with a summary callout (`"X of Y ejections (Z%) from flakes/infra in last 7d"`—the live counterpart to the Dec 1 137/153 baseline).
   - Secondary chart: uncached flake rate over time (`failed_both` % and `pass_on_retry` %), toggleable by `host_class` (`macOS` vs `Linux`) and `step_key` (`bazel-build-test` vs `mac-app-build`).
3. **Infrastructure Classes tab:** Table of `infra_class` buckets showing failed jobs, queue ejections caused, top affected hosts (`anaplian`, `zoologist-1`, etc.), live `EngineHealthBanner` state, and link to any open `AttentionGroup` or `investigation` task.
4. **Cross-surface jumps & capture testability:** Clicking an active CI `EngineHealthBanner` or an `"Open in CI Health"` link on a `ci-flake-detector:*` chore opens and focuses `Window("CI Health", id: "ci-health")` (mirroring `openWorkItemInTokenUsage` in `ChatViewModel+TokenUsage.swift:184-196`). Add deterministic fixture scenes under `--capture-ci-health` (`BossCapture.swift`) for headless PNG verification.

---

## 6. Coverage gaps: `mac-app-build`, Swift XCTest cases, timeouts, and `mono-integrity`

Closing the `mac-app-build` gap requires more than adding `--flaky_test_attempts=2` to `mac-app-build.sh`. Inspection revealed five coupled pieces:

1. **Single `--keep_going` test invocation + BEP + `report-flaky-tests.py` in `.buildkite/steps/mac-app-build.sh:30-38`:**
   - Today `mac-app-build.sh` runs two separate `bazel_verify_only test` commands without `--keep_going`; if `BossTestsShard1` fails, `//tools/boss/installer/...` never runs and a second `report-flaky-tests.py` invocation would overwrite the first `flaky-tests.json`.
   - Combine both target patterns into one command matching `bazel-build-test.sh:40-57`:
     ```sh
     bazel_verify_only test --flaky_test_attempts=2 \
       --remote_download_regex='.*testlogs/.*\.(log|xml)$' \
       --build_event_json_file="${report_dir}/events.json" \
       --nobuild_event_json_file_path_conversion \
       --test_output=errors --keep_going \
       -- //tools/boss/app-macos/... //tools/boss/installer/... || test_status=$?
     ```
   - Keeping `-- //tools/boss/app-macos/... //tools/boss/installer/...` on a `bazel_verify_only ` line satisfies `test_rule_covers_the_targets_the_step_builds` in `.buildkite/steps/tests/mac_app_build_decision_test.py:599-606`.
2. **Paired pipeline YAML and verification manifest updates (enforced by tests):**
   - Add `bazel-testlogs/**/test.log` and `bazel-testlogs/**/test.xml` to `artifact_paths` in **both** `.buildkite/pipeline.yml:88-90` and `.buildkite/pipeline-mac-app-build.yml:29-30`—`test_uploaded_step_is_the_static_step_under_another_key` (`mac_app_build_decision_test.py:554-558`) fails if those two step blocks diverge by a single line.
   - Update `BOSS_CI_VERIFICATION.json:2-18` (`mono/mac-app-build`) and `.buildkite/REQUIRED_CHECKS.md:41-60` in the same PR.
3. **XCTest and Swift Testing log parsing in `report-flaky-tests.py` (preserving Bazel test cache keys):**
   - Because `tools/test-sandbox/macos_direct_test_runner.template.sh:40-41` runs `xctest` directly without writing `XML_OUTPUT_FILE`, Bazel's fallback `test.xml` names only the shard runner (`tools/boss/app-macos/BossTestsShard1`).
   - Do **not** modify `macos_direct_test_runner.template.sh` (which would invalidate every cached `macos_unit_test` action). Instead, add XCTest (`^Test Case '-\[(\S+)\s+(\S+)\]' failed` and `^Test Case '(\S+\.\S+)' failed`) and Swift Testing (`^[✘✗] Test (?:"([^"]+)"|(\S+)).* failed`) log regexes alongside `LIBTEST_FAILURE` in `report-flaky-tests.py:35-42`.
4. **Timeout test-case extraction (`TIMEOUT` targets):**
   - When a Rust test hangs, `libtest` prints `test <name> has been running for over 60 seconds` (never `... FAILED`), and on macOS `tools/test-sandbox/capture_stacks.py` (`tools/test-sandbox/README.md:138-148`) writes sampled thread names to `test.log`. Parsing both patterns in `report-flaky-tests.py` attributes target-level timeouts in `engine_lib_test` and `work_db_test` to specific hung test functions.
5. **Per-job disambiguation and `mono-integrity` baseline:**
   - Stamp `step_key`, `job_id`, `agent_name`, `os_type`, and `remote_execution` into `flaky-tests.json` v2, and upload under `ci-test-report-${BUILDKITE_STEP_KEY:-step}.json` (or iterate per-job artifacts via Buildkite's build-artifacts list) so `bazel-build-test` and `mac-app-build` reports in the same build never collide.
   - Wire `--build_event_json_file` + `report-flaky-tests.py` into `.buildkite/steps/integrity-bazel.sh:36` so the 30-minute `mono-integrity` schedule supplies continuous `main`-branch uncached denominators on macOS.

---

## Component breakdown and implementation ordering

Each slice is sized well below the 30-file `change/file-count` limit (`CHECKS.yaml:73-78`) and ordered so observation and threshold validation precede autonomous chore creation:

| Order | Deliverable slice | Scope & key touchpoints | Est. files | Depends on |
| --- | --- | --- | --- | --- |
| **1** | **CI report v2 + `mac-app-build` retry & Swift/timeout case extraction** | Extend `.buildkite/steps/report-flaky-tests.py` (`schema_version: 2`, `FAILED`/`TIMEOUT` targets, `executed_targets`, XCTest/Swift Testing + timeout log parsers, agent/OS metadata); update `mac-app-build.sh`, `pipeline.yml`, `pipeline-mac-app-build.yml`, `BOSS_CI_VERIFICATION.json`, `REQUIRED_CHECKS.md`, `integrity-bazel.sh`, and `.buildkite/steps/tests/flaky_report_test.py`. | ~9 | None |
| **2** | **`boss-ci-log-reader` build/artifact client & infra classifier expansion** | Add `list_pipeline_builds` and artifact listing/download via `bk api` in `tools/boss/engine/ci-log-reader/src/lib.rs`; promote `Exit 34`, `ci-env.sh` host setup, Mac volume stalls, Linux `rustc` OOM, and `checkleft` clippy wall timeouts ahead of `LOADING_TERMINATOR` in `transient.rs`. | ~6 | None *(parallel with 1 & 3)* |
| **3** | **`work-db` flakiness schema, ejection persistence, and read-budget tests** | UTC migration `YYYYMMDD_HHMM_ci_flakiness_tables` (`legacy_version: None`) in `tools/boss/engine/work-db/src/schema_migration_registry.rs` + `schema_init.rs`; CRUD/rollup queries, `merge_poller` ejection recording, 60-day retention pruner, and `sweep_read_budget_tests.rs` registration (`< 500` pages). | ~12 | None *(parallel with 1 & 2)* |
| **4** | **`boss-ci-flakiness` evaluator crate & observe-only `ci_health_sweep`** | New pure crate `tools/boss/engine/ci-flakiness` (window rates, `branch_key` normalization, `broken_main` vs `flaky` vs `host_contention`, module/signature clustering, T1/T2/T3 thresholds); wire 180s `ci_health_sweep` in `engine/core` + `engine/app/src/app/server.rs` with `ci_flake_auto_file` defaulting **off** (ships inert for live burn-in). | ~15 | 1, 2, 3 |
| **5** | **Engine read RPCs (`GetCiFlakinessRows` / `GetCiFlakinessSeries`) + CLI** | Wire shapes in `protocol/src/wire.rs` + `events.rs`, `request_contract.rs` (`AdmissionLane::Bulk`), handlers in `engine/app`, and `boss ci flakiness` CLI subcommands so burn-in results can be inspected immediately. | ~13 | 4 |
| **6** | **Automatic chore filing, infra alert routing, and anti-band-aid check** | Turn on cluster-to-chore filing behind `ci_flake_auto_file` (routing to `automation_pool`, evidence brief, 3-way dedupe, ancestry-aware regression tracking, 3-open / 4-per-24h / 250M-token / storm caps); wire acute `EngineHealthIssue` + chronic `AttentionGroup` infra routing; add `CHECKS.yaml` ban on `flaky = True` in `BUILD` files. | ~15 | 4 *(parallel with 5)* |
| **7** | **macOS app `Window ▸ CI Health` (`⌘⇧I`) + headless capture** | `CiHealthWindow.swift` (Top Flaky Tests table + inspector, Swift Charts Trends & Queue Ejections tab, Infrastructure Classes tab), `BossMacApp.swift` command, `EngineClient` parsers, cross-surface jumps, and `--capture-ci-health` fixture scenes. | ~15 | 5 |
| **8** *(optional)* | **Known-flake short-circuit in per-PR `ci_watch`** | When a PR's sole failing check is a single known active `ci_flake_clusters` test case whose package inputs the PR did not touch, auto-retry the Buildkite job via `retry_buildkite_job` without charging `tasks.ci_attempt_budget`. | ~6 | 6 (after precision burn-in) |

---

## Open decisions for the repo owner

1. **Threshold and cap defaults:** Confirm the recommended 7-day thresholds (**T1:** `>= 3` `failed_both` & `>= 0.5%` across `>= 2` branches; **T2:** `>= 2` merge-queue ejections across `>= 2` PRs; **T3:** `>= 5` `pass_on_retry` & `>= 2.0%` across `>= 3` branches) and guardrails (`3` concurrent open chores, `4` filings/24h, `250M` net-equivalent tokens/24h), or adjust sensitivity before Slice 6 enables auto-filing.
2. **Chronic infrastructure action policy:** Confirm that chronic repo-diagnosable infra classes (such as the 92 Mac-bound `lint/rust` clippy timeouts and 13 Linux `rustc` OOMs) should file an operator-approved `AttentionGroup` proposal (`One-click -> Investigation doc`) rather than automatically dispatching an `investigation` worker with no human click.
3. **`mono-integrity` retry count:** When Slice 1 adds BEP + `report-flaky-tests.py` to `integrity-bazel.sh`, should `mono-integrity` stay at `--flaky_test_attempts=1` (keeping the 30-minute integrity build an unmasked red/green thermometer on `main`) or switch to `--flaky_test_attempts=2` (matching `bazel-build-test` so every integrity flake immediately proves `pass_on_retry` nondeterminism)? Recommended default: keep `--flaky_test_attempts=1`.
4. **Merge policy for auto-filed flake-fix PRs:** Confirm that flake-fix chores follow the existing `automations` rule (pre-merge automated review runs, human clicks Merge; never auto-enqueued into the merge queue).
5. **Known-flake short-circuit in `ci_watch` (Slice 8):** Decide whether to schedule Slice 8 once Slice 6 is live so unrelated PRs stop spending their 3-attempt CI-fix budget on already-tracked `main` flakes, or keep per-PR `ci_watch` strictly independent.
