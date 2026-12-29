# Merge manager: land changes fast and keep main green

- **Date:** 2026-12-28
- **Status:** Proposed design for review; changes no runtime behavior and leaves the merge queue enabled
- **Project:** Merge manager: land changes fast and keep main green
- **Source baseline:** `802d9c8d` on `main`
- **Related:** [intelligent merge queue investigation (`mono#3739`)](https://github.com/spinyfin/mono/pull/3739), [main-red CI wait (`mono#4880`)](https://github.com/spinyfin/mono/pull/4880), [continuous CI flakiness investigation (`mono#4088`)](https://github.com/spinyfin/mono/pull/4088), [automatic merge intent (`mono#4465`)](auto-merge-intent-for-low-risk-prs.md), [merge-backend head contract](../investigations/auto-merge-backend-head-contract.md), [merge intent](../merge-intent.md), [human attention and urgent escalation](human-attention-getting-the-operator-s-attention-well.md), [required CI checks](../../../../.buildkite/REQUIRED_CHECKS.md)

Today, merging an already-green pull request in `spinyfin/mono` takes a median of 28.9 minutes (88 minutes at p90) waiting on merge-queue builds, while breakages and platform-only errors that still slip onto `main` can leave `main` red for 21 hours waiting for a human Merge click (`mono#5294`) as concurrent workers pile onto broken code. Furthermore, merge, conflict, and CI-repair logic lives tightly coupled inside Boss's monolithic engine crates and `state.db`, making it unusable outside Boss and expensive to rebuild. This design introduces **Merge Manager** (`tools/merge-manager`), a placement-agnostic, standalone-capable component with its own state and strict one-way boundaries that gates landings with fast deterministic checks, lands green PRs without a long queue wait once the queue is turned off, publishes a verified `main-green` pointer so new work never starts from broken or unverified code, and automatically repairs `main` breakages and flaky tests forward under deterministic plain-code validators.

## Scope vs. the ask

1. **What was asked** — Project goal: _"A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy."_ The brief requires: (a) comparing three landing models (**A. A queue that repairs**, **B. Land first, repair main**, **C. Land first, publish when green**) and re-testing `mono#3739`'s November 2026 conclusion against December's 28.9-minute queue latency and a 120-merge, 8-breakage day; (b) designing a placement-agnostic **merge manager** component (`AI writes fixes, plain code decides what lands`) obeying seven boundary rules — works without Boss from a TOML file, better with Boss extras, narrow ports for host/CI/fixer/context/notifications, owns its own database without reading Boss's, zero `tools/boss/engine` imports so neither rebuilds the other, placement-agnostic contract tested across two placements (informed by `cube` and `checkleft`), and one owner per decision during transition; (c) covering all ten operational requirements (dual-platform Linux/macOS `main` watching within a tight GitHub/Buildkite call budget, 4-way deterministic classification, single-flight prioritized forward breakage repair, root-cause flake repair building on `mono#4088`, trial-then-enforce auto-merge with wrong-fix safeguards and human-only exclusions, `last_green_sha` containment, active 2-attempt escalation, live + replay proof before turning the queue off, visibility, and kill switches); and (d) planning Phases 1 and 2 in small PRs while outlining Phase 3 (early warning to running workers) with zero tasks.

2. **What this design solves** — All of it, recommending **Model C (Land first, publish when green via a Merge-Manager-maintained `last_green_sha` / `refs/heads/main-green` pointer)** inside a standalone-capable `tools/merge-manager` daemon and library connected to Boss solely through `merge-manager-protocol`, a versioned gRPC contract, delivered across fifteen PR-sized entries (Phase 1 in Entries 1–12, replay harness in Entry 13, Phase 2 flakes in Entry 14, post-burn-in proof ledger in Entry 15; Phase 3 outlined only).

3. **Scope changes** —

   1. **Decision S1 (pin `bazel-build-test` to both Linux and macOS on `main` and repair PRs only, leaving ordinary PR builds unchanged).** Today `bazel-build-test` runs once per build on `bazel-any` (mixing Linux and macOS agents), which let `mono#5283` and `mono#5329` fail on macOS, pass on Linux, merge, and break `main` on macOS. Splitting Linux (`buildkite/mono/bazel-build-test`) and macOS (`buildkite/mono/bazel-build-test-macos`) on `main` (~38 builds/day) and repair PRs (selected by branch-name-independent signals — `MERGE_MANAGER_REPAIR=1` build env / `main-repair` PR label, with `Merge-Manager-Repair:` trailer fallback — so custom prefixes and opaque-hash branch names work) guarantees "`main` is green" means green on both OSes without doubling CI across ~47 open PRs or requiring GitHub ruleset edits. `mac-app-build` already runs in full on `main` and never skips (`.buildkite/steps/mac_app_build_decision.py:138-139`). Recommendation: approve.

   2. **Decision S2 (use gRPC between Boss and Merge Manager; first run Merge Manager as its own process on the same machine, listening on a local Unix socket).** An earlier version of this decision sent JSON over HTTP on a Unix socket. Reviewing it, the repo owner commented: _"My general preference is to use grpc between components like this rather than unix sockets. We don't have to follow this if there's a strong reason not to, but I think architecturally, it should be the first choice of binding between decoupled components in boss."_ No strong reason against it was found, so gRPC with Protobuf is now the only protocol between the two.
      - **Why gRPC fits:** `boss-engine` already links `tonic` and `prost` and already serves one set of gRPC services over both a Unix socket and TLS (`tools/boss/engine/client-grpc/src/transport.rs`), so this adds no third-party dependency and no code-generation setup. `tools/capture-service` already runs as a standalone gRPC component with no Boss engine dependency. The drawback is that messages cannot be read by eye on the wire; `merge-manager status --json` covers inspection.
      - **Why a Unix socket first:** gRPC and the listen address are separate choices. Boss, Merge Manager and the `gh`/`bk` logins it uses share one machine, and a socket file that only the same user can open needs no port and no certificates. Running on another machine later adds a TCP address with mutual TLS, and changes no message, service or calling code ([Section 6](#6-placement-agnostic-contract-lessons-from-cube-and-checkleft-and-first-placement)).
      - **Why not inside the engine process first:** linking `merge-manager-core` into `engine_lib` or `merge-manager-bridge` would relink the engine on every `merge-manager-core` edit and break Rule 5's build isolation. In-process placement stays available through an optional separate binary (`tools/boss/engine/inproc-host`), uses the same gRPC client and service over an in-memory connection, and runs the same contract tests.
      - **Cost:** ~250 lines (<0.5 PR) to supervise the separate process, plus ~400 more lines than the JSON version for the Protobuf contract and its compatibility tests, which land first as their own PR (Entry 2). Recommendation: approve.

   3. **Decision S3 (ship narrow deterministic `main_repair` auto-merge after trial mode without waiting for `mono#4465`; gate green-`main` flake auto-merge behind `main_auto_merge_flake_repairs`, default off).** The owner approved automatic merge for failing-`main` repairs on 2026-12-20; `mono#4465` is a 10-PR low-risk PR pipeline that hard-excludes `tools/boss/engine/**`, `tools/cube/**`, and `BUILD*`. Safe behaviors (`merge_manager_watching_enabled`, `main_auto_repair_breakages`, `main_auto_repair_flakes`, `main_last_green_base`) default on in `trial` mode (proposing repairs without landing); `main_auto_merge_repairs` defaults off until trial burn-in and replay verification pass, then lands qualifying repairs via head-bound `enqueuePullRequest(expectedHeadOid)` (queue on) or synchronous `mergePullRequest(expectedHeadOid)` (queue off) under plain-code test-preservation, addition-survival, blast-radius, and human-only path validators ([Section 5](#5-trial-mode-wrong-fix-safeguards-and-merging-the-repair)). Green-`main` pass-on-retry flake repairs keep their own default-off auto-merge switch for explicit owner opt-in. Recommendation: approve.

   4. **Decision S4 (prioritize Boss repair workers via an engine `main_repair` dispatch tier above `high`, not human-only `critical`).** `tools/boss/engine/work-db/src/critical_priority.rs:3-5` reserves `critical` for humans because it overrides operator dispatch pauses. A dedicated `main_repair` tier sorts ahead of all ordinary `high` work and reviews with one reserved main-pool overflow slot while still honoring operator pauses. Recommendation: approve.

   5. **Decision S5 (add a per-repository rebase-base setting to `cube`, set and cleared with a new `cube repo set-rebase-base` command).** The `main-green` starting point must be switchable at runtime, including for workers that are already running. A spawn-time environment variable or the presence of an `origin/main-green` branch cannot do that: both outlive the flag, and with watching off the branch stops advancing. `cube` has to learn the current state at the moment it rebases, and keeping that state in `cube`'s own store preserves the one-way engine-to-`cube` dependency. Recommendation: approve.

4. **Not delivered** — Turning off `spinyfin/mono`'s merge queue (an owner action after Entry 15's proof ledger); cross-PR blame for unmerged PR failures (out of scope; `mono#4880` waiting is reused); Phase 3 implementation tasks (outlined only, per brief); Trunk merge-queue auto-arming (`spinyfin/mono` uses GitHub Direct/queue, and Trunk lacks expected-head submission per `auto-merge-backend-head-contract.md`); a GitHub status-checks `CiProvider` (only Buildkite is shipped now); and `mono#4088`'s multi-tab `Window -> CI Health` analytics app.

## Verdict

1. **Choose Model C (`Land first, publish when green`) with a `refs/heads/main-green` + `last_green_sha` pointer** rather than a separate integration branch. Before landing any green PR, Merge Manager runs a serialized <2-second deterministic pre-land check (`git merge-tree` against `main` tip + 3,000-line combined file check), catching all textual conflicts (48/week) and 22% of semantic breakages (6/27 file-size crossings) with **zero Bazel build wait**. Once the merge queue is off, clean PRs land on `main` in **under a minute**; `main`'s own Linux + macOS CI then advances `main-green` when green or triggers one forward repair when red, while new work, local rebases (except one that must reach the tip to clear a conflict), and releases consume only verified `main-green` commits (never falling back to unverified `main@origin` on staleness or cold start).
2. **Decouple Merge Manager cleanly (`tools/merge-manager/{protocol,core,cli}` + `lib/rust/merge_resolvers`).** Plain code owns `merge-manager.db`, landing serialization, `main` watching, classification, trial holds, and repair merge validators; AI fixers (`StandalonePatchFixer` or `BossWorkerFixer`) hold zero merge credentials and only return proposed repair PRs. Boss depends only on `merge-manager-protocol`, enforced by forward and reverse compile-input boundary tests.
3. **Default safe watching and trial proposals ON, decouple watching from landing cutover, and prove before turning the queue off.** `merge_manager_watching_enabled`, `main_auto_repair_breakages`, `main_auto_repair_flakes`, and `main_last_green_base` default `true` in `trial` mode (proposing without landing), while `merge_manager_landing_enabled` (handoff of ordinary PR landings off legacy Boss paths) and `main_auto_merge_repairs` (click-free landing) default `false` until verified. The replay harness (Entry 13) and live trial/enforce ledger (Entry 15) run with `spinyfin/mono`'s merge queue still ON and derive numeric queue-off and queue-back-on thresholds from measured results.

Outcome success metrics (paired with today's baselines; queue-off thresholds still come from Entry 15, not invented here):

- **Time from requested merge to landed:** today **28.9 min median / 88 min p90** (with merge queue on); tracked in isolated-repo replay and post-cutover (target regime: <1 min once the owner turns the queue off).
- **Time from `main` break to repair landing and to confirmed green (`main-green` advanced):** today **no automated repair**, up to **21 h** (`mono#5294`, 2026-12-19); tracked stage-by-stage (median and p90).
- **Share of `main` breakages and recurring flakes repaired without a human click:** today **0%**; tracked separately by failure class (compile/Clippy, test expectation, 3,000-line split, macOS-only escape, flake).
- **Cumulative hours `main` is red (per week and per 8-breakage day):** today **12 red builds/week (4.5%)**, up to 21 continuous hours on one unmerged repair.
- **Wrong or harmful repairs alongside real volume:** `harmful_count == 0` **across at least 15 replayed conflict/escape episodes and the >= 14-day live window** (so zero repairs can never trivially pass).

Supporting boundary criteria (structural invariants): forward and reverse Bazel boundary checks prove that no compile or link action of the component reads anything under `//tools/boss/...`, and that no engine compile or link action (`engine_lib`, the app library, the `engine` binary, `merge-manager-bridge`) reads anything under `//tools/merge-manager/core/...` (runfiles and app packaging, which bundle the `merge-manager` binary, are outside this guarantee); standalone `merge-manager` runs end-to-end from `merge-manager.toml` with no Boss binary or DB; and pre-land checks catch textual conflicts and combined >3,000-line crossings in <2 seconds without a build.

## Comparing the three models (and re-testing `mono#3739`)

### Re-testing `mono#3739` against December 2026 measurements

On 2026-11-18, `docs/investigations/intelligent-merge-queue.md` (`mono#3739`) measured a **2.8-minute median** enqueue-to-merge for non-ejected PRs and a **4.3-minute median** passing queue build. Because a 2.8-minute pre-merge gate was nearly free while a red `main` poisoned every worker rebasing onto `main`, `mono#3739` recommended keeping the pre-merge gate rather than detecting breakages after landing.

By 2026-12-21 to 2026-12-28 (390 merges, ~56/day), that premise changed by an order of magnitude:

- **Queue latency grew 10x:** Final queue builds now take a **median of 14.3 minutes**, and last-enqueue-to-merge takes a **median of 28.9 minutes (p90 88 minutes)** — more than twice the PR's own final CI (**11.6 minutes**).
- **The queue still did not keep `main` green:** `main` ran 269 builds with **12 red (4.5%)**, including macOS escapes (`mono#5283`, `mono#5329`) and combined-test regressions (`mono#5029` + `mono#5146` -> `mono#5294`), leaving `main` red for **21 hours** while 15 workers started on the broken tip.
- **Which `mono#3739` conclusions still hold:**
  1. **Affected-target parallel lanes still do not pay:** Only ~10% of co-queued PR pairs are target-disjoint, and ~46% touch `BUILD`/`.bzl` or global barrier files.
  2. **Flakes/infra (~50% of failed-check ejections) and mechanical textual conflicts (~40–45% lockfiles and same-spot insertions) dominate churn** and belong to plain-code retries and deterministic resolvers, not full agent sessions.
  3. **The resolution ladder and strict patch validators hold:** `Tier 0 (infra retry) -> Tier 1 (deterministic lockfile/keep-both resolvers) -> Tier 2 (bounded model fix validated in trial/shadow mode first) -> Tier 3 (full worker agent) -> Tier 4 (human escalation)`, paired with Incident 002's deletion/addition-survival tripwire and _"the model proposes; plain code decides."_
  4. **Why `mono#3739`'s objection to post-land detection flips under Model C:** `mono#3739` compared pre-merge gating against **Model B** (where every worker and rebase consumes raw `main` tip). **Model C** severs that coupling: PRs land immediately, while workspaces, local rebases, and releases consume only `main-green` (`last_green_sha`).

### Cheap pre-landing checks and textual conflicts across all three models

In the December 21–28 window, the queue saw **48 textual conflict evictions** plus **27 semantic breakages** (16 compile/Clippy errors, 5 test expectations, and **6 files crossing the 3,000-line limit**) and **29 flaky/load-sensitive test failures**.

Before landing a PR in _any_ model, Merge Manager serializes landings per repository and runs a **<2-second, zero-Bazel-build pre-land check** on a persistent bare/worktree scratch repo:

1. **Exact-tip `git merge-tree --write-tree <main_tip> <pr_head>`:** Detects 100% of textual conflicts in ~50 ms against the exact just-landed `main` commit. _What is missing from Boss's current conflict path:_ today `conflict_ladder.rs` waits for GitHub's lazy `mergeable` recomputation (which lags up to 120 seconds — `GITHUB_AGREEMENT_SECS` — after a merge, causing back-to-back landings to race stale `MERGEABLE` reads) or learns about conflicts only after a queue eviction. Running `git merge-tree` synchronously inside Merge Manager's landing lock closes that race completely and routes textual conflicts straight into the shared deterministic resolvers (`Cargo.lock`, `MODULE.bazel.lock`, keep-both insertions in `lib/rust/merge_resolvers`) and, if unresolvable mechanically, to a conflict fixer before landing.
2. **Combined-tree static checks (no compile):** On every file touched by the merged tree, check `CHECKS.yaml`'s **3,000-line `max_lines` limit**, conflict markers, and forbidden `boss-ism/file-text-leakage` patterns. This catches **all 6 of the 27 semantic breakages (22%)** _before_ landing — returning a typed `PreLandOutcome::NeedsSplitFix` outcome that routes the PR into Boss's existing `conflict_watch` / split-revision path (or `StandalonePatchFixer` in standalone mode) without breaking `main` or spending a CI build!

### Three-model comparison (including a 120-merge, 8-breakage day)

On a peak day with **120 merges** (~1 merge every 6 minutes across a 12-hour day) and **8 post-PR breakages** (roughly 2 of 8 — 22%, matching 6 of 27 in the measured week — are 3,000-line crossings caught pre-land, leaving **~6 breakages reaching `main`**):

| Dimension                                       | Model A: A queue that repairs                                                                                                                                                                                                  | Model B: Land first, repair `main`                                                                                                                                                                          | Model C: Land first, publish when green (Recommended)                                                                                                                                                                                                                                                                                                |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Time from "merge" to landed**                 | **30–60+ min median, 2–3+ hr p90** at 120 merges/day: 14.3-min queue builds + speculative chain restarts on 8 breaks + flakes (`(1-p)/p ≈ 5` max chain; holding the queue for an in-queue repair stalls everything behind it). | **< 1 minute** for clean PRs (~2s pre-land check + synchronous `mergePullRequest`).                                                                                                                         | **< 1 minute** for clean PRs (~2s pre-land check + synchronous `mergePullRequest`).                                                                                                                                                                                                                                                                  |
| **Time from "merge" to known good**             | Same as time to landed (**30–60+ min**).                                                                                                                                                                                       | **6–24 min** (`main` build) when green; **~31.5 min median to repair landing** and **~37.5–43.5 min (~40 min midpoint) to confirmed green** (plus human click `H` on ~25–35% assertion-touching breakages). | **6–24 min** (`main-green` advances on green `main` build); **~31.5 min median to repair landing** and **~37.5–43.5 min (~40 min midpoint) to confirmed green** (plus human click `H` on ~25–35% assertion-touching breakages).                                                                                                                      |
| **What other work & releases see while broken** | `main` stays green (except platform escapes unless every queue build runs both Linux and macOS).                                                                                                                               | **Broken `main` tip!** Across ~3.5–4.7 cumulative red hours (~4.7–6.3 h if all 8 reach `main`), ~30–40% of worker spawns and rebases pull broken `main` and fail CI.                                        | **Known-good `main-green` (`last_green_sha`) only!** Workers, rebases, and releases keep using the verified commit however old it is (escalating past 24h) and hold on cold start until a verified ancestor exists — never consuming unverified or broken commits.                                                                                   |
| **How culprit is identified**                   | Exact queued entry (or batch of `b`).                                                                                                                                                                                          | Commit window `(last_green_sha..=failing_sha]` (at 1 merge / 6 min and ~8–10 min build fail, typically **1–2 commits**), intersected with failing paths/crates.                                             | Same narrow **1–2 commit** `(last_green_sha..=failing_sha]` window + colliding-PR path/symbol intersection.                                                                                                                                                                                                                                          |
| **Extra CI load (120-merge day)**               | **+150 to +180 full builds/day** (120 queue entries + ~30–60 speculative rebuilds after failures; doubled again if dual-OS).                                                                                                   | **0 queue builds**; only `main` push builds (naturally coalesced by Buildkite during bursts) + ~6–8 repair PR builds.                                                                                       | **0 queue builds**; only `main` push builds (Linux + macOS `bazel-build-test`) + ~6–8 repair PR builds.                                                                                                                                                                                                                                              |
| **New machinery**                               | Custom speculative chain scheduler, candidate `boss-queue/*` branches, chain invalidation/bisection, in-queue patch splicing.                                                                                                  | `main` watcher, classifier, single-flight forward repairer, exact-head repair merger.                                                                                                                       | Model B + `refs/heads/main-green` pointer advancement and `last_green_sha` base selection (2 small hooks).                                                                                                                                                                                                                                           |
| **120-merge, 8-breakage day behavior**          | Queue depth saturates whenever two breakages or flakes hit back-to-back; every developer and agent waits 30–120+ minutes to land.                                                                                              | PRs land in <1 min, saving ~55+ PR-hours of queue wait, **but** ~3.5–4.7 cumulative red hours (+ `~1.5–2 × H` for assertion-touching holds) poison concurrent worker runs.                                  | PRs land in <1 min; roughly 2 of 8 breakages (22%) are 3,000-line crossings caught pre-land in <2s; ~6 breakages heal forward in **~3.5–4.7 cumulative red hours to confirmed green** (+ `~1.5–2 × H` human-click wait on ~25–35% assertion-touching breakages; ~4.7–6.3 h + `~2–3 × H` if all 8 reach `main`) with **zero poisoned worker starts**. |

#### Two forms of Model C: pointer vs. separate integration branch

Model C can separate "landed" from "known good" in two ways:

1. **Separate integration branch (`integration` receives PR merges; `main` fast-forwards on green):** Requires retargeting every open and future PR (`gh pr create`, `cube pr create`, GitHub default branch or rulesets, external scripts) from `main` to `integration`. On GitHub, merging into a non-default branch does not trigger default-branch issue auto-close or standard "merged to `main`" semantics unless `integration` _is_ made the default branch (which puts unverified commits back on the default checkout anyway). It also breaks Boss's existing single-default-branch invariant.
2. **PRs land on `main`; Merge Manager maintains `last_green_sha` and fast-forwards `refs/heads/main-green` on GitHub (Recommended):** Every PR targets `main` unchanged and merges via standard GitHub squash merge in <1 minute. Whenever a `main` commit passes all four Linux + macOS watched gates, Merge Manager advances `last_green_sha` in `merge-manager.db` and updates `refs/heads/main-green` on GitHub (`PATCH git/refs/heads/main-green`). Existing release jobs (`boss-release`, NativeLink release) already wait on `main`'s verification steps; Boss workers and `cube workspace local-rebase` base onto `last_green_sha`; and standalone non-Boss developers/CI scripts simply branch or release from `origin/main-green`! This requires **zero** PR retargeting and works identically with or without Boss.

## Goals

- Provide a standalone-capable, placement-agnostic **Merge Manager** component (`tools/merge-manager`) with zero `tools/boss` dependencies, its own SQLite database, narrow host/CI/fixer/context/notification ports, and deterministic plain-code landing authority.
- Land ready PRs cleanly with <2-second pre-land textual-conflict (`git merge-tree`) and combined 3,000-line file-size gates (plus mechanical lockfile/keep-both resolution), and verify every `main` and repair build on **both Linux and macOS**.
- Maintain a monotonic known-good `last_green_sha` (`refs/heads/main-green`) so ordinary worker spawns and local rebases do not start from broken or unverified `main` commits (except a rebase that must reach the tip to clear a conflict).
- Detect `main` breakages and recurring flaky tests within a tiny GitHub/Buildkite API budget (<8% of GraphQL quota during normal polling, plus bounded cursor catch-up after restarts), separate infrastructure retries from code/test repairs, dispatch at most one prioritized forward repair, run repairs in `trial` mode before `enforce` auto-merging under strict test-preservation, addition-survival, and human-only validators, and escalate actively after two failed attempts or 24-hour `last_green_sha` staleness.
- Prove both standalone and Boss-integrated operation on real `main` failures and >=15 historical replays with the merge queue still ON before proposing numeric queue-off and queue-back-on thresholds.

## Non-goals

- Turning off `spinyfin/mono`'s merge queue during implementation, automatically reverting merged features, skipping/weakening tests, raising retry counts/timeouts/size limits, or busting Bazel caches.
- Building a speculative multi-lane custom merge queue scheduler (Model A) or cross-PR failure attribution for unmerged PRs.
- Implementing Phase 3 (early symbol-rename warnings to running workers) in this plan — outlined only, per brief.
- Building `mono#4088`'s multi-tab `Window -> CI Health` historical analytics dashboard, a GitHub status-checks `CiProvider`, or Trunk expected-head auto-arming.

## Alternatives considered

- **Model A (A queue that repairs) and Model B (Land first without `main-green` isolation):** Rejected for the quantitative latency, CI-load, and blast-radius reasons established in [Comparing the three models](#comparing-the-three-models-and-re-testing-mono3739).
- **Keep merge and `main`-repair logic inside `boss-engine` crates (`merge-poller` / `core` / `work-db`) instead of extracting `tools/merge-manager`:** Rejected because it violates the owner's component-boundary direction: external repositories without Boss could not run it, every edit would continue recompiling `engine_lib` and `bossctl`/`Boss.app`, and landing vs. board concerns would stay entangled in `state.db`.
- **Wait for `mono#4465` (`BOSS_AUTO_MERGE.json` + background coordinator LLM gatekeeper) to merge repairs:** Rejected because `mono#4465` limits diffs to 8 files / 200 lines, hard-excludes `tools/boss/engine/**`, `tools/cube/**`, and `BUILD*` (disqualifying nearly all 27 real December `main` collisions), and puts an LLM coordinator in the merge-decision seat rather than plain deterministic validators (_"AI writes fixes, plain code decides what lands"_).
- **Run dual-platform `bazel-build-test` on every PR branch push:** Rejected because running macOS `bazel-build-test` across ~47 active PRs more than doubles Mac CI load to catch a 0.5% escape rate (`mono#5283`, `mono#5329`), whereas running dual-platform verification on `main` pushes and repair branches guarantees `main` and its fixes are green on both OSes at <10% of the fleet cost.

## Chosen approach

### Component boundary and placement architecture

```mermaid
flowchart LR
  subgraph Boss["Boss (optional integration)"]
    Engine["boss-engine + merge-manager-bridge"]
    Workers["Boss worker pool + AI review"]
    UI["macOS/iOS Chrome, Kanban, CoordinatorChat"]
  end
  subgraph Protocol["Stable Wire Boundary"]
    Proto["tools/merge-manager/protocol\n(merge_manager.v1 gRPC contract, idempotent RPCs)"]
  end
  subgraph MM["tools/merge-manager (zero tools/boss deps)"]
    Core["merge-manager-core\n(pre-land gates, watcher, classifier, validators)"]
    DB[("merge-manager.db\n(SQLite WAL)")]
    CLI["merge-manager CLI & daemon\n(merge-manager.toml)"]
    Fix["StandalonePatchFixer\n(lib/rust/merge_resolvers + bounded patch)"]
  end
  Engine -->|"generated gRPC client"| Proto
  Proto -->|"gRPC over a Unix socket (first version), in-memory, or TCP with mutual TLS"| Core
  Core --> DB
  CLI --> Core
  Core -->|Fixer port| Fix
  Core -.->|"Fixer, Context and Notifier requests on the WatchEvents stream"| Engine
  Engine --> Workers
  Engine --> UI
```

#### 1. Works without Boss (standalone setup)

A team with a GitHub repository and Buildkite CI runs Merge Manager with **one binary (`merge-manager`), one TOML file, `git`, `gh`, and `bk`** — no Boss engine, app, Cube pool, or `state.db`:

```toml
# merge-manager.toml
state_db = "/var/lib/merge-manager/merge-manager.db"
listen = "unix:/var/run/merge-manager/merge-manager.sock" # gRPC; same machine, same user

[repo]
slug = "spinyfin/mono"
default_branch = "main"
known_good_branch = "main-green"
scratch_dir = "/var/lib/merge-manager/scratch-mono"
watched_checks = [
  "buildkite/mono/bazel-build-test",
  "buildkite/mono/bazel-build-test-macos",
  "buildkite/mono/mac-app-build",
  "buildkite/mono/checks",
]
max_file_lines = 3000
repair_mode = "trial" # "trial" proposes PRs without auto-merging; "enforce" lands validated repairs

[fixer]
kind = "standalone" # deterministic lib/rust/merge_resolvers + optional bounded patch command
patch_command = ["claude", "-p", "--allowedTools", "Read,Edit,Grep,Glob"] # zero merge/push credentials

[notifications]
webhook_url = "https://hooks.example.test/merge-manager" # or command = [...]
```

- **What a standalone operator installs, runs, and sees:**
  - Runs `merge-manager serve --config merge-manager.toml`.
  - Requests a merge via `merge-manager submit --pr 5400 --head <sha>`.
  - Inspects health, queue/landing progress, `main-green`, and active incidents via `merge-manager status [--json]` and `merge-manager audit --since 7d`, plus a non-required `merge-manager/status` commit status on submitted PRs and the live `origin/main-green` branch on GitHub.

#### 2. Better with Boss

When Boss connects over `merge-manager-protocol`, Boss supplies rich context and execution muscle through the exact same interface without changing Merge Manager's state machine:

- **PR purpose and review state (`ChangeContextProvider`):** Boss supplies each merged PR's `## Summary` intent, verified Boss AI-review state (`completed_clean` on exact `head_sha`), and durable owner PR vetoes. Without Boss, Merge Manager reads GitHub PR titles/bodies and GitHub's `reviewDecision`.
- **Full multi-file and test-verified repairs (`BossWorkerFixer`):** When a breakage needs multi-crate refactoring, a >3,000-line module split, or a 20-run Bazel test reproduction that exceeds `StandalonePatchFixer`, Boss leases a Cube workspace and runs one prioritized `main-repair` worker with full Bazel remote-cache access, reporting the resulting PR back via `ReportRepairProposal`.
- **Rich operator surfaces (`Notifier` & status stream):** Boss projects Merge Manager's snapshots onto Kanban cards, `ContentViewChrome`'s `main-ci-pill`, `EngineHealthBanner`, foreground macOS notifications, and `CoordinatorChat`.

#### 3. Five small interfaces for what varies

Defined in `tools/merge-manager/core/src/ports.rs` with plain serializable structs and only the concrete implementations needed today:

1. **`CodeHost`** _(shipped: `GithubCodeHost`)_ — Two-stage GraphQL `main` history + `rateLimit` probe, PR metadata/files/diff fetch, scratch-repo fetch + `git merge-tree`, `refs/heads/main-green` fast-forward, head-bound `enqueuePullRequest(expectedHeadOid)` / synchronous `mergePullRequest(expectedHeadOid)` / `dequeuePullRequest`, and PR creation for standalone fixers.
2. **`CiProvider`** _(shipped: `BuildkiteCiProvider`)_ — Structured build/job metadata, cleaned 5,000-line log tail, `retry_job`, `trigger_build(commit_sha, branch, env)` (to launch an exact-head dual-platform build with `MERGE_MANAGER_REPAIR=1` when a repair PR's initial build lacked macOS checks), and `flaky-tests.json` artifact download via `bk`.
3. **`Fixer`** _(shipped: `StandalonePatchFixer` and `BossWorkerFixer` via the `WatchEvents` stream)_ — Accepts an immutable `RepairBrief` (`kind`, `base_sha`, `failing_sha`, failing checks/logs, colliding commits/diffs/purposes, forbidden tokens) and asynchronously reports a `RepairProposal { pr_number, pr_url, head_sha }` (or `FixerOutcome::Blocked { evidence }`). **A fixer holds zero merge authority; plain code in `merge-manager-core` validates and lands every proposal.**
4. **`ChangeContextProvider`** _(shipped: `GithubFallbackContext` and Boss-supplied context snapshots)_ — Supplies PR purpose summary, exact-head review cleanliness, and human vetoes.
5. **`Notifier`** _(shipped: `WebhookOrCommandNotifier` and Boss event-stream notifier)_ — Emits structured transitions (`MainRed`, `RepairProposedTrial`, `RepairAutoMerged`, `Escalated`, `MainRecovered`).

#### 4. State ownership and source-of-truth boundaries

Merge Manager owns `merge-manager.db` (SQLite WAL: `repo_watch_state`, `in_flight_commits`, `commit_gate_verdicts`, `landing_requests`, `main_incidents`, `repair_attempts`, `flake_observations`, `idempotency_keys`, `event_outbox`). Merge Manager never opens Boss's `state.db`, and Boss never opens `merge-manager.db`.

| Fact / lifecycle record                                                                               | Authoritative source of truth                                       | How the other side interacts                                                                                                                                                                                                                                                 |
| ----------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Human standing merge intent (`merge_intents`) & Boss pre-merge AI review verdict                      | **Boss (`state.db`)** (in Boss mode; CLI/GitHub in standalone mode) | Once Boss's review and approval gates pass on `head_sha`, Boss calls idempotent `SubmitLanding { repo, pr, approved_head_sha, review_clean_head_sha, pr_summary }`. A `main-repair:` PR has no standing intent: a Merge click sends `ApproveHeldRepair` instead (Section 7). |
| Pre-land `merge-tree` / 3,000-line verdict, landing serialization, queue entry, and landed receipt    | **Merge Manager (`merge-manager.db`)**                              | Boss subscribes to `WatchEvents(after_seq)` / `GetLandingState` to render card badges (`Pre-land conflict`, `Queued`, `Landed`) and retire `merge_intents` on merge or definitive refusal.                                                                                   |
| `main` gate verdicts, `last_green_sha` (`main-green`), active `main` incidents, and `main_red_checks` | **Merge Manager (`merge-manager.db`)**                              | Boss reads `GetMainHealth` (including `last_green_sha` over `merge-manager-protocol`) to arm `ci_main_red_waits` (`mono#4880`), position workspaces on `last_green_sha`, and render UI chrome.                                                                               |
| Repair attempt count, `trial` vs `enforce` admission verdict, and repair auto-merge execution         | **Merge Manager (`merge-manager.db`)**                              | In Boss mode, Boss executes the worker chore for a `RepairRequest` and reports `(pr_url, head_sha)` + AI review status; Merge Manager's deterministic validator decides whether to hold (`trial` / exclusion) or land (`enforce`).                                           |

#### 5. One-way dependencies and build isolation

- `tools/merge-manager/protocol`, `tools/merge-manager/core`, and `tools/merge-manager/cli` import **zero** crates under `tools/boss/`. Pure git/lockfile/keep-both conflict resolvers currently in `tools/boss/engine/deterministic-resolvers` (19 `src/**/*.rs` files, ~6,586 lines; `examples/keep_both_replay.rs` stays in `tools/boss/engine/deterministic-resolvers`) move verbatim into `lib/rust/merge_resolvers` (with `boss-deterministic-resolvers` converted into a thin re-export wrapper so zero sources compile from the old package and zero Boss callers change). Its two `tools/boss` dependencies are cleanly decoupled, the command runner in its own entry first:
  - `ConflictedFile` moves to a tiny zero-bloat `lib/rust/conflict_types` crate (re-exported by `boss-conflict-diagnosis`, avoiding pulling `globset`/`toml`/`git_utils` into `boss-conflict-diagnosis`).
  - Generic async `CommandOutput`, `CommandRunner`, and `RealCommandRunner` move into `lib/rust/process_runner` (`src/async_runner.rs`, re-exported by `boss-command-runner`), with the process-configuration, locale and output helpers made public there. `BossEnvStrippingRunner`, `BOSS_*` filtering and `CancelGuard` stay in `boss-command-runner`. `RealCommandRunner::without_boss_env()` is an inherent method (`tools/boss/command-runner/src/lib.rs:172`) returning a Boss type, so the moved struct cannot carry it: it is removed, and its callers in `tools/boss/tmux/src/lib.rs` and `tools/boss/tmux/src/tests.rs` construct `BossEnvStrippingRunner` directly. Boss env-stripping and tmux semantics stay out of `lib/rust/`.
    This avoids the dependency leak seen in `tools/cube/Cargo.toml:9` (`boss-pr-template`).
- Inside Boss, a thin bridge crate `tools/boss/engine/merge-manager-bridge` takes **only** `tools/merge-manager/protocol` from the component (never `merge-manager-core`). Editing `merge-manager-core` therefore reruns **no** engine compile or link action (`engine_lib`, the app library, `boss-engine`, `bossctl`) and no Swift compile, and editing `tools/boss/engine/**` reruns no `merge-manager` compile or link action. The guarantee covers compile and link actions only, not the set of targets a build produces: `:engine`'s runfiles and Boss.app packaging include the `merge-manager` binary, so after a core edit, building either one rebuilds `merge-manager`, and whatever consumes those runfiles or that package reruns. Two Bazel boundary tests enforce both directions in CI:
  - **Forward fence:** no input of any shipped component target (the `merge-manager` binary, `merge-manager-protocol`, `merge-manager-core`, `lib/rust/merge_resolvers`) is under `//tools/boss/...`.
  - **Reverse fence (compile and link inputs only):** no compile or link input of `//tools/boss/engine/core:engine`, `:engine_lib`, `//tools/boss/engine/app:app` (all added in Entry 3) or `merge-manager-bridge` (added in Entry 9 when that crate is created) is under `//tools/merge-manager/core/...`. It is deliberately not a plain `deps()` query, which also follows `data`: `:engine` carries the `merge-manager` binary as runfiles `data` (below), and that binary links `merge-manager-core`. Like `credential_compile_boundary_test`, it walks only the compile attributes of a `genquery` graph with the shared `tools/boss/engine/compile-query-graph/compile_query_graph.py`, which never follows `data`, and a positive control checks that the walk from the `merge-manager` binary does reach `merge-manager-core`.

#### 6. Placement-agnostic contract, lessons from `cube` and `checkleft`, and first placement

**Lessons from existing separations in `spinyfin/mono`:**

- **`checkleft` (`tools/checkleft/`):** Succeeded at strict dependency isolation (zero `tools/boss` dependencies, standalone release binary, identical local and CI behavior). Its limitation is stateless one-shot CLI stdout/exit-code communication: when a GitHub PR-description call hits HTTP 504, exit code `1` conflates infrastructure errors with real findings, forcing `tools/boss/engine/ci-log-reader/src/transient.rs:14` to scrape stdout text.
- **`cube` (`tools/cube/`):** Succeeded at separate SQLite ownership (`cube.db` vs `state.db`) and remote-capable JSON transport (`CubeJsonTransport` in `tools/boss/engine/host-execution/src/cube.rs` runs identically locally and over SSH). Three things caused friction: (1) a `boss-pr-template` crate dependency leaked into `tools/cube/Cargo.toml:9`; (2) spawning a cold CLI process per call required 30–90s timeout wrappers, flock contention handling, and orphan lease reapers in Boss; and (3) `tools/cube/src/app/workspace_local_rebase.rs:33` had to shell _back_ into `$BOSS_BIN engine conflicts resolve-rebase` via environment variables (which is why this design has the engine write the verified base into `cube`'s own store, Section 6, instead of having `cube` shell out to `$BOSS_BIN` for it).

**The contract is gRPC, whatever the listen address:**

- **One Protobuf contract.** `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto` (package `merge_manager.v1`) defines one `MergeManagerService`. Rust code is generated during the build by the shared `//third_party/prost:prost_toolchain` and never checked in, as in `tools/boss/protocol-spoke` and `tools/capture-service/protocol`. Messages carry plain data only: never shared memory, DB handles or local file paths, and Merge Manager never shells back into `$BOSS_BIN`.
- **Boss always makes the connection.** Every RPC is a single request and response, except `WatchEvents(after_seq)`, which streams events to the caller. Repair requests, context requests and notifications reach Boss on that stream, and Boss answers with ordinary calls such as `ReportRepairProposal`. Merge Manager never needs an address for Boss.
- **Every call is safe to retry.** Each mutation carries an `idempotency_key`. Repeating a request returns the original result; reusing its key with different content returns `ALREADY_EXISTS`. Callers set a deadline on every single-response call, retry `UNAVAILABLE` and `DEADLINE_EXCEEDED` with the same key, and resume `WatchEvents` from the last `event_seq` they stored. These rules hold even when both sides are on one machine.
- **Compatibility is checked, not assumed.** The contract follows the evolution rules in `tools/boss/protocol-spoke/README.md`: field and enum numbers are permanent, removed ones are `reserved`, new fields are optional with a documented default, and an unknown value never counts as success. A breaking change needs a new `merge_manager.v2` package. A schema-rule test and an old/new-peer test enforce this, and Entry 2 adds the directory to checkleft's `proto/breaking` check, which lists its directories explicitly in `CHECKS.yaml`.

The generated client and service are the same in every placement; only the connection between them differs. `merge-manager-bridge` is handed an open `tonic` `Channel` and does not know which kind it has:

| Where Merge Manager runs         | Connection                             | Status                                                                                                             |
| -------------------------------- | -------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| Own process, same machine        | Unix socket                            | **First version, in production**                                                                                   |
| Inside the `boss-engine` process | In-memory stream (`tokio::io::duplex`) | Contract tests now; production use needs the optional binary described below                                       |
| Another machine                  | TCP with mutual TLS                    | Not built; the contract tests also run over plain loopback TCP, so nothing in the contract can rely on one machine |

**One parameterized contract test suite (`tools/merge-manager/tests/placement_contract_test.rs`)** runs every test over an in-memory connection, a spawned `merge-manager serve` process on a Unix socket, and a test-only loopback TCP listener.

**Moving to another machine later** needs no `.proto` change. It adds a `tcp:` form of `listen` and the matching bridge setting, certificates checked against a list of allowed clients (the pattern in `tools/capture-service/src/tls.rs`), `gh` and `bk` logins on that machine, and something there to start the process, because the bridge supervises only a local one. That is roughly one small PR. Until then `merge-manager serve` accepts only `unix:` addresses and refuses anything else at startup.

**Recommended first placement — a separate local process (`merge-manager serve`) on a Unix socket, supervised by `merge-manager-bridge`:**

- **Why a Unix socket over TCP:** Both sides run on one machine as one user, so file permissions are enough to control access. `serve` follows `tools/boss/engine/client-grpc`: it creates the socket with mode `0600`, accepts only the same user, and refuses to replace a live listener or a file that is not a socket. There is no port to choose, no certificate to rotate and nothing reachable from the network. `client-grpc` depends on Boss crates, so Merge Manager cannot import it and carries its own small version (~90 lines).
- **Why over in-process:** Linking `merge-manager-core` into `engine_lib` or `merge-manager-bridge` would break Rule 5's physical build isolation and leave standalone daemon startup unexercised in daily production. The separate process costs ~250 lines of supervisor glue (<0.5 PR) while keeping builds decoupled and surviving `boss-engine` restarts without dropping `main` monitoring.
- **Composition point for optional in-engine placement (preserving Rules 4 and 5):** If in-engine placement is ever selected, `merge-manager-core` is linked **only** into a separate leaf composition binary target (`tools/boss/engine/inproc-host`, e.g., `//tools/boss/engine/inproc-host:engine_inproc`, chosen by build/packaging configuration). That leaf binary starts the generated service on an in-memory stream and passes the connected `Channel` into `boss-engine-app`, which uses it exactly like the Unix-socket one. Neither `engine_lib`, `boss-engine-app`, `merge-manager-bridge`, nor the default `//tools/boss/engine/core:engine` binary ever depends on `merge-manager-core` — preserving Rules 4 and 5 and limiting any relink cost to that optional leaf binary. This design ships only the Unix-socket placement in production; the in-memory connection is used by the contract test suite.
- **Bundling, discovery, start, crash/restart, upgrade, version mismatch, and credentials:**
  - _Bundling & discovery:_ `//tools/merge-manager/cli:merge-manager` (`stamp = 0`, satisfying `bundled_binaries_default_stamp` in `tools/boss/engine/core/BUILD.bazel:1624`) is added to `BUNDLED_APP_ADDITIONAL_CONTENTS` in `tools/boss/engine/core/bundled_binaries.bzl` (`"Resources/bin"`) and to `//tools/boss/engine/core:engine`'s dev-mode `data` runfiles, with minimal visibility (`//tools/boss/app-macos:__pkg__`, `//tools/boss/engine/core:__pkg__`, `//tools/boss/installer:__pkg__`). `sign-boss-app.sh` signs all Mach-Os under `Contents/Resources/bin/` automatically (`tools/boss/installer/sign_boss_app_test.sh` asserts `${BUNDLE_ID}.merge-manager`). `merge-manager-bridge` locates the binary via a new `resolve_merge_manager` helper in `tools/boss/engine/worker-bin/src/merge_manager.rs` (reusing `resolve_engine_binary` at `tools/boss/engine/worker-bin/src/lib.rs:234`: env override -> `BOSS_BIN_DIR` -> runfiles -> `bazel-bin` -> sibling of `current_exe()`, **no PATH fallback**, and excluded from worker `launcher_names()`).
  - _Start & crash/restart:_ When `merge_manager_watching_enabled` or `merge_manager_landing_enabled` is on (or in standalone `serve`), `merge-manager-bridge` connects to `~/Library/Application Support/Boss/merge-manager.sock` and spawns `merge-manager serve` on connect-refused (guarded by an advisory lockfile `.pid` so concurrent callers never double-spawn). On crash, SQLite WAL preserves committed rows and `merge-manager-bridge` reconnects with backoff and replays unacknowledged idempotent requests from its cursor.
  - _Upgrade & version mismatch:_ On connect, `Hello` agrees a wire version and a set of named features, and reports the running binary's build ID. As in the spoke protocol, the wire version stays 1 across additive releases and a build ID never decides compatibility. The bridge uses the build ID only to replace the bundled daemon: when it differs from the bundled binary's, `merge-manager-bridge` sends `GracefulShutdown` (which finishes any active <2s landing call and exits) and launches the bundled one. If the two sides share no wire version (e.g., an external daemon from another branch), `Hello` returns a readable rejection, the client refuses mutations, and Boss raises a clear `merge_manager_version_mismatch` `EngineHealthIssue`.
  - _Credentials:_ The daemon inherits host `gh` and `bk` CLI access for GitHub status/merge calls and Buildkite reads/retries; spawned fixers never receive merge authority.

#### 7. One owner per decision and safe transition

Ownership switches **independently** for watching/trial repairs (`merge_manager_watching_enabled`, **default `true`**) and PR landing (`merge_manager_landing_enabled`, **default `false`**) so `spinyfin/mono` immediately starts watching `main`, publishing `main-green`, and proposing `trial` repairs without moving every PR merge onto new code on day one:

| Decision / behavior                                                                      | Legacy owner (`landing = false, watching = false`)                 | Intermediate state (`watching = true, landing = false`, default)                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | Full cutover (`watching = true, landing = true`)                                                                                                                                |
| ---------------------------------------------------------------------------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Standing human merge approval & pre-merge AI review                                      | Boss Engine (`merge_intents`, `pr_review`)                         | **Boss Engine**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | **Stays in Boss Engine** (calls `SubmitLanding` once ready; calls `CancelLanding` on withdrawal/park/veto).                                                                     |
| Pre-land conflict check, mechanical resolvers at merge time, & GitHub queue/direct merge | Boss Engine (`merge_when_ready`, `conflict_ladder`, `merge_queue`) | **Boss Engine** (legacy paths keep handling ordinary PR landings and conflicts unchanged)                                                                                                                                                                                                                                                                                                                                                                                                                                             | **Moves to Merge Manager**; unresolvable hunks (`NeedsConflictFix`) and >3,000-line crossings (`NeedsSplitFix`) route back to Boss `conflict_watch::on_conflict_detected_with`. |
| `main` polling, `last_green_sha` (`main-green`), & `main` infra job retries              | Partial reactive probe in Boss (`CommandMainCiProbe`)              | **Merge Manager** (`watcher.rs`; Boss does not call `CommandMainCiProbe` or double-retry `main`)                                                                                                                                                                                                                                                                                                                                                                                                                                      | **Merge Manager** (`watcher.rs`).                                                                                                                                               |
| Holding open PRs whose only failing check is red on `main` (`mono#4880`)                 | Boss Engine (`ci_main_red`)                                        | **Split cleanly:** Merge Manager owns `main_red_checks`; Boss `ci_main_red` consumes it to hold/wake Kanban PR cards                                                                                                                                                                                                                                                                                                                                                                                                                  | **Same clean split.**                                                                                                                                                           |
| Per-PR `ci_watch` remediation for failures **not** red on `main`                         | Boss Engine (`ci_watch`)                                           | **Stays in Boss Engine** unchanged                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | **Stays in Boss Engine** unchanged.                                                                                                                                             |
| `main` breakage & flake repair lifecycle and repair auto-merge                           | None today (manual filing & manual Merge click)                    | **Merge Manager** owns incident/attempt/validator state (`trial` default, proposing only); **Boss** runs `BossWorkerFixer` (`fixer_mode = "external_disabled"` between Entry 9 and Entry 10 so `StandalonePatchFixer` never starts on `spinyfin/mono`)                                                                                                                                                                                                                                                                                | **Merge Manager** owns incident/attempt/validator/merge state; **Boss** executes worker chores via `BossWorkerFixer`.                                                           |
| **Repair PRs (`created_via` starts with `"main-repair:"`)**                              | N/A                                                                | **Single owner per concern, regardless of `merge_manager_landing_enabled`:** conflicts → **Merge Manager** (`merge_resolvers` / re-brief); CI failures → **Merge Manager** (2-attempt budget; Boss `ci_watch` stands down); AI review → **Boss `pr_review`** (feeds `ChangeContextProvider`); landing → **Merge Manager**: automatically when `main_auto_merge_repairs = true`, and on a human Merge click forwarded as `ApproveHeldRepair` (Boss's automated `merge_when_ready`, `merge_waiting` and `merge_queue` paths stand down) | **Same ownership** (Merge Manager owns conflicts, CI failures, and exact-head landing; Boss `pr_review` owns AI review findings).                                               |

- **Zero double-action during transition (exact legacy stand-down sites):**
  - When `merge_manager_watching_enabled = true`, `tools/boss/engine/merge-poller/src/ci_main_red.rs`, `tools/boss/engine/merge-poller/src/pass.rs:605`, and `tools/boss/engine/completion/src/run_done_declaration.rs:1033` read `main_red_checks` from Merge Manager instead of calling `CommandMainCiProbe`, and Boss never retries `main` Buildkite jobs. Between Entry 9 and Entry 10, `merge-manager-bridge` launches the daemon with `fixer_mode = "external_disabled"` so red `main` records incidents and feeds `ci_main_red_waits` without starting `StandalonePatchFixer` on `spinyfin/mono`.
  - **Automated repair-PR stand-down (Entry 10, while `merge_manager_watching_enabled` is on, regardless of `merge_manager_landing_enabled`):** No automated Boss path acts on a `created_via = "main-repair:"` PR: not `try_defer_for_active_main_red` (`tools/boss/engine/merge-poller/src/ci_main_red.rs:315`, called from `ci_watch.rs:675`), `ci_watch::on_ci_failure_detected` (`tools/boss/engine/merge-poller/src/ci_watch.rs:361`), `conflict_watch`, `merge_when_ready`'s automatic resumption, `merge_waiting`, or `merge_queue` — so a repair PR never waits on the red `main` gate it exists to fix, never has two fixers racing on its conflicts or CI failures, and never races Boss's lander when `main_auto_merge_repairs = true` while `merge_manager_landing_enabled = false`. Boss `pr_review` still reviews the repair PR and supplies its verdict through `ChangeContextProvider`. With watching off nothing else owns an open repair PR, so the stand-down lifts and it is handled like any other PR; only the `waiting_main_ci` exemption stays, because a repair PR must never wait for the breakage it fixes.
  - **Human Merge click on a repair PR (Entries 8 and 10):** In the default configuration, and for every validator or human-only hold, a repair PR lands only because a person says so, and Boss's Merge button remains the way to say it. While watching is on, `handle_merge_when_ready` (`tools/boss/engine/app/src/app/review.rs`) applies its existing refusals and open-revision confirmation, then hands a `main-repair:` PR to `merge-manager-bridge` instead of any legacy conflict, CI, arming or queue path. The bridge sends `ApproveHeldRepair { repo, pr, approved_head_sha }` with an idempotency key, where `approved_head_sha` is the head Merge Manager last reported for that repair (`RepairProposedTrial` or `Escalated`), so no Boss request field is added. Boss records no standing merge request, so `merge_waiting` never resumes it. Then:
    - Merge Manager refuses the approval if the PR head has moved, and reports the new head once it has validated it.
    - The approval overrides the trial hold, validator holds, human-only exclusions and, as Boss's Merge button does today, a missing or unclean AI review, each recorded as an override. It never overrides the required Linux and macOS checks or a merge conflict, and it does not depend on `main_auto_merge_repairs`.
    - Merge Manager stores the approval in `merge-manager.db` and owns what follows: it triggers a missing macOS build and lands head-bound as soon as the required checks pass. A failed check or a queue ejection drops the approval, returns the PR to held and notifies, so another click is needed. Any head change, including Merge Manager's own conflict resolution, also drops it.
    - If the daemon is unreachable, the click fails with a visible error and does not fall back to a legacy merge.
    - Standalone, the operator merges the held PR on GitHub; Merge Manager observes the merge and waits for `main` confirmation.
  - Before flipping `merge_manager_landing_enabled` from `false` to `true` for a repository, `merge-manager-bridge` waits for any active `conflict_resolutions` or `disarm_drain` row on a PR to settle. While `true`, every legacy landing/conflict path checks `!merge_manager_landing_enabled` at entry and stands down for ordinary PRs too: `tools/boss/engine/core/src/merge_when_ready.rs` (`disarm_stopped_merge`, `resume_after_conflict`), `merge_waiting.rs` (`resume_waiting_merge`), `conflict_watch.rs` (`resolve_conflict`, `on_conflict_detected`, `on_conflict_detected_with`, `resume_owed_resolution`), `conflict_ladder.rs` (`try_mechanical_rungs`), `merge_poller_adapters.rs`, `merge_intent.rs`, `tools/boss/engine/merge-poller/src/pass.rs`, `sweep.rs`, and `merge_queue.rs`.
  - When Merge Manager returns `PreLandOutcome::NeedsConflictFix` or `NeedsSplitFix` in Boss mode, `merge-manager-bridge` invokes Boss's existing `conflict_watch::on_conflict_detected_with` / `conflict_remediation` flow (reusing existing conflict resolution rather than dropping it when legacy polling stands down). Flipping `merge_manager_landing_enabled` back to `false` calls `WithdrawAllActiveQueueSubmissions` (for `SubmitLanding` requests; repair PRs follow their own switches) and immediately restores legacy engine ownership.
- **Reusable pattern & cost for future Boss splits:** gRPC with Protobuf is the first choice between decoupled Boss components; use something else only for a specific reason stated in that component's design. Where a component listens is a separate choice: a Unix socket when both sides share a machine and user, TCP with mutual TLS otherwise. The steps are _(1) a versioned Protobuf contract crate that depends on neither side, with idempotency keys, an `event_seq` stream and `proto/breaking` turned on -> (2) engine-free core crate with its own SQLite DB and <=5 domain ports, sharing low-level utilities only via `lib/rust/` -> (3) a separate process with a configurable listen address + one contract test suite run in-memory and across processes + forward & reverse Bazel compile-input boundary tests -> (4) split watching/landing cutover switches fencing legacy paths._ Upfront cost is **~4 PRs** (the gRPC contract, the component skeleton with its contract suite, and two mechanical extractions: the command runner into `lib/rust/process_runner`, then `lib/rust/merge_resolvers`), eliminating cross-crate rebuilds and `state.db` lock contention permanently. The contract PR is ~650 lines including its tests and README; the code generation and the breaking-change check already exist.

---

### Operational design: watching, classifying, repairing, and landing

#### 1. Watching `main`, dual-platform gates, catch-up, and API call budget

**Invariant:** _A `main` commit `C` is verified green (`last_green_sha` / `refs/heads/main-green`) if and only if every configured watched gate across both Linux and macOS has a terminal `SUCCESS` verdict on `C` itself (`SKIPPED` and `NEUTRAL` never count as `main` passes)._

- **`mac-app-build` never skips on `main`:** `.buildkite/steps/mac_app_build_decision.py:138-139` forces a full run on the default branch (`if branch == default_branch: return 'a build of the default branch'`), and `.buildkite/pipeline.yml:171` declares `mac-app-build` directly for `main` webhook builds (while `main` schedule/ui/api builds run `mac-app-build-release` via `.buildkite/pipeline-verify.yml`, emitting the same `buildkite/mono/mac-app-build` status).
- **Dual-platform Buildkite steps (`.buildkite/pipeline.yml`, `.buildkite/pipeline-verify.yml`):** On `main` builds and **repair PRs** (selected via branch-name-independent signals — `MERGE_MANAGER_REPAIR=1` build env and the `main-repair` GitHub PR label, with `Merge-Manager-Repair:` commit trailer fallback on pushes before PR creation — so custom `worker_branch_prefix`, `OpaqueHash`, `CustomPrefix`, and standalone `merge-manager/repair-*` branches all trigger identically), `bazel-build-test` pins `os: linux` (`buildkite/mono/bazel-build-test`) and runs in parallel with `bazel-build-test-macos` pinned to `os: darwin` on `bazel-any` (`buildkite/mono/bazel-build-test-macos`, added to `depends_on` for `boss-release` and NativeLink selectors), alongside full `mac-app-build` (`macos-arm64`) and `checks`. If a repair PR's initial build lacked `bazel-build-test-macos` (or full `mac-app-build`), `repair_loop.rs` (Entry 8) calls `CiProvider::trigger_build` (Entry 7, `<= 1` `bk build create` call per repair attempt — `0–8` calls/day even on an 8-breakage day) on exact `head_sha` with `MERGE_MANAGER_REPAIR=1`. Ordinary PR builds keep single `bazel-build-test` on `bazel-any`.
- **Two-stage polling, cursor catch-up beyond 20 commits, and `in_flight_commits` tracking (60s cadence, throttled when `rateLimit.remaining` drops below low-water):**
  - _Idle & terminal:_ 1-point GraphQL tip OID query (`defaultBranchRef.target.oid` + `rateLimit`) = **60 pts/hr (1.2% of the 5,000 pt/hr personal-token limit)** and **0 `bk` calls**.
  - _Advancing, in-flight, or red (newest 20 commits):_ One 20-commit GraphQL rollup query (`history(first: 20)`, `contexts(first: 30)` with `pageInfo.hasNextPage` truncation guard + `rateLimit`, ~6 pts/call) = **~360 pts/hr (7.2% of quota)**, replacing `ci_main_red`'s duplicate query.
  - _Startup & burst catch-up past 20 commits:_ `merge-manager.db` persists `last_observed_tip_sha`. Whenever neither `last_observed_tip_sha` nor `last_green_sha` appears in the newest-20 window (e.g., after an overnight outage or >20-commit burst), the watcher paginates backward via `history(first: 50, after: $endCursor)` (capped at 10 pages = 500 commits per cycle; **~15–30 GraphQL pts** for a 100-commit catch-up, ~0.6% of hourly quota). If still truncated after 10 pages, it emits a truncation escalation instead of silently dropping missed history.
  - _Unfinished commits leaving the newest-20 window:_ `merge-manager.db` persists every commit in `in_flight_commits` (all commits newer than `last_green_sha`, plus any commit whose watched gates remain `Pending`/`InFlight`, regardless of age). Aged in-flight commits are polled via batched GraphQL aliases (`c0: object(oid: "...") { ... on Commit { statusCheckRollup { contexts(first: 30) { ... } } } }`, **~2 pts per 20 aged commits** while unfinished) until every gate reaches a terminal state, so slow or queued macOS builds are never orphaned.
  - _On newly failed `(commit, gate)` (persisted once in `merge-manager.db`):_ **2–3 `bk` calls** (`build view`, `job log`, and `flaky-tests.json` artifact when present) plus **<= 10 GitHub REST PR/compare lookups** across `(last_green_sha..=failing_sha]` (plus 1 `flaky-tests.json` artifact fetch per green `main` build in Phase 2, ~38/day, skipped when Buildkite metadata carries no `FLAKY` annotation).
- **Fast pushes and restarts:** Walking newest-to-oldest above `last_green_sha` per gate `G`: a terminal `Pass` on `C_pass > C_fail` proves `G` already recovered; a latest completed `Fail` on `C_fail` while newer commits `C_new > C_fail` are still `InFlight` triggers classification immediately without waiting 20 minutes for queued builds ahead to fail on the same broken tree. `last_green_sha` and `refs/heads/main-green` advance monotonically to the newest commit where all four gates are `SUCCESS` with no newer failure. Startup reconciles through cursor pagination above rather than assuming a 20-commit window.

#### 2. Four-way deterministic failure classification

Evaluated in strict precedence order using structured job state and 5,000-line log signatures (reusing `transient.rs` rules). **Every red `main` gate — real breakage, flaky test, or unclear (and infrastructure once retries exhaust) — immediately publishes `main_red_checks`**, arming `mono#4880` `waiting_main_ci` for open PRs from minute zero:

1. **Infrastructure:** Buildkite agent-loss `signal_reason` (`agent_stop`, `agent_lost`, `expired`, etc.), `checkleft` exit `3` (`CheckInputUnavailable`), or hard host/remote signatures (`BazelExit34`, `BazelExit36`, `DiskFull`, `CacheIoError`, `RemoteExecutionUnavailable`, `UpstreamUnavailable`) **with zero concrete code/test defect markers** (`FAIL: //`, `TIMEOUT: //`, `error[E`, `** TEST FAILED **`, `** BUILD FAILED **`, or in-repo `BUILD`/`.bzl` errors). **Action:** Never edit code; Merge Manager calls Buildkite `retry_job` at most **2 times** (immediate, then 3-minute backoff; Boss never double-retries `main`); escalate on retry exhaustion (publishing `main_red_checks`) or >=3 `main` infra failures in 30 minutes.
2. **Flaky test:** Test-only failure (`FAIL:` / `TIMEOUT:` / `** TEST FAILED **`) with a **non-cached fresh pass** (`cachedLocally == false`, `cachedRemotely == false`) of the same `(target, case_or_target)` **from the exact same gate, platform (`os`/`arch`), and Bazel test `configuration`** (a Linux pass **never** witnesses a macOS failure, preventing the `mono#5283`/`mono#5329` escape class!). Across different commits in the 7-day `main` flake ledger, "same test inputs" requires **either** an identical **Bazel test action/input digest** (from BEP / execlog) **or**, when a digest is unavailable, a **full `bazel query` reverse-dependency-closure check** confirming no file changed in `(last_green_sha..=failing_sha]` is in `deps(<target>)` (including transitive dependencies and Bazel/CI config files). Fail closed: if neither matches, classify as **Real breakage**. Green `main` builds carrying `FLAKY` pass-on-retry entries in `flaky-tests.json` are also recorded silently. **Action:** Publish `main_red_checks` if `main` is red; never retry to "turn green"; dispatch a root-cause flake repair (immediate if `main` is red; at `>= 2` occurrences in 7 days if `main` stayed green).
3. **Real breakage:** Any compile/Clippy/`checkleft`/packaging failure, or any test failure without a verified same-platform, same-config, same-input pass witness. **Action:** Immediately publish `main_red_checks` and start one breakage repair.
4. **Unclear:** Unreadable log or non-zero exit with neither infra nor defect markers. **Action:** Immediately publish `main_red_checks`, retry log/metadata fetch **once** on the next 60s tick; if still unclear, immediately dispatch an owned breakage repair with raw job metadata and `bk` hints (if the worker proves an external host fault, its `Blocked` report triggers immediate owner escalation). **No failure sits unowned past one 60-second poll.**

#### 3. Repairing a breakage (Phase 1)

- **Single-flight & priority:** `merge-manager.db` enforces `UNIQUE(repo_slug) WHERE kind = 'breakage' AND status = 'active'`. In Boss mode (`main_auto_repair_breakages`, default `true` in `trial` mode), `BossWorkerFixer` creates one chore (`created_via = "main-repair:breakage:<incident_id>"`) using **standard Boss execution branch naming** via `expected_branch_name` in `tools/boss/engine/storage-values/src/branch_identity.rs` (preserving `boss/exec_<id>`, custom `worker_branch_prefix`, `OpaqueHash`, `CustomPrefix`, and `work-db/src/published_pr.rs`'s `boss/exec_` recovery path unchanged), tagged with the **`main-repair` GitHub PR label** and **`Merge-Manager-Repair: <incident_id>` commit trailer** so Buildkite's branch-name-independent selector always runs both Linux and macOS checks. It sorts ahead of all ordinary `high`/`medium`/`low` work and reviews with one reserved main-pool overflow slot (respecting operator pauses). In standalone mode, `StandalonePatchFixer` runs one bounded repair job on `merge-manager/repair-<incident_id>` with the same label and trailer.
- **Collision-aware repair brief (positioned on `main@origin` tip):** Includes failing gate(s) and platform (`linux` / `macos`), cleaned diagnostic excerpt, every commit and PR summary in `(last_green_sha..=failing_sha]`, and side-by-side diffs of colliding PRs whose changed paths intersect the failing crate/file/target — instructing the fixer to **preserve every merged feature forward** (e.g., updating a newly added caller to a renamed signature, or cleanly splitting a file that two PRs pushed over 3,000 lines).
- **Several breakages at once:** All currently red gates on `main` are bundled into the single active breakage repair so one PR brings the tree green across all required checks; if an independent gate fails later after repair 1 merges, `main`'s post-merge build immediately starts a fresh incident and 2-attempt budget for gate 2.
- **New merges landing during a repair:** Updates `latest_observed_main_sha` without spawning a second repair; textual conflicts on the open repair PR resolve via `lib/rust/merge_resolvers` and re-verify exact-head CI and validators before landing.
- **`main` recovering by itself:** If a newer `main` commit passes every failing gate of the active incident, Merge Manager marks the incident `resolved_self_recovered`, dequeues/disarms and closes any unmerged repair PR, tells Boss to stop the live repair worker and release its Cube lease, and releases `waiting_main_ci` PRs.
- **Exempt from `waiting_main_ci`:** `tools/boss/engine/merge-poller/src/ci_main_red.rs:315` (`try_defer_for_active_main_red`, called from `ci_watch.rs:675`) has no `main-repair:` exemption today; Entry 10 adds an unconditional exemption for `created_via = "main-repair:"` items (plus unit test) so a repair PR that fixes one part of a red gate or fails that same gate on attempt 1 never waits for itself to recover.
- **Unidentifiable breaking merge:** When `(last_green_sha..=failing_sha]` exceeds 10 commits (fetched via `compare`), `last_green_sha` is unknown on cold start, or no changed file intersects the failing target, the brief records _"Attribution: no single breaking merge identified deterministically"_ alongside the commit list and failure log and dispatches immediately.

#### 4. Repairing a flake (Phase 2, building on `mono#4088`)

- **Evidence, threshold, and priority (`main_auto_repair_flakes`, default `true` in `trial` mode):** Requires a fresh failure and a non-cached BEP fresh pass on `main` meeting Section 2's **same-gate, same-platform, same-Bazel-configuration, and same-input-digest (or full `deps()` closure)** rule (existing retry settings — `--flaky_test_attempts=2` on `bazel-build-test`, 1 attempt on `mac-app-build` — are **never** raised). Red-`main` flakes trigger immediately at breakage priority (`threshold = 1`); green-`main` pass-on-retry `FLAKY` targets trigger at **`>= 2` fresh `main` occurrences in a rolling 7-day window** (filtering out the ~7/29 singletons while catching `AppIdleTests` (7), `BoardResponsivenessTests` (6), and `probe_progress` (3)). Green-`main` flake repairs run single-flight at `medium` priority on Boss's automation pool and **pause dispatch whenever `main` is red**. Recurrences count only on `main` commits descending from the merged fix commit.
- **Triggering-condition reproduction & repeated-run proof:**
  1. **Record triggering conditions:** The repair brief captures the failure's observed environment from Buildkite/BEP metadata (`os`/`arch`, Bazel config/flags, parallel full-suite vs isolated execution, observed load/concurrency context, and any test seed/args).
  2. **Reproduce before the fix:** The repair must reproduce the failure under those same triggering conditions **before** editing code (recording exact command and fail/run ratio). If the failure **cannot be reproduced**, the repair must state concretely why and is **held for a human** (never auto-merged as a speculative un-reproduced fix).
  3. **Pass repeated runs under the same conditions:** Require a deterministic ordering/budget test (fake clock, synchronization barrier, or CPU budget assertion as in `mono#5294`) **plus** **`bazel test --runs_per_test=20 <target>` (`20/20` fresh passes)** **under those same triggering conditions** (when load-sensitive, using at most two bounded busy helper processes cleaned up on exit including on failure, per shared-machine rules) with all Bazel caches left intact.
- **Reused, simplified, and dropped from `mono#4088`:**
  - _Reused:_ Extending `.buildkite/steps/report-flaky-tests.py` to emit final `FAILED`/`TIMEOUT` cases alongside `FLAKY` attempts while recording `os`/`arch`, `configuration`, action/input digest, and `cachedLocally` / `cachedRemotely`; wiring `mac-app-build.sh` to upload BEP/XCTest reports without changing retries; infra filtering; target-level single-flight dedupe; post-fix ancestry checks; and anti-bandaid rules.
  - _Simplified:_ Ingest **`main` builds only** (~38/day) with `1` red or `>= 2`/7d `FLAKY` thresholds in one `flake_observations` table, instead of all-branch pagination (40 `bk` calls/pass, 30-day backfill, full passing-case denominators `F/N`, `R/N`, `H/N`, and 6 rollup tables).
  - _Dropped:_ Cross-PR merge-queue timeline attribution, 100M-token rolling admission ledger, and the standalone multi-tab `Window -> CI Health` analytics app.

#### 5. Trial mode, wrong-fix safeguards, and merging the repair

**Rule: AI writes fixes, plain code decides what lands.** A fix that passes CI by silently deleting a colliding feature or weakening a check is the primary risk (Incident 002 precedent). Merge Manager limits and detects that risk in four layers:

1. **Mandatory `trial` mode before `enforce`:** `repair_mode` defaults to `"trial"` (`main_auto_merge_repairs = false`). In `trial` mode, Merge Manager runs the full repair and plain-code validation pipeline, records `would_auto_merge` and validator results in `merge-manager.db`, and holds the green repair PR for a human click ([the click path](#7-one-owner-per-decision-and-safe-transition)) so every proposed diff is inspected during burn-in before `enforce` is enabled.
2. **Plain-code deterministic validators (`tools/merge-manager/core/src/validators.rs`) — all conjunctive before auto-merge:**
   - **Provenance & active incident:** PR was registered for an active `merge-manager.db` repair attempt (`main` has not self-recovered), PR is open/non-draft targeting `main`, and zero writers are active on the PR.
   - **Exact-head dual-platform CI & review:** Every required check **plus** `buildkite/mono/bazel-build-test-macos` (and real `mac-app-build`) is `SUCCESS` on `head_sha`; in Boss mode, pre-merge AI review (briefed with the colliding PRs' summaries + patches vs. the repair patch) completed `completed_clean` on `head_sha` with zero unresolved findings or `CHANGES_REQUESTED` reviews.
   - **Pre-existing test/assertion preservation & colliding-PR addition survival:** Two distinct structural checks:
     - _Pre-existing test preservation (all commits, regardless of age):_ Refuses auto-merge whenever the repair diff **removes, comments out, or renames any existing test case or test target, or removes/loosens assertion lines** (`assert!`, `assert_eq!`, `assert_ne!`, `XCTAssert*`, `#expect`, `self.assert*`, `#[test]`, `#[tokio::test]`, `func test*`, `*_test` rules in `BUILD*`), paired with before/after test-case count checks where structured reports exist. Line-preserving >3,000-line splits must preserve every test name and assertion line with zero net loss.
     - _Colliding-PR addition survival:_ Compares non-comment/non-import lines and symbols (`fn `, `struct `, `enum `, `func `, test cases) added by commits in `(last_green_sha..=failing_sha]` against the repair diff; deleting a merged PR's newly added symbols or code instead of integrating them refuses auto-merge and escalates.
   - **Locality & blast-radius bound:** `<= 15` changed files and `<= 600` added+deleted lines (except verified line-preserving splits of a >3,000-line file within one package touching `<= 6` files with net non-import line delta within `±30`).
   - **Hard human-only exclusions (never auto-merged — held in Review + immediate owner escalation):**
     - _CI, Bazel/test config, sandbox, check limits, & agent policy:_ `.buildkite/**`, `.github/**`, `.cube/**`, `tools/test-sandbox/**`, `.bazelrc`, `.bazelrc.*`, `*.bazelrc`, `.bazelversion`, `.bazelignore`, `REPO.bazel`, `WORKSPACE*`, `pytest.ini`, `pyproject.toml`, `Package.swift` test settings, `CHECKS.yaml` (any depth), `BOSS_AUTO_MERGE.json`, `merge-manager.toml`, `AGENTS.md`, `CLAUDE.md`, `BOSS.md`, `BOSS_COORDINATOR.md`.
     - _Auth, signing, credentials, permissions, & installer:_ `tools/boss/trunk_auth/**`, `tools/boss/credential-store/**`, `tools/boss/keychain/**`, `tools/boss/spoke-credentials/**`, `tools/boss/installer/**`, `tools/boss/engine/worker-policy/**`, `tools/boss/engine/shell-guard/**`, `*Auth*`, `*Signing*`, `*Credential*`, `*Permission*`.
     - _Database migrations & third-party dependencies:_ any `migrations`, `schema_migration_registry.rs`, `schema_init.rs`, `MODULE.bazel*`, or root `Cargo.toml` `[workspace.dependencies]` edits (first-party crate wiring in `BUILD.bazel`, member `Cargo.toml`, and `Cargo.lock` is allowed).
     - _Test or check weakenings:_ added `#[ignore`, `XCTSkip`, `flaky = True`, `flaky = 1`, `BYPASS_`, `#[allow(`, `swiftlint:disable`, `# noqa`, added `manual`/`exclusive` tags on test targets, removed suite entries, **raised test `size`** (`small` -> `medium` -> `large` -> `enormous`), **raised `timeout` attributes in `BUILD*`**, or **raised `--test_timeout`, `--flaky_test_attempts`, or `--test_retries` settings**.
3. **Exact-head landing & post-merge confirmation:** Submits via `enqueuePullRequest(expectedHeadOid: head_sha)` when a queue ruleset is active or synchronous `gh pr merge --squash --match-head-commit <head_sha>` when the queue is off (**never** persistent `enablePullRequestAutoMerge`), with immediate `dequeuePullRequest` withdrawal on any head change, self-recovery, veto, or flag-off. The incident stays `awaiting_main_confirmation` until `main`'s post-merge build passes all four Linux/macOS gates (advancing `main-green`).
4. **How a subtle wrong fix is noticed after landing:** Every auto-merged repair carries commit trailer `Merge-Manager-Repair: <incident_id>`, appears in `merge-manager audit` and Boss's post-merge review feed, and is monitored for 7 days: if a subsequent `main` failure, revert, or hotfix hits the same package within 7 days, Merge Manager automatically trips a **per-repo repair circuit breaker** (dropping `repair_mode` back to `trial`) and escalates to the owner!

- **Owner decision list for auto-merging:**
  - _Failing-`main` repairs (including a test flake currently turning `main` red):_ auto-merge when `main_auto_merge_repairs` is on and all validators pass.
  - _Green-`main` pass-on-retry flake repairs:_ require **both** `main_auto_merge_repairs` and `main_auto_merge_flake_repairs` (default **off**) for separate owner opt-in after burn-in.
  - _Strict pre-existing assertion-line hold (recommended baseline):_ keeping the assertion-edit prohibition strict holds **all 5 of 27 (19%)** test-expectation breakages plus ~2–4 compile/Clippy renames touching assertion lines (**~25–35% of breakages reaching `main`**) for a one-click human merge on the already-green, review-clean repair PR. This protects standalone mode (no AI review) from silent weakening; narrowing it solely for compiler-named symbol renames inside assertions would be a separate owner-approved revision.

#### 6. Containing the damage: `main-green` (`last_green_sha`) starting points

Behind `main_last_green_base` (default **`true`**, scoped **strictly to repositories Merge Manager watches** — `repo_watched == true`):

- Whenever `last_green_sha` advances, Merge Manager updates `refs/heads/main-green` on GitHub. Standalone users and scripts branch or release from `origin/main-green`.
- **How `cube` learns the base, and unlearns it:** `cube` keeps a per-repository rebase-base setting in its own store: a verified commit SHA, a hold with a reason, or nothing. It is set and cleared with `cube repo set-rebase-base <repo> --commit <sha> | --hold <reason> | --clear`. `merge-manager-bridge` is the only writer, through a narrow port the engine app implements over the existing `CubeJsonTransport`, on every execution host (local or SSH) that runs work for the repository. It writes each new `last_green_sha` while both `main_last_green_base` and `merge_manager_watching_enabled` are on, clears the setting as soon as either is off or the repository is no longer watched, and reconciles at startup and on every tick, so a failed write is retried. `cube` reads the setting on every `cube workspace local-rebase` (`cube workspace rebase`, which rebases and pushes, chiefly to clear conflicts, is unchanged and still targets the tip); neither a spawn-time environment variable nor the presence of `origin/main-green` decides anything.
- **Unwatched repositories are completely untouched:** Boss manages multiple repositories, whereas `merge-manager.toml` watches only configured slug(s). Every repository where `repo_watched == false` has no setting and continues using `main@origin` (or its default branch) exactly as today — never held!
- In Boss, for watched repositories only, fresh-branch worker spawns in `tools/boss/engine/dispatch/src/coordinator/execution.rs` read the verified `last_green_sha` from `merge-manager-bridge` and position onto `jj new <last_green_sha>` (verified ancestor of `main@origin`). Workers still target GitHub PR base branch `main`.
- **What the setting changes in `cube workspace local-rebase`:** It replaces the destination only when that destination would be the default branch: `--base main`, or `--pr <N>` whose base is `main`. Stacked PRs and other explicit bases are unaffected. Rebasing onto a commit SHA is new `cube` support (`--base` today takes a branch name, resolved as `base@remote`): `cube` fetches, checks that the SHA is an ancestor of `main@origin`, rebases onto it, and prints the destination it used and why. With a hold set, it refuses the rebases the setting would have redirected and names the reason.
  - A branch that already contains the verified commit is left where it is.
  - A PR that GitHub reports as conflicting, or whose mergeability is not yet known, rebases onto the `main@origin` tip as today, because a rebase onto an older commit may not clear the conflict.
  - The append-only revision policy is unchanged and applies first: a mergeable PR keeps its head and is not rebased, `--base` is still refused, and a conflicted PR rebases onto the tip.
  - `main-repair:` executions set `CUBE_REBASE_AT_TIP=1`, which ignores the setting, because they must start from the broken tip.
- **No fallback to unverified `main@origin` on staleness, cold start, or daemon outage (watched repos only):**
  - **Stale pointer (>24 hours old):** Keep using the verified `last_green_sha` **however old it is** and fire an age-based staleness escalation (Section 7) so the owner fixes the blocked `main` rather than silently spawning new work onto broken code.
  - **Cold start (no persisted `last_green_sha` yet):** Walk backward through `main` commit history to find the **newest verified ancestor** passing all four Linux + macOS watched gates. If no verified ancestor exists yet, **hold ordinary worker spawns for that watched repo and write the hold to `cube`** with waiting reason `"awaiting initial verified main-green commit"` until one exists.
  - **Daemon unreachable (watched repo):** Reuse the bridge's last cached verified `last_green_sha` (`cube` keeps the last value written to it); if none is cached, hold that repo's spawns and write the hold to `cube` with `"merge-manager daemon unreachable; awaiting verified main-green"`, and raise an `EngineHealthIssue` (never affecting unwatched repos).
- **Exemptions & kill switches:** `main-repair:` executions always base onto `main@origin` tip; optional `merge_freshness` rebases defer while `main` is red. Turning off either `main_last_green_base` or `merge_manager_watching_enabled` clears the setting (with watching off and the base flag still on, the engine logs `"main_last_green_base inactive: merge_manager_watching_enabled is false"`), so new spawns and every later rebase, including from workers already running, use `main@origin` as today, with no restart and no frozen base. A remote host the engine cannot reach keeps its last value until the write succeeds.

#### 7. Escalation

After **2 failed repair attempts** (or **45 minutes** continuous red `main`), **24-hour `last_green_sha` staleness** (or cold-start no-verified-ancestor hold), **2 failed `main` Buildkite infra retries** (or >=3 infra failures in 30m), **2 failed flake repair generations in 30 days**, **history catch-up truncation (>500 missed commits)**, or a **human-only exclusion hold**, Merge Manager fires an active escalation once per incident:

- **In Boss (all in Phase 1):** Simultaneous (1) full-width red `error` `EngineHealthBanner` (`ContentViewChrome.swift` and paired iOS banner) with one-click buttons to open any held repair PR or failing build, (2) engine-authored fixed-template interrupt message in `CoordinatorChat` (fencing any worker blocker summary as untrusted text and naming the broken SHA, suspected breaking PRs, held repair PR, and `last_green_sha`) — both delivered in Entry 10 (`boss-repair-dispatch-and-escalation`), and (3) foreground-interrupting macOS `UNUserNotificationCenter` alert (`mainBrokenEscalationCategory` with `[.banner, .list, .sound]` in `ReviewNotificationCenter.swift`, via `FrontendEvent::MainCiEscalated`) delivered in Entry 11 (`main-status-visibility`, **Phase 1 — not gated on flakes**). All three clear/withdraw automatically when `main` turns green.
- **Standalone:** Structured `ESCALATED` event to stderr/audit log plus configured webhook POST or alert command.

#### 8. Proof before turning the queue off (and 8-breakage day estimate)

This validation campaign evaluates the completed system **while `spinyfin/mono`'s production merge queue stays ON** (its gate governs only the owner's subsequent decision to turn the queue off). It is split across **Entry 13 (`replay-harness`, starting immediately after Phase 1 breakage repair)** and **Entry 15 (`proof-ledger-and-thresholds`, post-burn-in investigation)** so no single worker sleeps through a 14-day window:

1. **>= 15-episode stratified replay (`replay-harness`, Entry 13):** Splits cleanly across `tools/merge-manager/tests/replay_harness.rs` (standalone, zero `tools/boss` deps) and `tools/boss/engine/merge-manager-bridge/tests/replay_boss_harness.rs` (Boss-connected, speaking only `merge-manager-protocol` so both boundary checks hold). Replays real December 21–28 collisions (textual/mechanical conflicts, ~9 compile/Clippy collisions, ~3 test expectations, ~3 >3,000-line crossings, and macOS escapes `mono#5283`/`mono#5329`) in-repo against local bare git repositories and recorded Buildkite payloads — no external GitHub repo or credentials required. Local replay cannot prove live GitHub squash/queue API races, real Buildkite agent queues, or live macOS `bazel-any` latency; those require an optional owner-provisioned scratch repo (e.g., `spinyfin/mono-merge-manager-sandbox` with its own Buildkite pipeline, queue-off ruleset, and credentials). Publishes baseline results in `tools/boss/docs/investigations/merge-manager-replay-baseline.md`.
2. **>= 14-day live `spinyfin/mono` run (`trial` -> `enforce`, recorded automatically for Entry 15):**
   - _What records evidence automatically:_ `merge-manager.db` records every incident, attempt, validator verdict, `would_auto_merge` decision, stage-by-stage timestamp, human-click wait `H` on assertion-touching holds, and 7-day post-merge regression outcome, exported via `merge-manager audit --export-ledger`.
   - _Who switches `trial` to `enforce` and when:_ the repo owner flips `main_auto_merge_repairs = true` after inspecting early `trial` proposals and Entry 13's replay ledger (and optionally flips `main_auto_merge_flake_repairs` later).
   - _Concrete start mechanism for Entry 15 (`proof-ledger-and-thresholds`):_ created with **`autostart: false` (operator-held)** so it never runs prematurely when Entries 12, 13, and 14 merge; the repo owner starts it explicitly (`bossctl work start <id>` or dragging to Doing) once `>= 14` live days are recorded. If started early (`< 14` days), the worker stops `blocked` naming the missing days; if started after `>= 14` days still in `trial` mode (`main_auto_merge_repairs = false`), it publishes a trial-only report distinguishing `would_auto_merge` proposals from `enforce` auto-merges and **does not recommend turning the queue off** until an `enforce` window completes.
3. **Thresholds derived from measured results (`tools/boss/docs/investigations/merge-manager-proof-ledger.md`), not guessed now:**
   - _Turn queue OFF only when:_ `harmful_count == 0` across 100% of trial and enforce episodes (paired with >= 15 real replayed + live episodes); pre-land checks catch 100% of replayed textual and >3,000-line collisions; expected weekly owner escalations `7 * λ_post_preland * (1 - p_repair)` is accepted by the owner with no failure class systematically failing; and measured `T_break_to_confirmed_green` p90 keeps `main-green` well inside `merge.freshness_max_base_age_hours` (6h).
   - _Turn queue BACK ON (one GitHub ruleset toggle; Merge Manager adapts automatically) if:_ `>= 1` harmful auto-merged repair occurs; any non-infra breakage stays red past `max(2 * T_p90_measured, 60 min)`; rolling 7-day failure rate `1 - p_live` exceeds `2 * (1 - p_repair_proof)`; or post-recovery conflict rate on `main-green`-based PRs exceeds `1.5x` baseline.
4. **Estimated red duration on a day with 8 breakages (consistent with the comparison table above):**
   - _Per single-attempt incident:_ `~8 min` `main` fail + `0.5 min` poll/classify + `11 min` fixer edit & local test + `12 min` dual-OS PR CI + parallel AI review + <0.5 min exact-head merge = **`~31.5 min` median to repair landing**; plus **`~6–12 min` post-merge `main` build** across all four Linux/macOS gates (baseline `main` median 6 min, p90 24 min) = **`~37.5–43.5 min` (`~40 min` midpoint) to confirmed green (`main-green` advanced, `awaiting_main_confirmation` cleared)**. Including ~15% second-attempt retries (+25 min), expected duration per incident is **`~44 min` to confirmed green**.
   - _With pre-land 3,000-line checking (roughly 2 of 8 breakages — 22%, matching 6 of 27 in the measured week — prevented pre-land in <2s, leaving **6 reaching `main`**):_ serial sum `6 × 43.75 min ≈ 4.4 h`; accounting for ~1–2 overlapping busy-hour collisions (~15–20% overlap, since one active breakage repair bundles concurrent red gates), automated recovery accounts for **`~3.5–4.7` cumulative hours to confirmed green** (`~2.8–3.6 h` to repair landing) **plus `~1.5–2 × H` human-click wait** for the ~25–35% of breakages whose fix edits a pre-existing assertion line (all 5/27 test-expectation breakages plus ~2–4 assertion-touching compile renames, held for a one-click merge under the strict validator in Section 5).
   - _Worst case (all 8 breakages reaching `main`):_ serial sum `8 × 43.75 min ≈ 5.8 h`; with ~2 overlapping collisions, **`~4.7–6.3` cumulative hours to confirmed green** (`~3.5–4.5 h` to repair landing) **plus `~2–3 × H` human-click wait** on assertion-touching holds — vs **21 continuous hours** from one breakage on 2026-12-19, while concurrent work on `main-green` experiences **zero minutes of broken-base failures**.

#### 9. Visibility

- **Standalone:** `merge-manager status [--json]` and `merge-manager audit [--export-ledger]`.
- **Boss CLI & macOS App (Phase 1, Entry 11 — not gated on flakes):** `boss engine main-status [--json]`; `ContentViewChrome.swift` `main-ci-pill` (`main: green` / `checking` / `red — Repair #15090 (1/2)` plus `last_green_sha` staleness age) with a 4-gate Linux/macOS + `main-green` popover; `EngineHealthBanner` one-click **Select Repair Card** and **Open Build/PR** buttons; foreground macOS `UNUserNotificationCenter` escalation alert; and `"Waiting on main repair #<short_id>"` on `waiting_main_ci` Kanban cards (`tools/boss/app-macos/Sources/WorkCardStatus.swift:359`). Phase 2 (Entry 14) extends the popover with flake observation counts and active flake repairs.

#### 10. Kill switches

Six independent per-file live switches in `tools/boss/engine/feature-flags/src/flags/` (mirrored to Merge Manager config overrides via `SetRuntimeFlags`), with safe non-merging behaviors **default on**:

1. `merge_manager_watching_enabled` (default **`true`**): `main` watching, `last_green_sha` / `refs/heads/main-green` publishing, `main` Buildkite infra retries, and `main_red_checks` feeding `ci_main_red_waits` (flipping off restores `CommandMainCiProbe`, returns open repair PRs to ordinary Boss handling, and clears `cube`'s rebase-base setting).
2. `merge_manager_landing_enabled` (default **`false`**): per-repo PR landing ownership cutover off legacy Boss `merge_when_ready`/`conflict_watch`/`merge_queue` paths. _Why off initially:_ separates live watching/trial proof from moving every PR merge onto new code; turned on per repo by the repo owner after Entry 9 lands and shadow `main` watching looks clean. Flipping off calls `WithdrawAllActiveQueueSubmissions` and restores legacy paths.
3. `main_auto_repair_breakages` (default **`true`**): automatic single-flight breakage repair creation (proposes in `trial` mode until `main_auto_merge_repairs` is enabled).
4. `main_auto_repair_flakes` (default **`true`**): Phase 2 automatic red-`main` and `>= 2`/7d green-`main` flake repair proposals (in `trial` mode; paused whenever `main` is red).
5. `main_auto_merge_repairs` (default **`false`**, plus companion `main_auto_merge_flake_repairs`, default **`false`**): switches repairs from `trial` (propose only) to `enforce` (click-free landing). _Why off initially:_ brief mandates `trial` burn-in before auto-merging; turned on by the repo owner after Entry 13's replay ledger and early live `trial` proposals show zero harmful fixes (green-`main` flakes require a separate owner opt-in). Flipping off immediately dequeues/disarms any automatically submitted repair PR; a head a person approved keeps its approval.
6. `main_last_green_base` (default **`true`**): verified `last_green_sha` positioning for fresh worker spawns and `cube workspace local-rebase` (flipping off clears `cube`'s rebase-base setting, so new spawns and every later rebase use `main@origin`).

#### Phase 3 outline (no tasks in this plan): early warning to running workers

Once Phases 1 and 2 are live, Merge Manager already diffs every newly green `main-green` commit range. Phase 3 extends `MainGreenAdvanced` events in `merge-manager-protocol` with touched file paths and extracted changed public Rust/Swift item names (`pub fn`, `pub struct`, `pub enum`, `public func`, deleted files). `boss-engine` intersects that set against active worker executions' `task_targets` and live workspace modified/imported crates, delivering a non-interrupting background probe notice (_"`main-green` updated `<symbol>` in `<path>` at `<sha>`; run `cube workspace local-rebase --base main` before opening your PR"_) so workers adapt before CI ever fails. Per the brief, Phase 3 is outlined only and has zero entries in the breakdown below.

## Risks / open questions

- **Silent wrong fix passing CI:** Mitigated by mandatory `trial` mode burn-in, full pre-existing test/assertion preservation, the colliding-PR addition-survival validator, Incident 002's deletion tripwire, 15-file / 600-line locality bounds, expanded human-only exclusions (including `.bazelrc*` and test configs), independent AI review against colliding PR intents, and the 7-day post-merge regression circuit breaker that drops back to `trial`.
- **Cold-cache drift on `main` builds after turning the queue off:** Without queue builds warming combined commits, `main` builds may move toward 12–20 minutes on multi-PR bursts; Entry 13's replay and Entry 15's post-cutover recovery-time circuit breaker measure this directly.
- **Two processes on the Boss host (`boss-engine` + `merge-manager`):** Mitigated by bundling `merge-manager` (`stamp = 0`) in `Contents/Resources/bin/`, lockfile-guarded lazy autostart, `Hello` build-ID auto-restart on Boss upgrades, SQLite WAL crash safety, and the shared placement contract test suite.
- **Mac `bazel-any` capacity for `bazel-build-test-macos` on `main`:** Adds ~38–45 remote-execution-enabled macOS builds/day (vs hundreds if enabled on all PRs); Entry 1 verifies `bazel-any` darwin queue wait times before Entry 15's cutover review.
- **Cold-start hold on a brand-new repository:** Holding ordinary spawns/rebases until one verified ancestor exists (rather than falling back to unverified `main@origin`) prevents poisoned starts; a repo with zero green builds must complete its first green `main` build (or temporarily flip `main_last_green_base = false`) before ordinary work launches.

## Proposed implementation task breakdown

Breakdown size: 15 entries (15 in-scope, 0 deferred) — (14 project_task, 1 investigation) — this footprint exceeds 10 entries because the project spans Buildkite dual-platform CI, a new standalone component (`tools/merge-manager`), two mechanical extractions (the async command runner, then the conflict resolvers: ~6,586 lines moved verbatim, ~250 net edited lines), Boss daemon bundling/cutover/conflict handoff, prioritized repair dispatch, Phase 1 visibility and macOS alerts, verified `main-green` containment in Boss and `cube`, Phase 2 flake detection and repair, the replay harness, and the post-burn-in proof ledger; splitting keeps every non-mechanical PR <= 29 files and <= 1,450 net changed lines with <= 3 deliverables (rather than under-splitting to stay under 10). Smallest set completing Phase 1 end to end: Entries 1-8 for standalone Model C (dual-platform CI, gRPC contract, component boundary, command-runner move, resolver extraction, pre-land gates, main watching, standalone repair/validators), Entries 1-11 for full Boss-integrated breakage repair with UI and foreground alerts, plus Entry 12 for verified `main-green` containment. Success is measured by outcome metrics paired with today's baselines rather than structural properties alone: (1) time from requested merge to landed (baseline today: 28.9 min median, 88 min p90 with queue on; post-cutover regime <1 min, tracked in replay meanwhile), (2) time from `main` break to repair landing and to confirmed green (`main-green` advanced; baseline: up to 21 h on 2026-12-19, zero auto-repairs), (3) share of breakages and recurring flakes repaired without a human click (baseline: 0%), (4) cumulative hours `main` is red (baseline: 12 red builds/week, 4.5%), and (5) `harmful_count == 0` reported alongside >= 15 replayed conflict/escape episodes and the >= 14-day live window (queue-off and queue-back-on thresholds still come from Entry 15, not invented now).

### Verify main and main-repair builds on both Linux and macOS in Buildkite

Split `main` and repair-PR verification across explicit Linux and macOS steps on the shared `bazel-any` pool while leaving ordinary PR builds and branch-protection status names unchanged, using branch-name-independent repair signals so custom prefixes and opaque-hash branch names trigger full dual-OS verification. Runs in parallel with component boundary setup and resolver extraction.

Task kind: project_task

Major deliverables:

1. Pin default-branch `bazel-build-test` in `.buildkite/pipeline.yml` and `.buildkite/pipeline-verify.yml` to `os: linux` under `buildkite/mono/bazel-build-test`, add a parallel `os: darwin` step reporting `buildkite/mono/bazel-build-test-macos` (gating `boss-release` and NativeLink main selectors), and confirm `mac-app-build` always runs in full on `main` (`mac_app_build_decision.py:138-139`, never the skip stub) without doubling ordinary PR builds.
2. Trigger both Linux and macOS `bazel-build-test` steps and full `mac-app-build` on repair PRs via branch-name-independent signals (`MERGE_MANAGER_REPAIR=1` build env and the `main-repair` PR label, plus `Merge-Manager-Repair:` commit trailer fallback) so selection works for standard `boss/exec_*`, custom `worker_branch_prefix`, `OpaqueHash`, `CustomPrefix`, and standalone `merge-manager/repair-*` branches without changing `branch_identity.rs`.
3. Extend `.buildkite/steps/tests` pipeline exclusivity coverage and `.buildkite/REQUIRED_CHECKS.md` so no build emits duplicate GitHub commit-status contexts.

Likely changed files:

- `.buildkite/pipeline.yml`
- `.buildkite/pipeline-verify.yml`
- `.buildkite/REQUIRED_CHECKS.md`
- `.buildkite/README.md`
- `.buildkite/steps/mac_app_build_decision.py`
- `.buildkite/steps/tests/mac_app_build_decision_test.py`
- `.buildkite/steps/tests/nativelink_pipeline_test.py`

Estimated size: ~7 files / ~360 changed lines

Reasoning: Delivers the dual-platform health precondition for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy": today `bazel-build-test` runs once per build on `bazel-any`, allowing macOS-only breakages like mono#5283 and mono#5329 to pass on Linux and break `main` on macOS.

Scope: in-scope

Effort: small

Dependencies: none

### Define the merge_manager.v1 gRPC contract crate and its compatibility checks

Define the versioned gRPC contract that Boss and the `merge-manager` CLI use to call Merge Manager, as a small crate that depends on neither side. Ships inert: nothing serves or calls it until the next entry.

Task kind: project_task

Major deliverables:

1. Add `tools/merge-manager/protocol` with the `merge_manager.v1` Protobuf contract: `Hello` version and feature negotiation, an `idempotency_key` on every mutation, the landing, health and repair calls, and the `WatchEvents(after_seq)` stream. Code is generated by the shared `//third_party/prost:prost_toolchain` and never checked in; the crate depends on nothing under `//tools/boss/...` or `//tools/merge-manager/core/...`.
2. Add a helper that connects the generated client to a Unix socket, and a README stating the evolution, retry and deadline rules.
3. Add schema-rule and old/new-peer compatibility tests, and add the contract's directory to checkleft's `proto/breaking` check in `CHECKS.yaml`.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `CHECKS.yaml`
- `tools/merge-manager/protocol/BUILD.bazel` (new)
- `tools/merge-manager/protocol/Cargo.toml` (new)
- `tools/merge-manager/protocol/README.md` (new)
- `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto` (new)
- `tools/merge-manager/protocol/src/lib.rs` (new)
- `tools/merge-manager/protocol/src/connect.rs` (new)
- `tools/merge-manager/protocol/tests/compat.rs` (new)
- `tools/merge-manager/protocol/tests/schema_rules.rs` (new)

Estimated size: ~11 files / ~650 changed lines

Reasoning: Defines the only interface between Boss and the component, which is what makes it "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy". Landing it first lets later entries build on a checked contract.

Scope: in-scope

Effort: medium

Dependencies: none

### Create the standalone merge-manager component, SQLite store, and placement contract suite

Introduce the engine-free `tools/merge-manager/core` and `tools/merge-manager/cli` packages serving the `merge_manager.v1` contract, with standalone TOML config and daemon/CLI binary (`stamp = 0`), isolated SQLite persistence, five domain ports, forward and reverse compile-input boundary checks, and the placement contract test suite. Ships inert with no Boss wiring yet.

Task kind: project_task

Major deliverables:

1. Add `tools/merge-manager/core` with its own SQLite WAL database (`merge-manager.db`, including `repo_watch_state`, `in_flight_commits`, `commit_gate_verdicts`, `landing_requests`, `main_incidents`, `repair_attempts`, `idempotency_keys`, and `event_outbox`, never touching Boss `state.db`) and the five narrow port traits (`CodeHost`, `CiProvider`, `Fixer`, `ChangeContextProvider`, `Notifier`), plus `tools/merge-manager/cli` (`merge-manager serve`, `status`, `submit`, `cancel`, `audit`) driven by `merge-manager.toml`, where `serve` listens for gRPC on the `unix:` address in `listen` (socket mode `0600`, same user only) and refuses any other kind of address.
2. Enforce one-way isolation with a forward Bazel test proving no component target has an input under `//tools/boss/...`, plus the engine half of the reverse compile-input boundary test: no compile or link input of `//tools/boss/engine/core:engine`, `:engine_lib` or `//tools/boss/engine/app:app` is under `//tools/merge-manager/core/...`, walking compile attributes only (never `data`) with the shared `compile_query_graph.py` and a positive control (the `merge-manager-bridge` half is added in Entry 9 when that crate is created).
3. Run one parameterized placement contract test suite through the generated gRPC client, exercising idempotent submission, duplicate retry, key reuse with different content, deadline expiry, event-stream resume, crash/restart recovery, and version-mismatch handling identically over an in-memory connection, a spawned `merge-manager serve` process on a Unix socket, and a test-only loopback TCP listener.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/merge-manager/core/BUILD.bazel` (new)
- `tools/merge-manager/core/Cargo.toml` (new)
- `tools/merge-manager/core/src/lib.rs` (new)
- `tools/merge-manager/core/src/ports.rs` (new)
- `tools/merge-manager/core/src/store.rs` (new)
- `tools/merge-manager/core/src/service.rs` (new)
- `tools/merge-manager/cli/BUILD.bazel` (new)
- `tools/merge-manager/cli/Cargo.toml` (new)
- `tools/merge-manager/cli/src/main.rs` (new)
- `tools/merge-manager/cli/src/listen.rs` (new)
- `tools/merge-manager/tests/placement_contract_test.rs` (new)
- `tools/merge-manager/tests/BUILD.bazel` (new)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/tests/merge_manager_compile_boundary_test.sh` (new)
- `tools/boss/engine/core/tests/merge_manager_compile_boundary_test.py` (new)

Estimated size: ~17 files / ~1050 changed lines

Reasoning: Establishes the owner-mandated component boundary for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" so Boss depends solely on `merge-manager-protocol` without cross-rebuilding `boss-engine`.

Scope: in-scope

Effort: large

Dependencies: Define the merge_manager.v1 gRPC contract crate and its compatibility checks

### Move the async command runner into lib/rust/process_runner

Mechanical move of the generic async command runner into the existing `lib/rust/process_runner` crate, with Boss environment stripping left behind and its two tmux call sites updated. No behaviour change.

Task kind: project_task

Major deliverables:

1. Move `CommandOutput`, the `CommandRunner` trait, `RealCommandRunner` and the process-configuration, locale and output helpers into `lib/rust/process_runner/src/async_runner.rs`, public there, and re-export the types from `boss-command-runner` so their callers are unchanged; keep `BossEnvStrippingRunner`, `BOSS_*` filtering and `CancelGuard` in `boss-command-runner`.
2. Remove `RealCommandRunner::without_boss_env()` (an inherent method that cannot be added to a moved type) and construct `BossEnvStrippingRunner` directly at its callers in `tools/boss/tmux`, with the environment-stripping tests still covering it.
3. Verify `bazel test //lib/rust/process_runner/... //tools/boss/command-runner/... //tools/boss/tmux/...` with no behaviour change.

Likely changed files:

- `Cargo.lock`
- `lib/rust/process_runner/BUILD.bazel`
- `lib/rust/process_runner/Cargo.toml`
- `lib/rust/process_runner/src/async_runner.rs` (new)
- `lib/rust/process_runner/src/lib.rs`
- `tools/boss/command-runner/BUILD.bazel`
- `tools/boss/command-runner/Cargo.toml`
- `tools/boss/command-runner/src/lib.rs`
- `tools/boss/tmux/src/lib.rs`
- `tools/boss/tmux/src/tests.rs`

Estimated size: ~10 files / ~220 changed lines

Reasoning: Lets `merge-manager` and its conflict resolvers run external commands without depending on Boss, which is what makes it "A separate component, usable with or without Boss".

Scope: in-scope

Effort: small

Dependencies: none

### Extract deterministic conflict resolvers and shared types to lib/rust/merge_resolvers

Pure mechanical refactor (~250 net edited lines of wiring/re-exports plus ~6,586 lines moved verbatim with zero behavior change; if deleted origin paths push the diff check over 45 files, use the documented `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor:` exception). Follows the command-runner move and runs in parallel with dual-platform CI and the `merge-manager` skeleton.

Task kind: project_task

Major deliverables:

1. Extract `ConflictedFile` into `lib/rust/conflict_types` (re-exported verbatim by `boss-conflict-diagnosis` with no added deps) and point the resolvers at `lib/rust/process_runner` for the async command types, removing both `tools/boss` dependency edges from the resolver library.
2. Move all 19 resolver source and unit-test files (~6,586 lines) verbatim from `tools/boss/engine/deterministic-resolvers/src/` into `lib/rust/merge_resolvers/src/` (keeping `examples/keep_both_replay.rs` in `tools/boss/engine/deterministic-resolvers`) and convert `boss-deterministic-resolvers` into a thin re-export wrapper so zero sources are compiled from the old package and zero Boss callers change behavior.
3. Verify `bazel test //lib/rust/conflict_types/... //lib/rust/merge_resolvers/... //tools/boss/engine/deterministic-resolvers/...` and confirm `//lib/rust/merge_resolvers/...` has zero dependency edges to `//tools/boss/...`.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `lib/rust/conflict_types/BUILD.bazel` (new)
- `lib/rust/conflict_types/Cargo.toml` (new)
- `lib/rust/conflict_types/src/lib.rs` (new)
- `tools/boss/engine/conflict-diagnosis/BUILD.bazel`
- `tools/boss/engine/conflict-diagnosis/Cargo.toml`
- `tools/boss/engine/conflict-diagnosis/src/lib.rs`
- `lib/rust/process_runner/BUILD.bazel`
- `lib/rust/merge_resolvers/BUILD.bazel` (new)
- `lib/rust/merge_resolvers/Cargo.toml` (new)
- `lib/rust/merge_resolvers/src/command.rs` (moved)
- `lib/rust/merge_resolvers/src/conflict_lockfiles.rs` (moved)
- `lib/rust/merge_resolvers/src/keep_both/lexer.rs` (moved)
- `lib/rust/merge_resolvers/src/keep_both/markers.rs` (moved)
- `lib/rust/merge_resolvers/src/keep_both/mod.rs` (moved)
- `lib/rust/merge_resolvers/src/keep_both/rust_items.rs` (moved)
- `lib/rust/merge_resolvers/src/keep_both/tests.rs` (moved)
- `lib/rust/merge_resolvers/src/keep_both/use_list.rs` (moved)
- `lib/rust/merge_resolvers/src/lib.rs` (moved)
- `lib/rust/merge_resolvers/src/lockfile.rs` (moved)
- `lib/rust/merge_resolvers/src/lockfile_base_tests.rs` (moved)
- `lib/rust/merge_resolvers/src/recipe_config.rs` (moved)
- `lib/rust/merge_resolvers/src/registry.rs` (moved)
- `lib/rust/merge_resolvers/src/resolvers/bazel_module_lock.rs` (moved)
- `lib/rust/merge_resolvers/src/resolvers/cargo_lock.rs` (moved)
- `lib/rust/merge_resolvers/src/resolvers/generated_lock.rs` (moved)
- `lib/rust/merge_resolvers/src/resolvers/keep_both.rs` (moved)
- `lib/rust/merge_resolvers/src/resolvers/mod.rs` (moved)
- `lib/rust/merge_resolvers/src/resolvers/recipe.rs` (moved)
- `tools/boss/engine/deterministic-resolvers/BUILD.bazel`
- `tools/boss/engine/deterministic-resolvers/Cargo.toml`
- `tools/boss/engine/deterministic-resolvers/src/lib.rs`

Estimated size: ~33 files / ~250 changed lines

Reasoning: Removes the `tools/boss` dependency blocker so `merge-manager` can reuse existing lockfile and keep-both resolvers for "automatically fixes conflicts, breakages and flaky tests so that main stays healthy" while keeping zero dependency edges from `tools/merge-manager` to `tools/boss`.

Scope: in-scope

Effort: medium

Dependencies: Move the async command runner into lib/rust/process_runner

### Implement pre-land conflict and size gates and head-bound GitHub landing

Add the pre-land `git merge-tree` + 3,000-line gate, mechanical resolver integration, and exact-head GitHub landing adapter to `merge-manager`. Independent of `main` watching so both can land in parallel.

Task kind: project_task

Major deliverables:

1. Implement serialized per-repository pre-land verification in `merge-manager-core` on a persistent scratch worktree: exact-tip `git merge-tree --write-tree`, combined 3,000-line `max_lines` check, conflict-marker check, and `boss-ism/file-text-leakage` scan with zero Bazel build wait.
2. Wire `lib/rust/merge_resolvers` into the pre-land path to resolve mechanical lockfile and keep-both conflicts automatically, returning typed `PreLandOutcome::NeedsConflictFix` or `NeedsSplitFix` outcomes when non-mechanical hunks or combined >3,000-line crossings require a fixer.
3. Implement the GitHub `CodeHost` landing adapter (`enqueuePullRequest(expectedHeadOid)` when a queue ruleset is active, synchronous `mergePullRequest(expectedHeadOid)` when off, `dequeuePullRequest` withdrawal) with fixture-repo tests covering races, conflicts, 3,000-line blocks, and head mismatches.

Likely changed files:

- `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto`
- `tools/merge-manager/core/Cargo.toml`
- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/lib.rs`
- `tools/merge-manager/core/src/github_host.rs` (new)
- `tools/merge-manager/core/src/pre_land.rs` (new)
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/core/tests/pre_land_test.rs` (new)
- `tools/merge-manager/cli/src/main.rs`

Estimated size: ~9 files / ~900 changed lines

Reasoning: Delivers fast deterministic landing and pre-land conflict/size rejection for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", stopping all textual conflicts and 22% of semantic breakages (3,000-line crossings) in under two seconds without a build.

Scope: in-scope

Effort: medium

Dependencies: Create the standalone merge-manager component, SQLite store, and placement contract suite, Extract deterministic conflict resolvers and shared types to lib/rust/merge_resolvers

### Implement quota-safe main watching, catch-up, classification, and main-green publishing

Add quota-safe `main` watching with restart/burst catch-up beyond 20 commits, tracked in-flight builds, Buildkite log/retry integration, `refs/heads/main-green` publishing, and fail-closed four-way classification to `merge-manager`. Independent of `pre-land-checks-and-landing`.

Task kind: project_task

Major deliverables:

1. Implement two-stage GitHub polling (1 pt/min idle; ~6 pts/min advancing/red) plus cursor-based `history(first: 50, after: $cursor)` catch-up past the 20-commit window (capped at 10 pages with truncation escalation), `in_flight_commits` batched polling for unfinished builds leaving the newest-20 window, cold-start verified-ancestor search, and monotonic `last_green_sha` / `refs/heads/main-green` advancement across Linux and macOS `SUCCESS` gates.
2. Implement the Buildkite `CiProvider` adapter (`build view`, cleaned 5,000-line `job log`, at most two Buildkite `retry_job` calls for infrastructure failures, and `trigger_build(commit_sha, branch, env)` to start an exact-head dual-platform build with `MERGE_MANAGER_REPAIR=1` when a repair PR's initial build lacks macOS checks) with explicit call-budget accounting and rate-limit low-water backoff.
3. Implement strict four-way classification (`infra`, `flake` requiring same gate + platform + Bazel config and same action/input digest or full `deps()` closure check with fail-closed fallback to `breakage`, `breakage`, and 1-retry `unclear`), publishing `main_red_checks` on every red `main` gate (flaky or not), with unit and replay-fixture tests.

Likely changed files:

- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/ports.rs`
- `tools/merge-manager/core/src/github_watch.rs` (new)
- `tools/merge-manager/core/src/buildkite_ci.rs` (new)
- `tools/merge-manager/core/src/watcher.rs` (new)
- `tools/merge-manager/core/src/classify.rs` (new)
- `tools/merge-manager/core/src/store.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/core/tests/watcher_test.rs` (new)
- `tools/merge-manager/cli/src/main.rs`

Estimated size: ~10 files / ~1150 changed lines

Reasoning: Implements reliable dual-platform `main` watching and known-good pointer publishing for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" without exhausting GitHub quota or misclassifying single-platform breakages as flakes.

Scope: in-scope

Effort: large

Dependencies: Create the standalone merge-manager component, SQLite store, and placement contract suite, Move the async command runner into lib/rust/process_runner

### Implement repair lifecycle, trial mode, deterministic validators, and standalone fixer

Add the single-flight repair state machine, strict test-preservation and human-only validators, standalone zero-credential fixer, webhook/command notifications, and automatic ledger export. Completes standalone Phase 1 operation with no Boss binary or database required.

Task kind: project_task

Major deliverables:

1. Implement the single-flight breakage repair lifecycle in `merge-manager-core` (`repair_mode = "trial"` default proposing without landing; `enforce` after proof), invoking `CiProvider::trigger_build` with `MERGE_MANAGER_REPAIR=1` whenever a repair PR's initial build lacks `buildkite/mono/bazel-build-test-macos` or full `mac-app-build`, mid-repair merge handling, `main` self-recovery PR withdrawal/closure, `awaiting_main_confirmation`, and the 7-day post-merge regression circuit breaker that drops back to `trial` and escalates. Implement `ApproveHeldRepair`: a person's head-bound approval of a held repair overrides trial and validator holds but never required checks or conflicts, is stored until the checks pass, and is dropped on a head change, failed check or queue ejection, with lifecycle tests for each.
2. Implement plain-code validators (`validators.rs`): colliding-PR addition survival, strict refusal to remove, rename, or edit any pre-existing test case/target or assertion line regardless of age (explicitly holding test-expectation breakages — 5 of 27 measured — and assertion-touching renames for a one-click human merge on the green repair PR), 15-file/600-line locality bound (line-preserving >3,000-line split exception), human-only exclusions including `.bazelrc*`, `.bazelversion`, `.bazelignore`, `REPO.bazel`, `WORKSPACE*`, and test-config files, and anti-weakening scans covering raised test `size`, `timeout`, `--test_timeout`, `--flaky_test_attempts`, and `manual`/`exclusive` tags.
3. Implement `StandalonePatchFixer` (worktree deterministic resolvers plus optional bounded patch command with zero merge credentials, adding the `main-repair` PR label and `Merge-Manager-Repair:` trailer), webhook/command `Notifier`, and `merge-manager audit --export-ledger`, with exhaustive validator and lifecycle tests.

Likely changed files:

- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/validators.rs` (new)
- `tools/merge-manager/core/src/standalone_fixer.rs` (new)
- `tools/merge-manager/core/src/repair_loop.rs` (new)
- `tools/merge-manager/core/src/notifier.rs` (new)
- `tools/merge-manager/core/src/store.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/core/tests/validators_test.rs` (new)
- `tools/merge-manager/cli/src/main.rs`
- `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto`
- `tools/merge-manager/core/tests/held_repair_approval_test.rs` (new)

Estimated size: ~11 files / ~1250 changed lines

Reasoning: Delivers standalone end-to-end trial-then-enforce repair and plain-code merge authority for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" so no wrong or test-weakening repair can land automatically.

Scope: in-scope

Effort: large

Dependencies: Extract deterministic conflict resolvers and shared types to lib/rust/merge_resolvers, Implement quota-safe main watching, catch-up, classification, and main-green publishing

### Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff

Ship the bundled `merge-manager` binary, protocol-only `merge-manager-bridge` supervisor (with `fixer_mode = "external_disabled"` until Entry 10 connects Boss fixers, so red `main` records incidents and feeds `ci_main_red_waits` without starting `StandalonePatchFixer`), separate watching vs. landing cutover flags, legacy stand-down guards, and Boss conflict/split revision handoff reusing existing `conflict_watch` machinery.

Task kind: project_task

Major deliverables:

1. Bundle `//tools/merge-manager/cli:merge-manager` (`stamp = 0`) in `tools/boss/engine/core/bundled_binaries.bzl` and dev-mode `engine` runfiles, update `tools/merge-manager/cli/BUILD.bazel` minimal visibility and `tools/boss/installer/sign_boss_app_test.sh`, and add `resolve_merge_manager` in `tools/boss/engine/worker-bin/src/merge_manager.rs` (reusing `resolve_engine_binary`, no PATH fallback, excluded from worker launchers).
2. Create `tools/boss/engine/merge-manager-bridge` (depending solely on `merge-manager-protocol`, verified by adding it to the roots of the reverse compile-input boundary test) to supervise the local daemon and call it through the generated gRPC client over its Unix socket, with lockfile autostart, `Hello` build-ID upgrade restarts, and `fixer_mode = "external_disabled"` so `StandalonePatchFixer` never auto-starts on `spinyfin/mono` before Entry 10 connects `BossWorkerFixer`.
3. Add independent runtime flags `merge_manager_watching_enabled` (default `true`: watching, `main-green`, `main` infra retries, and feeding `ci_main_red_waits` instead of `CommandMainCiProbe`) and `merge_manager_landing_enabled` (default `false`: PR landing ownership cutover); add stand-down guards to all legacy merge/conflict/probe paths when landing is enabled; and route Merge Manager's `NeedsConflictFix` and `NeedsSplitFix` outcomes to Boss's existing `conflict_watch::on_conflict_detected_with` / `conflict_remediation` path so unresolvable conflicts and >3,000-line splits keep working.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/merge-manager/cli/BUILD.bazel`
- `tools/boss/engine/core/bundled_binaries.bzl`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/installer/sign_boss_app_test.sh`
- `tools/boss/engine/worker-bin/src/merge_manager.rs` (new)
- `tools/boss/engine/worker-bin/src/lib.rs`
- `tools/boss/engine/merge-manager-bridge/BUILD.bazel` (new)
- `tools/boss/engine/merge-manager-bridge/Cargo.toml` (new)
- `tools/boss/engine/merge-manager-bridge/src/lib.rs` (new)
- `tools/boss/engine/merge-manager-bridge/src/supervisor.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/merge_manager_watching_enabled.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/merge_manager_landing_enabled.rs` (new)
- `tools/boss/engine/core/src/merge_when_ready.rs`
- `tools/boss/engine/core/src/merge_waiting.rs`
- `tools/boss/engine/core/src/conflict_watch.rs`
- `tools/boss/engine/core/src/conflict_ladder.rs`
- `tools/boss/engine/core/src/merge_poller_adapters.rs`
- `tools/boss/engine/core/src/merge_intent.rs`
- `tools/boss/engine/merge-poller/Cargo.toml`
- `tools/boss/engine/merge-poller/BUILD.bazel`
- `tools/boss/engine/merge-poller/src/pass.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/merge-poller/src/merge_queue.rs`
- `tools/boss/engine/merge-poller/src/ci_main_red.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app/merge_manager.rs` (new)

Estimated size: ~29 files / ~1350 changed lines

Reasoning: Connects Boss cleanly over the one-way protocol boundary for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", enabling immediate `main` watching and `main-green` publishing without prematurely switching ordinary PR landings off legacy Boss paths.

Scope: in-scope

Effort: large

Dependencies: Implement pre-land conflict and size gates and head-bound GitHub landing, Implement quota-safe main watching, catch-up, classification, and main-green publishing, Verify main and main-repair builds on both Linux and macOS in Buildkite

### Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

Connect `BossWorkerFixer`, `ChangeContextProvider`, prioritized `main_repair` dispatch, self-recovery cleanup, and active `EngineHealthIssue` + `CoordinatorChat` escalation over `merge-manager-bridge` using standard Boss branch naming.

Task kind: project_task

Major deliverables:

1. Add `main_auto_repair_breakages` (default `true`, proposing in `trial` mode without landing) and `main_auto_merge_repairs` (default `false`, owner flips on after trial burn-in and replay verification), and give every repair PR one owner: while watching is on, automated `created_via = "main-repair:"` stand-down guards (`try_defer_for_active_main_red`, `ci_watch`, `conflict_watch`, `merge_when_ready` resumption, `merge_waiting`, `merge_queue`), and a human Merge click routed from `handle_merge_when_ready` to `ApproveHeldRepair`, with tests proving a repair PR failing the red `main` gate never waits for itself and that clicking Merge on a held repair PR sends the approved head, records no standing merge request, and fails visibly when the daemon is unreachable.
2. Add the `main_repair` dispatch priority tier sorting ahead of ordinary `high` work (one reserved main-pool overflow slot, honoring operator dispatch pauses, never using human-only `critical`) enable `ChangeContextProvider` (PR summaries, exact-head AI review `completed_clean` state, owner vetoes), and implement `BossWorkerFixer` using standard execution branch names (`expected_branch_name`), the `main-repair` PR label and `Merge-Manager-Repair:` trailer, colliding-PR summaries/diffs briefed on `main@origin`, and self-recovery lease cancellation.
3. Wire active escalation after 2 failed repair attempts, 45 minutes red, 24-hour `last_green_sha` staleness, 2 failed `main` infra retries, or any human-only exclusion hold via `EngineHealthIssue` and an engine-authored `CoordinatorChat` interrupt notice (paired with foreground macOS notification in `main-status-visibility`).

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/main_auto_repair_breakages.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/main_auto_merge_repairs.rs` (new)
- `tools/boss/engine/merge-manager-bridge/BUILD.bazel`
- `tools/boss/engine/merge-manager-bridge/src/fixer.rs` (new)
- `tools/boss/engine/merge-manager-bridge/src/context.rs` (new)
- `tools/boss/engine/merge-manager-bridge/src/lib.rs`
- `tools/boss/engine/work-db/src/progression/progression_candidates.rs`
- `tools/boss/engine/dispatch/src/coordinator/scheduler.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/engine/app/src/app/merge_manager.rs`
- `tools/boss/engine/merge-poller/src/ci_main_red.rs`
- `tools/boss/engine/merge-poller/src/ci_watch.rs`
- `tools/boss/engine/core/src/conflict_watch.rs`
- `tools/boss/engine/core/src/merge_when_ready.rs`
- `tools/boss/engine/core/src/merge_waiting.rs`
- `tools/boss/engine/merge-poller/src/merge_queue.rs`
- `tools/boss/engine/app/src/app/review.rs`
- `tools/boss/engine/app/tests/review_service_rpc/main.rs`
- `tools/boss/engine/app/tests/review_service_rpc/cases/held_repair_merge.rs` (new)

Estimated size: ~22 files / ~1450 changed lines

Reasoning: Completes Phase 1 Boss-integrated breakage repair and active escalation for "automatically fixes conflicts, breakages and flaky tests so that main stays healthy" while immediately starting live `trial` proposals on real `main` failures without risking unreviewed auto-merges.

Scope: in-scope

Effort: large

Dependencies: Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff, Implement repair lifecycle, trial mode, deterministic validators, and standalone fixer

### Surface Phase 1 main health, breaking PRs, active repairs, and macOS escalation alerts

Project Merge Manager's live status and breakage-repair escalations through Boss CLI, window chrome, Kanban cards, and `UNUserNotificationCenter` inside Phase 1 (depends only on breakage repair dispatch, never on flakes; the flake entry extends the popover later).

Task kind: project_task

Major deliverables:

1. Expose `GetMainHealth`, `boss engine main-status [--json]`, and `FrontendEvent::MainCiEscalated` projecting Merge Manager's `MainHealthSnapshot` (per-gate Linux and macOS verdicts, `head_sha`, `last_green_sha`, staleness age, `trial` vs `enforce` mode, suspected breaking PRs, active breakage repair status, and attempt counts) with full protocol, read-admission, worker-policy, and wire/replay test updates.
2. Render a compact `main-ci-pill` and detail popover in `ContentViewChrome.swift`, add one-click Select Repair Card and Open Build/PR actions to `EngineHealthBanner`, link `waiting_main_ci` cards in `WorkCardStatus.swift` to the active repair short ID, and deliver foreground-interrupting macOS escalation alerts in `ReviewNotificationCenter.swift`.
3. Verify healthy, trial-held, repairing, waiting-card, stale-pointer, and escalated states with parser/unit tests and registered quiet component captures.

Likely changed files:

- `tools/boss/protocol/src/types/main_watch.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/wire/sorted_request_variants_test.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/broadcasts.rs`
- `tools/boss/cli/src/engine_cmds.rs`
- `tools/boss/app-macos/Sources/Models.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/ContentViewChrome.swift`
- `tools/boss/app-macos/Sources/WorkCardStatus.swift`
- `tools/boss/app-macos/Sources/ReviewNotificationCenter.swift`
- `tools/boss/app-macos/Sources/ChatViewModel.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Tests/BossTests/MainCiStatusTests.swift` (new)
- `tools/boss/app-macos/Sources/ComponentCapture/MainCiStatusComponentScene.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`

Estimated size: ~25 files / ~1150 changed lines

Reasoning: Delivers Phase 1 operator visibility and foreground macOS escalation alerts for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" without waiting for Phase 2 flake work.

Scope: in-scope

Effort: medium

Dependencies: Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

### Start new workspaces and local rebases strictly from verified main-green commits

Spawns and `cube workspace local-rebase` on watched repositories use the verified `last_green_sha`, which `cube` reads from its own per-repository setting at rebase time. Turning off `main_last_green_base` or watching clears the setting. Unwatched repositories are unchanged. Depends on `boss-bridge-and-cutover`.

Task kind: project_task

Major deliverables:

1. Add a per-repository rebase-base setting to `cube` (`cube repo set-rebase-base <repo> --commit <sha> | --hold <reason> | --clear`, kept in cube's own store) and apply it in `cube workspace local-rebase` only where the destination would be the default branch: rebase onto a verified commit SHA (new support: fetch, then check it is an ancestor of `main@origin`), leave a branch that already contains it, refuse on a hold, send conflicting or unknown-mergeability PRs and `CUBE_REBASE_AT_TIP=1` to the tip, and keep the append-only policy unchanged.
2. Add `main_last_green_base` (default `true`) and make `merge-manager-bridge` the only writer of that setting, on every execution host, for watched repositories: write each new `last_green_sha`, clear it when the flag or watching is off or the repository is unwatched, reconcile at startup and every tick, and write a hold on cold start or on an unreachable daemon with nothing cached, leaving unwatched repositories unchanged on `main@origin`.
3. Position fresh-branch worker spawns onto the verified `last_green_sha` (`main-repair:` executions start at the tip and set `CUBE_REBASE_AT_TIP=1`), keep a verified SHA however old it is (escalating past 24 hours), defer optional `merge_freshness` rebases while `main` is red, and test watched, cold-start, stale, unwatched, daemon-unreachable, flag-off, watching-off and already-running-worker cases.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/main_last_green_base.rs` (new)
- `tools/boss/engine/merge-manager-bridge/src/lib.rs`
- `tools/boss/engine/merge-manager-bridge/src/rebase_base.rs` (new)
- `tools/boss/engine/app/src/app/merge_manager.rs`
- `tools/boss/engine/host-execution/src/cube.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/core/src/spawn_flow.rs`
- `tools/boss/engine/core/src/merge_waiting.rs`
- `tools/cube/src/store.rs`
- `tools/cube/src/store/rebase_base.rs` (new)
- `tools/cube/src/cli.rs`
- `tools/cube/src/app/repo.rs`
- `tools/cube/src/app/dispatch.rs`
- `tools/cube/src/app/workspace_local_rebase.rs`
- `tools/cube/src/app/tests/rebase_tests.rs`
- `tools/cube/src/app/tests/repo_tests.rs`

Estimated size: ~16 files / ~800 changed lines

Reasoning: Keeps ordinary work off a broken or unverified `main` for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", with a starting point that switches off at rebase time, including for workers already running.

Scope: in-scope

Effort: large

Dependencies: Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff

### Build and run isolated conflict and platform-escape replay harness for Phase 1 proof

Isolate the historical conflict/escape replay harness and baseline run as its own reviewable entry starting right after Phase 1 breakage repair dispatch, feeding the later proof-ledger investigation.

Task kind: project_task

Major deliverables:

1. Build the standalone replay harness (`tools/merge-manager/tests/replay_harness.rs` + `replay_fixtures.toml`, zero `tools/boss` deps) and the Boss-integrated replay driver (`tools/boss/engine/merge-manager-bridge/tests/replay_boss_harness.rs`, speaking only `merge-manager-protocol` so both boundary checks pass) covering at least 15 stratified December 2026 queue-caught conflicts and platform escapes (textual/mechanical, compile/Clippy collisions, test-expectation drifts, >3,000-line crossings, and mono#5283/mono#5329 macOS escapes).
2. Execute all >= 15 episodes in-repo against local bare git repositories and recorded Buildkite check payloads (requiring no external GitHub repo or credentials), exporting structured timing, pre-land catch, validator verdict, and proposed-diff audit records, and naming explicitly what local replay cannot prove (live GitHub squash/queue API races, real Buildkite queues, and live macOS `bazel-any` latency — covered if the owner provisions an optional scratch repo such as `spinyfin/mono-merge-manager-sandbox`).
3. Publish initial Phase 1 replay baseline results in `tools/boss/docs/investigations/merge-manager-replay-baseline.md` so breakage-loop proof starts immediately after Phase 1 without waiting for Phase 2 flakes, UI work, or external repo provisioning.

Likely changed files:

- `tools/merge-manager/tests/replay_harness.rs` (new)
- `tools/merge-manager/tests/replay_fixtures.toml` (new)
- `tools/merge-manager/tests/BUILD.bazel`
- `tools/merge-manager/core/BUILD.bazel`
- `tools/boss/engine/merge-manager-bridge/tests/replay_boss_harness.rs` (new)
- `tools/boss/engine/merge-manager-bridge/BUILD.bazel`
- `tools/boss/docs/investigations/merge-manager-replay-baseline.md` (new)

Estimated size: ~7 files / ~980 changed lines

Reasoning: Generates repeatable pre-cutover evidence for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" immediately after the Phase 1 breakage loop is wired, without blocking on a 14-day live wait inside one task.

Scope: in-scope

Effort: medium

Dependencies: Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

### Detect and repair main flaky tests with input-digest witnesses and triggering-condition proof

Add structured BEP/XCTest/libtest reporting without raising retries, `merge-manager.db` flake tracking, trial-default flake repair dispatch subordinated to broken `main`, triggering-condition reproduction and 20-run proof, and additive flake status rows in the already-shipped Phase 1 popover.

Task kind: project_task

Major deliverables:

1. Extend `.buildkite/steps/report-flaky-tests.py` and wire `.buildkite/steps/mac-app-build.sh` (keeping existing retry counts unchanged) to upload structured BEP and XCTest/libtest/JUnit records for both pass-on-retry `FLAKY` targets and final `FAILED`/`TIMEOUT` targets, including `os`/`arch`, `configuration`, action/input digest, and `cachedLocally`/`cachedRemotely` flags.
2. Add `main_auto_repair_flakes` (default `true`, proposing in `trial` mode and paused whenever `main` is red) and `main_auto_merge_flake_repairs` (default `false`, separate owner opt-in for green-`main` flakes), dispatching immediate high-priority repairs on red-`main` flakes and single-flight repairs at `>= 2` fresh `main` occurrences in 7 days with post-fix commit-ancestry recurrence checks and 2-generation escalation.
3. Enforce the triggering-condition proof protocol (record triggering conditions, reproduce the failure under those conditions before the fix or hold for a human with an explanation, pass `bazel test --runs_per_test=20 <target>` under those same conditions within the 2-helper-process shared-machine bound alongside deterministic ordering/budget tests) and extend the `main-ci-pill` popover with flake observation counts and active flake repairs.

Likely changed files:

- `.buildkite/steps/report-flaky-tests.py`
- `.buildkite/steps/mac-app-build.sh`
- `.buildkite/steps/tests/flaky_report_test.py`
- `tools/boss/engine/feature-flags/src/flags/main_auto_repair_flakes.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/main_auto_merge_flake_repairs.rs` (new)
- `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto`
- `tools/merge-manager/core/src/buildkite_ci.rs`
- `tools/merge-manager/core/src/flakes.rs` (new)
- `tools/merge-manager/core/src/store.rs`
- `tools/merge-manager/core/src/validators.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/boss/engine/merge-manager-bridge/src/fixer.rs`
- `tools/boss/engine/merge-manager-bridge/src/lib.rs`
- `tools/boss/app-macos/Sources/Models.swift`
- `tools/boss/app-macos/Sources/ContentViewChrome.swift`
- `tools/boss/app-macos/Tests/BossTests/MainCiStatusTests.swift`

Estimated size: ~16 files / ~1150 changed lines

Reasoning: Delivers Phase 2 ("automatically fixes conflicts, breakages and flaky tests so that main stays healthy"), reusing mono#4088's cache-aware BEP reporter with strict same-platform/config/digest flake evidence and failing-condition 20-run proof.

Scope: in-scope

Effort: large

Dependencies: Surface Phase 1 main health, breaking PRs, active repairs, and macOS escalation alerts, Verify main and main-repair builds on both Linux and macOS in Buildkite, Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

### Audit live trial/enforce evidence and replay baseline to derive queue-off thresholds

Created with `autostart: false` (operator-held) and started explicitly by the repo owner once >= 14 days of automated `merge-manager.db` ledger entries and >= 15 replay episodes exist; stops `blocked` if started early and publishes a trial-only report (without recommending queue-off) if the owner kept `main_auto_merge_repairs = false`.

Task kind: investigation

Major deliverables:

1. Created with `autostart: false` (operator-held) so it never launches immediately when Entries 12, 13, and 14 merge: the repo owner starts it explicitly (via `bossctl work start <id>` or dragging to Doing) once `merge-manager audit --export-ledger` records >= 14 live days (with `spinyfin/mono`'s merge queue kept ON). If started early (< 14 live days), the worker stops and reports `blocked` naming the missing days instead of inventing thresholds; if >= 14 days exist but `main_auto_merge_repairs` stayed `false` (`trial`), it publishes a trial-only report distinguishing `would_auto_merge` proposals from `enforce` auto-merges and does not recommend turning the queue off until an `enforce` window completes.
2. Audit every proposed and merged repair diff for silent wrong fixes (`harmful_count == 0` required alongside >= 15 real episodes) and publish `tools/boss/docs/investigations/merge-manager-proof-ledger.md` reporting measured outcome metrics against today's baselines (requested-merge-to-landed vs 28.9 min median / 88 min p90, repair landing vs confirmed green, human-held assertion-edit share and click latency `H`, repair share by class for breakages and flakes, cumulative red hours, and recalibrated 120-merge / 8-breakage totals) plus empirically derived numeric queue-off and queue-back-on thresholds.

Likely changed files:

- `tools/boss/docs/investigations/merge-manager-proof-ledger.md` (new)
- `tools/boss/docs/designs/merge-manager-land-changes-fast-and-keep-main-green.md`

Estimated size: ~2 files / ~350 changed lines

Reasoning: Produces the empirical cutover and rollback decision record for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", deriving queue-off and queue-back-on thresholds from recorded live and replayed results rather than guesses.

Scope: in-scope

Effort: medium

Dependencies: Build and run isolated conflict and platform-escape replay harness for Phase 1 proof, Detect and repair main flaky tests with input-digest witnesses and triggering-condition proof, Start new workspaces and local rebases strictly from verified main-green commits

Non-blocking merge-order hints:

- Implement pre-land conflict and size gates and head-bound GitHub landing / Implement quota-safe main watching, catch-up, classification, and main-green publishing: Both entries are independent and can run in parallel after `merge-manager-component-boundary`, sharing thin wiring edits in `tools/merge-manager/core/BUILD.bazel`, `tools/merge-manager/core/src/service.rs`, and `tools/merge-manager/cli/src/main.rs`; whichever merges second must preserve both modules and subcommands.
- Wire prioritized Boss breakage repair workers, context snapshots, and active escalation / Start new workspaces and local rebases strictly from verified main-green commits: Both entries depend on `boss-bridge-and-cutover` and can run in parallel afterward; they share incidental edits in `tools/boss/engine/merge-manager-bridge/src/lib.rs`, `tools/boss/engine/app/src/app/merge_manager.rs` and `tools/boss/engine/dispatch/src/coordinator/execution.rs` (repair dispatch and approval vs. the verified starting point); whichever lands second must keep both.
- Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff / Wire prioritized Boss breakage repair workers, context snapshots, and active escalation: Entry 10 depends on Entry 9 and adds the automated `main-repair:` stand-down guards inside files Entry 9 also edited for `merge_manager_landing_enabled` (`conflict_watch.rs`, `merge_when_ready.rs`, `merge_waiting.rs`, `merge_queue.rs`, `ci_main_red.rs`).
