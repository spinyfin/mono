# Flaky tests: catch risky patterns in review, check new tests after merge, and repair

- **Date:** 2026-12-30
- **Status:** Proposed design for review; changes no runtime or CI behavior
- **Project:** Flaky tests: catch risky patterns in review, check new tests after merge, and repair
- **Source baseline:** `4eef1361` on `main`; live Buildkite and GitHub window: `2026-12-23T19:00Z` to `2026-12-30T19:00Z`
- **Related:** [earlier CI flakiness investigation (`mono#4088`)](https://github.com/spinyfin/mono/pull/4088), [Merge Manager design (`mono#5683`)](https://github.com/spinyfin/mono/pull/5683), [changed-test PR retry gate (`mono#5491`)](https://github.com/spinyfin/mono/pull/5491), [durable flaky-test CI repair (`mono#5620`)](https://github.com/spinyfin/mono/pull/5620), [required CI checks](../../../../.buildkite/REQUIRED_CHECKS.md), [test sandbox and `--test_filter`](../../../test-sandbox/README.md), [remote execution priority](../../../../.buildkite/README.md)

Developers and automated workers in `spinyfin/mono` lose merge-queue slots and pull-request builds to intermittent test failures, while target-level pre-merge blocks on large shared test binaries punish unrelated pull requests for pre-existing races. This design pairs runtime-flagged named-pattern checks in pull-request review with a strictly lowest-priority post-merge Buildkite runner that repeatedly exercises new, modified, and repaired test cases during idle fleet windows, feeding a Boss engine sweep that files bounded root-cause repairs ranked by CI harm. When implemented, fewer merges and pull-request builds fail from flaky tests while pull-request CI and merging get no slower or harder.

## Scope vs. the ask

1. **What was asked** — Project goal: _"Fewer builds and merges fail because of flaky tests, without making merging slower or harder."_ Project brief and repo-owner direction (2026-12-30):
   - _"Reduce flaky tests through review, checks after merging, and repair, without adding cost or friction before merge."_
   - _"New flaky tests may land. No expensive repeated runs or high-load runs as a gate before merge."_
   - _"Reviewers look for patterns that often cause flakiness and push back on them."_
   - _"After merge, lower-priority automation checks new tests for flakiness when there is spare capacity."_ (Elaborated in the task brief as: _"Pick up tests added or changed by merged PRs and run them repeatedly, including under load where past flakes needed it."_)
   - _"Do not skew the trade-off so far that merging becomes much more painful."_
   - _"This is separate from the work on how changes are landed. It must be useful whichever merge queue is used."_

2. **What this design solves** — Delivers a three-stage loop across eight focused, single-capability PRs: (a) runtime-flagged named-pattern PR review guidance (`pr_review_flaky_test_patterns`) and one non-blocking `checkleft` warning on test environment mutation (`test/no-unisolated-env-mutation`); (b) an hourly lowest-priority Buildkite pipeline (`priority: -10`, NativeLink `--remote_execution_priority=-10`) that runs 20 fresh repetitions (`15` isolated case runs + `5` intra-binary sibling-thread runs, omitting synthetic host CPU burners per Decision S3) of newly added, modified, and recently repaired test cases across Linux and macOS during idle fleet windows; and (c) structured Linux/macOS failure artifacts ingested across `main`, merge-queue, PR, and post-merge builds by a modular `boss-flake-ranker` crate and Boss engine sweep that separates flakes from infrastructure faults and deterministic breaks, ranks confirmed flakes by harm, files capped deduplicated root-cause repair chores, and verifies resolution from accumulated fresh post-merge runs plus 7 days of real busy-CI Git ancestry.

3. **Scope changes** —
   1. **Decision S1 (demote `flaky_test_gate.py` from a blocking PR check to a direct-test-diff non-blocking warning annotation and `changed_in_branch` tag; recommended for owner approval).** Modifying `flaky_test_gate.py` changes an existing pre-merge CI behavior introduced in [`mono#5491`](https://github.com/spinyfin/mono/pull/5491). Live measurement across its entire 7-day production lifetime (`2026-12-23T21:56Z` to `2026-12-30T19:00Z`) shows it failed 22 PR builds across 17 branches, with at least 12 of 22 (54.5%) caused by unrelated pre-existing flakes inside shared crate targets (`app_test`, `engine_lib_jj_046_test`, `driver_test`, `completion_merge_jj_046_test`, `host-execution_test`) rather than tests the PR touched. Demoting it to a warning (`CI_FLAKY_TEST_GATE_MODE=warn`), dropping whole-crate `CODE_ATTRIBUTES` expansion and sticky GitHub commit statuses, and ingesting PR `flaky-tests.json` artifacts in Row 6 removes pre-merge collateral blocks while preserving direct-test-diff retry attribution for repair ranking. Entry 2 is isolated so rejecting or deferring Decision S1 leaves the rest of the plan untouched.
   2. **Decision S2 (create one low-priority Buildkite pipeline `flunge/mono-flake-check` running `.buildkite/pipeline-flake-check.yml` hourly with a two-scope read-only Buildkite token secret, plus `CI_REMOTE_PRIORITY_POST_MERGE_FLAKE_CHECK=-10` in `.buildkite/steps/remote-execution.sh`).** A dedicated Buildkite pipeline is required rather than adding a schedule to `flunge/mono` because `flunge/mono` scheduled `main` builds are reserved for `boss-release-decide` and post GitHub commit statuses on `main`; isolating post-merge flake checks in `mono-flake-check` guarantees zero commit-status collision on `main` and gives an instant pipeline-level off-switch (`MONO_POST_MERGE_FLAKE_CHECK_ENABLED=0`).
   3. **Decision S3 (narrow post-merge "under load" checking to intra-binary multi-thread sibling contention plus `--jobs=4`/`8` concurrent sandbox execution, omitting synthetic host CPU/I/O saturation on the shared NativeLink workers; recommended for owner approval).** Eleven of 47 audited historical flake fixes (`23.4%`) depended on busy-host CPU or I/O scheduling delay to fail, **but** NativeLink's workers (`tools/remote-execution/nativelink/worker-macos.json5:98-115` and `headcrash-worker/worker.json5:70-85`) treat `cpu_count` purely as a scheduler slot count with **no OS `cpuset`, `CPUQuota`, or Mach CPU partition** in `linux_remote_action_sandbox.sh` or `hermetic_test_wrapper.sh`. Spawning synthetic CPU/disk burners inside a remote action therefore steals CPU and memory bandwidth directly from co-resident merge-queue, PR, and Boss-worker actions on the same host (risking the 16 GB Mac worker keepalive stalls documented in `hub.json5:230` and violating `AGENTS.md`'s rule against busy loops and stress tools on shared machines), while adding a load hook to `hermetic_test_wrapper.sh` or `--test_env` would re-key test action caches. Instead, load-sensitive `< 1s` deadlines and sleeps are caught pre-merge by `R1`/`R2` review checks and post-merge by Row 6's ingestion of real busy daytime CI builds (`main`, merge-queue, and PR `flaky-tests.json` artifacts), and repaired tests must survive 7 full days of real busy-CI traffic before resolving.

4. **Not delivered** — Synthetic CPU, memory, or disk load generation on the shared NativeLink workers during post-merge checks (narrowed by Decision S3 above unless an isolated dedicated stress worker with cgroup CPU pinning is provisioned later); any pre-merge `--runs_per_test` repetition, stress run, or new blocking pre-merge check or lint (excluded by owner direction); changes to merge-queue admission or landing mechanics (owned by [`mono#5683`](https://github.com/spinyfin/mono/pull/5683)); automatic test quarantine, `#[ignore]`, `flaky = True`, or extra test retries (forbidden as non-fixes); and unrequested surfaces from [`mono#4088`](https://github.com/spinyfin/mono/pull/4088) (all-branch passing-case denominator ingestion, 30-day historical backfill, a 100M-token reservation ledger, and a `Window -> CI Health` macOS UI).

## Goals

- **Catch high-risk flakiness patterns during ordinary PR review** with named rules tied to changed test lines, existing repository test helpers, explicit acceptable-idiom exclusions (~8% measured PR hit rate), and a runtime engine off-switch (`pr_review_flaky_test_patterns`), adding zero pre-merge test runs and zero new blocking pre-merge lints.
- **Proactively detect newly landed flaky tests on both Linux and macOS** after merge using only spare Buildkite and NativeLink capacity, strictly below merge builds, `main` builds, PR CI, and agents' own builds, without starving Buildkite agent pools, disturbing co-resident worker actions, or triggering the remote hub's 240-second priority-bypass promotion.
- **Repair the flakes that cause real harm** by combining post-merge findings with `main`, merge-queue, and PR flake artifacts across any landing system (GitHub Merge Queue, Trunk Merge Queue, or Merge Manager), ranking strictly by harm (`failed_checks` merge-queue removals first, then failed PR builds, then pass-on-retry and post-merge detections), filing bounded deduplicated root-cause repair chores, and verifying from accumulated fresh post-merge runs plus 7 days of real busy-CI Git ancestry that merged fixes stay clean.
- **Preserve runtime control** via five independent, zero-commit runtime off-switches: `pr_review_flaky_test_patterns` (PR review guidance), `CI_FLAKY_TEST_GATE_MODE` (branch retry warning), `MONO_POST_MERGE_FLAKE_CHECK_ENABLED` (post-merge Buildkite runner), `flake_observation_sweep` (Boss artifact ingestion), and `flake_repair_filing` (automatic repair task creation).
- **Meet a flake-isolated outcome bar against the current baseline:** over a rolling 14-day post-rollout window compared against the `2026-12-23..2026-12-30` baseline below, reduce **confirmed flake-caused `failed_checks` merge-queue removals per 100 merged PRs** (baseline: **`4.93` per 100 merged PRs** [`17 / 345`]) and **flake-caused non-gate failed PR builds per 100 PR builds** (baseline: **`~2.3` per 100 PR builds**, keeping the `1.90` per 100 `flaky_test_gate.py` failures separate so demoting the gate does not count as success), while keeping p50/p90 PR `bazel-build-test` duration (`9.7m` / `37.3m`) and final merge-queue wait (`17.1m` / `85.8m`) no worse.

## Non-goals

- Adding repeated test runs, CPU/load generators, or new blocking required checks or `severity: error` lints before merge.
- Running synthetic CPU/disk burn loops inside shared NativeLink remote workers that lack per-action OS CPU partitioning (Decision S3).
- Replacing or redesigning how ready PRs land onto `main` (`gh-readonly-queue/*`, `trunk-merge/*`, or `main-pending`).
- Hiding flaky tests via additional retries (`--flaky_test_attempts > 2`), `flaky = True` Bazel tags, `#[ignore]`, `XCTSkip`, test deletion, weakened assertions, or inflated arbitrary sleeps/timeouts.
- Building a standalone macOS CI analytics window, new Boss frontend RPCs, or passing-test inventory ingestion across green builds.
- Automatically dispatching workers to mutate production Linux/Mac Buildkite agent hosts or NativeLink services on infrastructure failures (remote-execution Exit 34, agent loss, disk full).

## Current baseline and evidence

All figures below were measured directly on `2026-12-30` from `main` (`96e890b9` / `4eef1361`) and read-only queries against Buildkite (`flunge/mono` and `flunge/mono-integrity`) and GitHub (`spinyfin/mono`) covering the 7-day window **`2026-12-23T19:00:00Z` to `2026-12-30T19:00:00Z`**. The December 1 figures from [`mono#4088`](https://github.com/spinyfin/mono/pull/4088) predate remote Linux test execution, remote priority levels, and `flaky_test_gate.py`, and are not used as current baselines.

### 1. Live 7-day Buildkite and merge-queue baseline, isolating flakes from breaks and infrastructure

**Classification method used for baseline isolation:** Every failed merge-queue build (`n = 56` of `507` MQ builds) and a deterministic `1-in-3` chronological audit of non-gate failed PR builds (`n = 82` of `244` non-gate failed PR builds; the `22` `flaky_test_gate.py` blocks are reported in their own category) had its Buildkite annotations and raw `bk job log` (ANSI-stripped) classified in strict order:

1. _Infrastructure:_ `ci-remote-execution-*` watchdog/probe annotations, `(Exit 34): UNAVAILABLE`, worker loss, `ENOSPC`, tag-fetch failure, or Buildkite agent loss/timeout (`exit_status` `-1`, `143`, `137`, `timed_out`) with no concrete test target failure.
2. _Deterministic compile, Clippy, or `checks`:_ `[bazel-build] build/Clippy FAILED`, `manual-target Clippy FAILED`, failure before `--- [bazel-test] testing` / `testing macOS app`, or `checks` step failure.
3. _Test-phase failures (`//pkg:target FAILED|TIMEOUT`):_ Cross-checked against each PR's changed file list (`gh pr view --json files`) and 7-day target recurrence. A test-phase failure is counted as **flake-caused** when the failing target passed on `main` and either failed outside any package modified by the PR or belonged to the confirmed multi-branch recurring flake set (`>= 2` distinct failing PR lineages or `bazel-flaky-*` retry witnesses in the 7-day window); it is counted as a **deterministic test break** when the PR modified that target's package and no cross-branch flake witness existed (such as PR `#5656` breaking `//tools/boss/engine/client-grpc:method_policy_coverage_test` across 3 queued prefix builds `42205`, `42206`, `42212`).
4. _Unclassified (explicitly separated):_ Jobs exiting without a target summary (`2` MQ builds, `1 / 82` sampled PR builds), GitHub `failed_checks` queue removals without a matching terminal Buildkite failure within 5 minutes (`11 / 40` removals, e.g., cancelled queue prefixes after a group failure), and pre-PR first-push branch test failures lacking GitHub PR file metadata (`15 / 82` sampled non-gate PR failures).

| Baseline measure (`2026-12-23T19:00Z` – `2026-12-30T19:00Z`)                                                                                                |                                  Total 7-day count | Normalized rate                                                                                                   | Isolated breakdown (flakes vs. breaks vs. infra vs. unclassified)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------: | ----------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Merged pull requests & queue latency**                                                                                                                    |                      **345 merges** (`49.3 / day`) | **17.1m p50** / **85.8m p90** final MQ wait (`n = 343`)                                                           | End-to-end PR creation-to-merge p50 is `302.1m`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| **GitHub `failed_checks` merge-queue removals** _(single removal metric used throughout this design; excludes `25 merge_conflict` and `2 manual` removals)_ |                    **40 removals** (across 35 PRs) | **11.59 per 100 merged PRs** (**`4.93` flake-caused per 100 merged PRs**)                                         | • **Confirmed flake-caused:** **17 / 40** (**`4.93` per 100 merged PRs**, `42.5%`)<br>• **Deterministic break:** **10 / 40** (`2.90` per 100 merged PRs, `25.0%`)<br>• **Infrastructure:** **2 / 40** (`0.58` per 100 merged PRs, `5.0%`)<br>• **Unclassified:** **11 / 40** (`3.19` per 100 merged PRs, `27.5%`)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| **Failed merge-queue builds (`flunge/mono`, `507` total: `353` passed, `56` failed, `98` canceled)**                                                        |                               **56 failed builds** | **11.05 per 100 MQ builds** (**`3.94` flake-caused per 100 MQ builds**)                                           | • **Confirmed flake-caused:** **20 / 56** (**`3.94` per 100 MQ builds**, `35.7%` — including **10 / 10** `mac-app-build`-only failures on `AppIdleTests`, `BossTestsCoordinatorChatThreadFilter`, `BossTestsLargeMessageRender`, `BossTestsNavigatorPerformanceAttention`, `BossTestsShard4/5`, plus `probe_progress_test` [4], `worker_pane_lifecycle_test`, `fixture_boundaries_test`, `host-execution_test`, `service_test`, `codex_handoff_transport_test`, and `azure_spot_vm_lifecycle_test`)<br>• **Deterministic break:** **31 / 56** (`6.11` per 100 MQ builds: `28` compile/Clippy/`checks` + `3` PR `#5656` batch test breaks)<br>• **Infrastructure:** **3 / 56** (`0.59` per 100 MQ builds)<br>• **Unclassified:** **2 / 56** (`0.39` per 100 MQ builds: twin builds `40788`/`40789`) |
| **Failed PR/branch builds (`1,160` total: `884` passed, `266` failed, `10` canceled)**                                                                      | **266 failed builds** (`22` gate + `244` non-gate) | **22.93 per 100 PR builds** (**`~2.3` non-gate flake-caused** + **`1.90` `flaky_test_gate` reported separately**) | • **`flaky_test_gate.py` blocks (separate):** **22 / 266** (**`1.90` per 100 PR builds**)<br>• **Non-gate failures (`244` builds, `21.03` per 100 PR builds; `1-in-3` audit `n = 82`):**<br> – **Confirmed flake-caused:** `9 / 82` (**`~2.3` per 100 PR builds**, ~`27` builds/week: `2` outside touched packages + `7` on multi-PR recurring flake targets)<br> – **Compile / Clippy / `checks`:** `39 / 82` (`~10.0` per 100 PR builds)<br> – **PR-local deterministic test break:** `15 / 82` (`~3.8` per 100 PR builds)<br> – **Infrastructure:** `3 / 82` (`~0.8` per 100 PR builds)<br> – **Unclassified (pre-PR branches without PR metadata `15/82` + targetless `1/82`):** `16 / 82` (`~4.1` per 100 PR builds)                                                                          |
| **Passing step durations**                                                                                                                                  | `931` PR / `365` MQ Linux; `970` PR / `400` MQ Mac | PR `bazel-build-test`: **9.7m p50** / **37.3m p90**<br>PR `mac-app-build`: **5.3m p50** / **18.9m p90**           | MQ `bazel-build-test`: `12.0m` p50 / `27.3m` p90; MQ `mac-app-build`: `5.7m` p50 / `12.7m` p90.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| **Builds passing only on retry (`bazel-flaky-*`)**                                                                                                          |    **209 builds** (`1,963` ran `bazel-build-test`) | **10.65 per 100 `bazel-build-test` builds**                                                                       | **127 PR/branch** (`60.8%`), **63 MQ** (`30.1%`), **19 `main`** (`9.1%`). Top targets: `host-execution_test` (30), `driver_test` (30), `completion_merge*_test` (42, fixed in `mono#5663`), `app_test` (20), `proposal_questions_test` (20, fixed in `mono#5599`), `service_test` (15), `probe_progress_test` (12), `engine_lib_jj_046_test` (12), `boss*_test` (9).                                                                                                                                                                                                                                                                                                                                                                                                                               |

### 2. Measured impact of `flaky_test_gate.py` (100% of production lifetime)

[`mono#5491`](https://github.com/spinyfin/mono/pull/5491) landed at `2026-12-23T21:56:46Z` (followed by [`mono#5508`](https://github.com/spinyfin/mono/pull/5508) at `23:23:00Z`), after [`mono#5381`](https://github.com/spinyfin/mono/pull/5381) added `azure_spot_vm_lifecycle_test` which passed on retry on its PR and failed both attempts in MQ Build `40695`. Across its entire 7-day production lifetime (`1,160` PR/branch builds):

- `flaky_test_gate.py` annotated **23 builds** across **17 branches**: `1` gate `git fetch` timeout (`Build 41150` on [`mono#5520`](https://github.com/spinyfin/mono/pull/5520), fixed in [`mono#5606`](https://github.com/spinyfin/mono/pull/5606)) and **22 failed PR builds** (`8.3%` of all failed PR builds).
- **54.5% confirmed false blame on shared crate targets:** Because `flaky_test_gate.py` traverses `CODE_ATTRIBUTES = ('crate', 'binary')` (`.buildkite/steps/flaky_test_gate.py:74,264`), editing any `.rs` file in `engine/app`, `engine/core`, `engine/driver`, or `engine/host-execution` marks all tests in `app_test`, `engine_lib_test`, `driver_test`, or `host-execution_test` as "added or changed by this PR." In **12 of the 22 failed builds (54.5%)** (`40923` on [`mono#5487`](https://github.com/spinyfin/mono/pull/5487), `40951`/`40975` on [`mono#5496`](https://github.com/spinyfin/mono/pull/5496), `41301` on [`mono#5578`](https://github.com/spinyfin/mono/pull/5578), `41409`/`41424` on [`mono#5592`](https://github.com/spinyfin/mono/pull/5592), `41770` on [`mono#5629`](https://github.com/spinyfin/mono/pull/5629), `42299`, `42887` on [`mono#5764`](https://github.com/spinyfin/mono/pull/5764), `43149`, and `43193`/`43197` on [`mono#3381`](https://github.com/spinyfin/mono/pull/3381)), the PR never touched the failing test file or module.
- **Induced collateral edits and bandaid sleeps:** Because the gate writes a sticky `flaky-changed-test: <target>` failure status and [`mono#5620`](https://github.com/spinyfin/mono/pull/5620) (`ci_retry_requires_repair`) refuses retries and dispatches a CI-fix worker on the blocked PR, unrelated feature PRs were forced to edit foreign tests just to merge: [`mono#5640`](https://github.com/spinyfin/mono/pull/5640) added `"Retry transient spawn failures in the cancelled bookmark creation test"`, and [`mono#5559`](https://github.com/spinyfin/mono/pull/5559) added `"Wait for hung-wait probe events with sleep instead of yield"`.

### 3. Recurring root causes across 47 merged flaky-test fixes (and which ones needed host load)

Auditing `ancestors(main)` from June through December 2026 (excluding 13 CI/runner machinery PRs and 5 pure 60-second shard-split PRs) yields **47 verified merged flaky-test fix PRs**, each classified from its diff:

| Root-cause category                                                                                           | Merged fix PRs |     Share | Verified examples on `main`                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| ------------------------------------------------------------------------------------------------------------- | -------------: | --------: | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **1. Fixed sleeps, uncoordinated async/subprocess spawns, short deadlines, and macOS UI layout/scroll races** |         **17** | **36.2%** | [`mono#5757`](https://github.com/spinyfin/mono/pull/5757), [`mono#5663`](https://github.com/spinyfin/mono/pull/5663), [`mono#5599`](https://github.com/spinyfin/mono/pull/5599), [`mono#5589`](https://github.com/spinyfin/mono/pull/5589), [`mono#5581`](https://github.com/spinyfin/mono/pull/5581), [`mono#5537`](https://github.com/spinyfin/mono/pull/5537), [`mono#5468`](https://github.com/spinyfin/mono/pull/5468), [`mono#5449`](https://github.com/spinyfin/mono/pull/5449), [`mono#5267`](https://github.com/spinyfin/mono/pull/5267), [`mono#4916`](https://github.com/spinyfin/mono/pull/4916), [`mono#4505`](https://github.com/spinyfin/mono/pull/4505), [`mono#4504`](https://github.com/spinyfin/mono/pull/4504), [`mono#3841`](https://github.com/spinyfin/mono/pull/3841), [`mono#3785`](https://github.com/spinyfin/mono/pull/3785), [`mono#3743`](https://github.com/spinyfin/mono/pull/3743), [`mono#3285`](https://github.com/spinyfin/mono/pull/3285), [`mono#3057`](https://github.com/spinyfin/mono/pull/3057) |
| **2. Shared process environment (`set_var`/`remove_var`), globals, inherited FDs/children, and shared paths** |         **13** | **27.7%** | [`mono#5582`](https://github.com/spinyfin/mono/pull/5582), [`mono#5348`](https://github.com/spinyfin/mono/pull/5348), [`mono#5207`](https://github.com/spinyfin/mono/pull/5207), [`mono#4605`](https://github.com/spinyfin/mono/pull/4605), [`mono#4111`](https://github.com/spinyfin/mono/pull/4111), [`mono#4043`](https://github.com/spinyfin/mono/pull/4043), [`mono#3716`](https://github.com/spinyfin/mono/pull/3716), [`mono#2858`](https://github.com/spinyfin/mono/pull/2858), [`mono#2386`](https://github.com/spinyfin/mono/pull/2386), [`mono#2297`](https://github.com/spinyfin/mono/pull/2297), [`mono#1503`](https://github.com/spinyfin/mono/pull/1503), [`mono#1500`](https://github.com/spinyfin/mono/pull/1500), [`mono#1481`](https://github.com/spinyfin/mono/pull/1481)                                                                                                                                                                                                                                             |
| **3. Live wall-clock assertions, second-boundary timestamps, and real/virtual clock expiry races**            |          **7** | **14.9%** | [`mono#4833`](https://github.com/spinyfin/mono/pull/4833), [`mono#4285`](https://github.com/spinyfin/mono/pull/4285), [`mono#4120`](https://github.com/spinyfin/mono/pull/4120), [`mono#4117`](https://github.com/spinyfin/mono/pull/4117), [`mono#3822`](https://github.com/spinyfin/mono/pull/3822) (with [`mono#3883`](https://github.com/spinyfin/mono/pull/3883)), [`mono#3636`](https://github.com/spinyfin/mono/pull/3636), [`mono#2947`](https://github.com/spinyfin/mono/pull/2947)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| **4. Unix socket `SUN_LEN` / teardown-rebind races and SQLite lock/snapshot contention**                      |          **5** | **10.6%** | [`mono#3509`](https://github.com/spinyfin/mono/pull/3509), [`mono#2435`](https://github.com/spinyfin/mono/pull/2435), [`mono#2264`](https://github.com/spinyfin/mono/pull/2264), [`mono#1772`](https://github.com/spinyfin/mono/pull/1772), [`mono#1569`](https://github.com/spinyfin/mono/pull/1569)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| **5. Unspecified async delivery, scheduler-budget batching, executor-tick, or tie-break ordering**            |          **5** | **10.6%** | [`mono#5591`](https://github.com/spinyfin/mono/pull/5591), [`mono#5186`](https://github.com/spinyfin/mono/pull/5186), [`mono#3626`](https://github.com/spinyfin/mono/pull/3626), [`mono#3227`](https://github.com/spinyfin/mono/pull/3227), [`mono#2376`](https://github.com/spinyfin/mono/pull/2376)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |

**Which historical fixes needed host load vs. intra-binary concurrency or boundary timing:**

- **11 of 47 PRs (`23.4%`) explicitly cited busy-worker CPU, disk, or `dyld` contention in their PR descriptions/commits as what made the race fail in CI while passing locally:** subprocess spawn/readiness racing `< 1s` or startup deadlines (`mono#5589` 0.6s Kiro guard, `mono#5267` capture-service child startup, `mono#3057` 15s `bossctl` cold `dyld`/AMFI startup reaching 27.9s, `mono#5468` and `mono#5449` 10ms HTTP mock timeouts), async/RPC deadlines or wall-clock latency assertions under busy scheduling (`mono#5663` `< 2s` latency, `mono#5599` `< 300ms` latency, `mono#3743` `300–500ms` spoke-adapter RPC deadlines, `mono#4117` 2 MiB socket write vs 1s read), and loaded AppKit/SQLite stalls (`mono#4916` 5.57s cold table mount vs 5s limit, `mono#3509` 61-reader `SQLITE_BUSY` with 0ms busy wait).
- **The other 36 of 47 PRs (`76.6%`) reproduced without host saturation:** intra-binary multi-thread collisions inside one `rust_test` shard or `XCTest` bundle (`13` Category-2 PRs sharing `std::env`, globals, FDs across `fork()`, and `TEST_TMPDIR`, plus `mono#1772`/`mono#1569`/`mono#2264`), second-boundary/calendar straddles (`mono#4833`, `mono#4285`, `mono#2947`, `mono#3822`, `mono#3636`), and unpinned task/frame ordering (`5` Category-5 PRs plus `mono#5757`, `mono#4505`, `mono#4504`, `mono#3841`, `mono#3785`).

## Alternatives considered

### Alternative 1: Pre-merge repeated test execution or retaining `flaky_test_gate.py` as a blocking PR check

- **Approach:** Run changed tests `--runs_per_test=10..20` on every PR before merge, or keep `flaky_test_gate.py` (`mono#5491`) failing PR builds whenever a changed target passes on retry.
- **Why rejected:** Pre-merge `--runs_per_test` violates the 2026-12-30 owner direction and adds priority-`5` load during peak daytime bursts when Linux p99 waits approach `195 s` (`tools/remote-execution/nativelink/hub.json5:332`). Retaining `flaky_test_gate.py` as a blocking gate adds no test runs (`mono#5491`'s premise), **but** in a repository with large crate test binaries (`app_test`, `engine_lib_test`, `driver_test`), target-level crate attribution failed 22 PR builds in 7 days with a >=54.5% collateral rate and pushed blocked feature workers into bandaid `sleep` edits (`mono#5559`). Converting it to a direct-test-diff warning and ingesting PR `flaky-tests.json` artifacts in Boss preserves the signal at zero merge friction.

### Alternative 2: Host the post-merge new-test check as a Boss scheduled automation

- **Approach:** Register a cron row in Boss's `automations` table (`tools/boss/engine/core/src/automation_scheduler.rs`) to lease a local `cube` workspace and run `bazel test --runs_per_test=20`.
- **Why rejected on four checkable grounds:**
  1. **Globally paused by the repo owner:** `METADATA_KEY_AUTOMATION_PAUSED` (`tools/boss/engine/app/src/app/handler_helpers.rs:118`) currently suspends `automation_scheduler::spawn_loop` (`automation_scheduler.rs:380`), blocks `EngineTriageDispatcher::fire` (`automation_triage.rs:118`), and holds `DispatchPool::Automation` tasks at `Queued — automation paused` (`tools/boss/engine/dispatch/src/coordinator/scheduler.rs:1384`). Assuming that pause will lift is ruled out.
  2. **Wrong execution primitive:** Boss scheduled automations dispatch an LLM session (`ExecutionKind::AutomationTriage`, `automation_triage.rs:4`), spending model tokens and a local `cube` workspace lease for deterministic `git diff`, `bazel query`, and `bazel test` execution.
  3. **Incomplete platform fidelity and laptop sleep:** Boss runs on macOS, cannot run Linux-only local targets natively, and pauses whenever the laptop sleeps.
  4. **Established Buildkite precedent:** `flunge/mono-integrity` already runs unattended across Linux and macOS Buildkite agents at zero LLM cost and uploads standard Buildkite artifacts.

### Alternative 3: Ship `mono#4088`'s full 8-PR CI Health subsystem or leave flake repair inside Merge Manager (`mono#5683`)

- **Approach A (`mono#4088`):** Ingest all passing and failing test cases across every build (`40` `bk` calls per 3-minute pass), backfill 30 days into 6 rollup tables, build report RPCs and a `Window -> CI Health` macOS UI, enforce a 100M-token reservation ledger, and hold automatic filing behind a 14-day manual burn-in.
- **Approach B (`mono#5683` Entry 18):** Implement flake observation and repeated-run repair inside `tools/merge-manager` (`merge-manager.db`).
- **Why rejected:** `mono#4088` spends weeks building UI/RPCs and passing-case rollups that harm ranking (`mq_removals`, `pr_builds_failed`, `pass_on_retry`) does not need: scanning finished builds and downloading `flaky-tests.json` only on failed or `bazel-flaky-*`-annotated builds costs `~2.6` `bk` calls per 5-minute pass instead of `40` and requires 3 compact tables instead of 6+UI. `mono#5683` Entry 18 couples flake repair to an unmerged landing daemon, whereas keeping flake detection and repair in Buildkite + Boss makes it work identically across GitHub Merge Queue, Trunk Merge Queue, and Merge Manager.

## Chosen approach

```mermaid
flowchart LR
    PR["PR diff on changed tests"] --> Rev["1. PR Review (R1-R5, flagged) + checkleft warn (L1)"]
    PR --> CI["Normal CI (1 retry, direct-diff warn)"]
    CI --> Merge["Merged to main (any merge queue)"]
    Merge --> PM["2. mono-flake-check (hourly, Buildkite -10 / Hub -10)"]
    CI --> Art["flaky-tests.json v2 (main, MQ, PR)"]
    PM --> Sum["flaky-tests.json v2 + flake-check-summary.json"]
    Art --> Sweep["3. Boss flake_observation_sweep + boss-flake-ranker"]
    Sum --> Sweep
    Sweep --> File["Guarded root-cause repair chore (<=2 open, <=2/day)"]
    File -->|"Flake-Repair-Target trailer (commit + PR)"| PM
    Sum --> Verify["Post-fix verification (>=20 fresh passes + 7d busy CI)"]
```

### 1. Review: push back on named flaky patterns (behind a runtime flag) and warn on test env mutation

#### Reviewer guidance (`FLAKY_TEST_PATTERNS_RUBRIC`)

Boss's PR reviewer is static and read-only (`tools/boss/engine/pr-review/src/render.rs:907-909`). Reviewers may emit a flaky-test finding **if and only if** an **added or modified test line** matches one of five named pattern IDs (`R1`–`R5`), cites `file:line`, names the existing repository helper, and verifies against the checked-out file that none of the pattern's acceptable idioms apply. Speculative worries (_"might flake under load"_) are forbidden.

| ID & Pattern                                          | How to recognize in changed test code                                                                                                                                                                                                                                                                                                                                                          | What to use instead (existing `mono` helpers)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             | When acceptable (do **not** flag)                                                                                                                                                                                                                                                                                                                                                 |
| ----------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **`R1` Fixed synchronization sleep**                  | `tokio::time::sleep`, `thread::sleep`, `Task.sleep`, `Thread.sleep`, `RunLoop.current.run(until:)`, or Python `time.sleep` placed between an async/UI/thread trigger and an assertion with no condition check or virtual clock (`17` fixes, e.g. `mono#5663`, `mono#4505`, `mono#5537`).                                                                                                       | Pre-registered `tokio::sync::Notify` (`enable()` before trigger, `mono#3785`/`mono#5599`), `await task.value` (`mono#4505`), `wait_until` (`tools/boss/engine/execution-contracts/src/spawn_confirmation.rs:152`) with a `>= 10s` hang guard, `EngineFixtureReadiness.waitForListening` (`tools/boss/app-macos/Tests/EngineIntegration/EngineFixtureReadiness.swift:8`), `CoordinatorChatRenderProbe` + `settle` (`AccessibilityTestHelpers.swift:10`), or paused clocks (`tokio::time::pause()`, `ManualRefetchClock` in `ManualRefetchClock.swift:15`). | (a) Short poll-interval sleeps (`5–50ms`) _inside_ a `while !ready()` / `repeat ... while` condition loop with a `>= 5s` hang deadline; (b) `tokio::time::sleep` under active `tokio::time::pause()` with no unparked background `spawn_blocking` I/O (`mono#3822`); (c) long `sleep(60s)` / `.seconds(3600)` inside a mock stream/server closure built to block until cancelled. |
| **`R2` Sub-second real-I/O or subprocess deadline**   | Spawning a real child process, disk/SQLite transaction, or real socket/HTTP round-trip under a `< 1s` wall-clock timeout before child/server readiness is confirmed, or asserting `elapsed < Duration::from_millis(...)` (covers 9 of the 11 historical load-only fixes: `mono#5589`, `mono#5267`, `mono#5468`, `mono#5449`, `mono#5599`, `mono#5663`, `mono#3743`, `mono#4117`, `mono#3057`). | Gate countdowns on an explicit child/server readiness marker (control socket, stdout line, `waitForListening`), reap child process groups via `ProcessGroupChild` (`tools/boss/engine/test-process/src/lib.rs:11`), use `>= 5s` deadlines on healthy answered RPCs (`mono#3743`), and prove non-blocking ordering with `Notify`/`Barrier` instead of wall-clock latency bounds.                                                                                                                                                                           | Intentional timeout-path tests against an already-ready in-memory mock/channel that deliberately never replies, with no subprocess spawn or cold dyld load inside the timed window.                                                                                                                                                                                               |
| **`R3` Live wall-clock or second-boundary assertion** | Equality, `< 1s` window, or calendar-date comparisons against live `SystemTime::now()`, `Utc::now()`, `now_epoch_secs()`, SQLite `strftime('%s','now')`, or `Date()`, or hardcoded calendar timestamps compared to live `now` (`7` fixes, e.g. `mono#4833`, `mono#4117`, `mono#4285`, `mono#2947`).                                                                                            | Thread-local `NowGuard::{set, set_advancing}` (`tools/boss/engine/utils/src/epoch_time.rs:51`), injected `Clock` / `ManualClock` / `ManualRefetchClock`, or deterministic epoch parameters passed to pure functions.                                                                                                                                                                                                                                                                                                                                      | Using `Instant::now()` or `Date()` solely as a `>= 5s` polling hang-guard deadline, or wide relative offsets (`now - 48h` against a 7-day retention window as in `mono#2376`) far from any boundary.                                                                                                                                                                              |
| **`R4` Unisolated process or shared-path state**      | Mutating `std::env::set_var`/`remove_var`, `setenv`, `set_current_dir`, `UserDefaults.standard`, or process-wide `static` globals; binding a non-zero fixed port; or performing real I/O / `UnixListener::bind` on a constant filename under `/tmp` or `temp_dir()` shared across threads in one test binary (`13` fixes, e.g. `mono#5348`, `mono#1481`, `mono#1500`, `mono#2386`).            | Pure env-lookup closures (`WorkConfig::load_from` in `mono#1481`), `Command::env(...)`, `tempfile::tempdir()`, `open_db()` (`tools/boss/engine/work-db-test-support/src/db_template.rs:16`), `UserDefaults(suiteName: UUID().uuidString)`, `"127.0.0.1:0"`, and short unique socket paths inside `TEST_TMPDIR` (`< 104` bytes for `SUN_LEN`, `mono#2435`).                                                                                                                                                                                                | Synthetic path/URL literals (`"/tmp/ws"`, `"http://127.0.0.1:18001"`) passed to pure parsers/DB fields with no filesystem or socket I/O; or subprocess-hook tests where an external crate reads `std::env` directly and _every_ reader and writer acquires the same mutex _before_ reading (`mono#5582`) or the target sets `--test-threads=1` (`mono#4111`).                     |
| **`R5` Unpinned concurrent or tie-break ordering**    | Asserting exact `Vec`/stream order over concurrent tasks, unawaited fire-and-forget writes, hash/directory iteration, or `ORDER BY <second-timestamp>` without a deterministic tie-breaker (`rowid` / monotonic seq) when rows share a second (`5` fixes, e.g. `mono#5591`, `mono#5186`, `mono#2376`).                                                                                         | Drain initial registration/handshake frames explicitly (`mono#5186`), drop senders and await consumer `JoinHandle`s before asserting (`mono#2376`), compare sorted/set values when order is unspecified, or include `rowid` / `id` tie-breakers in SQL (`mono#5591`).                                                                                                                                                                                                                                                                                     | Asserting exact sequence when deterministic ordering is the contract under test and inputs carry distinct keys or serialized barriers.                                                                                                                                                                                                                                            |

#### Placement in `tools/boss/engine/pr-review/`, severity bar, and runtime kill switch

1. **Runtime engine kill switch (`pr_review_flaky_test_patterns`, `default_enabled: true`):** Add `tools/boss/engine/feature-flags/src/flags/pr_review_flaky_test_patterns.rs` and pass `feature_flags.is_enabled("pr_review_flaky_test_patterns")` at all five prompt call sites in `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs:693,1984,2024,2033,2040` via `ReviewBriefPacket` (`tools/boss/engine/pr-review/src/brief.rs`). When `bossctl flags set pr_review_flaky_test_patterns off` is run, both `FLAKY_TEST_PATTERNS_RUBRIC` and the supervisor's `R1`–`R5` adjudication rule are omitted immediately without an engine restart or code change.
2. **Rubric and severity wiring:** When enabled, `FLAKY_TEST_PATTERNS_RUBRIC` is interpolated next to `MIRROR_TESTS_RUBRIC` (`render.rs:976-992`) in `render_rubric_section` (`render.rs:1076`, also used by `post_merge_render.rs`), `render_delta_rubric_section` (`delta_render.rs:545`), and `render_remediation_rubric_section` (`delta_render.rs:857`). Because `category: "tests"` is not in `is_always_on_category` (`parsing.rs:451-459`), `medium` findings do not trigger revisions on automatic pre-merge reviews; following `KILL_SWITCH_RUBRIC` (`render.rs:1068`), reviewers emit `category: "tests"`, `severity: "high"`, and `confidence: "high"` **only** on confirmed `R1`–`R5` matches in changed test lines, and `render_supervisor_initial_prompt` (`supervisor_render.rs:125`) rejects any leaf finding lacking an `R1`–`R5` ID, citing unchanged lines, or matching an acceptable exclusion in the checked-out file.
3. **Measured firing rate on recent merged PRs:** Auditing `ancestors(main, 100)` (`97 / 100` touched tests; `36 / 100` matched raw keywords, of which `28` were benign poll loops, 60s mock hangs, or `"/tmp/ws"` strings) shows `R1`–`R5` would fire on **8 of 100 merged PRs (8.0%)** (`mono#5698`, `mono#5802`, `mono#5790`, `mono#5680`, `mono#5783`, `mono#5533`, `mono#5745`, `mono#5756`), adding ~`0.08` revisions/PR while stopping bare sleeps and `80–400ms` real subprocess timeouts before merge.

#### Non-blocking `checkleft` lint selection (zero new pre-merge gates)

- **Ship one well-supported non-blocking warning (`test/no-unisolated-env-mutation`, `severity: warning`, `changed_lines_only: true`):** Backed by **13 merged flaky-test fix PRs (27.7%)** in Category 2 (`mono#5582`, `mono#5348`, `mono#4111`, `mono#1500`, `mono#1481`), scoped via framework `include` to `*test*.rs`, `**/tests/**/*.rs`, `**/Tests/**/*.swift`, and `*test*.py`, matching `(?:std::)?env::(?:set_var|remove_var)\s*\(` and `\b(?:setenv|unsetenv)\s*\(`. Using `severity: warning` (matching `boss-ism/file-text-leakage` in `CHECKS.yaml:298-332`) adds zero merge-blocking friction, stays compatible with `mono-integrity`'s `checkleft run --all` without legacy exclusion lists, and runs in `<5 ms`.
- **Why other patterns are NOT linted:** Fixed TCP ports have **0 historical merged flake-fix PRs and 0 repo matches** (adding a blocking lint would violate the rule against new pre-merge blocking checks for an unmeasured problem; `R4` in review already covers it). Sleeps (**722** test hits, >85% valid poll loops or mock hangs), live clocks (**77+** Rust hits plus Swift `RunLoop` deadlines, ~80% valid hang guards), and `"/tmp/..."` literals (**896** hits, >95% synthetic non-I/O strings) require control-flow context and belong exclusively in review.

### 2. After merge: check new, changed, and repaired tests during spare capacity

#### Hosting, read-only credential, fail-skip policy, and runtime off-switch

Host the post-merge runner as Buildkite pipeline **`flunge/mono-flake-check`** uploading `.buildkite/pipeline-flake-check.yml` on an **hourly schedule (`0 * * * *`, 24 ticks/day)** against `main`, with two independent steps: `flake-check-linux` (queue `bazel-any`, `os=linux`, `arch=amd64`, `concurrency: 1`, `concurrency_group: "mono-flake-check-linux"`) and `flake-check-macos` (queue `macos-arm64`, `concurrency: 1`, `concurrency_group: "mono-flake-check-macos"`). It emits **no** GitHub commit statuses and checks `MONO_POST_MERGE_FLAKE_CHECK_ENABLED` (default `1`) before doing work.

- **Read-only Buildkite credential and fail-safe skip:** Store a dedicated Buildkite API token **`MONO_FLAKE_CHECK_BK_READ_TOKEN`** carrying **only `read_builds` and `read_pipelines` scopes** (the exact two-scope read-only token pattern documented in `tools/remote-execution/buildkite-metrics/README.md:32`) in Buildkite cluster secrets. `post-merge-flake-check.sh` loads it via `buildkite-agent secret get MONO_FLAKE_CHECK_BK_READ_TOKEN` (following `.buildkite/steps/boss-signing-env.sh:34`), passes it only to `post_merge_flake_check.py`'s capacity/budget HTTP queries, and **`unset`s it before any `bazel` command executes** so it never enters a Bazel action environment or cache key. If the secret is missing/empty, or if **any** Buildkite API call returns a non-200 status, HTTP `429`, malformed JSON, or `> 5 s` timeout at startup or between waves, the runner **immediately skips the run (`exit 0`)** with a Buildkite `info` annotation rather than assuming spare capacity exists.

#### Enforcing lowest priority at BOTH Buildkite agents and the NativeLink hub (including the 240-second rule)

| Resource / Scheduler                                                                                                                             | Merge queue | `main` / release | PR CI       | Developer / Boss worker builds | **`mono-flake-check` (this design)**                                                                                           |
| ------------------------------------------------------------------------------------------------------------------------------------------------ | ----------- | ---------------- | ----------- | ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------ |
| **Buildkite job `priority:`**                                                                                                                    | `0`         | `0`              | `0`         | n/a                            | **`-10`** (`concurrency: 1` per OS pool)                                                                                       |
| **Buildkite agents held** (`28` `bazel-any` = `12` Linux + `16` Mac; `24` `macos-arm64`)                                                         | As needed   | As needed        | As needed   | `0`                            | **At most `1 / 12` (`8.3%`) Linux** (`27 / 28` `bazel-any` free); **at most `1 / 24` (`4.2%`) `macos-arm64`** (`23 / 24` free) |
| **NativeLink `--remote_execution_priority`** (`hub.json5` runs **highest** `i32` first; `--config=requested` is `40`, broken-`main` fix is `30`) | `20`        | `10`             | `5`         | **`0`** (omits flag)           | **`-10`** (`CI_REMOTE_PRIORITY_POST_MERGE_FLAKE_CHECK=-10` in `remote-execution.sh`)                                           |
| **NativeLink worker slots used** (`66` static Linux; `124` static macOS in `hosts.json`)                                                         | `--jobs=64` | `--jobs=64`      | `--jobs=64` | Default jobs                   | **`--jobs=4` Linux (`6.1%`)**; **`--jobs=8` macOS (`6.5%`)**                                                                   |

1. **Buildkite agent contention and worst-case delay bound:** Job `priority: -10` orders waiting jobs, but once started a Buildkite job holds its `1` agent until the step exits. Live `/agents` inventory shows **`28` connected `bazel-any` agents** (`12` Linux `amd64` across `empiricist`, `zoologist`, `headcrash`, `ethicsgradient` + `16` macOS `arm64` spillover agents) and **`24` connected `macos-arm64` agents**. Because `concurrency: 1` caps `mono-flake-check` to **1 Linux agent and 1 macOS agent**, and the step only starts when `<= 1` heavy CI job is active on that pool (leaving `>= 10` Linux agents and `>= 22` `macos-arm64` agents idle), arriving merge or PR builds suffer **`0 seconds` of Buildkite agent wait** whenever at least one of the other `27` `bazel-any` or `23` `macos-arm64` agents is free (`>99.8%` of all minutes in the 7-day dataset). Even if an instant burst of `>= 11` Linux jobs (or `>= 23` `macos-arm64` jobs) arrives simultaneously and consumes every sibling agent:
   - **Yielding during setup (3 checkpoints):** The runner checks `waiting_jobs_count == 0` and active heavy pool jobs `<= 1` (i) **before** sourcing `ci-env.sh` (`< 2 s` exit), (ii) **immediately after** `ci-env.sh` host/tag setup (`<= 15 s`), and (iii) **immediately after** `bazel query` target selection before launching the first test wave (`<= 30 s`).
   - **Yielding during waves (hard worst-case delay bound):** Each Bazel test wave is wrapped in `.buildkite/steps/exec_with_timeout.py` with a **`150 s` wall-clock ceiling** plus `~5 s` artifact upload, bounding the **longest possible agent-hold delay under an all-agent burst to `155 seconds`**, after which the between-wave check sees `waiting_jobs_count > 0` (or `> 1` heavy job) and exits `0`.
2. **NativeLink remote worker slots and the 240-second `max_priority_bypass_s` proof (`hub.json5:318-337`):**
   - **No queue behind running actions:** Overriding `.ci.bazelrc`'s `--jobs=64` with `--jobs=4` (Linux) and `--jobs=8` (macOS) leaves **`62 / 66` (`93.9%`) Linux slots** and **`116 / 124` (`93.5%`) macOS slots** completely free of `mono-flake-check` actions at every instant, and between waves any BEP remote queue wait `> 10 s` (`wall_attempt_duration - test_process_duration`, catching direct developer/Boss-worker builds that create no Buildkite job) triggers an immediate `exit 0` yield.
   - **Why `-10` actions can never reach 240 seconds:** On the hub, an action queued for `240 s` (`max_priority_bypass_s: 240`) jumps ahead of higher priorities (`0..40`), and at `300 s` (`NL_HEALTH_MAX_QUEUE_AGE_S=300` in `hub-health.sh:67`) triggers a health alert. Because `exec_with_timeout.py` sends `SIGTERM` to the Bazel client group at **`150 s`**, Bazel cancels its gRPC `Execute` stream at `t <= 150 s`; even under an ungraceful TCP drop where the hub waits its full `client_action_timeout_s: 60` (`hub.json5:292`) before dropping orphaned queued actions, maximum queue residence is **`150 s + 60 s = 210 s < 240 s < 300 s`**. Priority inversion via the 240-second rule is structurally impossible.

#### Why synthetic host load is omitted on shared workers (Decision S3), and what contention IS exercised

In `tools/remote-execution/nativelink/worker-macos.json5:98-115` and `headcrash-worker/worker.json5:70-85`, `cpu_count` is purely a NativeLink slot-reservation counter: neither Linux `linux_remote_action_sandbox.sh` (`bwrap --unshare-pid`) nor macOS `hermetic_test_wrapper.sh` (`sandbox-exec`) creates an OS `cpuset`, `CPUQuota`, or Mach CPU partition. Running synthetic CPU or I/O burn processes inside an action therefore spills directly across the host kernel scheduler onto co-resident merge-queue, PR, and Boss-worker actions (`headcrash` also hosts the hub and Buildkite agents, and 16 GB Mac workers risk keepalive stalls under pressure; `hub.json5:230`), while modifying `hermetic_test_wrapper.sh` or passing load `--test_env` flags would invalidate test action cache keys and violate `AGENTS.md`'s rule against stress loops on shared machines.

`mono-flake-check` therefore exercises **intra-binary multi-thread contention** (`5` runs widened to the enclosing module/class so sibling tests contend concurrently on `libtest`'s thread pool over `std::env`, globals, FDs, and `TEST_TMPDIR`) plus **`--jobs=4`/`8` multi-slot execution**, while omitting synthetic host CPU burners (**Decision S3**). Load-only timing races (`11 / 47` historical fixes) are instead caught pre-merge by `R1`/`R2` review checks and post-merge by Row 6's ingestion of real busy daytime CI builds (`--jobs=64`).

#### Target selection, partial-run carry-forward for repairs, wave batching, and daily capacity budget

- **Selection order and partial-run carry-forward:**
  - **Priority 0 (repaired-test verification — 7-day lookback, partial carry-forward):** Selects targets from (a) `Flake-Repair-Target: <target> [filter=<case>]` trailers on `main` commits merged within the last **7 days** and (b) any `FLAKE_REPAIR_VERIFY_TARGETS` build env passed by Row 8's missing-trailer fallback. Reads cumulative `executed_fresh_passes` across prior `flake-check-summary.json` artifacts for `(repair_commit, target, filter)`: if an earlier run yielded between waves or hit the `150 s` wave cutoff after completing e.g. `10 / 20` non-cached BEP `PASSED` runs (interrupted/unstarted runs count as `0`), subsequent hourly ticks schedule **only the remaining `20 - cumulative_fresh_passes` runs** (`10` runs) until `20` fresh passes complete or `>= 1` fresh failure proves regression.
  - **Priorities 1–3 (48-hour / 100-commit `main` diff lookback, newest merges first):** (1) Newly added test targets and newly added test functions/methods in test diffs (never expanding a production `.rs` edit into thousands of crate unit tests); (2) modified existing test functions/methods; (3) helper/fixture edits inside existing test modules (dropped first under budget pressure).
- **Exact `--test_filter` mapping and warm-server wave batching (`15 + 5 = 20` runs, caches untouched):**
  - _Rust (`rust_test`, `third_party/patches/rules_rs-rules_rust-test-wrapper.patch`):_ Pass `--test_filter=<fn_name>` (falling back to `--test_filter=<module_stem>::` if `test_wrapper.sh` reports `matched none of the tests` on a helper-only edit; targets with `<= 25` cases or `use_libtest_harness = False` run unfiltered).
  - _macOS (`macos_unit_test`, `//tools/test-sandbox:macos_direct_test_runner`):_ Bundle changed methods in the same target into one comma-separated `--test_filter=ClassA/testOne,ClassB/testTwo` (`tools/test-sandbox/README.md:506`).
  - _Two waves per item/module on a warm Bazel daemon:_ Keeping `--cache_test_results=auto` and all remote/disk caches untouched, run **one 15-run isolated case wave** (`--runs_per_test=15 --runs_per_test_detects_flakes --flaky_test_attempts=1 --test_filter=<case>`, ~`10–20 s`) plus **one shared 5-run sibling-concurrency wave per enclosing module/class** (`--runs_per_test=5 --runs_per_test_detects_flakes --test_filter=<module_or_class>`, ~`15–20 s`).
- **Reconciled daily demand, startup overhead, cap, and expected coverage:**
  - Across the 7-day baseline (`10,080` minutes), `0` heavy CI jobs were active **65.9% of the time (`15.8 hr/day`) on Linux** and **65.6% (`15.7 hr/day`) on macOS**.
  - On the hourly schedule (`24` ticks/day/pool), busy daytime ticks skip in `< 2 s` before starting Bazel and quiet no-merge ticks exit in `< 5 s`, leaving **`~10–12` active runs/day** paying `~1.0 min` of checkout + `ci-env.sh` + `bazel query` startup (`~10–12` job-min/day).
  - At `~49.3` merged PRs/day (`~65` Linux changed test items across `~45` modules + `<= 2` Priority-0 repair verifications; `~25` macOS changed items across `~15` classes/bundles):
    - **Linux expected demand:** `~12 min` startup + `67 × 12 s` (`13.4 min`) isolated waves + `45 × 15 s` (`11.3 min`) shared module waves + `~5 min` upload/checks = **`~42` Linux job-minutes/day** (`~82 min` on a 2× surge day), capped at **`120` Linux job-minutes/day** (`<= 8.0` remote slot-hours/day = `0.5%` of Linux fleet slot-hours, `12.7%` of 0-job idle headroom) → **95%–100% expected daily Linux coverage** (`~80%–90%` on 2× surge days).
    - **macOS expected demand:** `~10 min` startup + `16 × 20 s` (`5.3 min`) bundled case waves + `15 × 20 s` (`5.0 min`) class waves + `~3 min` upload = **`~23` macOS job-minutes/day** (`~45 min` on a 2× surge day), capped at **`90` macOS job-minutes/day** (`<= 12.0` remote slot-hours/day = `0.4%` of macOS fleet slot-hours, `9.6%` of 0-job idle headroom) → **95%–100% expected daily macOS coverage**.
  - Ordinary diff items older than **48 hours** or displaced by the daily cap expire harmlessly as `expired_capacity_or_age` in `flake-check-summary.json` and a Buildkite `info` annotation.

#### Detection power of `N = 20` runs (and what a clean `20 / 20` result does and does not show)

Under independent per-run failure probability $p_{\text{check}}$, $P(\ge 1\text{ failure in }20\text{ runs}) = 1 - (1 - p_{\text{check}})^{20}$. **Crucially, $p_{\text{check}}$ is the failure probability under `mono-flake-check`'s own low-load, spare-capacity conditions — for load-triggered timing races (`11 / 47` historical fixes), $p_{\text{check}}$ on an unloaded worker can be much lower than $p_{\text{busy\_ci}}$ during peak `--jobs=64` daytime builds:**

| Per-run failure rate under check conditions ($p_{\text{check}}$) | Detection probability in $N = 20$ runs | Same rate's two-attempt CI hard-fail ($p^2$, Linux) | Same rate's single-attempt CI fail ($p$, macOS) |
| ---------------------------------------------------------------: | -------------------------------------: | --------------------------------------------------: | ----------------------------------------------: |
|                                                          **20%** |                              **98.8%** |                                     4.00% of builds |                                 20.0% of builds |
|                                                          **15%** |                              **96.1%** |                                     2.25% of builds |                                 15.0% of builds |
|                                                        **13.9%** |                              **95.0%** |                                     1.93% of builds |                                 13.9% of builds |
|                                                          **10%** |                              **87.8%** |                                     1.00% of builds |                                 10.0% of builds |
|                                                           **5%** |                              **64.2%** |                                     0.25% of builds |                                  5.0% of builds |
|                                                           **2%** |                              **33.2%** |                                     0.04% of builds |                                  2.0% of builds |
|                                                           **1%** |                              **18.2%** |                                     0.01% of builds |                                  1.0% of builds |

- **What `20 / 20` clean passes shows:** Bounds $p_{\text{check}} < 13.9\%$ at 95% confidence ($1 - 0.05^{1/20}$) under single-case and intra-binary module concurrency, catching high-rate functional, ordering, and shared-env/FD/path races immediately after merge.
- **What `20 / 20` clean passes does NOT show:** It neither rules out low-rate flakes ($p_{\text{check}} \le 2\text{--}5\%$, where a `2%` flake passes `20 / 20` runs `66.8%` of the time) **nor proves a load-dependent timing race ($p_{\text{check}} \approx 0, p_{\text{busy\_ci}} > 0$) is deterministic**, nor tests UTC midnight/week boundaries outside the run window. That is why Row 6 ingests real busy-CI artifacts and Row 8 requires **both** `>= 20` fresh post-merge passes **and** `7` full days of zero descendant failures in busy daytime CI before resolving a repair.

### 3. Repair: rank by harm, file bounded root-cause fixes, and verify without stalling

#### What is kept and dropped from `mono#4088`, and the handover with `mono#5683`

| Capability                                                                                        | Earlier proposals (`mono#4088` / `mono#5683`)                                              | This design                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| ------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Structured Linux + macOS failure/flake artifact (`flaky-tests.json` v2)                           | `mono#4088` Entries 1–2; `mono#5683` Entry 18                                              | **Kept (Entry 3):** extend `report-flaky-tests.py` with `failed_tests` + `cachedRemotely` and wire `mac-app-build.sh` without changing retry counts.                                                                                                                                                                                                                                                                                                         |
| Build discovery & PR evidence vs. passing-case rollups                                            | `mono#4088` Entries 3–4 (all passing cases, 30-day backfill, 6 tables, 40 `bk` calls/pass) | **Simplified (Entries 5–6):** discover finished `flunge/mono` (`main`, merge-queue, **and PR**) + `mono-flake-check` builds, downloading `flaky-tests.json` **only** on failed or `bazel-flaky-*`-annotated builds (`~2.6` avg / `<= 25` max `bk` calls per 5-minute pass; 3 tables; no 30-day backfill).                                                                                                                                                    |
| `Window -> CI Health` macOS app + report RPCs (~25+ files) + 100M-token reservation ledger        | `mono#4088` Entries 5–6, 7–8                                                               | **Dropped:** unrequested; repairs appear directly as provenance-linked Kanban chores capped at `<= 2` open and `<= 2` filed/24h.                                                                                                                                                                                                                                                                                                                             |
| Flake detection, `flake_observations`, and `flake_proof` repair loop inside `tools/merge-manager` | `mono#5683` Section 5 & Entry 18 (`main_auto_repair_flakes`)                               | **Handed over to this project:** remove Entry 18 and flake repair from `mono#5683`. Merge Manager keeps **only** its minimum landing-branch need: when a `main-pending` batch build fails a test (with no compile/lint error), rerun that check once on the **same commit and environment**; if it passes, advance `main` without opening a breakage bisection, leaving the resulting `flaky-tests.json` artifact for Boss's flake sweep to rank and repair. |

#### Bounded all-branch artifact ingestion, classification, and lexicographic harm ranking

- **Measured Buildkite API call budget (including PR builds):** `flunge/mono` finishes `2,577` builds/week = **`~6.4` builds per 5-minute sweep pass**, of which only `337` failed builds + `209` `bazel-flaky-*` builds = `546` builds/week (**`~0.27` builds per 5-minute pass**) carry non-empty failure or retry evidence. One Buildkite GraphQL page query per 5-minute pass inspects finished `flunge/mono` builds (`annotations(first: 5)` + job states), plus 1 query for `flunge/mono-flake-check`, and fetches `flaky-tests.json` / `flake-check-summary.json` via REST **only** for those `~0.27` report-bearing builds/pass (**`~2.6` `bk` calls/pass average**, hard-capped at **`25` `bk` calls and `10` artifact downloads per pass** with durable cursor catch-up). This ingests all `127 / 209` PR pass-on-retry builds, busy daytime CI failures of load-sensitive tests, and Entry 2's `changed_in_branch` tags alongside `main`, merge-queue, and `mono-flake-check` runs.
- **Separating flakes from infrastructure and deterministic breaks (`boss-flake-ranker`, Row 5):**
  1. Exclude jobs classified as `Verdict::Transient` by `boss_ci_log_reader::transient::classify_job` (`tools/boss/engine/ci-log-reader/src/transient.rs:367`) and exclude attempts with `cached_locally` or `execution_info.cachedRemotely`.
  2. Require **same-commit nondeterminism** (`overallStatus == "FLAKY"` in CI or `1..19 / 20` failures in `mono-flake-check`, on a target present on `main`) **or** **cross-lineage recurrence** (`FAILED`/`TIMEOUT` across `>= 2` distinct branch lineages where the PR diff did not touch the target, paired with `>= 1` fresh passing `main` build of that step in 7 days). Single-PR failures stay in `ci_watch`; targets failing `20 / 20` in `mono-flake-check` or failing consecutively on `main` with zero fresh `main` passes are flagged as deterministic `main` breaks rather than flakes.
- **Lexicographic 7-day harm tuple `(mq_removals, pr_builds_failed, retry_and_postmerge_score)`:**
  1. **Tier 1 (`mq_removals >= 1`):** Confirmed flake failing a merge-queue build (`gh-readonly-queue/*`, `trunk-merge/*`, `merge_group`) linked to a `failed_checks` merge-queue removal (or failed queue build). Always ranks above `mq_removals == 0`.
  2. **Tier 2 (`mq_removals == 0, pr_builds_failed >= 1`):** Distinct unrelated PR, `main`, or `mono-integrity` builds where this confirmed flake caused a final `FAILED`/`TIMEOUT` (`>= 2` builds, or `>= 1` build plus a `mono-flake-check` reproduction or `changed_in_branch` retry witness).
  3. **Tier 3 (`mq_removals == 0, pr_builds_failed == 0`):** `pass_on_retry_distinct_builds + (3 * post_merge_failed_batches) + (2 * changed_in_branch_builds)`, eligible immediately when `mono-flake-check` catches a newly merged flake (`1..19 / 20` failed) or at `>= 3` distinct pass-on-retry builds across `>= 2` branch lineages in 7 days.
- **Modular crate and storage justification:** `tools/boss/engine/flake-ranker` lands first on its own (Row 5) as a pure leaf crate so `engine/core` and `engine/app` stay thin; Row 6 adds one UTC `WorkDb` migration (`flake_ingestion_cursors`, `flake_incidents`, `flake_observations`, 30-day raw retention, registered in `sweep_read_budget_tests.rs`) because existing `work-db` CI tables (`schema_init.rs:1655-1663`) are `work_item_id`-scoped and cannot aggregate cross-PR or post-merge history.

#### Guarded automatic filing, trailer propagation across merge methods (Row 7), and bounded post-fix verification (Row 8)

- **Pool routing under `automation_paused` and caps (`Row 7`):** Chores are created inside a `BEGIN IMMEDIATE` transaction with `source_automation_id = NULL`, `CreationTrigger::FlakeRepair`, and `created_via = "flake-repair:<target>"` (routing to `DispatchPool::Main`, unaffected by `METADATA_KEY_AUTOMATION_PAUSED`, and controlled independently by `bossctl flags set flake_repair_filing off`). Creation is capped at **`<= 2` open `flake-repair:*` chores** and **`<= 2` created per rolling 24h**, deduplicated across **all** open manual and automated tasks in the product (`task_targets.rs:118` + `automation-dedup`). Briefs attach the harm counts, up to 5 build/job URLs, introducing `main` commit/PR (`flake-check-summary.json` or 2-second read-only `git log -n 1 -S "<case>"`), a requirement to replace timing assumptions with deterministic readiness/clock gates (not merely pass idle runs), and `boss_ci_log_reader::bandaid` (`bandaid.rs:22-94`) enforcement rejecting retries, `flaky = true`, `#[ignore]`, `XCTSkip`, timeout inflation, or deleted assertions.
- **How `Flake-Repair-Target` reaches the landed `main` commit, missing-trailer detection, and fallback (`Rows 7 & 8`):**
  1. _Guaranteed propagation across squash and merge modes:_ Inspecting landed commits on `spinyfin/mono` `main` (`jj log -r 'ancestors(main, 8)'`) confirms GitHub's squash merge embeds **branch commit message bodies** (`COMMIT_MESSAGES` / bulleted multi-commit bodies), whereas `PR_BODY`-configured queues or future landing modes read the PR description. Row 7 (`tools/boss/engine/completion/src/finalize_passes.rs`) therefore requires the exact `Flake-Repair-Target: <target> [filter=<case>]` trailer in **both the branch tip commit message and the PR body** before accepting `boss propose done --outcome delivered` on any `flake-repair:*` task — preserving the trailer onto `main` under GitHub `COMMIT_MESSAGES` squash, `PR_BODY` squash, merge commits, Trunk, and Merge Manager alike.
  2. _Missing-trailer detection and one-shot fallback:_ When a `flake-repair:*` PR merges at `fix_commit_sha`, Row 8 inspects `git -C <shared_repo_store> log -n 1 --format=%B <fix_commit_sha>`. If a manual human squash edit stripped `Flake-Repair-Target:`, Row 8 records `trailer_missing_on_main = true` on `flake_incidents` and triggers **one** fallback Buildkite run via `CiLogReader` (`bk build create --pipeline mono-flake-check --branch main --commit <fix_commit_sha> --env FLAKE_REPAIR_VERIFY_TARGETS="<target>|<filter>"`), which Row 4 schedules at Priority 0 identically to a commit trailer.
- **Partial-run accumulation, 7-day busy-CI load proof, and bounded `verification_incomplete` expiry (`Row 8`):**
  1. _Accumulating partial runs across yields or 150s cutoffs:_ `post-fix-verification` sums non-cached `executed_fresh_passes` across all `flake-check-summary.json` runs whose `tested_main_sha` descends from `fix_commit_sha` (`git merge-base --is-ancestor`). If an hourly run yielded or hit the `150 s` wave cutoff after `10` passes, Row 4 schedules the remaining `10` runs on the next idle tick until cumulative `executed_fresh_passes >= 20`.
  2. _7-day real busy-CI load requirement:_ Because `mono-flake-check` omits synthetic host CPU load (Decision S3), `20 / 20` post-merge passes alone do not prove a load-triggered race is fixed. An incident transitions `verifying -> resolved` **only** when **both** cumulative `executed_fresh_passes >= 20` **and** **7 full days** of real daytime `main`, merge-queue, and PR CI builds (`--jobs=64`) pass with **zero** fresh failures on commits descending from `fix_commit_sha` (older un-rebased commits are ignored as `pre_fix`).
  3. _Bounded terminal state when 20 runs are never reached:_ If 7 days elapse after `fix_commit_sha` with `0` descendant failures in CI **but** cumulative `executed_fresh_passes < 20` (e.g., `mono-flake-check` was disabled or capacity-capped all week), the incident transitions out of `verifying` to **`verification_incomplete`** (recording `executed_fresh_passes/20` and the reason) — never falsely claiming `resolved` and never stalling in `verifying` indefinitely. Any subsequent descendant failure on a `verifying` or `verification_incomplete` incident transitions to `regressed` (capped at `2` repair generations in 30 days before halting auto-filing and raising one attention item on the repair task).

### 4. Standalone value, cost, and rollout order across the 8 changes

| Order & Entry                                                                            | Standalone improvement                                                                                                                                                    | Ongoing cost                                                                                                            | Runtime off-switch                                             |
| ---------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| **1. PR review rubric (`R1`–`R5`) + `checkleft` env warning** (`~9` files)               | Pushes back on sleeps, `<1s` load-sensitive subprocess timeouts, live-clock assertions, and env mutations before merge.                                                   | ~`0.08` extra revisions/PR (`8%` hit rate); `0` blocking lints; `0` extra test runs.                                    | `bossctl flags set pr_review_flaky_test_patterns off`          |
| **2. Demote `flaky_test_gate.py` to direct-diff warning** (`~6` files, _Decision S1_)    | Eliminates `22` PR build blocks/week (`54.5%` crate-wide collateral blocks) while tagging direct test-diff retries in `flaky-tests.json`.                                 | `0` extra compute; removes pre-test GitHub status writes and second-worktree `bazel query`.                             | `CI_FLAKY_TEST_GATE_MODE=warn\|off\|fail`                      |
| **3. Linux + macOS v2 `flaky-tests.json` artifacts** (`~7` files)                        | Adds structured `FAILED`/`TIMEOUT` + XCTest case artifacts across Linux and `mac-app-build` (`10` MQ flake failures/week).                                                | A few KB JSON upload per step; `0` retry or latency change.                                                             | Backward-compatible v1/v2 artifact emitter.                    |
| **4. `mono-flake-check` hourly spare-capacity runner** (`~10` files, _Decisions S2, S3_) | Exercises 95%–100% of new, changed, and `Flake-Repair-Target` tests 20× (with partial carry-forward) on Linux and macOS during idle windows.                              | `~42m/day` Linux (cap `120m`), `~23m/day` Mac (cap `90m`) at priority `-10`; `0` LLM tokens; `0` synthetic host stress. | `MONO_POST_MERGE_FLAKE_CHECK_ENABLED=0`                        |
| **5. Pure `boss-flake-ranker` leaf crate** (`~7` files)                                  | Lands pure artifact/trailer parsing, infra/cache filtering, harm ranking, and repair brief generation with fast unit tests.                                               | Compile-only leaf crate; `0` runtime overhead.                                                                          | Leaf library (no background loop yet).                         |
| **6. `WorkDb` storage & all-branch `flake_observation_sweep`** (`~14` files)             | Ingests `main`, MQ, PR (`127/209` retry builds + busy-CI load failures), and `mono-flake-check` artifacts into durable harm-ranked incidents.                             | `~2.6` avg (`<= 25` max) `bk` calls per 5-minute pass; `0` LLM tokens.                                                  | `bossctl flags set flake_observation_sweep off`                |
| **7. Guarded automatic root-cause repair filing** (`~14` files)                          | Files `<= 2` open / `<= 2` daily deduplicated root-cause repairs, enforcing commit+PR `Flake-Repair-Target` trailers and `bandaid.rs` checks.                             | At most `2` concurrent chores in `DispatchPool::Main`.                                                                  | `bossctl flags set flake_repair_filing off`                    |
| **8. Post-fix verification & missing-trailer fallback** (`~10` files)                    | Triggers `FLAKE_REPAIR_VERIFY_TARGETS` if a trailer was stripped, sums partial fresh passes to `>= 20` + 7 busy-CI days, and bounds stalls via `verification_incomplete`. | Local git checks + at most 1 fallback `bk` build when a manual squash strips a trailer.                                 | Governed by `flake_observation_sweep` / `flake_repair_filing`. |

## Risks / open questions

### Decisions for the repo owner (with recommendations)

1. **Owner Decision D1 (`flaky_test_gate.py` policy — Decision S1):**
   - _Options:_ (a) **Make it a direct-test-diff non-blocking warning** (`CI_FLAKY_TEST_GATE_MODE=warn`, tagging `changed_in_branch` in `flaky-tests.json` for Row 6 PR ingestion without failing PR builds or writing GitHub commit statuses); (b) **Remove it entirely**; (c) **Keep it blocking**.
   - _Recommendation:_ **(a) Make it a direct-test-diff non-blocking warning.** Stops 22 PR blocks/week (`54.5%` crate-wide collateral blocks) while feeding direct-diff PR retry attribution into Row 6's Tier 3 ranker.
2. **Owner Decision D2 (hosting the post-merge check and provisioning its read-only token — Decision S2):**
   - _Options:_ (a) **Hourly scheduled Buildkite pipeline `flunge/mono-flake-check`** (`0 * * * *`, Buildkite `priority: -10`, NativeLink `--remote_execution_priority=-10`) with a two-scope Buildkite cluster secret `MONO_FLAKE_CHECK_BK_READ_TOKEN` (`read_builds`, `read_pipelines`); (b) **Boss scheduled automation** (currently globally paused).
   - _Recommendation:_ **(a) Hourly scheduled Buildkite pipeline.** Works while Boss scheduled automations stay paused, spends zero LLM tokens, covers Linux and macOS identically to CI, and skips cleanly (`exit 0`) if the token or API is unavailable.
3. **Owner Decision D3 (omitting synthetic CPU/disk load burners on shared NativeLink workers — Decision S3):**
   - _Options:_ (a) **Omit synthetic worker load** (relying on intra-binary sibling-thread waves, `R1`/`R2` pre-merge deadline/sleep review, and Row 6's ingestion of real `--jobs=64` busy-CI failures); (b) **Provision a dedicated isolated cgroup/single-tenant stress worker later** for synthetic CPU-throttled runs off the shared worker pool.
   - _Recommendation:_ **(a) Omit synthetic worker load on the shared NativeLink fleet**, because shared workers lack OS CPU partitioning per slot (`worker-macos.json5`, `linux_remote_action_sandbox.sh`) and busy loops on them directly degrade co-resident CI and developer builds.
4. **Owner Decision D4 (worker pool for automatically filed flake-repair chores while `automation_paused` is active):**
   - _Options:_ (a) **Route to `DispatchPool::Main` (`source_automation_id = NULL`) under `flake_repair_filing` and `<= 2` open / `<= 2` daily caps**; (b) **Decouple `DispatchPool::Automation` from `automation_paused` for `CreationTrigger::FlakeRepair`**; (c) **Hold behind `automation_paused`**.
   - _Recommendation:_ **(a) Route to `DispatchPool::Main` with `source_automation_id = NULL` and `<= 2` open chores**, matching `project_postmortem_sweep` with an instant one-command off-switch (`bossctl flags set flake_repair_filing off`).
5. **Owner Decision D5 (initial default of `flake_repair_filing` when Row 7 merges):**
   - _Options:_ (a) **Default `true`** (immediately filing `<= 2` top harm-ranked repairs/day after Row 6 has populated `flake_incidents`); (b) **Default `false`** until manually flipped on.
   - _Recommendation:_ **(a) Default `true`**, matching repository kill-switch policy while bounded to at most 2 open chores.

### Operational risks and mitigations

- **All-agent burst arriving mid-wave on Buildkite or developer burst on NativeLink:** _Mitigation:_ `concurrency: 1` holds at most `1 / 28` `bazel-any` (`1 / 12` Linux) and `1 / 24` `macos-arm64` agents; 3 setup checkpoints yield in `<= 30 s`; `--jobs=4`/`8` leaves `>93%` of remote slots free; BEP queue wait `> 10 s` yields after the wave; and the `150 s` wave lease caps worst-case single-agent drain at `155 s` while keeping hub queue age `<= 210 s < 240 s`.
- **Reviewer false alarms on valid polling helpers:** _Mitigation:_ Restricted to `confidence: "high"` named `R1`–`R5` matches on changed test lines, verified against enclosing callers by the supervisor, and instantly reversible via `bossctl flags set pr_review_flaky_test_patterns off`.
- **One-time Buildkite setup for Row 4:** `.buildkite/pipeline-flake-check.yml` ships inert until `flunge/mono-flake-check`, its `0 * * * *` schedule, and `MONO_FLAKE_CHECK_BK_READ_TOKEN` are configured in Buildkite (disclosed prominently in Row 4's PR body; Row 4 skips cleanly with `exit 0` until the secret is present, and Row 8 transitions unverified repairs after 7 days to `verification_incomplete` rather than stalling).

## Proposed implementation task breakdown

Breakdown size: 8 entries (8 in-scope, 0 deferred) — Cut along eight single-capability seams: (1) PR review rubric and non-blocking env-mutation checkleft warning behind a runtime engine flag, (2) owner-approved demotion of flaky_test_gate.py to a lightweight non-blocking warning, (3) structured v2 Linux and macOS CI test-failure artifacts, (4) the lowest-priority post-merge Buildkite spare-capacity runner (with partial-run carry-forward for Flake-Repair-Target and FLAKE_REPAIR_VERIFY_TARGETS re-verifications, omitting synthetic worker CPU burners per Decision S3), (5) the pure boss-flake-ranker leaf crate landed on its own first, (6) Buildkite artifact ingestion across main, merge-queue, PR, and post-merge builds into WorkDb, (7) guarded automatic root-cause repair filing (enforcing Flake-Repair-Target trailers in both commit message and PR body), and (8) post-fix verification with missing-trailer fallback, 7-day real-CI busy-load observation, and bounded verification_incomplete expiry. Success against "Fewer builds and merges fail because of flaky tests, without making merging slower or harder" is measured over a rolling 14-day window against the 2026-12-23..2026-12-30 flake-isolated baseline (4.93 confirmed flake-caused failed_checks merge-queue removals per 100 merged PRs [17/345] and ~2.3 flake-caused non-gate failed PR builds per 100 PR builds, reporting the 1.90/100 flaky_test_gate blocks separately): both flake-caused rates must decline while p50/p90 PR bazel-build-test duration (9.7m / 37.3m) and merge-queue wait (17.1m / 85.8m) do not regress.

### Add runtime-flagged flaky-test pattern guidance to PR review and env-mutation warning to checkleft

Equip Boss's read-only PR reviewers with named-pattern checks (R1-R5) behind a runtime engine off-switch (pr_review_flaky_test_patterns, default on) and add a non-blocking checkleft warning on process environment mutation in tests, delivering "Reviewers look for patterns that often cause flakiness and push back on them" toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder." Drops any blocking fixed-port lint so zero new pre-merge blocking checks are added.

Task kind: project_task

Major deliverables:

1. Add boss-feature-flags flag pr_review_flaky_test_patterns (default_enabled: true) and thread it from worker_spawn.rs through ReviewBriefPacket into render_rubric_section, render_delta_rubric_section, render_remediation_rubric_section, and render_post_merge_reviewer_initial_prompt so toggling bossctl flags set pr_review_flaky_test_patterns off immediately restores the previous prompts without restart.
2. Add FLAKY_TEST_PATTERNS_RUBRIC (patterns R1-R5 grounded in 47 merged fixes, existing helper pointers such as wait_until, tokio::time::pause, NowGuard, ManualRefetchClock, ProcessGroupChild, and open_db, acceptable-idiom exclusions, and high-confidence/high-severity gating on changed test lines) plus the matching supervisor false-alarm rejection rule in render_supervisor_initial_prompt (also gated on pr_review_flaky_test_patterns).
3. Add non-blocking checkleft warning test/no-unisolated-env-mutation (severity: warning, changed_lines_only: true on Rust set_var/remove_var and Swift setenv/unsetenv in test paths, backed by 13 merged flake-fix PRs) to root CHECKS.yaml with config tests.

Likely changed files:

- `CHECKS.yaml`
- `tools/checkleft/src/config/tests.rs`
- `tools/boss/engine/feature-flags/src/flags/pr_review_flaky_test_patterns.rs` (new)
- `tools/boss/engine/pr-review/src/brief.rs`
- `tools/boss/engine/pr-review/src/render.rs`
- `tools/boss/engine/pr-review/src/delta_render.rs`
- `tools/boss/engine/pr-review/src/post_merge_render.rs`
- `tools/boss/engine/pr-review/src/supervisor_render.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`

Estimated size: ~9 files / ~340 changed lines

Reasoning: Cheapest standalone improvement: ships first with zero CI pipeline or database dependencies to deliver "Fewer builds and merges fail because of flaky tests, without making merging slower or harder" by catching risky patterns (including the 11/47 load-sensitive <1s deadline and sleep shapes) in ~8% of PRs during review, with an instant runtime flag to restore prior review behavior.

Scope: in-scope

Effort: small

Dependencies: none

### Demote flaky_test_gate from a blocking PR failure to a direct-test-diff non-blocking warning

Execute Decision S1 (once approved by the repo owner) by converting flaky_test_gate.py from a blocking check with sticky flaky-changed-test: commit statuses and whole-crate CODE_ATTRIBUTES expansion into a lightweight non-blocking warning annotation and direct-test-diff changed_in_branch tag in flaky-tests.json (ingested from PR builds in Row 6). Eliminates 22 PR build blocks/week (54.5% unrelated crate-wide collateral blocks) toward "without making merging slower or harder."

Task kind: project_task

Major deliverables:

1. Update .buildkite/steps/flaky_test_gate.py and .buildkite/steps/bazel-build-test.sh so pass-on-retry targets whose own test srcs/data/rule changed in the branch diff emit a non-blocking Buildkite warning annotation and stamp changed_in_branch: true in flaky-tests.json, dropping CODE_ATTRIBUTES crate-wide expansion and removing flaky-gate-run / flaky-changed-test: GitHub commit-status writes.
2. Add runtime environment switch CI_FLAKY_TEST_GATE_MODE=warn|off|fail (default warn) so behavior can be toggled in Buildkite settings without a pipeline commit.
3. Update .buildkite/REQUIRED_CHECKS.md, .buildkite/README.md, and .buildkite/steps/tests/flaky_report_test.py for non-blocking warning mode and exit-0 branch verification.

Likely changed files:

- `.buildkite/REQUIRED_CHECKS.md`
- `.buildkite/README.md`
- `.buildkite/steps/bazel-build-test.sh`
- `.buildkite/steps/flaky_test_gate.py`
- `.buildkite/steps/report-flaky-tests.py`
- `.buildkite/steps/tests/flaky_report_test.py`

Estimated size: ~6 files / ~230 changed lines

Reasoning: Directly supports "New flaky tests may land" and "Fewer builds and merges fail because of flaky tests, without making merging slower or harder" by removing pre-merge collateral PR blocks while passing direct-test-diff retry attribution into PR artifact ingestion.

Scope: in-scope

Effort: small

Dependencies: none

### Emit structured flaky and failed test artifacts across Linux and macOS CI

Extend report-flaky-tests.py and mac-app-build.sh so both Linux and macOS CI steps upload a backward-compatible v2 flaky-tests.json artifact recording final FAILED and TIMEOUT test targets alongside FLAKY pass-on-retry targets, with local and remote cache-replay provenance and XCTest/Swift failing-case extraction. Supplies structured cross-platform failure evidence toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder" without changing retry counts or step latency.

Task kind: project_task

Major deliverables:

1. Extend .buildkite/steps/report-flaky-tests.py (preserving all v1 fields and FLAKY annotations) with schema_version: 2, step_key, invocation_id, execution_info.cachedRemotely provenance, and a failed_tests array capturing final FAILED/TIMEOUT targets and parsed Rust libtest, JUnit, and XCTest failing case names.
2. Wire .buildkite/steps/mac-app-build.sh to write Build Event Protocol JSON for its app/macOS-only and installer test runs and invoke report-flaky-tests.py on pass and fail while preserving single-attempt execution and original exit codes.
3. Add fixture unit tests in .buildkite/steps/tests/flaky_report_test.py covering final FAILED/TIMEOUT extraction, remote-cache replay flags, macOS XCTest failure logs, and exit-code preservation.

Likely changed files:

- `.buildkite/README.md`
- `.buildkite/REQUIRED_CHECKS.md`
- `.buildkite/steps/bep_test_events.py`
- `.buildkite/steps/report-flaky-tests.py`
- `.buildkite/steps/mac-app-build.sh`
- `.buildkite/steps/tests/flaky_report_test.py`
- `.buildkite/steps/tests/BUILD.bazel`

Estimated size: ~7 files / ~450 changed lines

Reasoning: Provides the unified Linux and macOS structured evidence contract consumed by both the post-merge runner and Boss's flake ranker toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Scope: in-scope

Effort: medium

Dependencies: none

### Run lowest-priority post-merge flake checks on new, changed, and repaired tests during spare capacity

Add the hourly scheduled Buildkite pipeline configuration (.buildkite/pipeline-flake-check.yml, concurrency: 1 per pool) and runner for Linux and macOS that checks Priority-0 repaired targets (from Flake-Repair-Target commit trailers over a 7-day repair window or FLAKE_REPAIR_VERIFY_TARGETS fallback env, carrying partial non-cached pass counts forward across yields or 150s cutoffs until 20 fresh runs complete) ahead of newly added/modified test cases within a 48-hour main window using 15 isolated case runs plus 5 shared module/class-concurrency runs (no synthetic host CPU burners, per Decision S3). Enforces Buildkite job priority -10, NativeLink --remote_execution_priority=-10, multi-checkpoint setup and between-wave yielding via a two-scope read-only Buildkite secret (skipping exit 0 on any query failure), --jobs=4/8 remote caps, a 150-second wave lease (< 240s hub priority-bypass cliff), and calibrated 120m Linux / 90m macOS daily caps (~95-100% daily coverage), delivering "After merge, lower-priority automation checks new tests for flakiness when there is spare capacity" toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Task kind: project_task

Major deliverables:

1. Add CI_REMOTE_PRIORITY_POST_MERGE_FLAKE_CHECK=-10 and the post-merge-flake-check build type to .buildkite/steps/remote-execution.sh (with tests in remote_execution_test.sh and docs in .buildkite/README.md) so post-merge actions queue below merge-queue (20), main (10), PR (5), and developer/agent (0) actions.
2. Implement .buildkite/pipeline-flake-check.yml (concurrency: 1 per OS pool, priority: -10), .buildkite/steps/post-merge-flake-check.sh, and .buildkite/steps/post_merge_flake_check.py with MONO_POST_MERGE_FLAKE_CHECK_ENABLED off-switch, read-only MONO_FLAKE_CHECK_BK_READ_TOKEN secret loading (unset before Bazel runs; fail-safe exit-0 skip on missing secret or API failure), setup + between-wave capacity checks, Priority-0 repair selection (from Flake-Repair-Target trailers over a 7-day window and FLAKE_REPAIR_VERIFY_TARGETS build env, carrying partial completed BEP pass counts forward across wave yields or 150s cutoffs to run only the remaining 20 - cumulative_fresh_passes runs) ahead of 48h diff-to---test_filter extraction, 15 isolated + 5 shared module/class runs (--runs_per_test_detects_flakes, untouched caches), --jobs=4/8 caps, 150s wave lease, and 120m Linux / 90m macOS daily caps.
3. Upload flaky-tests.json and flake-check-summary.json (recording per-wave and cumulative executed_fresh_passes, executed_fresh_failures, tested_main_sha, verification_for_commit, introduced_by_commit/pr, yields, and expired items) plus Buildkite annotations, with unit tests covering partial-run carry-forward after yield/150s cutoff, FLAKE_REPAIR_VERIFY_TARGETS fallback selection, diff-to-filter fallback, and API-failure skip.

Likely changed files:

- `.buildkite/README.md`
- `.buildkite/pipeline-flake-check.yml` (new)
- `.buildkite/steps/BUILD.bazel`
- `.buildkite/steps/remote-execution.sh`
- `.buildkite/steps/post-merge-flake-check.sh` (new)
- `.buildkite/steps/post_merge_flake_check.py` (new)
- `.buildkite/steps/tests/BUILD.bazel`
- `.buildkite/steps/tests/remote_execution_test.sh`
- `.buildkite/steps/tests/post_merge_flake_check_test.py` (new)
- `.buildkite/steps/tests/post_merge_flake_check_test.sh` (new)

Estimated size: ~10 files / ~1080 changed lines

Reasoning: Proactively exercises newly merged and recently repaired tests 20x across Linux and macOS using idle fleet capacity without delaying PR/merge builds or disturbing sibling worker slots, directly serving "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Scope: in-scope

Effort: medium

Dependencies: Emit structured flaky and failed test artifacts across Linux and macOS CI

### Create focused boss-flake-ranker crate for pure flake classification, harm ranking, and repair briefs

Land the standalone, dependency-minimal tools/boss/engine/flake-ranker leaf crate on its own before database and sweep wiring. Implements v1/v2 flaky-tests.json and flake-check-summary.json parsing, local/remote cache-replay filtering, transient-infrastructure exclusion inputs, nondeterminism vs deterministic-main-break vs single-PR-regression classification, lexicographic harm ranking (mq_removals, pr_builds_failed, retry_and_postmerge_score), and root-cause repair brief and Flake-Repair-Target trailer formatting/parsing toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Task kind: project_task

Major deliverables:

1. Create tools/boss/engine/flake-ranker (minimal Bazel visibility, zero upward dependencies on work-db, core, or app) with typed parsers for v1/v2 flaky-tests.json (including changed_in_branch), flake-check-summary.json (including partial/cumulative executed_fresh_passes and verification_for_commit), and Flake-Repair-Target trailers.
2. Implement pure cache-replay filtering, infrastructure-verdict exclusion, same-commit and cross-lineage nondeterminism classification (separating deterministic main breaks and PR-local breaks from flakes), and 7-day lexicographic harm ranking (mq_removals, pr_builds_failed, retry_and_postmerge_score).
3. Implement deterministic repair-brief and Flake-Repair-Target trailer formatting plus unit tests over Linux, macOS XCTest, cache-replay, deterministic-break, and partial post-merge summary fixtures.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/flake-ranker/BUILD.bazel` (new)
- `tools/boss/engine/flake-ranker/Cargo.toml` (new)
- `tools/boss/engine/flake-ranker/src/lib.rs` (new)
- `tools/boss/engine/flake-ranker/src/ranking.rs` (new)
- `tools/boss/engine/flake-ranker/src/brief.rs` (new)

Estimated size: ~7 files / ~560 changed lines

Reasoning: Follows the modular crate rule by landing pure classification, harm ranking, and trailer/brief parsing and formatting first in an isolated crate with fast unit tests, supporting "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Scope: in-scope

Effort: medium

Dependencies: Emit structured flaky and failed test artifacts across Linux and macOS CI

### Ingest CI, PR, and post-merge flake artifacts into WorkDb behind flake_observation_sweep

Add bounded Buildkite artifact reading to CiLogReader, a WorkDb migration for flake_ingestion_cursors, flake_incidents, and flake_observations, and a 300-second engine observation sweep behind the flake_observation_sweep runtime off-switch. Discovers finished builds across main, merge-queue, PR branches, and mono-flake-check within a bounded <= 25 bk calls / <= 10 artifact downloads per 5-minute pass budget (fetching artifacts only on failed test jobs, bazel-flaky-\* annotated PR/CI builds, and mono-flake-check runs) and persists ranked harm metrics toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Task kind: project_task

Major deliverables:

1. Extend tools/boss/engine/ci-log-reader with bounded Buildkite build-annotation discovery and artifact download for flaky-tests.json and flake-check-summary.json across flunge/mono (main, merge-queue, and PR builds) and flunge/mono-flake-check.
2. Add a unique UTC WorkDb migration creating flake_ingestion_cursors, flake_incidents, and flake_observations with 30-day raw observation retention, idempotent occurrence keys, merge-poller queue-removal linking, and registered sweep_read_budget_tests.rs coverage.
3. Wire a 300-second engine sweep in core behind boss-feature-flags flag flake_observation_sweep (default_enabled: true, starting from a first-boot high-water mark, capped at <= 25 bk calls and <= 10 report-bearing builds per pass) with restart/idempotency and budget tests.

Likely changed files:

- `tools/boss/engine/ci-log-reader/BUILD.bazel`
- `tools/boss/engine/ci-log-reader/src/lib.rs`
- `tools/boss/engine/ci-log-reader/src/artifacts.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/flake_observation_sweep.rs` (new)
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/work-db/Cargo.toml`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/flake_incidents_migration.rs` (new)
- `tools/boss/engine/work-db/src/flake_incidents.rs` (new)
- `tools/boss/engine/work-db/src/tests/sweep_read_budget_tests.rs`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/src/flake_observation_sweep.rs` (new)

Estimated size: ~14 files / ~720 changed lines

Reasoning: Connects live main, merge-queue, PR (including changed_in_branch retry warnings), and post-merge Buildkite artifacts into durable harm-ranked incidents within a ~2.6 avg / <= 25 max bk-call budget per pass, serving "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Scope: in-scope

Effort: medium

Dependencies: Create focused boss-flake-ranker crate for pure flake classification, harm ranking, and repair briefs

### Automatically file capped, deduplicated root-cause flake-repair chores

Add guarded automatic creation of root-cause flake-repair chores behind the independent flake_repair_filing runtime off-switch (default on), filing top harm-ranked incidents (<= 2 open repairs, <= 2 created per rolling 24h) with source_automation_id = NULL so repairs dispatch in DispatchPool::Main while scheduled cron automations remain paused. Includes cross-board deduplication against open manual and automated items, introducing-PR blame, delivery-gate enforcement requiring Flake-Repair-Target trailers in both the branch tip commit message and PR body so every squash/merge method preserves it onto main, and bandaid-diff rejection toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Task kind: project_task

Major deliverables:

1. Add CreationTrigger::FlakeRepair and CREATED_VIA_FLAKE_REPAIR_PREFIX ("flake-repair:") in boss-protocol and work-db provenance, plus the independent boss-feature-flags runtime off-switch flake_repair_filing (default_enabled: true).
2. Implement BEGIN IMMEDIATE transactional repair chore filing (max 2 open flake-repair:\* items, max 2 created per rolling 24h, deduplicated against both flake-repair:<target> and any open manual or automated task matching the target or failing case via broadened task_targets/automation-dedup checks), enriching briefs with introducing main commit/PR blame (from flake-check-summary.json or bounded read-only git log -S) and the exact Flake-Repair-Target: <target> [filter=<case>] trailer.
3. Enforce in finalize_passes.rs on flake-repair:\* delivered completions both (a) ci_log_reader::bandaid checks rejecting retries, flaky = true, #[ignore], XCTSkip, timeout inflation, cache bypasses, or deleted assertions and (b) presence of the expected Flake-Repair-Target trailer in both the tip commit message and PR body, covered by delivery-gate, cap, and dedupe tests.

Likely changed files:

- `tools/boss/protocol/src/types/common.rs`
- `tools/boss/protocol/src/types/creation_trigger.rs`
- `tools/boss/engine/feature-flags/src/flags/flake_repair_filing.rs` (new)
- `tools/boss/engine/ci-log-reader/src/bandaid.rs`
- `tools/boss/engine/work-db/src/work_provenance_assembler.rs`
- `tools/boss/engine/work-db/src/task_targets.rs`
- `tools/boss/engine/work-db/src/flake_incidents.rs`
- `tools/boss/engine/work-db/src/flake_repair_filing.rs` (new)
- `tools/boss/engine/completion/src/finalize_passes.rs`
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/flake_observation_sweep.rs`
- `tools/boss/engine/core/src/flake_repair_filer.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/docs/operational-docs.md`

Estimated size: ~14 files / ~740 changed lines

Reasoning: Turns top harm-ranked flake incidents into bounded, deduplicated root-cause repair PRs whose Flake-Repair-Target trailer survives COMMIT_MESSAGES squash, PR_BODY squash, Trunk, and Merge Manager landings alike, advancing "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Scope: in-scope

Effort: medium

Dependencies: Ingest CI, PR, and post-merge flake artifacts into WorkDb behind flake_observation_sweep

### Verify merged flake repairs with missing-trailer fallback, partial-run accumulation, and 7-day ancestry checks

Close the verification loop after a flake-repair:\* PR merges at fix_commit_sha: inspect the landed main commit message for Flake-Repair-Target (triggering a one-shot mono-flake-check build with FLAKE_REPAIR_VERIFY_TARGETS if a manual merge stripped it), accumulate >= 20 observed non-cached passes across partial or yielded mono-flake-check runs descending from fix_commit_sha, require 7 full days of zero descendant failures across real busy daytime CI builds (covering load-dependent flakes that pass idle post-merge runs), transition unfinished 7-day checks to verification_incomplete instead of stalling in verifying, and escalate after 2 failed repair generations toward "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Task kind: project_task

Major deliverables:

1. On flake-repair:\* merge, record fix_commit_sha and fix_pr_url on flake_incidents in state verifying, inspect fix_commit_sha in the local shared repo store for Flake-Repair-Target, and when absent record trailer_missing_on_main = true and trigger one fallback Buildkite mono-flake-check build via CiLogReader passing FLAKE_REPAIR_VERIFY_TARGETS.
2. Accumulate observed non-cached post-fix passes across partial/rescheduled flake-check-summary.json runs whose tested_main_sha descends from fix_commit_sha (git merge-base --is-ancestor): transition verifying -> resolved once cumulative executed_fresh_passes >= 20 AND 7 days of real busy-CI builds pass with zero descendant failures, or transition verifying -> verification_incomplete (recording executed_fresh_passes/20 and reason) at 7 days if 20 fresh passes were never reached so no incident stalls in verifying.
3. Transition verifying or verification_incomplete -> regressed whenever a fresh failure occurs on a descendant of fix_commit_sha (ignoring older un-rebased commits as pre_fix), capping automatic re-filing at 2 generations in 30 days before halting auto-dispatch and raising one attention item, with tests covering partial-pass accumulation, missing-trailer fallback trigger, 7-day verification_incomplete expiry, and descendant regression.

Likely changed files:

- `tools/boss/engine/ci-log-reader/src/lib.rs`
- `tools/boss/engine/flake-ranker/src/lib.rs`
- `tools/boss/engine/flake-ranker/src/verification.rs` (new)
- `tools/boss/engine/work-db/src/flake_incidents.rs`
- `tools/boss/engine/work-db/src/flake_verification.rs` (new)
- `tools/boss/engine/core/runtime.bzl`
- `tools/boss/engine/core/src/flake_observation_sweep.rs`
- `tools/boss/engine/core/src/flake_repair_filer.rs`
- `tools/boss/engine/core/src/flake_post_fix_verifier.rs` (new)
- `tools/boss/docs/operational-docs.md`

Estimated size: ~10 files / ~580 changed lines

Reasoning: Prevents indefinite verifying stalls when runs yield or trailers are stripped while requiring both >= 20 fresh post-merge passes and 7 days of real busy-CI execution before declaring a flake resolved, completing "and a check afterwards that the flake is gone" for "Fewer builds and merges fail because of flaky tests, without making merging slower or harder."

Scope: in-scope

Effort: medium

Dependencies: Automatically file capped, deduplicated root-cause flake-repair chores, Run lowest-priority post-merge flake checks on new, changed, and repaired tests during spare capacity

Non-blocking merge-order hints:

- Demote flaky_test_gate from a blocking PR failure to a direct-test-diff non-blocking warning / Emit structured flaky and failed test artifacts across Linux and macOS CI: Both entries are independent and touch .buildkite/steps/report-flaky-tests.py, .buildkite/REQUIRED_CHECKS.md, and .buildkite/steps/tests/flaky_report_test.py; land flaky-gate-warning first if Decision S1 is approved immediately, and have whichever merges second forward-port both direct-test-diff changed_in_branch attribution and the v2 failed_tests schema preservingly.
- Emit structured flaky and failed test artifacts across Linux and macOS CI / Run lowest-priority post-merge flake checks on new, changed, and repaired tests during spare capacity: post-merge-flake-check depends on ci-failure-artifacts; both append documentation sections to .buildkite/README.md and test targets to .buildkite/steps/tests/BUILD.bazel.
