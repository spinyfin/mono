# Merge manager: land changes fast and keep main green

- **Date:** 2026-12-28
- **Status:** Proposed design for review; changes no runtime behavior and leaves the merge queue enabled
- **Project:** Merge manager: land changes fast and keep main green
- **Source baseline:** `802d9c8d` on `main`
- **Related:** [intelligent merge queue investigation (`mono#3739`)](https://github.com/spinyfin/mono/pull/3739), [main-red CI wait (`mono#4880`)](https://github.com/spinyfin/mono/pull/4880), [continuous CI flakiness investigation (`mono#4088`)](https://github.com/spinyfin/mono/pull/4088), [automatic merge intent (`mono#4465`)](auto-merge-intent-for-low-risk-prs.md), [merge-backend head contract](../investigations/auto-merge-backend-head-contract.md), [merge intent](../merge-intent.md), [human attention and urgent escalation](human-attention-getting-the-operator-s-attention-well.md), [required CI checks](../../../../.buildkite/REQUIRED_CHECKS.md)

Today, merging an already-green pull request in `spinyfin/mono` takes a median of 28.9 minutes (88 minutes at p90) waiting on merge-queue builds, while breakages and platform-only errors that still slip onto `main` can leave `main` red for 21 hours waiting for a human Merge click (`mono#5294`) as concurrent workers pile onto broken code. Furthermore, merge, conflict, and CI-repair logic lives tightly coupled inside Boss's monolithic engine crates and `state.db`, making it unusable outside Boss and expensive to rebuild. This design introduces **Merge Manager** (`tools/merge-manager`), a placement-agnostic, standalone-capable component with its own state and strict one-way boundaries that gates landings with fast deterministic checks, lands green PRs without a long queue wait once the queue is turned off, publishes a verified `main-green` pointer so new work never starts from broken code, and automatically repairs `main` breakages and flaky tests forward under deterministic plain-code validators.

## Scope vs. the ask

1. **What was asked** — Project goal: _"A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy."_ The brief requires: (a) comparing three landing models (**A. A queue that repairs**, **B. Land first, repair main**, **C. Land first, publish when green**) and re-testing `mono#3739`'s November 2026 conclusion against December's 28.9-minute queue latency and a 120-merge, 8-breakage day; (b) designing a placement-agnostic **merge manager** component (`AI writes fixes, plain code decides what lands`) obeying seven boundary rules — works without Boss from a TOML file, better with Boss extras, narrow ports for host/CI/fixer/context/notifications, owns its own database without reading Boss's, zero `tools/boss/engine` imports so neither rebuilds the other, placement-agnostic contract tested across two placements (informed by `cube` and `checkleft`), and one owner per decision during transition; (c) covering all ten operational requirements (dual-platform Linux/macOS `main` watching within a tight GitHub/Buildkite call budget, 4-way deterministic classification, single-flight prioritized forward breakage repair, root-cause flake repair building on `mono#4088`, trial-then-enforce auto-merge with wrong-fix safeguards and human-only exclusions, `last_green_sha` containment, active 2-attempt escalation, live + replay proof before turning the queue off, visibility, and kill switches); and (d) planning Phases 1 and 2 in small PRs while outlining Phase 3 (early warning to running workers) with zero tasks.

2. **What this design solves** — All of it, recommending **Model C (Land first, publish when green via a Merge-Manager-maintained `last_green_sha` / `refs/heads/main-green` pointer)** inside a standalone-capable `tools/merge-manager` daemon and library connected to Boss solely through `merge-manager-protocol`, delivered across eight PR-sized entries (Phase 1 in PRs 1–5, Phase 2 and proof in PRs 6–8, Phase 3 outlined only).

3. **Scope changes** —

   1. **Decision S1 (pin `bazel-build-test` to both Linux and macOS on `main` and repair branches only, leaving ordinary PR builds unchanged).** Today `bazel-build-test` runs once per build on `bazel-any` (mixing Linux and macOS agents), which let `mono#5283` and `mono#5329` fail on macOS, pass on Linux, merge, and break `main` on macOS. Splitting Linux (`buildkite/mono/bazel-build-test`) and macOS (`buildkite/mono/bazel-build-test-macos`) on `main` (~38 builds/day) and repair branches (`boss/main-repair-*`, `merge-manager/repair-*`) guarantees "`main` is green" means green on both OSes without doubling CI across ~47 open PRs or requiring GitHub ruleset edits. Recommendation: approve.

   2. **Decision S2 (ship local Unix-socket daemon placement first, proven alongside in-process placement in one shared contract test suite).** Linking `merge-manager-core` directly into `boss-engine` would violate Rule 5's physical build goal by relinking `boss-engine` on every `merge-manager` edit. Shipping `merge-manager serve` over a local Unix socket (`merge-manager.sock`) while Boss imports only the tiny `merge-manager-protocol` crate keeps both builds physically independent and exercises the exact standalone binary in production, at a cost of ~250 lines (<0.5 PR) over an in-process-only wiring. Both `InProcessTransport` and `UnixSocketTransport` run the same contract test suite on every CI run. Recommendation: approve.

   3. **Decision S3 (ship narrow deterministic `main_repair` auto-merge after trial mode without waiting for `mono#4465`; gate green-`main` flake auto-merge behind `main_auto_merge_flake_repairs`, default off).** The owner approved automatic merge for failing-`main` repairs on 2026-12-20; `mono#4465` is a 10-PR low-risk PR pipeline that hard-excludes `tools/boss/engine/**`, `tools/cube/**`, and `BUILD*`. Merge Manager enforces `repair_mode = "trial"` first (proposing repairs without landing) and then lands qualifying repairs via head-bound `enqueuePullRequest(expectedHeadOid)` (queue on) or synchronous `mergePullRequest(expectedHeadOid)` (queue off) under plain-code addition-survival, blast-radius, and human-only path validators ([Section 5](#5-trial-mode-wrong-fix-safeguards-and-merging-the-repair)). Green-`main` pass-on-retry flake repairs have their own default-off auto-merge switch for explicit owner opt-in. Recommendation: approve.

   4. **Decision S4 (prioritize Boss repair workers via an engine `main_repair` dispatch tier above `high`, not human-only `critical`).** `tools/boss/engine/work-db/src/critical_priority.rs:64` reserves `critical` for humans because it overrides operator dispatch pauses. A dedicated `main_repair` tier sorts ahead of all ordinary `high` work and reviews with one reserved main-pool overflow slot while still honoring operator pauses. Recommendation: approve.

4. **Not delivered** — Turning off `spinyfin/mono`'s merge queue (an owner action after Entry 8's proof ledger); cross-PR blame for unmerged PR failures (out of scope; `mono#4880` waiting is reused); Phase 3 implementation tasks (outlined only, per brief); Trunk merge-queue auto-arming (`spinyfin/mono` uses GitHub Direct/queue, and Trunk lacks expected-head submission per `auto-merge-backend-head-contract.md`); and `mono#4088`'s multi-tab `Window -> CI Health` analytics app.

## Verdict

1. **Choose Model C (`Land first, publish when green`) with a `refs/heads/main-green` + `last_green_sha` pointer** rather than a separate integration branch. Before landing any green PR, Merge Manager runs a serialized <2-second deterministic pre-land check (`git merge-tree` against `main` tip + 3,000-line combined file check), catching all textual conflicts (48/week) and 22% of semantic breakages (6/27 file-size crossings) with **zero Bazel build wait**. Once the merge queue is off, clean PRs land on `main` in **under a minute**; `main`'s own Linux + macOS CI then advances `main-green` when green or triggers one forward repair when red, while new work, rebases, and releases consume only `main-green`.
2. **Decouple Merge Manager cleanly (`tools/merge-manager/{protocol,core,cli}`).** Plain code owns `merge-manager.db`, landing serialization, `main` watching, classification, trial holds, and repair merge validators; AI fixers (`StandalonePatchFixer` or `BossWorkerFixer`) hold zero merge credentials and only return proposed repair branches/PRs. Boss depends only on `merge-manager-protocol`, enforced by a Bazel `genquery` boundary test.
3. **Prove in trial and enforce modes with the merge queue still ON first.** Repairs start in `trial` mode (proposing without landing), graduate to `enforce` on real `main` failures and >=15 replayed December conflicts on an isolated scratch repo, and establish empirically calibrated queue-off and queue-back-on thresholds before the owner turns the merge queue off.

Success is measured by five properties none of which holds today: (a) a Bazel `genquery` test proves `//tools/merge-manager/...` has zero dependency edges to `//tools/boss/...` and editing `merge-manager-core` does not recompile `boss-engine`; (b) standalone `merge-manager` runs end-to-end from `merge-manager.toml` with no Boss binary or database; (c) pre-land checks catch textual conflicts and combined >3,000-line crossings in <2 seconds without a build; (d) a red Linux or macOS gate on `main` dispatches one prioritized forward repair and lands it without a click after checks, review, and addition-survival validators pass while ordinary work branches from `main-green`; and (e) the proof ledger records zero harmful repairs.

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
  4. **Why `mono#3739`'s objection to post-land detection flips under Model C:** `mono#3739` compared pre-merge gating against **Model B** (where every worker and rebase consumes raw `main` tip). **Model C** severs that coupling: PRs land immediately, while workspaces, rebases, and releases consume only `main-green` (`last_green_sha`).

### Cheap pre-landing checks and textual conflicts across all three models

In the December 21–28 window, the queue saw **48 textual conflict evictions** plus **27 semantic breakages** (16 compile/Clippy errors, 5 test expectations, and **6 files crossing the 3,000-line limit**) and **29 flaky/load-sensitive test failures**.

Before landing a PR in _any_ model, Merge Manager serializes landings per repository and runs a **<2-second, zero-Bazel-build pre-land check** on a persistent bare/worktree scratch repo:

1. **Exact-tip `git merge-tree --write-tree <main_tip> <pr_head>`:** Detects 100% of textual conflicts in ~50 ms against the exact just-landed `main` commit. _What is missing from Boss's current conflict path:_ today `conflict_ladder.rs` waits for GitHub's lazy `mergeable` recomputation (which lags up to 120 seconds — `GITHUB_AGREEMENT_SECS` — after a merge, causing back-to-back landings to race stale `MERGEABLE` reads) or learns about conflicts only after a queue eviction. Running `git merge-tree` synchronously inside Merge Manager's landing lock closes that race completely and routes textual conflicts straight into the shared deterministic resolvers (`Cargo.lock`, `MODULE.bazel.lock`, keep-both insertions in `lib/rust/merge_resolvers`) and, if unresolvable mechanically, to a conflict fixer before landing.
2. **Combined-tree static checks (no compile):** On every file touched by the merged tree, check `CHECKS.yaml`'s **3,000-line `max_lines` limit**, conflict markers, and forbidden `boss-ism/file-text-leakage` patterns. This catches **all 6 of the 27 semantic breakages (22%)** _before_ landing — bouncing a combined >3,000-line PR pair into pre-land split resolution without breaking `main` or spending a CI build!

### Three-model comparison (including a 120-merge, 8-breakage day)

On a peak day with **120 merges** (~1 merge every 6 minutes across a 12-hour day) and **8 post-PR breakages** (reduced to **~6 on `main`** once pre-land catches the ~22% 3,000-line crossings):

| Dimension                                       | Model A: A queue that repairs                                                                                                                                                                                                  | Model B: Land first, repair `main`                                                                                                                              | Model C: Land first, publish when green (Recommended)                                                                                                                                     |
| ----------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Time from "merge" to landed**                 | **30–60+ min median, 2–3+ hr p90** at 120 merges/day: 14.3-min queue builds + speculative chain restarts on 8 breaks + flakes (`(1-p)/p ≈ 5` max chain; holding the queue for an in-queue repair stalls everything behind it). | **< 1 minute** for clean PRs (~2s pre-land check + synchronous `mergePullRequest`).                                                                             | **< 1 minute** for clean PRs (~2s pre-land check + synchronous `mergePullRequest`).                                                                                                       |
| **Time from "merge" to known good**             | Same as time to landed (**30–60+ min**).                                                                                                                                                                                       | **6–24 min** (`main` build) when green; **~31 min median** during a breakage repair.                                                                            | **6–24 min** (`main-green` advances on green `main` build); **~31 min median** during a breakage repair.                                                                                  |
| **What other work & releases see while broken** | `main` stays green (except platform escapes unless every queue build runs both Linux and macOS).                                                                                                                               | **Broken `main` tip!** Across ~3.5–4.5 cumulative red hours, ~30–40% of worker spawns and rebases pull broken `main` and fail CI.                               | **Known-good `main-green` (`last_green_sha`) only!** Workers, rebases, and releases never consume unverified or broken commits — matching Model A's safety.                               |
| **How culprit is identified**                   | Exact queued entry (or batch of `b`).                                                                                                                                                                                          | Commit window `(last_green_sha..=failing_sha]` (at 1 merge / 6 min and ~8–10 min build fail, typically **1–2 commits**), intersected with failing paths/crates. | Same narrow **1–2 commit** `(last_green_sha..=failing_sha]` window + colliding-PR path/symbol intersection.                                                                               |
| **Extra CI load (120-merge day)**               | **+150 to +180 full builds/day** (120 queue entries + ~30–60 speculative rebuilds after failures; doubled again if dual-OS).                                                                                                   | **0 queue builds**; only `main` push builds (naturally coalesced by Buildkite during bursts) + ~6–8 repair PR builds.                                           | **0 queue builds**; only `main` push builds (Linux + macOS `bazel-build-test`) + ~6–8 repair PR builds.                                                                                   |
| **New machinery**                               | Custom speculative chain scheduler, candidate `boss-queue/*` branches, chain invalidation/bisection, in-queue patch splicing.                                                                                                  | `main` watcher, classifier, single-flight forward repairer, exact-head repair merger.                                                                           | Model B + `refs/heads/main-green` pointer advancement and `last_green_sha` base selection (2 small hooks).                                                                                |
| **120-merge, 8-breakage day behavior**          | Queue depth saturates whenever two breakages or flakes hit back-to-back; every developer and agent waits 30–120+ minutes to land.                                                                                              | PRs land in <1 min, saving ~55+ PR-hours of queue wait, **but** 3.5–4.5 cumulative red hours poison ~40+ concurrent worker runs.                                | PRs land in <1 min; ~2 file-size collisions caught pre-land in <2s; ~6 breakages heal forward on `main` in ~30–35 min episodes (~3–4.5h cumulative) with **zero poisoned worker starts**. |

#### Two forms of Model C: pointer vs. separate integration branch

Model C can separate "landed" from "known good" in two ways:

1. **Separate integration branch (`integration` receives PR merges; `main` fast-forwards on green):** Requires retargeting every open and future PR (`gh pr create`, `cube pr create`, GitHub default branch or rulesets, external scripts) from `main` to `integration`. On GitHub, merging into a non-default branch does not trigger default-branch issue auto-close or standard "merged to `main`" semantics unless `integration` _is_ made the default branch (which puts unverified commits back on the default checkout anyway). It also breaks Boss's existing single-default-branch invariant.
2. **PRs land on `main`; Merge Manager maintains `last_green_sha` and fast-forwards `refs/heads/main-green` on GitHub (Recommended):** Every PR targets `main` unchanged and merges via standard GitHub squash merge in <1 minute. Whenever a `main` commit passes all four Linux + macOS watched gates, Merge Manager advances `last_green_sha` in `merge-manager.db` and updates `refs/heads/main-green` on GitHub (`PATCH git/refs/heads/main-green`). Existing release jobs (`boss-release`, NativeLink release) already wait on `main`'s verification steps; Boss workers and `cube workspace local-rebase` base onto `last_green_sha`; and standalone non-Boss developers/CI scripts simply branch or release from `origin/main-green`! This requires **zero** PR retargeting and works identically with or without Boss.

## Goals

- Provide a standalone-capable, placement-agnostic **Merge Manager** component (`tools/merge-manager`) with zero `tools/boss` dependencies, its own SQLite database, narrow host/CI/fixer/context/notification ports, and deterministic plain-code landing authority.
- Land ready PRs cleanly with <2-second pre-land textual-conflict (`git merge-tree`) and combined 3,000-line file-size gates (plus mechanical lockfile/keep-both resolution), and verify every `main` and repair build on **both Linux and macOS**.
- Maintain a monotonic known-good `last_green_sha` (`refs/heads/main-green`) so ordinary worker spawns and local rebases never start from broken or unverified `main` commits.
- Detect `main` breakages and recurring flaky tests within a tiny GitHub/Buildkite API budget (<8% of GraphQL quota), separate infrastructure retries from code/test repairs, dispatch at most one prioritized forward repair, run repairs in `trial` mode before `enforce` auto-merging under strict addition-survival and human-only validators, and escalate actively after two failed attempts.
- Prove both standalone and Boss-integrated operation on real `main` failures and >=15 historical replays with the merge queue still ON before proposing numeric queue-off and queue-back-on thresholds.

## Non-goals

- Turning off `spinyfin/mono`'s merge queue during implementation, automatically reverting merged features, skipping/weakening tests, raising retry counts/timeouts/size limits, or busting Bazel caches.
- Building a speculative multi-lane custom merge queue scheduler (Model A) or cross-PR failure attribution for unmerged PRs.
- Implementing Phase 3 (early symbol-rename warnings to running workers) in this plan — outlined only, per brief.
- Building `mono#4088`'s multi-tab `Window -> CI Health` historical analytics dashboard or Trunk expected-head auto-arming.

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
    Proto["tools/merge-manager/protocol\n(plain versioned data, idempotent RPCs)"]
  end
  subgraph MM["tools/merge-manager (zero tools/boss deps)"]
    Core["merge-manager-core\n(pre-land gates, watcher, classifier, validators)"]
    DB[("merge-manager.db\n(SQLite WAL)")]
    CLI["merge-manager CLI & daemon\n(merge-manager.toml)"]
    Fix["StandalonePatchFixer\n(lib/rust/merge_resolvers + bounded patch)"]
  end
  Engine -->|MergeManagerClient| Proto
  Proto -->|InProcess or UnixSocket/HTTP| Core
  Core --> DB
  CLI --> Core
  Core -->|Fixer port| Fix
  Core -.->|Fixer + Context + Notifier ports via outbox/events| Engine
  Engine --> Workers
  Engine --> UI
```

#### 1. Works without Boss (standalone setup)

A team with a GitHub repository and Buildkite (or GitHub status checks) runs Merge Manager with **one binary (`merge-manager`), one TOML file, `git`, `gh`, and `bk`** — no Boss engine, app, Cube pool, or `state.db`:

```toml
# merge-manager.toml
state_db = "/var/lib/merge-manager/merge-manager.db"
listen_socket = "/var/run/merge-manager/merge-manager.sock"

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
  - Requests a merge via `merge-manager submit --pr 5400 --head <sha>` (or optional `merge-when-ready` GitHub PR label polling when standalone trigger mode is enabled).
  - Inspects health, queue/landing progress, `main-green`, and active incidents via `merge-manager status [--json]` and `merge-manager audit --since 7d`, plus a non-required `merge-manager/status` commit status on submitted PRs and the live `origin/main-green` branch on GitHub.

#### 2. Better with Boss

When Boss connects over `merge-manager-protocol`, Boss supplies rich context and execution muscle through the exact same interface without changing Merge Manager's state machine:

- **PR purpose and review state (`ChangeContextProvider`):** Boss supplies each merged PR's `## Summary` intent, verified Boss AI-review state (`completed_clean` on exact `head_sha`), and durable owner PR vetoes. Without Boss, Merge Manager reads GitHub PR titles/bodies and GitHub's `reviewDecision`.
- **Full multi-file and test-verified repairs (`BossWorkerFixer`):** When a breakage needs multi-crate refactoring, a >3,000-line module split, or a 20-run Bazel test reproduction that exceeds `StandalonePatchFixer`, Boss leases a Cube workspace and runs one prioritized `main-repair` worker with full Bazel remote-cache access, reporting the resulting PR back via `ReportRepairProposal`.
- **Rich operator surfaces (`Notifier` & status stream):** Boss projects Merge Manager's snapshots onto Kanban cards, `ContentViewChrome`'s `main-ci-pill`, `EngineHealthBanner`, foreground macOS notifications, and `CoordinatorChat`.

#### 3. Five small interfaces for what varies

Defined in `tools/merge-manager/core/src/ports.rs` with plain serializable structs and only the concrete implementations needed today:

1. **`CodeHost`** _(shipped: `GithubCodeHost`)_ — Two-stage GraphQL `main` history + `rateLimit` probe, PR metadata/files/diff fetch, scratch-repo fetch + `git merge-tree`, `refs/heads/main-green` fast-forward, head-bound `enqueuePullRequest(expectedHeadOid)` / synchronous `mergePullRequest(expectedHeadOid)` / `dequeuePullRequest`, and PR creation for standalone fixers.
2. **`CiProvider`** _(shipped: `BuildkiteCiProvider`)_ — Structured build/job metadata, cleaned 5,000-line log tail, `retry_job`, and `flaky-tests.json` artifact download via `bk`.
3. **`Fixer`** _(shipped: `StandalonePatchFixer` and `BossWorkerFixer` via protocol outbox)_ — Accepts an immutable `RepairBrief` (`kind`, `base_sha`, `failing_sha`, failing checks/logs, colliding commits/diffs/purposes, forbidden tokens) and asynchronously reports a `RepairProposal { pr_number, pr_url, head_sha }` (or `FixerOutcome::Blocked { evidence }`). **A fixer holds zero merge authority; plain code in `merge-manager-core` validates and lands every proposal.**
4. **`ChangeContextProvider`** _(shipped: `GithubFallbackContext` and Boss-supplied context snapshots)_ — Supplies PR purpose summary, exact-head review cleanliness, and human vetoes.
5. **`Notifier`** _(shipped: `WebhookOrCommandNotifier` and Boss event-stream notifier)_ — Emits structured transitions (`MainRed`, `RepairProposedTrial`, `RepairAutoMerged`, `Escalated`, `MainRecovered`).

#### 4. State ownership and source-of-truth boundaries

Merge Manager owns `merge-manager.db` (SQLite WAL: `repo_watch_state`, `commit_gate_verdicts`, `landing_requests`, `main_incidents`, `repair_attempts`, `flake_observations`, `idempotency_keys`, `event_outbox`). Merge Manager never opens Boss's `state.db`, and Boss never opens `merge-manager.db`.

| Fact / lifecycle record                                                                               | Authoritative source of truth                                       | How the other side interacts                                                                                                                                                                                                       |
| ----------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Human standing merge intent (`merge_intents`) & Boss pre-merge AI review verdict                      | **Boss (`state.db`)** (in Boss mode; CLI/GitHub in standalone mode) | Once Boss's review and approval gates pass on `head_sha`, Boss calls idempotent `SubmitLanding { repo, pr, approved_head_sha, review_clean_head_sha, pr_summary }`.                                                                |
| Pre-land `merge-tree` / 3,000-line verdict, landing serialization, queue entry, and landed receipt    | **Merge Manager (`merge-manager.db`)**                              | Boss subscribes to `ListEvents(after_seq)` / `GetLandingState` to render card badges (`Pre-land conflict`, `Queued`, `Landed`) and retire `merge_intents` on merge or definitive refusal.                                          |
| `main` gate verdicts, `last_green_sha` (`main-green`), active `main` incidents, and `main_red_checks` | **Merge Manager (`merge-manager.db`)**                              | Boss reads `GetMainHealth` / `GetMainBase` to arm `ci_main_red_waits` (`mono#4880`), position workspaces on `last_green_sha`, and render UI chrome.                                                                                |
| Repair attempt count, `trial` vs `enforce` admission verdict, and repair auto-merge execution         | **Merge Manager (`merge-manager.db`)**                              | In Boss mode, Boss executes the worker chore for a `RepairRequest` and reports `(pr_url, head_sha)` + AI review status; Merge Manager's deterministic validator decides whether to hold (`trial` / exclusion) or land (`enforce`). |

#### 5. One-way dependencies and build isolation

- `tools/merge-manager/protocol`, `tools/merge-manager/core`, and `tools/merge-manager/cli` import **zero** crates under `tools/boss/`. Pure git/lockfile/keep-both conflict resolvers currently in `tools/boss/engine/deterministic-resolvers` move into `lib/rust/merge_resolvers` (re-exported by `boss-deterministic-resolvers` for existing callers), avoiding the dependency leak seen in `tools/cube/Cargo.toml:9` (`boss-pr-template`).
- Inside Boss, a thin bridge crate `tools/boss/engine/merge-manager-bridge` depends **only** on `tools/merge-manager/protocol` (never `merge-manager-core`). Editing `merge-manager-core` therefore triggers **zero** recompilation of `boss-engine`, `bossctl`, or `Boss.app`, and editing `tools/boss/engine/**` triggers **zero** recompilation of `merge-manager`. A Bazel `genquery` test enforces `deps(//tools/merge-manager/...) intersect //tools/boss/... == empty` in CI.

#### 6. Placement-agnostic contract, lessons from `cube` and `checkleft`, and first placement

**Lessons from existing separations in `spinyfin/mono`:**

- **`checkleft` (`tools/checkleft/`):** Succeeded at strict dependency isolation (zero `tools/boss` dependencies, standalone release binary, identical local and CI behavior). Its limitation is stateless one-shot CLI stdout/exit-code communication: when a GitHub PR-description call hits HTTP 504, exit code `1` conflates infrastructure errors with real findings, forcing `tools/boss/engine/ci-log-reader/src/transient.rs:14` to scrape stdout text.
- **`cube` (`tools/cube/`):** Succeeded at separate SQLite ownership (`cube.db` vs `state.db`) and remote-capable JSON transport (`CubeJsonTransport` in `tools/boss/engine/host-execution/src/cube.rs` runs identically locally and over SSH). Three things caused friction: (1) a `boss-pr-template` crate dependency leaked into `tools/cube/Cargo.toml:9`; (2) spawning a cold CLI process per call required 30–90s timeout wrappers, flock contention handling, and orphan lease reapers in Boss; and (3) `tools/cube/src/app/workspace_local_rebase.rs:33` had to shell _back_ into `$BOSS_BIN engine conflicts resolve-rebase` via environment variables.

**Merge Manager's transport contract:**

- Every call in `merge-manager-protocol` carries plain versioned JSON/HTTP-over-socket frames (`protocol_version`, `min_compatible_version`, explicit `idempotency_key` on every mutation, monotonic `event_seq` cursor on state streams — never shared memory, DB handles, or reverse `$BOSS_BIN` shellouts).
- Both `InProcessTransport` (routing serialized bytes directly to `MergeManagerService` in memory) and `UnixSocketTransport` (or TCP loopback/remote) implement `MergeManagerTransport`. **One parameterized contract test suite (`tools/merge-manager/tests/placement_contract_test.rs`)** runs every test against both placements.

**Recommended first placement — local Unix-socket daemon (`merge-manager serve`), supervised by `merge-manager-bridge`:**

- **Why over in-process:** In-process linking would force `//tools/boss/engine/core:engine` to relink on every `merge-manager-core` edit (breaking Rule 5's build isolation) and leave standalone daemon startup unexercised in daily production. The socket daemon costs ~250 lines of supervisor glue (<0.5 PR, inside Entry 2/4) while keeping builds decoupled and surviving `boss-engine` restarts without dropping `main` monitoring. _(Smallest fallback noted per brief: if ever desired, `merge-manager-bridge` can swap `UnixSocketTransport` for `InProcessTransport` in one configuration line while keeping `merge-manager.db` and `merge-manager-protocol` intact, saving ~250 lines at the cost of relinking `engine`.)_
- **Start, crash/restart, upgrade, version mismatch, and credentials:**
  - _Start & crash/restart:_ When `merge_manager_enabled` is on (or in standalone `serve`), `merge-manager-bridge` connects to `~/Library/Application Support/Boss/merge-manager.sock` and spawns `merge-manager serve` on connect-refused (guarded by an advisory lockfile `.pid` so concurrent callers never double-spawn). On crash, SQLite WAL preserves committed rows and `merge-manager-bridge` reconnects with backoff and replays unacknowledged idempotent requests from its cursor.
  - _Upgrade & version mismatch:_ On connect, `Hello` exchanges `(protocol_version, binary_build_id)`. Additive fields use `#[serde(default)]`. When a newly deployed Boss bundle carries a newer `merge-manager` binary build ID than the running daemon, `merge-manager-bridge` sends `GracefulShutdown` (which finishes any active <2s landing call and exits) and launches the updated binary. If `protocol_version` is incompatible (e.g., an external daemon from another branch), the client refuses mutations and raises a clear `merge_manager_version_mismatch` `EngineHealthIssue`.
  - _Credentials:_ The daemon inherits host `gh` and `bk` CLI access for GitHub status/merge calls and Buildkite reads/retries; spawned fixers never receive merge authority.

#### 7. One owner per decision and safe transition

| Decision / behavior                                                                             | Owner when `merge_manager_enabled = false` (today)                 | Owner when `merge_manager_enabled = true`                                                                                                   |
| ----------------------------------------------------------------------------------------------- | ------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------- |
| Standing human merge approval & pre-merge AI review                                             | Boss Engine (`merge_intents`, `pr_review`)                         | **Stays in Boss Engine** (calls `SubmitLanding` once ready; calls `CancelLanding` on withdrawal/park/veto).                                 |
| Pre-land conflict check, mechanical rebase/resolvers at merge time, & GitHub queue/direct merge | Boss Engine (`merge_when_ready`, `conflict_ladder`, `merge_queue`) | **Moves to Merge Manager** (requests a Boss conflict revision only if Tier-1 mechanical resolvers leave unresolvable hunks).                |
| `main` polling, `last_green_sha` (`main-green`), & `main` infra job retries                     | Partial reactive probe in Boss (`CommandMainCiProbe`)              | **Moves to Merge Manager** (`watcher.rs`).                                                                                                  |
| Holding open PRs whose only failing check is red on `main` (`mono#4880`)                        | Boss Engine (`ci_main_red`)                                        | **Split cleanly:** Merge Manager owns _which checks are red on `main`_; Boss `ci_main_red` consumes that fact to hold/wake Kanban PR cards. |
| Per-PR `ci_watch` remediation for failures **not** red on `main`                                | Boss Engine (`ci_watch`)                                           | **Stays in Boss Engine** unchanged.                                                                                                         |
| `main` breakage & flake repair lifecycle and repair auto-merge                                  | None today (manual filing & manual Merge click)                    | **Merge Manager** owns incident/attempt/validator/merge state; **Boss** executes worker chores via `BossWorkerFixer`.                       |

- **Zero double-action during transition:** Ownership is gated per product/repository by `merge_manager_enabled` (default `false`). While `false`, Merge Manager may run with `observe_only = true` (shadow watching `main` without mutating GitHub or filing repairs). Before transitioning a repo to `true`, `merge-manager-bridge` waits for any active `conflict_resolutions` or `disarm_drain` row on a PR to settle; while `true`, legacy `merge_poller` merge submission, queue-rebounce handling, merge-time `conflict_watch`, and `CommandMainCiProbe` check `!merge_manager_enabled` at entry and stand down. Flipping `merge_manager_enabled` back to `false` calls `WithdrawAllActiveQueueSubmissions` and immediately restores legacy engine ownership.
- **Reusable pattern & cost for future Boss splits:** _(1) zero-dependency protocol crate with idempotent plain-data messages + `event_seq` outbox -> (2) engine-free core crate with its own SQLite DB and <=5 domain ports, sharing low-level utilities only via `lib/rust/` -> (3) local socket daemon + parameterized in-process/socket contract test + Bazel `genquery` fence -> (4) per-product cutover switch fencing legacy paths._ Upfront cost is **~1 PR (~1,000–1,150 lines)**, eliminating cross-crate rebuilds and `state.db` lock contention permanently.

---

### Operational design: watching, classifying, repairing, and landing

#### 1. Watching `main`, dual-platform gates, and API call budget

**Invariant:** _A `main` commit `C` is verified green (`last_green_sha` / `refs/heads/main-green`) if and only if every configured watched gate across both Linux and macOS has a terminal `SUCCESS` verdict on `C` itself (`SKIPPED` and `NEUTRAL` never count as `main` passes)._

- **Dual-platform Buildkite steps (`.buildkite/pipeline.yml`, `.buildkite/pipeline-verify.yml`):** On `main` builds and repair branches (`boss/main-repair-*`, `merge-manager/repair-*`), `bazel-build-test` pins `os: linux` (`buildkite/mono/bazel-build-test`) and runs in parallel with `bazel-build-test-macos` pinned to `os: darwin` on `bazel-any` (`buildkite/mono/bazel-build-test-macos`, added to `depends_on` for `boss-release` and NativeLink selectors), alongside `mac-app-build` (`macos-arm64`) and `checks`. Ordinary PR builds keep single `bazel-build-test` on `bazel-any`.
- **Two-stage polling (60s cadence, throttled automatically when `rateLimit.remaining` drops below low-water):**
  - _Idle & terminal:_ 1-point GraphQL tip OID query (`defaultBranchRef.target.oid` + `rateLimit`) = **60 pts/hr (1.2% of the 5,000 pt/hr personal-token limit)** and **0 `bk` calls**.
  - _Advancing, in-flight, or red:_ One 20-commit GraphQL rollup query (`history(first: 20)`, `contexts(first: 30)` with `pageInfo.hasNextPage` truncation guard + `rateLimit`, ~6 pts/call) = **~360 pts/hr (7.2% of quota)**, eliminating `ci_main_red`'s duplicate query.
  - _On newly failed `(commit, gate)` (persisted once in `merge-manager.db`):_ **2–3 `bk` calls** (`build view`, `job log`, and `flaky-tests.json` artifact when present) plus **<= 10 GitHub REST PR/compare lookups** across `(last_green_sha..=failing_sha]`.
- **Fast pushes and restarts:** Walking newest-to-oldest above `last_green_sha` per gate `G`: a terminal `Pass` on `C_pass > C_fail` proves `G` already recovered; a latest completed `Fail` on `C_fail` while newer commits `C_new > C_fail` are still `InFlight` triggers classification immediately without waiting 20 minutes for queued builds ahead to fail on the same broken tree. `last_green_sha` and `refs/heads/main-green` advance monotonically to the newest commit where all four gates are `SUCCESS` with no newer failure. Startup loads `merge-manager.db` and reconciles against the 20-commit window idempotently.

#### 2. Four-way deterministic failure classification

Evaluated in strict precedence order using structured job state and 5,000-line log signatures (reusing `transient.rs` rules):

1. **Infrastructure:** Buildkite agent-loss `signal_reason` (`agent_stop`, `agent_lost`, `expired`, etc.), `checkleft` exit `3` (`CheckInputUnavailable`), or hard host/remote signatures (`BazelExit34`, `BazelExit36`, `DiskFull`, `CacheIoError`, `RemoteExecutionUnavailable`, `UpstreamUnavailable`) **with zero concrete code/test defect markers** (`FAIL: //`, `TIMEOUT: //`, `error[E`, `** TEST FAILED **`, `** BUILD FAILED **`, or in-repo `BUILD`/`.bzl` errors). **Action:** Never edit code; call Buildkite `retry_job` at most **2 times** (immediate, then 3-minute backoff); escalate on retry exhaustion or >=3 `main` infra failures in 30 minutes.
2. **Flaky test:** Test-only failure (`FAIL:` / `TIMEOUT:` / `** TEST FAILED **`) with a **non-cached fresh pass** (`cached_locally == false`, `cachedRemotely == false`) of the same `(target, case_or_target)` on the same `main` commit or in the 7-day `main` flake ledger where `(last_green_sha..=failing_sha]` did not touch that target's package/sources (plus silent recording of green `main` builds carrying `FLAKY` pass-on-retry entries in `flaky-tests.json`). **Action:** Never retry to "turn green"; dispatch a root-cause flake repair (immediate if `main` is red; at `>= 2` occurrences in 7 days if `main` stayed green).
3. **Real breakage:** Any compile/Clippy/`checkleft`/packaging failure, or any test failure without a verified non-cached pass witness. **Action:** Immediately broadcast `main_red_checks` (arming `mono#4880` `waiting_main_ci` for open PRs from minute zero) and start one breakage repair.
4. **Unclear:** Unreadable log or non-zero exit with neither infra nor defect markers. **Action:** Retry log/metadata fetch **once** on the next 60s tick; if still unclear, immediately dispatch an owned breakage repair with raw job metadata and `bk` hints (if the worker proves an external host fault, its `Blocked` report triggers immediate owner escalation). **No failure sits unowned past one 60-second poll.**

#### 3. Repairing a breakage (Phase 1)

- **Single-flight & priority:** `merge-manager.db` enforces `UNIQUE(repo_slug) WHERE kind = 'breakage' AND status = 'active'`. In Boss mode (`main_auto_repair_breakages`), `BossWorkerFixer` creates one chore (`created_via = "main-repair:breakage:<incident_id>"`, branch `boss/main-repair-<exec_id>`) sorted ahead of all ordinary `high`/`medium`/`low` work and reviews with one reserved main-pool overflow slot (respecting operator pauses). In standalone mode, `StandalonePatchFixer` runs one bounded repair job on `merge-manager/repair-<incident_id>`.
- **Collision-aware repair brief (positioned on `main@origin` tip):** Includes failing gate(s) and platform (`linux` / `macos`), cleaned diagnostic excerpt, every commit and PR summary in `(last_green_sha..=failing_sha]`, and side-by-side diffs of colliding PRs whose changed paths intersect the failing crate/file/target — instructing the fixer to **preserve every merged feature forward** (e.g., updating a newly added caller to a renamed signature, or cleanly splitting a file that two PRs pushed over 3,000 lines).
- **Several breakages at once:** All currently red gates on `main` are bundled into the single active breakage repair so one PR brings the tree green across all required checks; if an independent gate fails later after repair 1 merges, `main`'s post-merge build immediately starts a fresh incident and 2-attempt budget for gate 2.
- **New merges landing during a repair:** Updates `latest_observed_main_sha` without spawning a second repair; textual conflicts on the open repair PR resolve via `lib/rust/merge_resolvers` and re-verify exact-head CI and validators before landing.
- **`main` recovering by itself:** If a newer `main` commit passes every failing gate of the active incident, Merge Manager marks the incident `resolved_self_recovered`, dequeues/disarms and closes any unmerged repair PR, tells Boss to stop the live repair worker and release its Cube lease, and releases `waiting_main_ci` PRs.
- **Unidentifiable breaking merge:** When `(last_green_sha..=failing_sha]` exceeds 10 commits (fetched via `compare`), `last_green_sha` is unknown on cold start, or no changed file intersects the failing target, the brief records _"Attribution: no single breaking merge identified deterministically"_ alongside the commit list and failure log and dispatches immediately.

#### 4. Repairing a flake (Phase 2, building on `mono#4088`)

- **Evidence, threshold, and priority (`main_auto_repair_flakes`):** Requires a fresh failure and a non-cached BEP fresh pass on `main` (existing retry settings — `--flaky_test_attempts=2` on `bazel-build-test`, 1 attempt on `mac-app-build` — are **never** raised). Red-`main` flakes trigger immediately at breakage priority (`threshold = 1`); green-`main` pass-on-retry `FLAKY` targets trigger at **`>= 2` fresh `main` occurrences in a rolling 7-day window** (filtering out the ~7/29 singletons while catching `AppIdleTests` (7), `BoardResponsivenessTests` (6), and `probe_progress` (3)). Green-`main` flake repairs run single-flight at `medium` priority on Boss's automation pool and **pause dispatch whenever `main` is red**. Recurrences count only on `main` commits descending from the merged fix commit.
- **Root-cause & repeated-run proof under failure conditions:** The repair brief requires a deterministic ordering/budget test (fake clock, synchronization barrier, or CPU budget assertion as in `mono#5294`) plus **`bazel test --runs_per_test=20 <target>`** (`20/20` fresh passes on the failing OS with all Bazel caches left intact; if real contention is unavoidable, at most two bounded helper processes cleaned up on exit per shared-machine rules).
- **Reused, simplified, and dropped from `mono#4088`:**
  - _Reused:_ Extending `.buildkite/steps/report-flaky-tests.py` to emit final `FAILED`/`TIMEOUT` cases alongside `FLAKY` attempts while flagging `cached_locally` / `cachedRemotely`; wiring `mac-app-build.sh` to upload BEP/XCTest reports without changing retries; infra filtering; target-level single-flight dedupe; post-fix ancestry checks; and anti-bandaid rules.
  - _Simplified:_ Ingest **`main` builds only** (~38/day) with `1` red or `>= 2`/7d `FLAKY` thresholds in one `flake_observations` table, instead of all-branch pagination (40 `bk` calls/pass, 30-day backfill, full passing-case denominators `F/N`, `R/N`, `H/N`, and 6 rollup tables).
  - _Dropped:_ Cross-PR merge-queue timeline attribution, 100M-token rolling admission ledger, and the standalone multi-tab `Window -> CI Health` analytics app.

#### 5. Trial mode, wrong-fix safeguards, and merging the repair

**Rule: AI writes fixes, plain code decides what lands.** A fix that passes CI by silently deleting a colliding feature or weakening a check is the primary risk (Incident 002 precedent). Merge Manager limits and detects that risk in four layers:

1. **Mandatory `trial` mode before `enforce`:** `repair_mode` defaults to `"trial"` (`main_auto_merge_repairs = false`). In `trial` mode, Merge Manager runs the full repair and plain-code validation pipeline, records `would_auto_merge` and validator results in `merge-manager.db`, and holds the green repair PR for a human click so every proposed diff is inspected during burn-in before `enforce` is enabled.
2. **Plain-code deterministic validators (`tools/merge-manager/core/src/validators.rs`) — all conjunctive before auto-merge:**
   - **Provenance & active incident:** PR was registered for an active `merge-manager.db` repair attempt (`main` has not self-recovered), PR is open/non-draft targeting `main`, and zero writers are active on the PR.
   - **Exact-head dual-platform CI & review:** Every required check **plus** `buildkite/mono/bazel-build-test-macos` (and real `mac-app-build`) is `SUCCESS` on `head_sha`; in Boss mode, pre-merge AI review (briefed with the colliding PRs' summaries + patches vs. the repair patch) completed `completed_clean` on `head_sha` with zero unresolved findings or `CHANGES_REQUESTED` reviews.
   - **Colliding-PR addition-survival & both-parents deletion check:** Compares non-comment/non-import lines and symbols (`fn `, `struct `, `enum `, `func `, test cases) added by the commits in `(last_green_sha..=failing_sha]` against the repair diff; if a repair deletes a merged PR's newly added symbols or test functions instead of integrating them, plain code **refuses auto-merge** and escalates!
   - **Locality & blast-radius bound:** `<= 15` changed files and `<= 600` added+deleted lines (except verified line-preserving splits of a >3,000-line file within one package touching `<= 6` files with net non-import line delta within `±30`).
   - **Hard human-only exclusions (never auto-merged — held in Review + immediate owner escalation):**
     - _CI, sandbox, check limits, & agent policy:_ `.buildkite/**`, `.github/**`, `.cube/**`, `tools/test-sandbox/**`, `CHECKS.yaml` (any depth), `BOSS_AUTO_MERGE.json`, `merge-manager.toml`, `AGENTS.md`, `CLAUDE.md`, `BOSS.md`, `BOSS_COORDINATOR.md`.
     - _Auth, signing, credentials, permissions, & installer:_ `tools/boss/trunk_auth/**`, `tools/boss/credential-store/**`, `tools/boss/keychain/**`, `tools/boss/spoke-credentials/**`, `tools/boss/installer/**`, `tools/boss/engine/worker-policy/**`, `tools/boss/engine/shell-guard/**`, `*Auth*`, `*Signing*`, `*Credential*`, `*Permission*`.
     - _Database migrations & third-party dependencies:_ any `migrations`, `schema_migration_registry.rs`, `schema_init.rs`, `MODULE.bazel*`, or root `Cargo.toml` `[workspace.dependencies]` edits (first-party crate wiring in `BUILD.bazel`, member `Cargo.toml`, and `Cargo.lock` is allowed).
     - _Test or check weakenings:_ added `#[ignore`, `XCTSkip`, `flaky = True`, `flaky = 1`, `BYPASS_`, `#[allow(`, `swiftlint:disable`, `# noqa`, or raised `timeout` attributes in `BUILD*`.
3. **Exact-head landing & post-merge confirmation:** Submits via `enqueuePullRequest(expectedHeadOid: head_sha)` when a queue ruleset is active or synchronous `gh pr merge --squash --match-head-commit <head_sha>` when the queue is off (**never** persistent `enablePullRequestAutoMerge`), with immediate `dequeuePullRequest` withdrawal on any head change, self-recovery, veto, or flag-off. The incident stays `awaiting_main_confirmation` until `main`'s post-merge build passes all four Linux/macOS gates.
4. **How a subtle wrong fix is noticed after landing:** Every auto-merged repair carries commit trailer `Merge-Manager-Repair: <incident_id>`, appears in `merge-manager audit` and Boss's post-merge review feed, and is monitored for 7 days: if a subsequent `main` failure, revert, or hotfix hits the same package within 7 days, Merge Manager automatically trips a **per-repo repair circuit breaker** (dropping `repair_mode` back to `trial`) and escalates to the owner!

- **Owner decision list for flake auto-merging:** Failing-`main` repairs (including a test flake currently turning `main` red) auto-merge when `main_auto_merge_repairs` is on; green-`main` pass-on-retry flake repairs require **both** `main_auto_merge_repairs` and `main_auto_merge_flake_repairs` (default **off**) so the owner can approve green-`main` flake auto-merging separately after burn-in.

#### 6. Containing the damage: `main-green` (`last_green_sha`) starting points

Behind `main_last_green_base`:

- Whenever `last_green_sha` advances, Merge Manager updates `refs/heads/main-green` on GitHub. Standalone users and scripts branch or release from `origin/main-green`.
- In Boss, fresh-branch worker spawns in `tools/boss/engine/dispatch/src/coordinator/execution.rs` position onto `jj new <last_green_sha>` (verified ancestor of `main@origin`), and worker-session `cube workspace local-rebase` (`tools/cube/src/app/workspace_local_rebase.rs`) queries `boss engine main-base` (or `origin/main-green` when configured standalone) so workers about to publish do not rebase onto a newly broken `main` tip while still targeting GitHub PR base branch `main`.
- `main-repair` runs always base onto `main@origin` tip; optional `merge_freshness` rebases defer while `main` is red; cold-start or >24h-stale `last_green_sha` falls back safely to `main@origin`.

#### 7. Escalation

After **2 failed repair attempts** (or **45 minutes** continuous red `main`), **2 failed `main` Buildkite infra retries** (or >=3 infra failures in 30m), **2 failed flake repair generations in 30 days**, or a **human-only exclusion hold**, Merge Manager fires an active escalation once per incident:

- **In Boss:** Simultaneous (1) foreground-interrupting macOS `UNUserNotificationCenter` alert (`mainBrokenEscalationCategory` with `[.banner, .list, .sound]` in `ReviewNotificationCenter.swift`), (2) full-width red `error` `EngineHealthBanner` (`ContentViewChrome.swift` and paired iOS banner) with one-click buttons to open any held repair PR or failing build, and (3) engine-authored fixed-template interrupt message in `CoordinatorChat` (fencing any worker blocker summary as untrusted text and naming the broken SHA, suspected breaking PRs, held repair PR, and `last_green_sha`). All three clear/withdraw automatically when `main` turns green.
- **Standalone:** Structured `ESCALATED` event to stderr/audit log plus configured webhook POST or alert command.

#### 8. Proof before turning the queue off (and 8-breakage day estimate)

This validation campaign evaluates the completed system **while `spinyfin/mono`'s production merge queue stays ON** (its gate governs only the owner's subsequent decision to turn the queue off):

1. **>= 14-day live `spinyfin/mono` run (`trial` -> `enforce`):** Runs first in `trial` mode and then `enforce` mode on live `main` failures (~12 red builds/week today) and `FLAKY` runs.
2. **>= 15-episode stratified replay on an isolated scratch repository (both standalone and Boss-connected, queue OFF on the scratch repo):** Replays real December 21–28 collisions (textual/mechanical conflicts, ~9 compile/Clippy collisions, ~3 test expectations, ~3 >3,000-line crossings, and macOS escapes `mono#5283`/`mono#5329`).
3. **Thresholds derived from measured results (`tools/boss/docs/investigations/merge-manager-proof-ledger.md`), not guessed now:**
   - _Turn queue OFF only when:_ `harmful_count == 0` across 100% of trial and enforce episodes; pre-land checks catch 100% of replayed textual and >3,000-line collisions; expected weekly owner escalations `7 * λ_post_preland * (1 - p_repair)` is accepted by the owner with no failure class systematically failing; and measured `T_break_to_green` p90 keeps `main-green` well inside `merge.freshness_max_base_age_hours` (6h).
   - _Turn queue BACK ON (one GitHub ruleset toggle; Merge Manager adapts automatically) if:_ `>= 1` harmful auto-merged repair occurs; any non-infra breakage stays red past `max(2 * T_p90_measured, 60 min)`; rolling 7-day failure rate `1 - p_live` exceeds `2 * (1 - p_repair_proof)`; or post-recovery conflict rate on `main-green`-based PRs exceeds `1.5x` baseline.
4. **Estimated red duration on a day with 8 breakages:** Pre-land 3,000-line checking stops ~22% of those 8 breakages (**~1.8 -> ~2 breakages prevented pre-land** in <2s), leaving **~6 breakages reaching `main`** (or if all 8 are compile/test collisions reaching `main`: per incident, `~8 min` `main` fail + `0.5 min` poll + `11 min` fixer edit & local test + `12 min` PR CI & parallel AI review & <0.5m direct merge = **~31.5 minutes median** tree-broken and status-red duration). Across **8 breakages on `main`** (accounting for ~2 overlapping busy-hour collisions offset by ~15% second-attempt retries at +25 min), `main` is red for **~3.5 to 5.5 cumulative hours** (~2.7–4.2 hours when 2 of the 8 are 3,000-line crossings caught pre-land), vs **21 continuous hours** from one breakage on 2026-12-19 — while concurrent work on `main-green` experiences **zero minutes of broken-base failures**.

#### 9. Visibility

- **Standalone:** `merge-manager status [--json]` and `merge-manager audit`.
- **Boss CLI & macOS App:** `boss engine main-status [--json]`; `ContentViewChrome.swift` `main-ci-pill` (`main: green` / `checking` / `red — Repair #15090 (1/2)`) with a 4-gate Linux/macOS + `main-green` popover; `EngineHealthBanner` one-click **Select Repair Card** and **Open Build/PR** buttons; and `"Waiting on main repair #<short_id>"` on `waiting_main_ci` Kanban cards (`tools/boss/app-macos/Sources/WorkCardStatus.swift:359`).

#### 10. Kill switches

Five independent per-file live switches in `tools/boss/engine/feature-flags/src/flags/` (mirrored to Merge Manager config overrides via `SetRuntimeFlags`):

1. `merge_manager_enabled` (default `false`): master per-repo ownership handoff between legacy Boss merge poller and Merge Manager (off withdraws open Merge Manager queue entries and restores legacy poller).
2. `main_auto_repair_breakages` (default `false`): automatic breakage repair creation and `main` Buildkite infra retries.
3. `main_auto_repair_flakes` (default `false`): automatic red-`main` and `>= 2`/7d green-`main` flake repairs.
4. `main_auto_merge_repairs` (default `false`, plus companion `main_auto_merge_flake_repairs`, default `false`): switches repairs from `trial` (propose only) to `enforce` (click-free landing); flipping off immediately dequeues/disarms any queued repair PR.
5. `main_last_green_base` (default `false`): `main-green` (`last_green_sha`) positioning for fresh worker spawns and `cube workspace local-rebase` (flipping off immediately returns `main@origin`).

#### Phase 3 outline (no tasks in this plan): early warning to running workers

Once Phases 1 and 2 are live, Merge Manager already diffs every newly green `main-green` commit range. Phase 3 extends `MainGreenAdvanced` events in `merge-manager-protocol` with touched file paths and extracted changed public Rust/Swift item names (`pub fn`, `pub struct`, `pub enum`, `public func`, deleted files). `boss-engine` intersects that set against active worker executions' `task_targets` and live workspace modified/imported crates, delivering a non-interrupting background probe notice (_"`main-green` updated `<symbol>` in `<path>` at `<sha>`; run `cube workspace local-rebase --base main` before opening your PR"_) so workers adapt before CI ever fails. Per the brief, Phase 3 is outlined only and has zero entries in the breakdown below.

## Risks / open questions

- **Silent wrong fix passing CI:** Mitigated by mandatory `trial` mode burn-in, the colliding-PR addition-survival validator, Incident 002's deletion tripwire, 15-file / 600-line locality bounds, human-only exclusions, independent AI review against colliding PR intents, and the 7-day post-merge regression circuit breaker that drops back to `trial`.
- **Cold-cache drift on `main` builds after turning the queue off:** Without queue builds warming combined commits, `main` builds may move toward 12–20 minutes on multi-PR bursts; Entry 8's replay and post-cutover recovery-time circuit breaker measure this directly.
- **Two processes on the Boss host (`boss-engine` + `merge-manager`):** Mitigated by lockfile-guarded lazy autostart, `Hello` build-ID auto-restart on Boss upgrades, SQLite WAL crash safety, and the shared dual-placement contract test suite.
- **Mac `bazel-any` capacity for `bazel-build-test-macos` on `main`:** Adds ~38–45 remote-execution-enabled macOS builds/day (vs hundreds if enabled on all PRs); Entry 1 verifies `bazel-any` darwin queue wait times before Entry 8 cutover review.

## Proposed implementation task breakdown

Breakdown size: 8 entries (8 in-scope, 0 deferred) — delivering a standalone-capable, placement-agnostic merge manager without delaying Phase 1 cuts naturally into eight PR-sized capabilities: dual-platform Buildkite main verification, the engine-free merge-manager component boundary and contract suite, deterministic pre-land gates plus main watching and standalone trial fixer, Boss integration for prioritized single-flight breakage repair and exact-head auto-merge, known-good main-green workspace and rebase containment, Phase 2 flaky-test reporting and repair, CLI and macOS visibility, and the trial-then-enforce proof campaign that calibrates queue-off thresholds (Phase 3 early warning is outlined only and has zero plan entries). Success is measured by five properties none of which holds today: a Bazel genquery test proves tools/merge-manager has zero dependency edges to tools/boss while changing merge-manager-core does not recompile boss-engine, standalone merge-manager runs end-to-end from a TOML file with no Boss process or database, pre-land checks catch textual conflicts and combined 3,000-line crossings in under two seconds without a Bazel build, red Linux or macOS main gates trigger one prioritized forward repair that lands automatically after checks, review, and addition-survival validation pass while ordinary work branches from main-green, and the proof ledger records zero harmful repairs before the owner turns the merge queue off.

### Verify main and main-repair builds on both Linux and macOS in Buildkite

Split default-branch and repair-branch verification across explicit Linux and macOS steps on the shared `bazel-any` pool while leaving ordinary PR builds and branch-protection status names unchanged, closing the mono#5283 and mono#5329 platform escape path. Runs in parallel with the `merge-manager` component boundary PR because their file sets are disjoint.

Task kind: project_task

Major deliverables:

1. Pin main-branch `bazel-build-test` verification in `.buildkite/pipeline.yml` and `.buildkite/pipeline-verify.yml` to `os: linux` under `buildkite/mono/bazel-build-test` and add a parallel `os: darwin` step reporting `buildkite/mono/bazel-build-test-macos` (gating `boss-release` and NativeLink main selectors) without doubling ordinary PR builds.
2. Run both Linux and macOS `bazel-build-test` steps (and real `mac-app-build` verification) on `boss/main-repair-*` and `merge-manager/repair-*` branches so a repair PR cannot pass on Linux while broken on macOS.
3. Extend `.buildkite/steps/tests` pipeline exclusivity coverage and `.buildkite/REQUIRED_CHECKS.md` so no build ever emits duplicate GitHub commit-status contexts.

Likely changed files:

- `.buildkite/pipeline.yml`
- `.buildkite/pipeline-verify.yml`
- `.buildkite/REQUIRED_CHECKS.md`
- `.buildkite/README.md`
- `.buildkite/steps/mac_app_build_decision.py`
- `.buildkite/steps/tests/mac_app_build_decision_test.py`

Estimated size: ~6 files / ~320 changed lines

Reasoning: Delivers the dual-platform health precondition for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy": today `bazel-build-test` runs once per build on `bazel-any` (Linux or macOS at random), allowing macOS-only Rust breakages like mono#5283 and mono#5329 to report green on Linux.

Scope: in-scope

Effort: small

Dependencies: none

### Create the standalone merge-manager component, protocol crate, SQLite store, and contract suite

Introduce the engine-free `tools/merge-manager` workspace packages, standalone TOML config and daemon/CLI binary, isolated SQLite persistence, five domain ports, Bazel no-boss-deps boundary test, and dual-placement (in-process + Unix socket) contract test suite. Ships inert with no Boss wiring yet; runs in parallel with the Buildkite dual-platform CI entry.

Task kind: project_task

Major deliverables:

1. Add `tools/merge-manager/protocol` (plain versioned data messages, idempotency keys, `Hello` version handshake, and `MergeManagerClient` over both `InProcessTransport` and `UnixSocketTransport`) and enforce one-way dependency isolation with a Bazel `genquery` test proving `//tools/merge-manager/...` has zero transitive dependencies on `//tools/boss/...`.
2. Add `tools/merge-manager/core` with its own SQLite database (`merge-manager.db`, never touching Boss `state.db`) and the five narrow port traits (`CodeHost`, `CiProvider`, `Fixer`, `ChangeContextProvider`, and `Notifier`) plus `tools/merge-manager/cli` (`merge-manager serve`, `status`, `submit`, `cancel`, `audit`) driven from a standalone `merge-manager.toml` configuration file.
3. Run one parameterized placement contract test suite exercising idempotent landing submission, duplicate retry, crash/restart recovery, and protocol version-mismatch handling identically against both the in-process router and a spawned `merge-manager serve` daemon process.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/merge-manager/protocol/BUILD.bazel` (new)
- `tools/merge-manager/protocol/Cargo.toml` (new)
- `tools/merge-manager/protocol/src/lib.rs` (new)
- `tools/merge-manager/protocol/src/transport.rs` (new)
- `tools/merge-manager/core/BUILD.bazel` (new)
- `tools/merge-manager/core/Cargo.toml` (new)
- `tools/merge-manager/core/src/lib.rs` (new)
- `tools/merge-manager/core/src/ports.rs` (new)
- `tools/merge-manager/core/src/store.rs` (new)
- `tools/merge-manager/core/src/service.rs` (new)
- `tools/merge-manager/cli/BUILD.bazel` (new)
- `tools/merge-manager/cli/Cargo.toml` (new)
- `tools/merge-manager/cli/src/main.rs` (new)
- `tools/merge-manager/tests/placement_contract_test.rs` (new)

Estimated size: ~16 files / ~1150 changed lines

Reasoning: Establishes the owner-mandated component boundary for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" in a single self-contained PR so Boss can later depend solely on `merge-manager-protocol` without cross-rebuilding `boss-engine`.

Scope: in-scope

Effort: large

Dependencies: none

### Implement pre-land conflict and size gates, main watching, main-green publishing, and standalone trial fixer

Equip `merge-manager` with real GitHub and Buildkite adapters, serialized <2-second pre-land `git merge-tree` and file-size checks, shared `lib/rust/merge_resolvers` mechanical conflict resolution, quota-safe dual-platform `main` watching that publishes `refs/heads/main-green`, deterministic repair validation (including trial mode and addition-survival checks), and the standalone fixer.

Task kind: project_task

Major deliverables:

1. Move pure git/lockfile/keep-both deterministic conflict resolvers into `lib/rust/merge_resolvers` (re-exported by `boss-deterministic-resolvers` with no behavior change) and implement serialized pre-land verification in `merge-manager-core`: in-memory `git merge-tree` against `main` tip, combined 3,000-line `max_lines` check on touched files, automatic mechanical conflict resolution before landing, and head-bound landing (`enqueuePullRequest` when a queue ruleset is active, synchronous `mergePullRequest(expectedHeadOid)` when off).
2. Implement the GitHub `CodeHost` and Buildkite `CiProvider` adapters with two-stage quota-safe `main` polling (1-point tip check when idle, 20-commit rollup window when advancing or red), monotonic `last_green_sha` and `refs/heads/main-green` advancement across Linux and macOS watched gates, and deterministic four-way classification (`infra` with at most two Buildkite job retries, `breakage`, `flake`, and 1-retry `unclear`).
3. Implement `StandalonePatchFixer` (worktree deterministic resolution plus optional bounded command/model patch generator with zero merge credentials), trial-mode holding (`repair_mode = trial` vs `enforce`), and plain-code repair validators (colliding-PR addition-survival check, locality and 15-file/600-line ceiling, human-only path denylist, and anti-weakening scan for `#[ignore]`, `XCTSkip`, `flaky`, `BYPASS_`, and timeout bumps) so standalone setups work end-to-end without Boss.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `lib/rust/merge_resolvers/BUILD.bazel` (new)
- `lib/rust/merge_resolvers/Cargo.toml` (new)
- `lib/rust/merge_resolvers/src/lib.rs` (new)
- `tools/boss/engine/deterministic-resolvers/Cargo.toml`
- `tools/boss/engine/deterministic-resolvers/BUILD.bazel`
- `tools/boss/engine/deterministic-resolvers/src/lib.rs`
- `tools/merge-manager/core/Cargo.toml`
- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/github_host.rs` (new)
- `tools/merge-manager/core/src/buildkite_ci.rs` (new)
- `tools/merge-manager/core/src/pre_land.rs` (new)
- `tools/merge-manager/core/src/watcher.rs` (new)
- `tools/merge-manager/core/src/validators.rs` (new)
- `tools/merge-manager/core/src/standalone_fixer.rs` (new)
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/cli/src/main.rs`

Estimated size: ~18 files / ~1350 changed lines

Reasoning: Delivers standalone end-to-end Model C operation and plain-code landing/repair authority for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", catching textual conflicts and 3,000-line file overflows pre-land without a Bazel build.

Scope: in-scope

Effort: large

Dependencies: Create the standalone merge-manager component, protocol crate, SQLite store, and contract suite

### Connect Boss to merge-manager for landing handoff, prioritized breakage repairs, and owner escalation

Add `tools/boss/engine/merge-manager-bridge` (depending on `merge-manager-protocol`, never `merge-manager-core`) to supervise the local `merge-manager` daemon, hand off approved PR landings without double-acting alongside legacy pollers, fulfill repair requests with single-flight prioritized Boss workers and PR review context, and drive active two-attempt owner escalation. Runs in parallel with known-good `main-green` workspace positioning after Entry 3.

Task kind: project_task

Major deliverables:

1. Wire `boss-engine` exclusively to `merge-manager-protocol` (auto-starting or connecting to the local `merge-manager` daemon socket) with per-repository ownership cutover (`merge_manager_enabled`, plus `main_auto_repair_breakages` and `main_auto_merge_repairs` runtime flags, all default off) that cleanly disables legacy engine merge/conflict/main-probe actions on Merge-Manager-owned repos while feeding `ci_main_red_waits` (mono#4880) proactively from Merge Manager's snapshot.
2. Implement Boss's `ChangeContextProvider` (supplying PR purpose, exact-head pre-merge AI review `completed_clean` state, and owner vetoes) and `BossWorkerFixer` creating at most one prioritized `main-repair` chore ahead of ordinary work (with one reserved main-pool overflow slot respecting operator pauses, never using human-only `critical`) briefed on `main@origin` with failing logs and colliding-PR summaries and diffs.
3. Handle mid-repair merges and `main` self-recovery (cancelling/closing superseded repair PRs and releasing worker leases), enforce `trial` vs `enforce` repair auto-merge with post-merge `main` green confirmation and automatic trial-mode hold on post-merge regression, and escalate actively after two failed attempts (or 45 minutes red) via `EngineHealthIssue`, engine-authored `CoordinatorChat` interrupt notice, and `FrontendEvent::MainCiEscalated`.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/merge_manager_enabled.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/main_auto_repair_breakages.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/main_auto_merge_repairs.rs` (new)
- `tools/boss/engine/merge-manager-bridge/BUILD.bazel` (new)
- `tools/boss/engine/merge-manager-bridge/Cargo.toml` (new)
- `tools/boss/engine/merge-manager-bridge/src/lib.rs` (new)
- `tools/boss/engine/merge-manager-bridge/src/fixer.rs` (new)
- `tools/boss/engine/merge-manager-bridge/src/supervisor.rs` (new)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/work-db/src/progression/progression_candidates.rs`
- `tools/boss/engine/dispatch/src/coordinator/scheduler.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/merge-poller/Cargo.toml`
- `tools/boss/engine/merge-poller/BUILD.bazel`
- `tools/boss/engine/merge-poller/src/ci_main_red.rs`
- `tools/boss/engine/merge-poller/src/pass.rs`
- `tools/boss/engine/core/src/merge_intent.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/engine/app/src/app/conditions.rs`

Estimated size: ~22 files / ~1350 changed lines

Reasoning: Completes Phase 1 end-to-end with Boss for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", keeping Boss coupled only to `merge-manager-protocol` via a focused `merge-manager-bridge` crate.

Scope: in-scope

Effort: large

Dependencies: Implement pre-land conflict and size gates, main watching, main-green publishing, and standalone trial fixer, Verify main and main-repair builds on both Linux and macOS in Buildkite

### Start new workspaces and local rebases from the known-good main-green commit

Separate landed `main` from known-good `main-green` across Boss worker spawns, `cube workspace local-rebase`, and standalone `origin/main-green` workflows behind `main_last_green_base`, exempting `main-repair` runs that must fix `main@origin` forward. Can run in parallel with Boss integration (Entry 4) after Entry 3.

Task kind: project_task

Major deliverables:

1. Add the `main_last_green_base` feature flag (default off) and `GetMainBase` / `boss engine main-base` reading the verified `last_green_sha` (`main-green`) from Merge Manager (falling back cleanly to `main@origin` when disabled, uninitialized, or running a `main-repair` execution).
2. Position fresh-branch worker spawns in `dispatch` onto `last_green_sha` when `main_last_green_base` is enabled and defer optional `merge_freshness` rebases while `main` is red.
3. Teach `cube workspace local-rebase` (using `origin/main-green` in standalone checkouts when configured, or `BOSS_BIN engine main-base` inside Boss worker sessions via `tools/cube/src/app/workspace_local_rebase.rs`) to rebase ordinary work onto the known-good commit while keeping the GitHub PR target branch `main`.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/main_last_green_base.rs` (new)
- `tools/boss/protocol/src/types/main_watch.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/sorted_request_variants_test.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/cli/src/engine_cmds.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/core/src/merge_waiting.rs`
- `tools/cube/src/app/workspace_local_rebase.rs`
- `tools/cube/src/app/tests/rebase_tests.rs`

Estimated size: ~17 files / ~900 changed lines

Reasoning: Implements Model C's known-good isolation for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", ensuring broken or still-testing `main` commits never poison concurrent worker branches or standalone developers using `main-green`.

Scope: in-scope

Effort: medium

Dependencies: Implement pre-land conflict and size gates, main watching, main-green publishing, and standalone trial fixer

### Detect and repair main flaky tests with BEP cache-aware reports and repeated-run proof

Add structured test-outcome reporting to `mac-app-build` and final failures in `report-flaky-tests.py` without changing retry counts, ingest non-cached `main` flake witnesses into `merge-manager.db`, dispatch single-flight root-cause flake repairs subordinated to any broken `main`, and gate green-`main` flake auto-merging behind `main_auto_merge_flake_repairs`.

Task kind: project_task

Major deliverables:

1. Extend `.buildkite/steps/report-flaky-tests.py` and wire `.buildkite/steps/mac-app-build.sh` (keeping existing retry counts unchanged) to upload structured BEP and XCTest/libtest/JUnit attempt and failing-case records for both pass-on-retry `FLAKY` targets and final `FAILED`/`TIMEOUT` targets, marking local and remote Bazel cache replays explicitly.
2. Add `main_auto_repair_flakes` and `main_auto_merge_flake_repairs` feature flags (both default off) and `merge-manager.db` flake observation tracking, dispatching immediate high-priority repairs on red-`main` flakes and single-flight background repairs at `>= 2` fresh pass-on-retry `main` occurrences in 7 days (paused whenever `main` is red), with post-fix commit-ancestry recurrence checks and 2-generation escalation.
3. Compose flake repair requests requiring deterministic root-cause tests and 20-run `bazel test --runs_per_test=20` verification under normal caching and shared-machine contention bounds, rejecting retries, skips, or timeout bumps.

Likely changed files:

- `.buildkite/steps/report-flaky-tests.py`
- `.buildkite/steps/mac-app-build.sh`
- `.buildkite/steps/tests/flaky_report_test.py`
- `tools/boss/engine/feature-flags/src/flags/main_auto_repair_flakes.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/main_auto_merge_flake_repairs.rs` (new)
- `tools/merge-manager/protocol/src/lib.rs`
- `tools/merge-manager/core/src/buildkite_ci.rs`
- `tools/merge-manager/core/src/flakes.rs` (new)
- `tools/merge-manager/core/src/store.rs`
- `tools/merge-manager/core/src/validators.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/boss/engine/merge-manager-bridge/src/fixer.rs`
- `tools/boss/engine/merge-manager-bridge/src/lib.rs`

Estimated size: ~13 files / ~1050 changed lines

Reasoning: Delivers Phase 2 ("automatically fixes conflicts, breakages and flaky tests so that main stays healthy"), reusing mono#4088's cache-aware BEP reporter design inside `merge-manager` without building a cross-branch analytics warehouse.

Scope: in-scope

Effort: large

Dependencies: Connect Boss to merge-manager for landing handoff, prioritized breakage repairs, and owner escalation, Verify main and main-repair builds on both Linux and macOS in Buildkite

### Surface merge-manager main health, breaking PRs, and active repairs in CLI and macOS app

Project Merge Manager's live status through the Boss engine socket, CLI, macOS window chrome, health banner, foreground notification center, and `waiting_main_ci` Kanban cards without recomputing policy in SwiftUI. Forward-port shared request-registration lines with `GetMainBase` preservingly.

Task kind: project_task

Major deliverables:

1. Expose `GetMainHealth` and `boss engine main-status [--json]` projecting Merge Manager's `MainHealthSnapshot` (per-gate Linux and macOS verdicts, `head_sha`, `last_green_sha`, trial vs enforce mode, suspected breaking PRs, active breakage or flake repair status, and attempt counts).
2. Render a compact `main-ci-pill` and detail popover in `ContentViewChrome.swift`, add one-click Select Repair Card and Open Build/PR actions to `EngineHealthBanner`, link `waiting_main_ci` cards in `WorkCardStatus.swift` to the active `main` repair short ID, and deliver foreground-interrupting macOS escalation alerts in `ReviewNotificationCenter.swift`.
3. Verify healthy, trial-held, repairing, waiting-card, and escalated states with parser/unit tests and registered quiet component captures.

Likely changed files:

- `tools/boss/protocol/src/types/main_watch.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/sorted_request_variants_test.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/cli/src/engine_cmds.rs`
- `tools/boss/app-macos/Sources/Models.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/ContentViewChrome.swift`
- `tools/boss/app-macos/Sources/WorkCardStatus.swift`
- `tools/boss/app-macos/Sources/ReviewNotificationCenter.swift`
- `tools/boss/app-macos/Sources/ChatViewModel.swift`
- `tools/boss/app-macos/Tests/BossTests/MainCiStatusTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`

Estimated size: ~18 files / ~1050 changed lines

Reasoning: Provides operator visibility and foreground macOS escalation interrupts for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", complementing standalone `merge-manager status` with native Boss board and window-chrome projection.

Scope: in-scope

Effort: medium

Dependencies: Connect Boss to merge-manager for landing handoff, prioritized breakage repairs, and owner escalation, Detect and repair main flaky tests with BEP cache-aware reports and repeated-run proof

### Validate trial and enforce modes on live failures and historical replays to calibrate queue-off thresholds

Exercise standalone and Boss-connected `merge-manager` first in `trial` mode (proposing without landing) and then in `enforce` mode across isolated-repo conflict replays and live `spinyfin/mono` failures with the production merge queue still ON, auditing every repair diff for silent wrong fixes and deriving the numeric thresholds for turning the queue off and back on.

Task kind: investigation

Major deliverables:

1. Build a replay harness driving at least 15 stratified December 2026 queue-caught conflict and platform-escape episodes (textual/mechanical conflicts, compile/Clippy collisions, test-expectation drifts, 3,000-line file-limit crossings, and mono#5283/mono#5329 macOS escapes) through both standalone `merge-manager` and Boss-integrated `merge-manager` on an isolated scratch repository, alongside a >= 14-day trial-then-enforce burn-in on `spinyfin/mono` with the production merge queue kept ON.
2. Publish `tools/boss/docs/investigations/merge-manager-proof-ledger.md` reporting pre-land catch rates, automatic repair share by class, stage-by-stage median and p90 break-to-green times, a complete semantic audit of every proposed/merged repair (`harmful_count` required to be zero), a recalibrated 120-merge / 8-breakage day figure, and concrete numeric queue-off and queue-back-on thresholds derived from those measured results.

Likely changed files:

- `tools/merge-manager/tests/replay_harness.rs` (new)
- `tools/merge-manager/core/BUILD.bazel`
- `tools/boss/docs/investigations/merge-manager-proof-ledger.md` (new)
- `tools/boss/docs/designs/merge-manager-land-changes-fast-and-keep-main-green.md`

Estimated size: ~4 files / ~800 changed lines

Reasoning: Proves trial and enforce behavior on real and replayed failures before the owner acts on turning the merge queue off for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", deriving cutover and rollback thresholds from evidence rather than guesses.

Scope: in-scope

Effort: large

Dependencies: Connect Boss to merge-manager for landing handoff, prioritized breakage repairs, and owner escalation, Detect and repair main flaky tests with BEP cache-aware reports and repeated-run proof, Start new workspaces and local rebases from the known-good main-green commit, Surface merge-manager main health, breaking PRs, and active repairs in CLI and macOS app

Non-blocking merge-order hints:

- Connect Boss to merge-manager for landing handoff, prioritized breakage repairs, and owner escalation / Start new workspaces and local rebases from the known-good main-green commit: Both entries can run in parallel after pre-land-checks-and-watching and share incidental edits in tools/boss/engine/dispatch/src/coordinator/execution.rs (identifying main-repair runs vs positioning ordinary spawns onto last_green_sha); whichever lands second must forward-port the first entry's spawn predicate preservingly.
- Start new workspaces and local rebases from the known-good main-green commit / Surface merge-manager main health, breaking PRs, and active repairs in CLI and macOS app: Both entries register one read-only engine request (GetMainBase and GetMainHealth) across tools/boss/protocol/src/wire/requests.rs, request_contract.rs, worker-policy, and tools/boss/cli/src/engine_cmds.rs; whichever merges second must keep both sorted request variants and CLI subcommands.
