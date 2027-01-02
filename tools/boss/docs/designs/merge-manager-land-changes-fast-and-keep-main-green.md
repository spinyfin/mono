# Merge manager: land changes fast and keep main green

- **Date:** 2026-12-30
- **Status:** Proposed design for review; changes no runtime behavior and leaves the merge queue enabled
- **Project:** Merge manager: land changes fast and keep main green
- **Source baseline:** `d92e058f` on `main`
- **Related:** [intelligent merge queue investigation (`mono#3739`)](https://github.com/spinyfin/mono/pull/3739), [main-red CI wait (`mono#4880`)](https://github.com/spinyfin/mono/pull/4880), [continuous CI flakiness investigation (`mono#4088`)](https://github.com/spinyfin/mono/pull/4088), [automatic merge intent (`mono#4465`)](auto-merge-intent-for-low-risk-prs.md), [merge-backend head contract](../investigations/auto-merge-backend-head-contract.md), [merge intent](../merge-intent.md), [human attention and urgent escalation](human-attention-getting-the-operator-s-attention-well.md), [required CI checks](../../../../.buildkite/REQUIRED_CHECKS.md)

Today, merging an already-green pull request in `spinyfin/mono` takes a median of 28.9 minutes (88 minutes at p90) waiting on merge-queue builds, while breakages that still slip through can leave `main` red for 21 hours waiting for a human Merge click (`mono#5294`) as concurrent workers pile onto broken code. Furthermore, merge, conflict, and CI-repair logic lives tightly coupled inside Boss's monolithic engine crates and `state.db`, making it unusable outside Boss and expensive to rebuild. This design introduces **Merge Manager** (`tools/merge-manager`), a placement-agnostic, standalone-capable component with its own state and strict one-way boundaries. It gates landings with fast deterministic checks, lands green PRs on a pending branch, `main-pending`, without a long queue wait once the queue is turned off, tests landed changes in batches, moves `main` forward to each commit on which every configured check passed, and repairs breakages and flaky tests forward under deterministic plain-code validators while other PRs keep landing.

## Scope vs. the ask

1. **What was asked** — Project goal: _"A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy."_ The brief requires: (a) comparing three landing models (**A. A queue that repairs**, **B. Land first, repair main**, **C. Land first, publish when green**) and re-testing `mono#3739`'s November 2026 conclusion against December's 28.9-minute queue latency and a 120-merge, 8-breakage day; (b) designing a placement-agnostic **merge manager** component (`AI writes fixes, plain code decides what lands`) obeying seven boundary rules — works without Boss from a TOML file, better with Boss extras, narrow ports for host/CI/fixer/context/notifications, owns its own database without reading Boss's, zero `tools/boss/engine` imports so neither rebuilds the other, placement-agnostic contract tested across two placements (informed by `cube` and `checkleft`), and one owner per decision during transition; (c) covering all ten operational requirements (`main` watching on both Linux and macOS, since taken out by the owner, within a tight GitHub/Buildkite call budget, 4-way deterministic classification, single-flight prioritized forward breakage repair, root-cause flake repair building on `mono#4088`, trial-then-enforce auto-merge with wrong-fix safeguards and human-only exclusions, `last_green_sha` containment, active 2-attempt escalation, live + replay proof before turning the queue off, visibility, and kill switches); and (d) planning Phases 1 and 2 in small PRs while outlining Phase 3 (early warning to running workers) with zero tasks.

   While reviewing this design, the repo owner then asked for these changes:

   - On how Boss and Merge Manager talk to each other: _"My general preference is to use grpc between components like this rather than unix sockets."_ (Decision S1)
   - On running the full tests on both Linux and macOS: _"let's file a revision to remove this separate concern from the design."_ (Decision S6)
   - On whether changes are batched the way today's queue batches them: _"for 3, it feels like we need to think through handling several merges landing at once. I think mq-like batching is probably desirabe here, but open to other ideas."_ (Decision S4)
   - On a known breakage: PRs keep landing while it is being fixed, because stopping them would make the tool feel less seamless and automatic. Batching applies to testing, never to landing. (Decision S5)
   - On the safe branch: after [a live test](#what-the-main-pending-test-showed) of both ways of working, use `main` as the safe branch and land PRs on `main-pending` first. (Decision S7)
   - On build priority: the owner approved four levels for the shared build hub. Fixes for a broken `main` get 30, below only the builds the owner asks for. This design covers that level; separate work adds the others. (Decision S8)
   - On completing repository independence (2026-12-29 plan review): deliver installable mono configuration and repair policy, exact rollout confirmations, a standalone held-repair approval command, a provisioned isolation-test job, and the corrected optional-check dependency; return the corrected plan for owner signoff. (Decision S9)
   - On narrowing human approval for automatic fixes (2026-12-30): _"You keep saying human clicks are required. This sounds like the bar / threshold for human approval is wrong in the current design."_ Approved rule: symbol renames (including inside assertion lines) and independent-reviewer-confirmed test-expectation updates land automatically with the owner told afterwards; deleted, skipped, disabled, or weakened tests or checks and sensitive files need a person; a replay of real past breakages replaces the live click-every-fix trial period. Target: under 5% of fixes need a person (to be measured, not assumed). (Decision S2)
   - On repository independence (2026-12-29): _"How does this generalize if the merge manager is used for other repos?"_ and _"also do a review of the design doc for other things that unnecessarily tie the merge manager's implementation to mono-specific assumptions."_ Apply optional repository checks, operator-owned safety policy and CI evidence, and audit admission, branch safety, CI settings and tuning against a non-mono standalone setup. (Decision S9)

2. **What this design solves** — All of it, recommending **Model C (land first, publish when green)** inside a standalone-capable `tools/merge-manager` daemon and library connected to Boss solely through `merge-manager-protocol`, a versioned gRPC contract. It is delivered across twenty-three PR-sized entries: a test of the GitHub rules in a throwaway repository in Entry 1, Phase 1 in Entries 2–16, the pre-enable replay gate in Entry 17, Phase 2 flakes in Entry 18, and the post-enable live proof ledger in Entry 19. Entries 20 and 21 supply the selected-check integration and isolated command runner; Entries 22 and 23 supply the assertion-change classifier, standalone command reviewer, Boss independent reviewer bridge, and post-land repair notifications. Their dependencies determine merge order, rather than their position at the end of the list. Phase 3 is outlined only. **Twenty-three entries and about 26,070 estimated lines are more than one capability, so this plan needs the repo owner's signoff before it is merged.** The smallest useful part is Entries 2–9 plus 21 and 22: the standalone component, landing on the configured default branch (in `spinyfin/mono`, live API-started builds also need Entry 11, and Entry 1 before using `build_branch = "main-pending"` prior to creating that branch). `main` carries the verified commit, and PRs land on `main-pending` first ([why](#the-safe-branch-main-with-landings-on-main-pending)).

3. **Scope changes** —

   1. **Decision S1 (use gRPC between Boss and Merge Manager; first run Merge Manager as its own process on the same machine, listening on a local Unix socket).** An earlier version of this decision sent JSON over HTTP on a Unix socket. Reviewing it, the repo owner commented: _"My general preference is to use grpc between components like this rather than unix sockets. We don't have to follow this if there's a strong reason not to, but I think architecturally, it should be the first choice of binding between decoupled components in boss."_ No strong reason against it was found, so gRPC with Protobuf is now the only protocol between the two.
      - **Why gRPC fits:** `boss-engine` already links `tonic` and `prost` and already serves one set of gRPC services over both a Unix socket and TLS (`tools/boss/engine/client-grpc/src/transport.rs`), so this adds no third-party dependency and no code-generation setup. `tools/capture-service` already runs as a standalone gRPC component with no Boss engine dependency. The drawback is that messages cannot be read by eye on the wire; `merge-manager status --json` covers inspection.
      - **Why a Unix socket first:** gRPC and the listen address are separate choices. Boss, Merge Manager and the `gh`/`bk` logins it uses share one machine, and a socket file that only the same user can open needs no port and no certificates. Running on another machine later adds a TCP address with mutual TLS, and changes no message, service or calling code ([Section 6](#6-placement-agnostic-contract-lessons-from-cube-and-checkleft-and-first-placement)).
      - **Why not inside the engine process first:** linking `merge-manager-core` into `engine_lib` or `merge-manager-bridge` would relink the engine on every `merge-manager-core` edit and break Rule 5's build isolation. In-process placement stays available through an optional separate binary (`tools/boss/engine/inproc-host`), uses the same gRPC client and service over an in-memory connection, and runs the same contract tests.
      - **Cost:** ~250 lines (<0.5 PR) to supervise the separate process, plus ~400 more lines than the JSON version for the Protobuf contract and its compatibility tests, which land first as their own PR (Entry 2). Recommendation: approve.

   2. **Decision S2 (ship narrow deterministic `main_repair` auto-merge after a passing replay gate, without waiting for `mono#4465` or a live click-every-fix trial period; gate green-`main` flake auto-merge behind `main_auto_merge_flake_repairs`, default off).** The owner approved automatic merge for failing-`main` repairs on 2026-12-20 and approved narrowing which fixes require a human click on 2026-12-30; `mono#4465` is a 10-PR low-risk PR pipeline that hard-excludes `tools/boss/engine/**`, `tools/cube/**`, and `BUILD*`. Watching and repair generation (`merge_manager_watching_enabled`, `main_auto_repair_breakages`, `main_auto_repair_flakes`) default on; `auto_merge_repairs` / `main_auto_merge_repairs` stays default off until Entry 17's replay of real past breakages (plus seeded negative controls) passes and remains the runtime off-switch afterward (also tripped off by the 7-day regression circuit breaker). There is no live period in which every fix waits for a click. Once enabled, qualifying repairs — including symbol renames inside assertion lines and updated test expectations confirmed by an independent AI reviewer (`reviewer_id != fixer_id`) against the colliding PR's diff and description — land automatically via head-bound `enqueuePullRequest(expectedHeadOid)` (queue on) or synchronous `mergePullRequest(expectedHeadOid)` (queue off) and notify the owner afterwards. A person is required only for deleted, skipped, disabled, or weakened tests or checks, sensitive files (credentials, signing, permissions, database migrations, third-party dependencies, and CI/check/agent-policy configuration), and the justified fallback holds in [Section 6](#6-automatic-repair-landing-wrong-fix-safeguards-and-human-holds) (target: under 5% of fixes, to be measured). Green-`main` pass-on-retry flake repairs keep their own default-off switch (`main_auto_merge_flake_repairs`) solely because the 2026-12-20 approval covered failing-`main` repairs; the design recommends enabling it after flake replay passes. Recommendation: approve.

   3. **Decision S3 (prioritize Boss repair workers via an engine `main_repair` dispatch tier above `high`, not human-only `critical`).** `tools/boss/engine/work-db/src/critical_priority.rs:3-5` reserves `critical` for humans because it overrides operator dispatch pauses. A dedicated `main_repair` tier sorts ahead of all ordinary `high` work and reviews with one reserved main-pool overflow slot while still honoring operator pauses. Recommendation: approve.

   4. **Decision S4 (land every PR on its own, and test landed changes in batches).** Merge Manager starts a verification build as soon as a slot is free, covering whatever landed since the last built commit, up to 8 merges. At most two verification builds run at once; a second starts once the first has run 10 minutes. When more than 8 merges are waiting, one of those slots builds the 8th so a later failure has at most 8 suspects. There is no timer and nothing waits to land. This replaces an earlier assumption that Buildkite combines `main` builds in a burst. It does not: the `mono` pipeline has `skip_queued_branch_builds` and `cancel_running_branch_builds` both set to false, so every merge would get its own full build. Compared with that, batching saves more than 40% of the builds on a busy day ([options and numbers](#batching-the-testing-of-landed-changes)). Recommendation: approve.

   5. **Decision S5 (a known breakage never blocks landing; a person can pause it).** The owner decided the first half. After two failed repair attempts Merge Manager makes one more, with a stronger model and the full list of suspect changes, then alerts a person, who can pause and resume ordinary landings by hand. It never pauses landing by itself and never reverts a change ([Section 7](#7-when-a-breakage-lasts-too-long)). Recommendation: approve.

   6. **Decision S6 (leave CI platform coverage out; directed by the repo owner).** The original brief asked for full tests on both Linux and macOS; the owner has taken that out. It is a gap in this repository's CI, not part of a merge manager, and running tests on whichever platform is free is a deliberate limit on CI load. Merge Manager watches whichever checks the repository configures, and adding a check later is a settings change. The limit this leaves is stated in [Risks](#risks--open-questions). This replaces the earlier dual-platform decision and removes its implementation task and dependencies; it needs no further approval to remove that work.

   7. **Decision S7 (`main` is the safe branch, and PRs land on `main-pending`; decided by the repo owner).** Contributors keep opening PRs against `main`. Just before landing, Merge Manager changes the PR's base to `main-pending` and squash-merges it there. Once a pending commit passes every configured check, it fast-forwards `main` to that commit. This adds five entries to the plan: the throwaway-repository test (Entry 1), landing on `main-pending` and publishing `main` (Entry 10), the pipeline change split out of batch testing (Entry 11), and two Boss PRs that stop treating "merged" as "on `main`" (Entries 13 and 14). It saves one: the PR of about 16 files and 800 lines that a separate safe branch would have needed so that new workspaces and rebases start from it. No further approval is needed for the choice itself.

   8. **Decision S8 (builds for a fix to the landing branch run at priority 30; level approved by the repo owner).** This covers the fix worker's own builds, the fix PR's CI, and the build that confirms the fix. Merge Manager only says that work is urgent. The repository decides what that means for its build system ([Section 10](#10-build-priority-for-fixes)). It adds no entry: the CI half is in Entry 11, the worker half in Entry 15.

   9. **Decision S9 (repository-independent policy and standalone setup; requested by the repo owner on 2026-12-29).** `git merge-tree` is the only built-in pre-land check. Optional operator-configured commands default to none and run without merge credentials. Human-only paths and test-preservation patterns are explicit repository settings, CI adapters supply comparable test evidence, and tool-specific failure signatures are optional presets. Ordinary-PR admission, safe-branch prerequisites, non-deploying API builds, Buildkite check mappings, squash-only startup validation, explicit Boss repository configuration and tuning apply equally outside mono. The standalone walkthrough and test use an npm repository on `master`. This adds two entries, for the optional selected checkleft integration and the isolated runner; all earlier decisions S1–S8 remain unchanged. The owner-requested additions are included in the plan-size and scope signoff. The corrected plan also delivers mono configuration and policy files, a standalone held-repair approval command and a required Linux isolation-test job. Owner approval covers provisioning that job's runtime; no worker changes CI hosts or the Boss machine without explicit approval. **Signoff requested before merge: the corrected 23-entry plan and decisions S1–S9**, with S2 updated per the owner's 2026-12-30 rule and S1 and S3–S8 unchanged.

4. **Not delivered** — Turning off `spinyfin/mono`'s merge queue, and the other owner steps of the switch to `main-pending`: the GitHub App, the branch rules and one Buildkite trigger filter (all after Entry 19's proof ledger, listed in [What must be ready before the switch](#11-what-must-be-ready-before-the-switch)); priority levels other than 30 on the build hub (separate work, Decision S8); running every check on both Linux and macOS (Decision S6); automatic reverts and an automatic landing pause (Decision S5); cross-PR blame for unmerged PR failures (out of scope; `mono#4880` waiting is reused); Phase 3 implementation tasks (outlined only, per brief); Trunk merge-queue auto-arming (`spinyfin/mono` uses GitHub Direct/queue, and Trunk lacks expected-head submission per `auto-merge-backend-head-contract.md`); a GitHub status-checks `CiProvider` (only Buildkite is shipped now); and `mono#4088`'s multi-tab `Window -> CI Health` analytics app.

## Terms

- **Landing branch (`landing_branch`; `main-pending` in mono):** the branch PRs merge into, and the one Merge Manager tests and repairs. Until [the switch](#11-what-must-be-ready-before-the-switch) it is `main`. Where this document says that `main` is watched, broken or repaired, it means the landing branch.
- **Safe commit (`last_green_sha`):** the newest landing-branch commit on which every configured check passed. It only ever moves forward.
- **Safe branch (`safe_branch`; `main` in mono):** the branch that carries the safe commit for people and tools.
- **Landed:** the PR's `landed_commit_sha` is on the landing branch (a squash commit in the first adapter). It may still turn out to be broken.
- **Published:** The configured safe branch contains the PR's `landed_commit_sha`. Only this completes work, releases work that depends on it, starts releases and closes issues. With no `safe_branch`, landing and publication are reported together; the recorded safe commit advances separately after verification. This mode does not depend on the branch being named `main`.
- **Batch:** the landed changes that one build tests together.

## Verdict

1. **Choose Model C (land first, publish when green).** Before landing any PR, Merge Manager verifies its exact-head checks, reviews and allowed base, then runs `git merge-tree` against the landing tip. This is the only built-in pre-land check. Optional repository commands default to none. In the measured `spinyfin/mono` sample, its configured file-size check would have caught 6/27 semantic breakages (22%); that is not a guarantee for another repository or for a timed-out check. Once the merge queue is off, clean PRs target **under a minute**, with optional-command time reported separately. Merge Manager then tests what has landed in batches: a passing build moves the safe commit forward, and a failing one starts a forward repair while other PRs keep landing. PRs land on `main-pending`, and `main` is fast-forwarded to each safe commit, so everything that starts from `main` starts from verified code.
2. **Decouple Merge Manager cleanly (`tools/merge-manager/{protocol,core,cli,pre-land-checks}` + `lib/rust/merge_resolvers`).** Plain code owns `merge-manager.db`, landing serialization, `main` watching, classification, assertion-diff classification, reviewer-verdict validation, exception holds, and repair merge decisions; AI fixers (`StandalonePatchFixer` or `BossWorkerFixer`) and independent AI reviewers (`StandaloneCommandReviewer` or `BossRepairReviewer`) hold zero merge credentials and only return proposals or structured review evidence. Boss depends only on `merge-manager-protocol`, enforced by forward and reverse compile-input boundary tests.
3. **Default watching and repair generation ON, gate automatic landing on replay (not a click-every-fix live period), and prove before turning the queue off.** `merge_manager_watching_enabled`, `main_auto_repair_breakages`, and `main_auto_repair_flakes` default `true`; `merge_manager_landing_enabled` (handoff of ordinary PR landings off legacy Boss paths) and `main_auto_merge_repairs` (click-free landing) default `false` until their respective gates pass. Entry 17's replay of real past breakages plus negative controls gates turning `main_auto_merge_repairs` on (with no live period where every fix waits for a click); once enabled, qualifying repairs land without a click and tell the owner afterwards, while `main_auto_merge_repairs` stays available as the runtime off-switch. Entry 19's >= 14-day live ledger then runs with automatic landing active and `spinyfin/mono`'s merge queue still ON to derive numeric queue-off and queue-back-on thresholds from measured results.

Outcome success metrics (paired with today's baselines; queue-off thresholds still come from Entry 19, not invented here):

- **Time from requested merge to landed:** today **28.9 min median / 88 min p90** (with merge queue on); tracked in isolated-repo replay and post-cutover (target regime: <1 min once the owner turns the queue off).
- **Time from landed to published:** how long a landed change waits until `main` contains it, which happens seconds after a commit containing it passes every configured check. Today it is about zero, because the queue tests before landing. Requested-to-published is reported too, because that is the wait for anyone who needs the change on `main`: about the same number, against 28.9 minutes today. Expected once landing comes first: a median of 9–18 minutes on a normal busy day and 18–33 on one with 8 breakages; the hours spent more than an hour behind are tracked too.
- **Time from `main` break to repair landing and to a passing commit that contains the repair:** today **no automated repair**, up to **21 h** (`mono#5294`, 2026-12-19); tracked stage-by-stage (median and p90).
- **Share of `main` breakages and recurring flakes repaired without a human click:** today **0%**; tracked separately by failure class (compiler/lint including assertion symbol renames, reviewer-confirmed test expectation, repository-check repair, flake; mono's file-size cases are one measured example).
- **Share of repair fixes held for a person:** today **no automated repairs**; **target: under 5%** with an independent AI reviewer configured (**target, not an achieved result**), tracked per hold reason alongside the standalone-without-reviewer share (see [Section 6](#6-automatic-repair-landing-wrong-fix-safeguards-and-human-holds) for the 27-breakage re-estimate).
- **Hours the landing branch is red, and commits published to `main` without a full pass:** today `main` is both, with **12 red builds/week (4.5%)** and up to 21 continuous hours on one unmerged repair. After the switch, `main-pending` can still be red; the number of `main` commits published without a full pass must be zero.
- **Wrong or harmful repairs alongside real volume:** `harmful_count == 0` **across Entry 17's replay gate (at least 15 real conflict and breakage episodes plus seeded negative controls with a 100% hold rate) and Entry 19's >= 14-day live window with automatic landing active** (so zero repairs can never trivially pass).

Supporting boundary criteria (structural invariants): forward and reverse Bazel boundary checks prove that no compile or link action of the component reads anything under `//tools/boss/...`, and that no engine compile or link action (`engine_lib`, the app library, the `engine` binary, `merge-manager-bridge`) reads anything under `//tools/merge-manager/core/...` (runfiles and app packaging, which bundle the `merge-manager` binary, are outside this guarantee); standalone `merge-manager` runs end-to-end in an npm repository on `master` with no Boss, Bazel, checkleft or `CHECKS.yaml`; conflicts are detected against the exact tip; optional-command outcomes and durations obey their configured limits, with no universal two-second promise.

## Comparing the three models (and re-testing `mono#3739`)

### Re-testing `mono#3739` against December 2026 measurements

On 2026-11-18, `docs/investigations/intelligent-merge-queue.md` (`mono#3739`) measured a **2.8-minute median** enqueue-to-merge for non-ejected PRs and a **4.3-minute median** passing queue build. Because a 2.8-minute pre-merge gate was nearly free while a red `main` poisoned every worker rebasing onto `main`, `mono#3739` recommended keeping the pre-merge gate rather than detecting breakages after landing.

By 2026-12-21 to 2026-12-28 (390 merges, ~56/day), that premise changed by an order of magnitude:

- **Queue latency grew 10x:** Final queue builds now take a **median of 14.3 minutes**, and last-enqueue-to-merge takes a **median of 28.9 minutes (p90 88 minutes)** — more than twice the PR's own final CI (**11.6 minutes**).
- **The queue still did not keep `main` green:** `main` ran 269 builds with **12 red (4.5%)**, including failures that only one platform showed (`mono#5283`, `mono#5329`) and combined-test regressions (`mono#5029` + `mono#5146` -> `mono#5294`), leaving `main` red for **21 hours** while 15 workers started on the broken tip.
- **Which `mono#3739` conclusions still hold:**
  1. **Affected-target parallel lanes still do not pay:** Only ~10% of co-queued PR pairs are target-disjoint, and ~46% touch `BUILD`/`.bzl` or global barrier files.
  2. **Flakes/infra (~50% of failed-check ejections) and mechanical textual conflicts (~40–45% lockfiles and same-spot insertions) dominate churn** and belong to plain-code retries and deterministic resolvers, not full agent sessions.
  3. **The resolution ladder and strict patch validators hold:** `Tier 0 (infra retry) -> Tier 1 (deterministic lockfile/keep-both resolvers) -> Tier 2 (bounded model fix gated by replay of real past breakages before automatic landing is enabled) -> Tier 3 (full worker agent) -> Tier 4 (human escalation)`, paired with Incident 002's deletion/addition-survival tripwire and _"the model proposes; plain code decides."_
  4. **Why `mono#3739`'s objection to post-land detection flips under Model C:** `mono#3739` compared pre-merge gating against **Model B** (where every worker and rebase consumes raw `main` tip). **Model C** separates "landed" from "known good": PRs land immediately, and the safe commit gives workspaces, rebases and releases something verified to use instead of the tip.

### Cheap pre-landing checks and textual conflicts across all three models

In `spinyfin/mono` during the December 21–28 window, the queue saw **48 textual conflict evictions** plus **27 semantic breakages** (16 compile/Clippy errors, 5 test expectations, and **6 files crossing the 3,000-line limit**) and **29 flaky/load-sensitive test failures**.

Before landing a PR in _any_ model, Merge Manager serializes landings per repository, applies the exact-head admission rules below, and checks a persistent scratch repository:

1. **Exact-tip `git merge-tree --write-tree <landing_tip> <pr_head>`:** Detects textual conflicts against the exact commit the previous landing produced; the earlier ~50 ms estimate is workload-specific, not a latency guarantee. _What is missing from Boss's current conflict path:_ today `conflict_ladder.rs` waits for GitHub's lazy `mergeable` recomputation (which lags up to 120 seconds — `GITHUB_AGREEMENT_SECS` — after a merge, causing back-to-back landings to race stale `MERGEABLE` reads) or learns about conflicts only after a queue eviction. Running `git merge-tree` synchronously inside Merge Manager's landing lock closes that race completely and routes textual conflicts straight into the shared deterministic resolvers (`Cargo.lock`, `MODULE.bazel.lock`, keep-both insertions in `lib/rust/merge_resolvers`) and, if unresolvable mechanically, to a conflict fixer before landing.
2. **Optional repository checks.** Run each command in `pre_land_checks` on the merged tree. None are configured by default. `spinyfin/mono` configures its file-size check, which would have caught 6 of its 27 measured semantic breakages (22%). Merge Manager sees only the command's exit code and bounded output; it knows nothing about checkleft, `CHECKS.yaml`, line limits or language syntax. A nonzero code in `fail_exit_codes` returns `NeedsPreLandFix { check, output }` with the PR head and landing tip attached. Boss maps the configured `file-size` name to its existing split-revision flow; other names use a general repair brief. A repository with no commands still gets conflict detection, batch testing and publication.

**Outcome and timing contract.** Exit 0 passes. Listed nonzero exits send the PR back with output and its base untouched. Every other exit, signal, launch error or timeout is recorded as an unavailable optional check, with its output, and landing proceeds if admission and conflict checks pass. A failed `git merge-tree`, unknown required check or missing review never takes this fail-open path. Commands run in configured order, stop at the first rejection, and each has a positive `timeout_seconds`; reject a zero failure code or duplicate name at startup. Persist `(head, landing_tip, operator_config_version, result, duration)` so changed inputs cannot reuse a result. The latency bound includes snapshot preparation and runner startup; on expiry terminate the whole isolated job. Report total optional-check time and unavailable checks separately. The normal batch build remains required before publication to a configured safe branch. One-branch mode has no such publication gate: landing there is immediately published, and verification only advances the recorded safe commit. Operators who need the gate configure a safe branch.

**Isolation is required, not environment filtering alone (Entry 21).** Commands and argv come only from the operator-owned configuration outside the checkout, never from a PR's copy of that file. Substitute the validated `{landing_tip}` SHA as one argument; do not invoke a host shell or resolve executables from the checkout. The first runner uses an operator-provisioned rootless OCI runtime and a preinstalled image pinned by digest (on macOS, its isolated Linux VM); only repositories opting into commands need it. The runtime executes the configured argv in the snapshot's working directory. No image build or pull occurs in the landing path. Reuse `lib/rust/process_runner` for process management; put this boundary in a focused `tools/merge-manager/pre-land-checks` crate, not a new general plugin system.

The sandbox receives a read-only, self-contained copy of the merged tree and local Git objects needed to compare with the landing tip, plus a disposable tmp directory. Its synthetic HEAD has the merged tree and the landing tip as parent, so changed-file and growth checks see the combined result. Strip Git hooks, credential helpers, local config, alternates and remote URLs; never mount the daemon's object store or worktree metadata. Supply only a small environment allowlist, no inherited descriptors, no network, no host home, keychain, SSH agent, credential files, daemon/runtime sockets or cloud metadata access. Run as an unprivileged user with a read-only image, no added capabilities and bounded processes, memory and output. Treat PR code, symlinks and check definitions as hostile, even when the selected tool interprets them. A missing sandbox or image is an unavailable check, never permission to execute on the host. Tests attempt file, environment, socket, network and symlink escapes using fake secrets, and verify timeout cleanup; they must run under `bazel test` and exercise the real isolation boundary, not just inspect argv.

**Where isolation is proved (Entry 21).** Use rootless Podman with crun on a dedicated Ubuntu 24.04 Linux VM/agent in Buildkite queue `merge-manager-isolation`. This is a new, explicitly provisioned test environment, not a claim that ordinary mono agents already have Podman. Section 11 step 0 requires the owner to approve and provision it before Entry 21's integration gate can pass: install pinned Podman/crun, enable unprivileged nested user namespaces and the required UID/GID and resource-limit support, and give the test account no merge, deployment or release credentials. Keep the existing Bazel test wrapper and sandbox; provisioning must demonstrate rootless execution inside them, without disabling either. Document supported versions and the capability preflight in the crate README.

**Select the isolation job on an ordinary agent, before adding a dedicated-queue dependency.** Entry 21 reuses the dynamic pipeline/dependency pattern in `.buildkite/steps/nativelink_pipeline.py` and the Git diff helpers in `mac_app_build_decision.py`. It adds the `merge-manager-isolation` job and its required `checks` dependency only when the build changes an isolation input: `tools/merge-manager/pre-land-checks/**`, `lib/rust/process_runner/**`, the runtime/image fixtures and checkleft image recipe, their declared build/module/toolchain inputs (including relevant root manifests, lockfiles and `.bazelrc`), the test sandbox, or the isolation selector, CI step and pipeline wiring. The selector owns one input rule set; include additions, deletions and both sides of renames. Unrelated builds retain ordinary `checks` with no isolation job, queue lookup, agent requirement or runtime dependency. Record the compared SHAs, matched inputs and decision; an unavailable diff or untrusted/missing baseline selects verification conservatively rather than certifying irrelevance.

**Selection ranges and existing results.** For PRs use the fetched base merge-base; for merge groups use their immutable base commit, never the last parent alone. For batched `main-pending` verification, compare the candidate with the **last fully verified commit recorded when the build was requested**, including every intervening change, not just the newest PR. Entry 8 supplies and persists that generic `verification_base_sha` in the CI build request; the Buildkite adapter carries it as build metadata for the selector. Validate its identity and ancestry, and do not replace it with a newer pointer while the job waits. Selection width is not a second core safety gate. A passing isolation run on the exact candidate counts regardless of its selection range. If isolation did not run, mono's CI reporter (or its adapter when validating recorded CI evidence) refuses that selective evidence **only when isolation was omitted and isolation inputs changed in the uncovered part since the last verified commit**. A narrower range containing only unrelated changes is valid; a repository that records no selection range is valid without inventing a range requirement. Every other passing exact-commit build counts as Section 1 says. The component consumes the provider's complete/incomplete check result and diagnostic, never paths or isolation-selection rules.

**Push builds and recovery with API builds disabled.** Mono's push selector can start from the event's before/after range, but its CI reporter must account for any uncovered history against a verified baseline before claiming complete `checks` evidence. It obtains that baseline from prior complete CI evidence on the branch; it does not read Boss state or require Merge Manager to start a build. If it cannot establish whether an omitted isolation run leaves a gap, it runs isolation conservatively on that candidate. This selection work happens before `checks` reports success. When validating an older build that explicitly records an omitted relevant input, the adapter reports incomplete verification, not `SUCCESS`; it does not apply a generic range-width refusal to ordinary passes or repositories without this selective policy. The separate safe-branch publication shortcut still requires the existing exact-commit verified status.

With `build_branch` unset, a red push followed by a green push therefore advances the safe commit normally: either no isolation input was missed, or the newer build ran isolation successfully. A genuine selective-evidence gap keeps only that candidate unverified and shows `Waiting for complete CI evidence`, its SHA/check, the omitted-input diagnostic and `API verification builds disabled` in `status`; it is not a code failure or a reason to start another repair. Recovery needs no API-triggered build: a subsequent push's CI covers the accumulated inputs, or the operator reruns the existing build's verification-only selector/isolation/checks jobs for the same SHA with the recorded verified baseline. That path runs no deployment or release jobs. Once complete passing evidence arrives, the normal watcher advances the safe commit and confirms recovery (subject to the existing same-environment repair-confirmation rule).

For a **relevant build**, explicitly run `bazel test //tools/merge-manager/pre-land-checks:oci_isolation_test` on the owner-provisioned queue. The Linux-only target is `manual` only to exclude broad platform wildcards; selected jobs always invoke it. Keep the normal test wrapper and sandbox. Declare the runtime as a test tool and build a tiny custom-command OCI fixture from declared Bazel inputs; import it into action-private storage under `TEST_TMPDIR`, without a registry pull or host image store/home. Missing runtime, namespace capability, fixture or resource isolation fails the selected job, never skips or returns success. An ordinary-agent result reporter requires a real passed outcome before `checks` can pass; a missing/offline agent or bounded queue-start deadline failure reports a structured `isolation-agent-unavailable` infrastructure outcome, never a code-repair trigger or a passing/skipped result. The selector stays on the ordinary agent to supervise queue start; if no agent is online or its bounded queue-start wait expires, it records the infrastructure failure and cancels the unstarted job so the failure reporter can run. The reporter never turns that cancellation into success. Thus the timeout/notification does not depend on code starting on the missing VM. The owner receives the existing CI-provider notification with the queue and affected builds. Reuse the ordinary-agent dependency-result reporting pattern, preserving other existing check dependencies. Do not run an alternative host command when the dedicated runtime is unavailable.

Tests cover a relevant change and failed/missing runtime; an unrelated change with no dedicated agent available and normal `checks` completion; and a mixed batch whose early change is relevant but newest PR is unrelated. Also cover deleted/renamed inputs and unknown selector ranges; accept narrower evidence when isolation passed or uncovered history is unrelated. Test a red push then green push with `build_branch` unset for mono and a repository with no range metadata, asserting safe-commit advancement, repair confirmation and zero API builds. Test the actual omitted-input hold and recovery through existing verification-only CI jobs. The real isolation fixture first shows fake host secrets readable outside the inner container, then proves they cannot be read inside it, so the outer Bazel sandbox cannot supply a false positive; assert real command execution, cleanup and each denied capability. Portable unit/contract tests on existing agents are not substitutes for selected isolation runs. This targeted job does not change S6's decision about full application checks on both platforms.

The Merge Manager host separately needs the approved runtime and pinned checkleft image only before mono enables its optional command (Section 11 step 3a). On the Boss Mac, the owner installs the Podman Linux VM; no CI or implementation worker installs it implicitly. Runtime capability failure is fatal to this integration test even though an unavailable optional check in production is audited and allowed to continue to batch verification.

**Mono's selected-check integration (Entry 20).** Add `checkleft run --check file/size`, selecting exact configured check IDs before resolving or launching other tools. Unknown IDs fail explicitly. Preserve normal nested config, severity, exclusions, changed-file growth semantics and approved bypass handling. The isolated image contains a reviewed prebuilt checkleft and its bundled check, not the checkout's `bin/checkleft` shim, so selecting file size never builds formatter/linter tools through Bazel. A selected-only offline invocation uses the packaged reviewed file-size implementation; an overridden or external executable definition returns unavailable, while full CI still evaluates that definition. It reads the synthetic commit description carrying the original changeset descriptions and a read-only PR-description snapshot supplied by the trusted host; it never fetches GitHub metadata or external definitions. The snapshot carries the existing bypass text without manufacturing any authorization. Unselected checks must not resolve or execute, including when config changes expand file scope. This integration uses `--offline --pr-description-file` as explicit new inputs; all new options are planned, not available today.

For this selected offline mode, reserve exit 1 for a completed Error-severity finding, 0 for success/warnings, 2 for execution/configuration errors and 3 for unavailable changeset inputs. Entry 20 adds this distinction without changing existing full-run callers. The command remains a black box to Merge Manager. Preinstall and pin the tool image outside landing; measure selected-run p50/p95 and the unavailable-check rate on representative combined trees, using a 10-second deadline, rather than asserting a two-second full checkleft run.

**Source audit at revision base `9eaa4159`.** `CHECKS.yaml:45–63` sets mono's `file/size` limit to 3,000 with Markdown, lockfile and generated-file exclusions and `allow_bypass: true`. `tools/checkleft/checks/file/size/src/lib.rs` also checks growth: an already-oversize file that shrinks is not rejected. `Cargo.lock` has **9,852 lines in this checkout**, not the quoted 9,966; either count demonstrates why a raw scan is wrong. `boss-ism/file-text-leakage` is warning-only (`CHECKS.yaml:281–298`), so it is not a pre-land rejection. No built-in marker scan is added: a clean merge introduces no conflict markers, while markers already committed are a repository CI concern. `RunArgs` in `tools/checkleft/src/main.rs` has no selected-check flag; formatter/linter definitions under `tools/checkleft/checks/{format,lint}` have deadlines up to 600,000 ms and can resolve Bazel tools. `exit_code_for_error` currently returns 1 for generic errors as well as findings and 3 for unavailable inputs or GitHub timeouts. This is why the proposed command needs the selected offline exit contract above; the original example cannot safely distinguish all those outcomes today.

### Three-model comparison (including a 120-merge, 8-breakage day)

In the `spinyfin/mono` workload model, on a peak day with **120 merges** (~1 merge every 6 minutes across a 12-hour day; the busiest real 24 hours had 126) and **8 post-PR breakages** (roughly 2 of 8 — 22%, matching 6 of 27 measured in `spinyfin/mono` — are 3,000-line crossings caught pre-land, leaving **~6 breakages reaching `main`**). Ranges run from today's fast `main` builds to queue-speed builds; the next section explains both and the replay they come from:

| Dimension                                | Model A: A queue that repairs                                                                                                                | Model B: Land first, repair `main`                                                                                                | Model C: Land first, publish when green (Recommended)                                                                                                                                                                                                                                                                                |
| ---------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| **Time from "merge" to landed**          | **29–74 min median, 78–155 min p90**, even if the queue tests in batches of up to 5: a breakage or flaky test holds up everything behind it. | **< 1 minute** for clean PRs (conflict check + synchronous merge; optional-command time is additional).                           | **< 1 minute** for clean PRs (conflict check + synchronous merge; optional-command time is additional).                                                                                                                                                                                                                              |
| **Time from "merge" to known good**      | Same as time to landed.                                                                                                                      | **18–33 min median, 72–97 min p90** with the batching chosen below. A breakage takes a median of 40–50 min to its repair landing. | Same as Model B: **18–33 min median, 72–97 min p90**.                                                                                                                                                                                                                                                                                |
| **What other work sees while broken**    | The landing branch stays green, apart from failures the checks did not show.                                                                 | **A broken tip.** For ~3.3–3.9 hours of that day, worker spawns and rebases can pull a broken commit and fail CI.                 | **Nothing.** `main-pending` is broken for as long, but `main` stays on the last safe commit. It stops moving, so new work starts from older code until the fix is verified.                                                                                                                                                          |
| **How the change at fault is found**     | The exact queue entry, or a search inside the batch.                                                                                         | At most 8 suspects per batch, ranked by the files and targets that failed, then up to two rounds of search builds.                | Same as Model B.                                                                                                                                                                                                                                                                                                                     |
| **Verification builds (120-merge day)**  | **~300** at today's ratio (1.8 queue builds and 0.7 `main` builds per merge); ~90 if the queue tested whole batches.                         | **73–81**, including reruns, search builds and repair PRs. Without batching, ~137.                                                | Same as Model B: **73–81**.                                                                                                                                                                                                                                                                                                          |
| **New machinery**                        | Custom speculative chain scheduler, candidate `boss-queue/*` branches, chain invalidation/bisection, in-queue patch splicing.                | Watcher, batch tester, classifier, forward repairer, exact-head repair merger.                                                    | Model B + moving each PR to `main-pending` to land it, publishing `main`, and keeping "landed" apart from "published" in Boss.                                                                                                                                                                                                       |
| **120-merge, 8-breakage day, summed up** | Queue depth saturates whenever two breakages or flakes hit back-to-back; everyone waits 30–150 minutes to land.                              | PRs land in <1 min and breakages heal forward, but all concurrent work shares the broken tip in the meantime.                     | PRs land on `main-pending` in <1 min and breakages heal forward there, while `main` stays good. A landed PR reaches `main` in 18–33 min (median). Only exception repairs (deleted/weakened tests, sensitive files, unconfirmed expectation edits, or exhausted attempts) wait for a person's click; target under 5%, to be measured. |

### Batching the testing of landed changes

Every PR lands on its own. What gets batched is the testing afterwards.

**What does not work.** An earlier version of this design relied on Buildkite to combine `main` builds during bursts. The `mono` pipeline has `skip_queued_branch_builds` and `cancel_running_branch_builds` both set to false, so it starts a full build for every push. Today's merge queue hides this, because it tests and merges up to 5 PRs as a group and one push can carry several of them. With the queue off, 120 merges would mean 120 full builds of the landing branch, and a second full build of each commit that is then published to `main`. [Section 9](#9-avoiding-duplicate-builds-and-overwritten-results) covers how both are avoided.

**The options**, on the same 120-merge, 8-breakage day:

| Option                                                                                                | Builds per day | Time to land (median / p90) | Time from landed to verified (median / p90) | Hours with a known breakage on the tip |
| ----------------------------------------------------------------------------------------------------- | -------------- | --------------------------- | ------------------------------------------- | -------------------------------------- |
| **1. Queue-style batches:** groups of up to 5, tested before landing, with a 5-minute wait to fill    | 88–92          | 29–74 / 78–155 min          | 0 (tested before landing)                   | 0                                      |
| **2. Land at once, one build at a time:** the next build tests everything that landed during the last | 64–73          | < 1 min                     | 29–50 / 86–117 min                          | 3.6–4.4                                |
| **3. A build for every merge**                                                                        | 137            | < 1 min                     | 7–15 / 57–74 min                            | 2.9–3.4                                |
| **4. Option 2, with a second build when the first one is slow (chosen)**                              | 73–81          | < 1 min                     | 18–33 / 72–97 min                           | 3.3–3.9                                |

On the same day without any breakage, option 4 needs 40–50 builds and verifies a change in a median of 9–18 minutes (p90 19–31). Option 3 needs 124 and takes 4–8 minutes.

**Counting unit:** each build above is one pipeline run on `main-pending` with the repository's existing checks and agent selection. Main verification and repair PRs do not get an additional platform build. Thus 73–81 means 73–81 pipeline runs, not 146–162; against 137 unbatched runs, that is 56–64 fewer (41–47%). The two verification slots below serve different landed commits, not two platforms for one commit. Publishing a commit adds one small `main` build that finds the existing result and runs no checks, so it is not counted. All timing and success estimates describe the configured checks only; they do not promise coverage of an environment that never ran.

**Where the numbers come from.** A replay of runs of 120 consecutive merges taken from the 400 newest `main` commits, keeping their real bursts and squeezed into 12 hours, 300 runs per option. Build times are drawn from measured builds. The low end of each range uses the time today's `main` builds need to finish all checks (median 5.4 minutes, p90 20). Those are fast because the queue has just built the same tree and filled the cache. The high end uses queue builds (median 14, p90 25), which is closer to what to expect once the queue is off. The replay assumes 3% of builds fail for flaky reasons, 11.5 minutes to write a fix, and a second attempt for 15% of repairs. It leaves out time spent waiting for a person's click, and the PRs' own builds, which are the same in every option.

**Choice: option 4.** Option 1 is the queue's grouping (up to 5, with a 5-minute wait to fill) plus in-queue repair. It keeps the tip clean and brings back the wait this project exists to remove: a breakage or flake still holds every PR behind it. Option 3 verifies fastest but costs about 70–90% more builds. Option 2 is the cheapest, and it is the starting point: land at once, grow a batch only while a build is running, no fill timer. The problem is the slow tail. Counted from start to finish, 10% of passing `main` builds take 26 minutes or more, against a median of 6.7, so one slow build holds everything behind it. Allowing a second build after 10 minutes (~1.5× the median, so typical builds stay one-at-a-time) cuts the median time to verified by about a third for roughly 10 more builds a day. The modeled ten-PR burst lands in 20–50 seconds before any optional-command overhead; a verification build of that group starts as soon as a slot is free. How the chosen option works, including failures, is in [Section 2](#2-testing-landed-changes-in-batches).

### The safe branch: `main`, with landings on `main-pending`

**Decided by the repo owner.** Model C separates "landed" from "known good", and there are two ways to show that split to everyone else:

1. **Chosen: PRs land on `main-pending`, and `main` carries the safe commit.** Everything that already starts from `main` gets verified code without changing: new workspaces, rebases, releases and people. Contributors still open PRs against `main`; only Merge Manager changes a PR's base. The cost sits in landing and in Boss, because GitHub and Boss both treat a merge into another branch as something less than a merge into `main`.
2. **Rejected: PRs land on `main`, and a separate branch, `main-green`, carries the safe commit.** Landing stays as it is today, and issues, releases and Boss need no change. But everyone who wants verified code has to know to use the other branch, `cube` needs a setting for a different rebase base, and the branch people see first is the one that breaks.

```mermaid
flowchart LR
    PR["PR opened against main"] -->|"change base, squash-merge"| Pending["main-pending<br/>(landed)"]
    Pending -->|"batch build"| Verdict{"Every configured<br/>check passed?"}
    Verdict -->|"yes: fast-forward"| Main["main<br/>(published)"]
    Verdict -->|"no: find the change, repair"| Repair["Repair PR"]
    Repair -->|"front of the line"| Pending
    Main --> After["Complete work, release dependents,<br/>close issues, start releases"]
```

**What "safe" means here.** The tree at the tip of `main` passed every configured check. A fast-forward brings the commits in between with it, so `main`'s history can contain a commit that failed, followed by its repair. `main` never stops at one.

Merge Manager has two settings, `landing_branch` and `safe_branch`. Until the switch, `landing_branch` is `main` and `safe_branch` is not set: Merge Manager watches, tests and proposes repairs on `main` with the merge queue still on, and only records the safe commit. The switch changes both settings and nothing else in the component ([Section 11](#11-what-must-be-ready-before-the-switch)).

## What the `main-pending` test showed

A live test on 2026-12-28 (UTC 2026-12-29) used temporary `merge-manager-experiment/20261228-1089-*` branches and four small PRs in `spinyfin/mono`, with the real Buildkite pipeline. The full log is in [`mono#5729`](https://github.com/spinyfin/mono/pull/5729), which will not be merged. Key facts recorded there:

- **Commits tested:** original `main` `9b5a5d7f88ae9e9a5ff7fe5f75fc8b5ae7e2fd8f`, scratch seed `be6bb92b73ea4adae250f11d3d2d52d35ecb1988`, `#5725` head `ef5fe511e6f602ebbdda56c9a0bc6dc3ec2d0cc2` (squash `f45eca2cf209f3bf0f80ce7c4efcb45a74c4e2e7`), `#5726` head `1cd7d04864c8805e0aaef61a93705222092c6678` (squash / promoted `60d4e6110b0fd9b177d5c7b806372fc5408dd636`), `#5727` head `b0e3ff5545e4115b46aa8d4bc9857ddb92ab0d31`, `#5728` head `4f62591971585bff37f3af0609aeefdf5c71b7d3`.
- **Key timings (client wall times):** `#5725` base `PATCH` 0.826 s (`mergeable: true`, `clean` at 2.590 s); wrong-head squash 409 in 1.163 s and rollback `PATCH` 0.852 s; `#5725` and `#5726` squash merges 2.659 s and 2.961 s (5.640 s total, builds `42437`/`42438` started ~3.1 s apart); `#5726` mid-build base `PATCH` 1.060 s (`mergeable: true` by 51.1 s, no intervening sample); safe-branch fast-forward `PATCH` 1.208 s (duplicate build `42445` created 1.973 s later); non-fast-forward 422 refusals 0.524 s and 0.453 s. Of 10 builds created, 3 passed (`42428` 66.570 s, `42429` 64.145 s, `42438` 313.352 s) and 7 were canceled (`42426`, `42427`, `42430`, `42431`, `42437`, `42439`, `42445`).

| What was tried                                               | What happened                                                                                                                                                                                | Evidence                                                                                                                          |
| ------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| Change the base of a PR that already passed                  | The head commit, all 11 check records and the review stayed. GitHub knew after about 3 seconds that it could merge. No new build started.                                                    | [#5725](https://github.com/spinyfin/mono/pull/5725)                                                                               |
| Merge that PR with the wrong expected head                   | GitHub refused (409). Putting the old base back left the PR open with its head and review intact.                                                                                            | [#5725](https://github.com/spinyfin/mono/pull/5725)                                                                               |
| Change the base while a build is running                     | The build finished normally and was not replaced.                                                                                                                                            | [#5726](https://github.com/spinyfin/mono/pull/5726), [build 42429](https://buildkite.com/flunge/mono/builds/42429)                |
| Squash-merge two PRs in a row, each at its exact head        | Both landed in under 6 seconds, one on top of the other. Each push to the pending branch started its own full build.                                                                         | [#5725](https://github.com/spinyfin/mono/pull/5725), [#5726](https://github.com/spinyfin/mono/pull/5726)                          |
| Land the lower PR of a stack                                 | GitHub moved the upper PR to the pending branch by itself but did not rebase it, so its diff showed both changes.                                                                            | [#5727](https://github.com/spinyfin/mono/pull/5727)                                                                               |
| Change the base when the pending branch is two commits ahead | The PR's diff shrank to its own change.                                                                                                                                                      | [#5728](https://github.com/spinyfin/mono/pull/5728)                                                                               |
| Fast-forward the safe branch to a passing commit             | It worked without force, and the commit kept its check records. Two updates that were not fast-forwards were refused (422). Two seconds later a **second build of the same commit** started. | [build 42438](https://buildkite.com/flunge/mono/builds/42438), then [build 42445](https://buildkite.com/flunge/mono/builds/42445) |
| Cancel one of two builds of the same commit                  | The cancelled build **put errors over the passing results**, because both builds write to the same check names.                                                                              | [build 42430](https://buildkite.com/flunge/mono/builds/42430) over [build 42429](https://buildkite.com/flunge/mono/builds/42429)  |

**Only read in documentation or code:** that builds of a branch other than `main` skip the full Mac app build today (the test builds did), whether approvals survive a base change under branch protection, how branch rules combine, and that GitHub acts on closing keywords in a PR description only when the PR targets the default branch ([base changes](https://docs.github.com/en/pull-requests/how-tos/create-pull-requests/changing-the-base-branch-of-a-pull-request), [rules](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets), [linked issues](https://docs.github.com/en/issues/tracking-your-work-with-issues/using-issues/linking-a-pull-request-to-an-issue)).

**Test limits and what was not tested:** the review that survived on `#5725` was only an author's `COMMENTED` review (not an independent approval), `#5725` carried only commit statuses (no check runs), and the stand-in branches were not the default branch and had no branch protection (so `#5726`'s unprotected merge exercised squash mechanics only, not green-check enforcement). Also not tested: approvals under branch protection, native GitHub stack groups, closing issues, publishing releases, production rule enforcement, and several writers or a large burst at once. Entry 1 tests these in a throwaway repository before anything depends on them.

**Buildkite settings behind the two problems.** `skip_builds_for_existing_commits` is false, so the same commit on another branch gets another build. `separate_pull_request_statuses` is false, so all builds of a commit share one set of check names. `build_pull_request_base_branch_changed` is also false, which is why changing the base starts nothing. `build_pull_request_merge_commits` is also false, so PR builds test only the PR head, not the merged result; preserved green checks do not cover the new combination, which the post-landing `main-pending` build tests. [Section 9](#9-avoiding-duplicate-builds-and-overwritten-results) says how the design avoids both problems without changing these.

**A side effect to avoid next time.** The temporary branches were made from a commit on the real `main`. Buildkite built that commit again, and cancelling one of those builds put errors on the commit's Bazel and Mac checks, where everyone could see them. Use a throwaway repository, or set the CI filter before making the branch.

## Goals

- Provide a standalone-capable, placement-agnostic **Merge Manager** component (`tools/merge-manager`) with zero `tools/boss` dependencies, its own SQLite database, narrow host/CI/fixer/context/notification ports, and deterministic plain-code landing authority.
- Land ready PRs after exact-head checks, review and base admission, a built-in textual-conflict check (`git merge-tree`) and optional isolated repository commands (none by default), and test everything that lands in batches, without ever making a PR wait for a batch.
- Keep `main` safe: land on `main-pending`, and move `main` only forward, only to a commit on which every configured check passed. Report "landed" and "published" as different things, and let only "published" complete work.
- Detect `main` breakages and recurring flaky tests within a tiny GitHub/Buildkite API budget (<8% of GraphQL quota during normal polling, plus bounded cursor catch-up after restarts), separate infrastructure retries from code/test repairs, dispatch one prioritized forward repair per distinct failure while other PRs keep landing, gate automatic repair landing on a replay of real past breakages (no click-every-fix live period), then land qualifying repairs — including symbol renames inside assertions and independently reviewed test-expectation updates — under plain-code weakening, addition-survival, size, exact-head, and sensitive-file validators while telling the owner afterwards, and alert a person when automatic repair runs out of attempts or the safe commit falls an hour behind.
- Prove both standalone and Boss-integrated operation on real `main` failures and >=15 historical replays with the merge queue still ON before proposing numeric queue-off and queue-back-on thresholds.

## Non-goals

- Turning off `spinyfin/mono`'s merge queue during implementation, automatically reverting merged changes, automatically pausing landings, skipping/weakening tests, raising retry counts/timeouts/size limits, or busting Bazel caches.
- Building a speculative multi-lane custom merge queue scheduler (Model A) or cross-PR failure attribution for unmerged PRs.
- Running the repository's checks on more platforms than they use today, or asking contributors to open PRs against anything but `main`.
- Implementing Phase 3 (early symbol-rename warnings to running workers) in this plan — outlined only, per brief.
- Building `mono#4088`'s multi-tab `Window -> CI Health` historical analytics dashboard, a GitHub status-checks `CiProvider`, or Trunk expected-head auto-arming.

## Alternatives considered

- **Model A (A queue that repairs) and Model B (Land first without a safe commit):** Rejected for the latency, CI-load, and blast-radius reasons established in [Comparing the three models](#comparing-the-three-models-and-re-testing-mono3739).
- **Carry the safe commit on a separate `main-green` branch:** Rejected by the repo owner after the live test, for the reasons in [The safe branch](#the-safe-branch-main-with-landings-on-main-pending).
- **Keep merge and `main`-repair logic inside `boss-engine` crates (`merge-poller` / `core` / `work-db`) instead of extracting `tools/merge-manager`:** Rejected because it violates the owner's component-boundary direction: external repositories without Boss could not run it, every edit would continue recompiling `engine_lib` and `bossctl`/`Boss.app`, and landing vs. board concerns would stay entangled in `state.db`.
- **Wait for `mono#4465` (`BOSS_AUTO_MERGE.json` + background coordinator LLM gatekeeper) to merge repairs:** Rejected because `mono#4465` limits diffs to 8 files / 200 lines, hard-excludes `tools/boss/engine/**`, `tools/cube/**`, and `BUILD*` (disqualifying nearly all 27 real December `main` collisions), and puts an LLM coordinator in the merge-decision seat rather than plain deterministic validators (_"AI writes fixes, plain code decides what lands"_).

## Chosen approach

### Component boundary and placement architecture

```mermaid
flowchart LR
  subgraph Boss["Boss (optional integration)"]
    Engine["boss-engine + merge-manager-bridge"]
    Workers["Boss worker pool + independent pr_review"]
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
    Rev["StandaloneCommandReviewer\n(optional, read-only, zero merge creds)"]
  end
  Engine -->|"generated gRPC client"| Proto
  Proto -->|"gRPC over a Unix socket (first version), in-memory, or TCP with mutual TLS"| Core
  Core --> DB
  CLI --> Core
  Core -->|Fixer port| Fix
  Core -->|RepairReviewer port| Rev
  Core -.->|"Fixer, Reviewer, Context and Notifier requests on the WatchEvents stream"| Engine
  Engine --> Workers
  Engine --> UI
```

#### 1. Works without Boss (standalone setup)

A team with a GitHub repository and Buildkite CI runs Merge Manager with **one binary (`merge-manager`), one operator-owned TOML file, `git`, `gh`, and `bk`** — no Boss engine, app, Cube pool, or `state.db`. The operator also installs the configured patch-command backend and its model credentials, isolated from the daemon's merge credentials; that is only needed for model-written repairs. Optional pre-land commands additionally need the isolated runner described above. This minimal example uses a fictional npm repository, a single Linux pipeline, the repository's default branch `master`, no merge queue and about five merges a day:

```toml
state_db = "/var/lib/merge-manager/widgets.db"
listen = "unix:/var/run/merge-manager/widgets.sock"
pre_land_checks = []

[repo]
slug = "example/widgets"
landing_branch = "master" # resolves to and is checked against the GitHub default branch
scratch_dir = "/var/lib/merge-manager/widgets"
watched_checks = ["tests"]
merge_method = "squash" # the only supported method in version 1
auto_merge_repairs = false # enable only after replay passes; runtime off-switch
# No safe_branch: landing is publication; verification records a safe commit.
# pr_checks defaults to watched_checks.

[ci]
provider = "buildkite"
organization = "example"
pipeline = "widgets"
checks = [{ name = "tests", kind = "build" }]
failure_presets = []

[fixer]
kind = "standalone"
patch_command = ["claude", "-p", "--allowedTools", "Read,Edit,Grep,Glob"]

[reviewer]
kind = "none" # "none" | "command" | "external"; see Section 6 for which fixes are held when "none"
# For independent review of updated test expectations without Boss:
# kind = "command"
# reviewer_id = "standalone-reviewer" # must differ from fixer identity
# command = ["claude", "-p", "--allowedTools", "Read,Grep,Glob"] # read-only, zero merge/edit creds
# timeout_seconds = 300

[notifications]
command = ["/opt/widgets/notify-operator"]
```

**Startup and admission, for every repository.** Resolve the repository's default branch (the default for an omitted `landing_branch`), verify all configured branches and Buildkite organization/pipeline, and validate every configured check against the pipeline's check mapping. A check can cover a whole build (`kind = "build"`) or all jobs for a stable step key (`kind = "step", step_key = "test"`), including parallel jobs. Dynamic step keys need an operator-declared mapping checked against observed builds; an unknown check fails startup rather than being silently ignored. A whole-build check passes only when all required jobs pass. Cancelled, skipped, blocked or missing jobs give **no result**, never success or a defect. Warn when Buildkite's skip/cancel settings can prevent obtaining a complete result; retain observations and wait for a later full verification, without opening repairs for cancellation. Startup performs one pipeline read and one latest-build read; refresh metadata only when configuration changes or the provider reports a mismatch, not every poll.

For **every ordinary or repair PR**, require `pr_checks` (default `watched_checks`) to pass on the exact approved head, satisfy the repository's review requirements, and refuse outstanding change requests. An unknown, pending, cancelled or skipped result is a hold. A submitted review-clean claim cannot replace these checks. The provider must identify the tested head commit; a result only for a synthetic merge commit is not silently treated as an exact-head pass. Accept bases only from `{landing_branch, safe_branch if configured}`; hold stacked PRs until their base is accepted and their own current head passes. Recheck admission immediately before head-bound merge and after any base change. A textual merge conflict or unverified admission never fails open. The first GitHub adapter supports **squash only**: check GitHub allows it and reject any other `merge_method` at startup. Wire receipts use `landed_commit_sha`, not a method-specific field name.

**Separate safe-branch prerequisites.** Refuse `safe_branch` without `[github_app]`, distinct branch names and a safe tip that is an ancestor of the landing tip. At startup, inspect effective repository and organization branch rules: only this App may write either branch; the safe branch requires this App's `merge-manager/verified` status and permits the intended fast-forward; the landing branch retains PR checks/reviews but has no "must be up to date" rule or merge queue for immediate landing. Deletion and force-push protections remain outside any App bypass. Missing rules or unreadable permissions refuse landing/publication, with a concrete diagnostic; never infer protection from the config alone. Recheck on configuration changes and before enabling landing/publication. One-branch queue-on operation remains supported. Repositories with no safe branch still require a supported default/landing branch and exact-head PR checks; only the separate publication protections are absent. Mono's switch checklist below applies these general requirements. Steps 3 and 9 below spell out the non-deploying and overlap confirmations respectively; startup refuses an incomplete configuration.

**No accidental deployment, in any repository.** `verification.build_branch` is unset by default: observe push/scheduled builds only, start no batch, search or classification-rerun API builds, and never invent a branch name. An explicit `build_branch` requires `build_branch_non_deploying = true`, the operator's confirmation that API builds of arbitrary commits under that name cannot deploy or release. If it equals the landing or safe branch, also require `allow_build_branch_overlap = true`; otherwise refuse startup. This is an explicit configuration assertion after inspecting the pipeline, not an automatic inference from a branch name. Empty strings are invalid. If unset and the provider shows PR-only triggers or no landing-branch verification, startup and `status` report "No landing-branch verification; safe commit unavailable" and the remedy: enable push/scheduled verification or configure a confirmed non-deploying build branch. With no results, never invent a safe commit. A cancellation remains no result; a later build can cover that commit.

**Walkthrough and standalone test fixture.** The operator confirms `example/widgets` allows squash and Buildkite `example/widgets` runs `npm ci && npm test` on PRs and pushes to `master`, all on one Linux environment, with no deploy step. Start the daemon using the minimal config; it reports the latest fully passing `master` commit as safe. Submit an ordinary PR at its reviewed head. Its whole-build `tests` result must pass on that head, it must target `master`, and no change request may remain. `git merge-tree` checks the current tip; there is no checkleft lookup or optional sandbox invocation. With no queue, merge the exact head using squash and emit `Landed` plus `Published` with `landed_commit_sha`. The push build runs npm tests; a pass advances the recorded safe commit, while a failure starts one repair and leaves the safe commit unchanged. The standalone fixer proposes the repair without merge authority. Before `auto_merge_repairs` is enabled (and whenever a fix hits an exception hold, or updates a test expectation while `[reviewer] kind = "none"`), the operator runs `merge-manager approve-repair --pr <repair-pr> --head <reviewed-sha>` against the configured daemon after reviewing that passing exact head. Once the replay gate passes and the operator sets `auto_merge_repairs = true`, qualifying fixes (including pure symbol renames inside assertions, and expectation updates when `[reviewer] kind = "command"` confirms them) land without a click and notify the operator afterwards. The CLI sends the `ApproveHeldRepair` RPC with an idempotency key; the daemon remains the only landing authority. Its push build confirms recovery. No API-triggered build or flake proof command is assumed. If the operator later adds protected safe branch `release` and the App, the operator uses the same approval command: GitHub refuses a direct human merge to the App-only landing branch, the daemon lands the approved repair as the App, and verification gates `Published` until `release` is fast-forwarded. Tests run the real daemon against local Git fixtures and fake GitHub/Buildkite endpoints for this entire path, plus PR-only triggers, stacked bases, changed heads, outstanding reviews, cancelled builds and unknown checks. The npm fixture has no Bazel, checkleft or `CHECKS.yaml`; Bazel is only mono's outer test harness.

**Mono's optional, advanced configuration** (not defaults in the component or Boss bridge):

```toml
# merge-manager.toml
state_db = "/var/lib/merge-manager/merge-manager.db"
listen = "unix:/var/run/merge-manager/merge-manager.sock" # gRPC; same machine, same user

[repo]
slug = "spinyfin/mono"
landing_branch = "main-pending" # PRs are moved here to merge, and this is what gets tested
safe_branch = "main"            # fast-forwarded to each commit that passed every check
# For one branch only: landing_branch = "main" and no safe_branch. The safe commit is then recorded, not published.
scratch_dir = "/var/lib/merge-manager/scratch-mono"
watched_checks = [ # a commit is safe when all of these passed on it; add a check here to require it
  "buildkite/mono/bazel-build-test",
  "buildkite/mono/mac-app-build",
  "buildkite/mono/checks",
]
auto_merge_repairs = false # enable only after Entry 17's replay passes and policy is installed; runtime off-switch
merge_method = "squash"

[ci]
provider = "buildkite"
organization = "flunge"
pipeline = "mono"
checks = [
  { name = "buildkite/mono/bazel-build-test", kind = "step", step_key = "bazel-build-test" },
  { name = "buildkite/mono/mac-app-build", kind = "step", step_key = "mac-app-build" },
  { name = "buildkite/mono/checks", kind = "step", step_key = "checks" },
]
failure_presets = ["bazel", "checkleft", "rust", "xcode"] # optional, not inferred from repository name

# Optional: omit this entire entry for repositories without combined-tree checks.
[[pre_land_checks]]
name = "file-size"
command = ["/opt/checkleft", "run", "--check", "file/size", "--offline", "--pr-description-file", "/inputs/pr-description.txt", "--base-ref", "{landing_tip}", "--format", "json"]
fail_exit_codes = [1]
timeout_seconds = 10
image = "<operator-installed-image@sha256:digest>" # must be a real pinned image at startup

[repair_policy]
file = "/etc/merge-manager/mono-repair-policy.toml" # operator-reviewed lists described in Section 6

[verification]
batching = true                # false: start one build per landed commit
# build_branch = "main-pending" # unset by default; owner sets after pipeline verification
# build_branch_non_deploying = true # mandatory before any API-triggered build
# allow_build_branch_overlap = true # also mandatory once main-pending is the landing branch
max_batch = 8                  # most merges that may rest on one build
second_build_after_minutes = 10 # start a second build when the first has run this long
behind_alert_minutes = 60      # alert when a landed change has waited this long to be published
urgent_env = { MERGE_MANAGER_URGENT = "1" } # added to builds that check a fix; CI decides what it means

[github_app] # required with safe_branch; the only writer of both branches
app_id = 123456
private_key_file = "/var/lib/merge-manager/github-app.pem"

[fixer]
kind = "standalone" # deterministic lib/rust/merge_resolvers + optional bounded patch command
patch_command = ["claude", "-p", "--allowedTools", "Read,Edit,Grep,Glob"] # zero merge/push credentials

[reviewer]
kind = "command" # "none" | "command" | "external" (use "external" in Boss mode)
reviewer_id = "standalone-reviewer" # must differ from fixer identity
command = ["claude", "-p", "--allowedTools", "Read,Grep,Glob"] # read-only, zero merge/edit credentials
timeout_seconds = 300

[notifications]
webhook_url = "https://hooks.example.test/merge-manager" # or command = [...]
```

- **What a standalone operator installs, runs, and sees:**
  - Runs `merge-manager serve --config merge-manager.toml`.
  - Requests a merge via `merge-manager submit --pr 5400 --head <sha>`.
  - Releases a held repair with `merge-manager approve-repair --pr <repair-pr> --head <reviewed-sha>`, using the same configured endpoint and operator authentication as the other CLI commands. This works whether `auto_merge_repairs` is on or off (for exception holds, circuit-breaker trips, or when `[reviewer] kind = "none"`), with one branch or an App-protected safe branch. The approval is bound to the reviewed head; RPC failure is visible and never falls back to a direct GitHub merge.
  - Inspects health, landing progress, what has landed but is not yet on `main`, how far behind `main` is, and active incidents via `merge-manager status [--json]` and `merge-manager audit --since 7d`, plus a non-required `merge-manager/status` commit status on submitted PRs.
  - Pauses and resumes ordinary landings via `merge-manager pause-landing --reason "..."` and `merge-manager resume-landing`.

**One fixer setting.** The only selector is `kind` under `[fixer]`: `"standalone"` uses the configured standalone patch backend; `"external_disabled"` records incidents without dispatching a fixer; `"external"` dispatches through the connected external fixer (BossWorkerFixer in Boss mode). The parser accepts only these three values, requires the selector explicitly and rejects unknown selector keys/values. There is no second mode field or fallback to standalone. Mono ships with `[fixer] kind = "external_disabled"`; after Entry 15, the owner sets `[fixer] kind = "external"` in the same installed file. If that external fixer is unavailable, retain the incident and report the unavailable worker connection; do not select another backend. Both standalone TOML examples above intentionally select `"standalone"`. Configuration tests parse the shipped mono file with this parser and exercise that exact owner edit.

**Operator configuration in Boss mode.** The bridge reads `merge_manager_config_dir` (default `/etc/boss/merge-manager/repos.d`), a directory outside every checkout. Each explicitly installed TOML file names one repository; duplicate slugs, invalid files or an unreadable configured directory produce a visible error. An absent directory enrolls nothing. The bridge passes the absolute configuration path to the daemon; it never generates, rewrites or populates that file, and bundled examples are never auto-enrolled. The owner writes and reviews installed configuration; ordinary workers and PRs cannot change it. Owner-controlled permissions and the daemon's untrusted-command isolation protect the directory. Keep credentials in the existing credential store or separate protected files, not in the checked-in example.

Entry 12 delivers **`tools/boss/config/merge-manager/spinyfin-mono.toml`** as the ready-to-review mono starting configuration and installation instructions. It names `spinyfin/mono`, `main`, the three real Buildkite step mappings and optional diagnostic presets, `auto_merge_repairs = false`, `[fixer] kind = "external_disabled"`, `[reviewer] kind = "external"` (Boss `pr_review`, wired in Entry 23), the policy path below and `pre_land_checks = []`; it omits `safe_branch` and `verification.build_branch`. It supplies reviewed state/socket/scratch paths for the Boss host outside a checkout. The owner installs it as **`/etc/boss/merge-manager/repos.d/spinyfin-mono.toml`** after Entry 12 merges (Section 11 step 2a), so default-on watching really begins. After Entry 15 connects Boss workers, the owner changes that section to `[fixer] kind = "external"`; the bridge does not silently edit the file. After Entry 17's replay passes and Entry 23 is merged, the owner sets `auto_merge_repairs = true` (Section 11 step 4a). No selected checkleft work or container runtime on the Boss host is needed for this initial watching/repair configuration.

Entry 9 delivers **`tools/merge-manager/config/mono-repair-policy.toml`**, the explicit mono sensitive-path, test/assertion/symbol/weakening, and generated-path policy, with validator fixtures. The owner reviews it and installs it as **`/etc/merge-manager/mono-repair-policy.toml`** before setting `auto_merge_repairs = true` (Section 11 step 2b). The file is an explicit mono artifact, never an implicit component preset. Entry 12's starting configuration can report it missing while `auto_merge_repairs = false`; enabling `auto_merge_repairs = true` remains refused until it is installed and validated. Both files are reviewed deliverables in the implementation entries, not new runtime files shipped by this design PR.

#### 2. Better with Boss

When Boss connects over `merge-manager-protocol`, Boss supplies rich context and execution muscle through the exact same interface without changing Merge Manager's state machine:

- **PR purpose and review state (`ChangeContextProvider`):** Boss supplies each merged PR's `## Summary` intent, verified Boss AI-review state (`completed_clean` on exact `head_sha`), and durable owner PR vetoes. Without Boss, Merge Manager reads GitHub PR titles/bodies and GitHub's `reviewDecision`.
- **Full multi-file and test-verified repairs (`BossWorkerFixer`):** When a breakage needs multi-crate refactoring, a repository-limit module split, or repeated triggering-condition test reproduction (in mono, 20 Bazel runs) that exceeds `StandalonePatchFixer`, Boss leases a Cube workspace and runs one prioritized `main-repair` worker with full Bazel remote-cache access, reporting its branch name via `ReportRepairBranch` before the worker starts and the resulting PR via `ReportRepairProposal`.
- **Independent repair review (`BossRepairReviewer`):** Boss's existing `pr_review` pipeline (strictly separate execution and identity from the repair worker) inspects repair PRs briefed with the suspect PRs' diffs and descriptions, returning structured expectation-match confirmations via `ReportRepairReview` (requiring both `completed_clean` and `findings_count == 0`). Without Boss, standalone mode uses `[reviewer] kind = "command"`, or holds updated test expectations when `kind = "none"`.
- **Rich operator surfaces (`Notifier` & status stream):** Boss projects Merge Manager's snapshots onto Kanban cards, `ContentViewChrome`'s `main-ci-pill`, `EngineHealthBanner`, foreground macOS notifications, `CoordinatorChat`, and a non-blocking post-merge feed for auto-merged repairs.

#### 3. Six small interfaces for what varies

Defined in `tools/merge-manager/core/src/ports.rs` with plain serializable structs and only the concrete implementations needed today:

1. **`CodeHost`** _(shipped: `GithubCodeHost`)_ — Two-stage GraphQL `main` history + `rateLimit` probe, PR metadata/files/diff fetch, scratch-repo fetch + `git merge-tree`, changing and restoring a PR's base, head-bound `enqueuePullRequest(expectedHeadOid)` / synchronous `mergePullRequest(expectedHeadOid)` / `dequeuePullRequest`, fast-forward-only update of the safe branch with a read-back, the `merge-manager/verified` status and urgent marker refs, reading and closing linked issues, and PR creation for standalone fixers.
2. **`CiProvider`** _(shipped: `BuildkiteCiProvider`)_ — Structured build/job metadata, cleaned 5,000-line log tail, `retry_job`, `trigger_build(commit_sha, branch, urgent, verification_base_sha)` for batch and search builds, `cancel_build` (only for builds Merge Manager started), the environment each job ran in as a plain label, structured test observations and an optional `TestInputWitness` from CI artifacts. Each witness carries producer/schema version, commit, check, test identity, known environment, configuration/input identity and fresh-versus-cached status. The core compares plain data; only the adapter knows the build tool. Buildkite can ingest the same versioned JSON artifact from npm/JUnit or Bazel producers.
3. **`Fixer`** _(shipped: `StandalonePatchFixer` and `BossWorkerFixer` via the `WatchEvents` stream)_ — Accepts an immutable `RepairBrief` (`kind`, `base_sha`, `failing_sha`, failing checks/logs, ranked suspect commits with diffs/purposes, earlier failed attempts, attempt profile (`standard` or `strongest`), `urgent`, operator-configured forbidden patterns and proof command). It reports the branch it will push to before its first push, and later a `RepairProposal { pr_number, pr_url, head_sha }` (or `FixerOutcome::Blocked { evidence }`). **A fixer holds zero merge authority; plain code in `merge-manager-core` validates and lands every proposal.**
4. **`RepairReviewer`** _(shipped: `StandaloneCommandReviewer`, `BossRepairReviewer` via `WatchEvents`, or unconfigured `None`)_ — Accepts a read-only `RepairReviewRequest` (`head_sha`, repair diff, suspect PR diffs and descriptions, changed assertion hunks, `fixer_id`) and returns a structured `RepairReviewVerdict` (`reviewer_id`, `head_sha`, `policy_version`, `verdict`, `confirmed_expectation_matches`, `findings`). Holds zero merge or edit credentials. Its verdict is evidence; plain code checks presence, independence (`reviewer_id != fixer_id`), cleanliness, exact head, and hunk coverage, and decides what lands.
5. **`ChangeContextProvider`** _(shipped: `GithubFallbackContext` and Boss-supplied context snapshots)_ — Supplies PR purpose summary, exact-head review status, and human vetoes.
6. **`Notifier`** _(shipped: `WebhookOrCommandNotifier` and Boss event-stream notifier)_ — Emits structured transitions (`Landed`, `Published`, `LandingRed`, `RepairHeld`, `RepairAutoMerged`, `VerificationBehind`, `Escalated`, `CircuitBreakerTripped`, `LandingPaused`, `LandingResumed`, `LandingRecovered`).

#### 4. State ownership and source-of-truth boundaries

Merge Manager owns `merge-manager.db` (SQLite WAL: `repo_watch_state`, `in_flight_commits`, `commit_gate_verdicts`, `landing_requests`, `landing_base_changes`, `publications`, `landing_incidents`, `repair_attempts`, `repair_reviews`, `flake_observations`, `idempotency_keys`, `event_outbox`). Merge Manager never opens Boss's `state.db`, and Boss never opens `merge-manager.db`. `landing_base_changes` holds what is needed to undo or finish a base change after a crash, and `publications` holds each attempt to move `main` with the builds that justified it ([Section 8](#8-landing-on-main-pending-and-publishing-main)).

| Fact / lifecycle record                                                                                                                                  | Authoritative source of truth                                       | How the other side interacts                                                                                                                                                                                                                                                                                                                                |
| -------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Human standing merge intent (`merge_intents`) & Boss pre-merge AI review verdict                                                                         | **Boss (`state.db`)** (in Boss mode; CLI/GitHub in standalone mode) | Once Boss's review and approval gates pass on `head_sha`, Boss calls idempotent `SubmitLanding { repo, pr, approved_head_sha, review_clean_head_sha, pr_summary }`. A `main-repair:` PR has no standing intent: a Merge click sends `ApproveHeldRepair` instead (Section 7).                                                                                |
| Pre-land conflict / configured-command verdict, landing serialization, queue entry, the change of base, and the landed receipt                           | **Merge Manager (`merge-manager.db`)**                              | Boss subscribes to `WatchEvents(after_seq)` / `GetLandingState` to render card badges (`Pre-land conflict`, `Queued`, `Landed, not yet on main`) and retire `merge_intents` on landing or definitive refusal. Landing completes nothing in Boss.                                                                                                            |
| Publication: which commits `main` was moved to, on what evidence, and which PRs each move published                                                      | **Merge Manager (`merge-manager.db`)**                              | For a PR merged into `main-pending`, Boss acts on the `Published` event: it completes the work item, releases dependents, starts reviews that need the merged code and lets releases start. Merge Manager closes the linked issues. For a PR merged into the default branch, in any repository, Boss's own merge detection does this without Merge Manager. |
| `main` check verdicts, the safe commit (`last_green_sha`), active `main` incidents, `landing_red_checks`, and the landing pause                          | **Merge Manager (`merge-manager.db`)**                              | Boss reads `GetLandingHealth` (including `last_green_sha`) to arm `ci_main_red_waits` (`mono#4880`) and render UI chrome, and sends `PauseLanding` / `ResumeLanding` when a person asks for it.                                                                                                                                                             |
| Repair attempt count, independent review evidence, validator/hold verdict, `auto_merge_repairs` / circuit-breaker state, and repair auto-merge execution | **Merge Manager (`merge-manager.db`)**                              | In Boss mode, Boss executes the worker chore for a `RepairRequest` and runs separate `pr_review` for `RepairReviewRequest`, reporting `(pr_url, head_sha)` and `ReportRepairReview`; Merge Manager's deterministic validator decides whether to retry, hold, or land and notifies afterwards.                                                               |

#### 5. One-way dependencies and build isolation

- The optional-command runner is its own small `tools/merge-manager/pre-land-checks` crate, built in Entry 21 on `lib/rust/process_runner`, with no Boss, checkleft or CI dependency. It joins the same forward boundary checks.
- `tools/merge-manager/protocol`, `tools/merge-manager/core`, and `tools/merge-manager/cli` import **zero** crates under `tools/boss/`. Pure git/lockfile/keep-both conflict resolvers currently in `tools/boss/engine/deterministic-resolvers` (19 `src/**/*.rs` files, ~6,586 lines; `examples/keep_both_replay.rs` stays in `tools/boss/engine/deterministic-resolvers`) move verbatim into `lib/rust/merge_resolvers` (with `boss-deterministic-resolvers` converted into a thin re-export wrapper so zero sources compile from the old package and zero Boss callers change). Its two `tools/boss` dependencies are cleanly decoupled, the command runner in its own entry first:
  - `ConflictedFile` moves to a tiny zero-bloat `lib/rust/conflict_types` crate (re-exported by `boss-conflict-diagnosis`, avoiding pulling `globset`/`toml`/`git_utils` into `boss-conflict-diagnosis`).
  - Generic async `CommandOutput`, `CommandRunner`, and `RealCommandRunner` move into `lib/rust/process_runner` (`src/async_runner.rs`, re-exported by `boss-command-runner`), with the process-configuration, locale and output helpers made public there. `BossEnvStrippingRunner`, `BOSS_*` filtering and `CancelGuard` stay in `boss-command-runner`. `RealCommandRunner::without_boss_env()` is an inherent method (`tools/boss/command-runner/src/lib.rs:172`) returning a Boss type, so the moved struct cannot carry it: it is removed, and its callers in `tools/boss/tmux/src/lib.rs` and `tools/boss/tmux/src/tests.rs` construct `BossEnvStrippingRunner` directly. Boss env-stripping and tmux semantics stay out of `lib/rust/`.
    This avoids the dependency leak seen in `tools/cube/Cargo.toml:9` (`boss-pr-template`).
- Inside Boss, a thin bridge crate `tools/boss/engine/merge-manager-bridge` takes **only** `tools/merge-manager/protocol` from the component (never `merge-manager-core`). Editing `merge-manager-core` therefore reruns **no** engine compile or link action (`engine_lib`, the app library, `boss-engine`, `bossctl`) and no Swift compile, and editing `tools/boss/engine/**` reruns no `merge-manager` compile or link action. The guarantee covers compile and link actions only, not the set of targets a build produces: `:engine`'s runfiles and Boss.app packaging include the `merge-manager` binary, so after a core edit, building either one rebuilds `merge-manager`, and whatever consumes those runfiles or that package reruns. Two Bazel boundary tests enforce both directions in CI:
  - **Forward fence:** no input of any shipped component target (the `merge-manager` binary, `merge-manager-protocol`, `merge-manager-core`, `merge-manager-pre-land-checks`, `lib/rust/merge_resolvers`) is under `//tools/boss/...`.
  - **Reverse fence (compile and link inputs only):** no compile or link input of `//tools/boss/engine/core:engine`, `:engine_lib`, `//tools/boss/engine/app:app` (all added in Entry 3) or `merge-manager-bridge` (added in Entry 12 when that crate is created) is under `//tools/merge-manager/core/...`. It is deliberately not a plain `deps()` query, which also follows `data`: `:engine` carries the `merge-manager` binary as runfiles `data` (below), and that binary links `merge-manager-core`. Like `credential_compile_boundary_test`, it walks only the compile attributes of a `genquery` graph with the shared `tools/boss/engine/compile-query-graph/compile_query_graph.py`, which never follows `data`, and a positive control checks that the walk from the `merge-manager` binary does reach `merge-manager-core`.

#### 6. Placement-agnostic contract, lessons from `cube` and `checkleft`, and first placement

**Lessons from existing separations in `spinyfin/mono`:**

- **`checkleft` (`tools/checkleft/`):** Succeeded at strict dependency isolation (zero `tools/boss` dependencies, standalone release binary, identical local and CI behavior). Its limitation is stateless one-shot CLI stdout/exit-code communication. Current `main.rs` distinguishes unavailable inputs and typed GitHub timeouts with exit `3`, but generic runtime errors still share exit `1` with findings. The existing `ci-log-reader/src/transient.rs` recognizes legacy output signatures; the selected offline command needs its own unambiguous result contract, not a Merge Manager parser for checkleft output.
- **`cube` (`tools/cube/`):** Succeeded at separate SQLite ownership (`cube.db` vs `state.db`) and remote-capable JSON transport (`CubeJsonTransport` in `tools/boss/engine/host-execution/src/cube.rs` runs identically locally and over SSH). Three things caused friction: (1) a `boss-pr-template` crate dependency leaked into `tools/cube/Cargo.toml:9`; (2) spawning a cold CLI process per call required 30–90s timeout wrappers, flock contention handling, and orphan lease reapers in Boss; and (3) `tools/cube/src/app/workspace_local_rebase.rs:33` had to shell _back_ into `$BOSS_BIN engine conflicts resolve-rebase` via environment variables.

**The contract is gRPC, whatever the listen address:**

- **One Protobuf contract.** `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto` (package `merge_manager.v1`) defines one `MergeManagerService`. Rust code is generated during the build by the shared `//third_party/prost:prost_toolchain` and never checked in, as in `tools/boss/protocol-spoke` and `tools/capture-service/protocol`. Messages carry plain data only: never shared memory, DB handles or local file paths, and Merge Manager never shells back into `$BOSS_BIN`.
- **Boss always makes the connection.** Every RPC is a single request and response, except `WatchEvents(after_seq)`, which streams events to the caller. Repair requests, review requests, context requests and notifications reach Boss on that stream, and Boss answers with ordinary calls such as `ReportRepairBranch`, `ReportRepairProposal`, and `ReportRepairReview`. Merge Manager never needs an address for Boss.
- **Every call is safe to retry.** Each mutation carries an `idempotency_key`. Repeating a request returns the original result; reusing its key with different content returns `ALREADY_EXISTS`. Callers set a deadline on every single-response call, retry `UNAVAILABLE` and `DEADLINE_EXCEEDED` with the same key, and resume `WatchEvents` from the last `event_seq` they stored. These rules hold even when both sides are on one machine.
- **Landed and published are different facts.** `GetLandingState` returns separate `landed` and `published` receipts, and the stream carries a separate event for each. A `Landed` event names the PR, the approved head, `landed_commit_sha`, the branch it is on and the PR's original base. A `Published` event names the old and new `main` commits, the builds that justified the move and every PR it contains. When no `safe_branch` is set, a landing is also its own publication and both events are sent together, so a client that only reads this stream has one rule in either setup: complete work on `Published`, never on `Landed`. Boss does not need the events in that case, because it detects merges into the default branch itself ([when Boss completes work](#when-boss-completes-work)). Each PR gets one event of each kind, even when a retry or a restart repeats the work behind it.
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
  - _Upgrade & version mismatch:_ On connect, `Hello` agrees a wire version and a set of named features, and reports the running binary's build ID. As in the spoke protocol, the wire version stays 1 across additive releases and a build ID never decides compatibility. The bridge uses the build ID only to replace the bundled daemon: when it differs from the bundled binary's, `merge-manager-bridge` sends `GracefulShutdown` (which drains the active landing within its configured command and RPC deadlines and exits) and launches the bundled one. If the two sides share no wire version (e.g., an external daemon from another branch), `Hello` returns a readable rejection, the client refuses mutations, and Boss raises a clear `merge_manager_version_mismatch` `EngineHealthIssue`.
  - _Credentials:_ Until the switch, the daemon uses the host's `gh` and `bk` logins for GitHub status/merge calls and Buildkite reads/retries. From the switch on, everything it writes to GitHub uses its own GitHub App, because branch rules must be able to tell Merge Manager from a person using the same account. The App's key is readable by the daemon only. Fixers never receive it, or any merge authority.

#### 7. One owner per decision and safe transition

Ownership switches **independently** for watching/repair generation (`merge_manager_watching_enabled`, **default `true`**) and PR landing (`merge_manager_landing_enabled`, **default `false`**) so an explicitly configured repository starts watching its landing branch, recording the safe commit, and proposing repairs without moving every PR merge onto new code on day one. The bridge starts a daemon only for a repository with an explicit operator configuration; flags alone do not enroll any repository. It supplies no mono slug, branch, check, pipeline or policy defaults. Landing on `main-pending` and publishing `main` come with full cutover, and only once the owner has done the steps in [Section 11](#11-what-must-be-ready-before-the-switch):

| Decision / behavior                                                                      | Legacy owner (`landing = false, watching = false`)                      | Intermediate state (`watching = true, landing = false`, default)                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | Full cutover (`watching = true, landing = true`)                                                                                                                                                                    |
| ---------------------------------------------------------------------------------------- | ----------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Standing human merge approval & pre-merge AI review                                      | Boss Engine (`merge_intents`, `pr_review`)                              | **Boss Engine**                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | **Stays in Boss Engine** (calls `SubmitLanding` once ready; calls `CancelLanding` on withdrawal/park/veto).                                                                                                         |
| Pre-land conflict check, mechanical resolvers at merge time, & GitHub queue/direct merge | Boss Engine (`merge_when_ready`, `conflict_ladder`, `merge_queue`)      | **Boss Engine** (legacy paths keep handling ordinary PR landings and conflicts unchanged)                                                                                                                                                                                                                                                                                                                                                                                                                                             | **Moves to Merge Manager**; unresolvable hunks (`NeedsConflictFix`) route to the existing conflict flow; `NeedsPreLandFix { check, output }` uses the configured routing (mono maps `file-size` to split revision). |
| `main` polling, batch builds, the safe commit & `main` infra job retries                 | Partial reactive probe in Boss (`CommandMainCiProbe`)                   | **Merge Manager** (`watcher.rs`; Boss does not call `CommandMainCiProbe` or double-retry `main`)                                                                                                                                                                                                                                                                                                                                                                                                                                      | **Merge Manager** (`watcher.rs`).                                                                                                                                                                                   |
| Moving `main`, and treating work as complete                                             | GitHub's merge queue moves `main`; Boss completes work when a PR merges | **Unchanged:** Boss detects the merge into `main` itself, and that counts as both landed and published                                                                                                                                                                                                                                                                                                                                                                                                                                | With no safe branch: unchanged. With one: **Merge Manager** moves `main` to verified commits, and **Boss** completes work on `Published`, not on the merge.                                                         |
| Holding open PRs whose only failing check is red on `main` (`mono#4880`)                 | Boss Engine (`ci_main_red`)                                             | **Split cleanly:** Merge Manager owns `landing_red_checks`; Boss `ci_main_red` consumes it to hold/wake Kanban PR cards                                                                                                                                                                                                                                                                                                                                                                                                               | **Same clean split.**                                                                                                                                                                                               |
| Per-PR `ci_watch` remediation for failures **not** red on `main`                         | Boss Engine (`ci_watch`)                                                | **Stays in Boss Engine** unchanged                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    | **Stays in Boss Engine** unchanged.                                                                                                                                                                                 |
| `main` breakage & flake repair lifecycle and repair auto-merge                           | None today (manual filing & manual Merge click)                         | **Merge Manager** owns incident/attempt/review-evidence/validator state (`auto_merge_repairs = false` until Entry 17's replay passes, then click-free for qualifying repairs); **Boss** runs `BossWorkerFixer` and `BossRepairReviewer` (`[fixer] kind = "external_disabled"` between Entry 12 and Entry 15 so `StandalonePatchFixer` never starts on `spinyfin/mono`)                                                                                                                                                                | **Merge Manager** owns incident/attempt/review-evidence/validator/merge state; **Boss** executes worker chores via `BossWorkerFixer` and independent review via `BossRepairReviewer`.                               |
| **Repair PRs (`created_via` starts with `"main-repair:"`)**                              | N/A                                                                     | **Single owner per concern, regardless of `merge_manager_landing_enabled`:** conflicts → **Merge Manager** (`merge_resolvers` / re-brief); CI failures → **Merge Manager** (3-attempt budget; Boss `ci_watch` stands down); AI review → **Boss `pr_review`** (feeds `ChangeContextProvider`); landing → **Merge Manager**: automatically when `main_auto_merge_repairs = true`, and on a human Merge click forwarded as `ApproveHeldRepair` (Boss's automated `merge_when_ready`, `merge_waiting` and `merge_queue` paths stand down) | **Same ownership** (Merge Manager owns conflicts, CI failures, and exact-head landing; Boss `pr_review` owns AI review findings).                                                                                   |

- **Zero double-action during transition (exact legacy stand-down sites):**
  - When `merge_manager_watching_enabled = true`, `tools/boss/engine/merge-poller/src/ci_main_red.rs`, `tools/boss/engine/merge-poller/src/pass.rs:605`, and `tools/boss/engine/completion/src/run_done_declaration.rs:1033` read `landing_red_checks` from Merge Manager instead of calling `CommandMainCiProbe`, and Boss never retries `main` Buildkite jobs. Between Entry 12 and Entry 15, `merge-manager-bridge` launches the daemon with `[fixer] kind = "external_disabled"` so red `main` records incidents and feeds `ci_main_red_waits` without starting `StandalonePatchFixer` on `spinyfin/mono`.
  - **Automated repair-PR stand-down (Entry 15, while `merge_manager_watching_enabled` is on, regardless of `merge_manager_landing_enabled`):** No automated Boss path acts on a `created_via = "main-repair:"` PR: not `try_defer_for_active_main_red` (`tools/boss/engine/merge-poller/src/ci_main_red.rs:315`, called from `ci_watch.rs:675`), `ci_watch::on_ci_failure_detected` (`tools/boss/engine/merge-poller/src/ci_watch.rs:361`), `conflict_watch`, `merge_when_ready`'s automatic resumption, `merge_waiting`, or `merge_queue` — so a repair PR never waits on the red `main` gate it exists to fix, never has two fixers racing on its conflicts or CI failures, and never races Boss's lander when `main_auto_merge_repairs = true` while `merge_manager_landing_enabled = false`. Boss `pr_review` still reviews the repair PR and supplies its verdict through `ChangeContextProvider`. With watching off nothing else owns an open repair PR, so the stand-down lifts and it is handled like any other PR; only the `waiting_main_ci` exemption stays, because a repair PR must never wait for the breakage it fixes.
  - **Human Merge click on a held repair PR (Entries 9 and 15):** For the exception holds in [Section 6](#6-automatic-repair-landing-wrong-fix-safeguards-and-human-holds) (deleted/weakened tests or checks, sensitive files, unreviewed or rejected expectation updates, exhausted attempts, or while `auto_merge_repairs = false` or the 7-day circuit breaker is tripped), a repair PR lands only because a person says so, and Boss's Merge button remains the way to say it. While watching is on, `handle_merge_when_ready` (`tools/boss/engine/app/src/app/review.rs`) applies its existing refusals and open-revision confirmation, then hands a `main-repair:` PR to `merge-manager-bridge` instead of any legacy conflict, CI, arming or queue path. The bridge sends `ApproveHeldRepair { repo, pr, approved_head_sha }` with an idempotency key, where `approved_head_sha` is the head Merge Manager last reported for that repair (`RepairHeld` or `Escalated`), so no Boss request field is added. Boss records no standing merge request, so `merge_waiting` never resumes it. Then:
    - Merge Manager refuses the approval if the PR head has moved, and reports the new head once it has validated it.
    - The approval overrides `auto_merge_repairs = false`, reviewer/expectation holds, sensitive-file/weakening/validator holds and, as Boss's Merge button does today, a missing or unclean AI review, each recorded as an override. It never overrides the required checks or a merge conflict, and it does not depend on `main_auto_merge_repairs`.
    - Merge Manager stores the approval in `merge-manager.db` and owns what follows: it lands head-bound as soon as the required checks pass. A failed check or a queue ejection drops the approval, returns the PR to held and notifies, so another click is needed. Any head change, including Merge Manager's own conflict resolution, also drops it.
    - If the daemon is unreachable, the click fails with a visible error and does not fall back to a legacy merge.
    - Standalone, the operator runs `merge-manager approve-repair --pr <repair-pr> --head <reviewed-sha>`. Entry 9 wires this to the same idempotent `ApproveHeldRepair` RPC and stored approval lifecycle. Merge Manager lands with its configured identity and waits for landing-branch confirmation, then publishes when a safe branch is configured. There is no human-write exception to App-only branch rules. Stale heads, failed checks, queue ejection and unreachable daemon remain visible failures, with no direct GitHub-merge fallback.
  - Before flipping `merge_manager_landing_enabled` from `false` to `true` for a repository, `merge-manager-bridge` waits for any active `conflict_resolutions` or `disarm_drain` row on a PR to settle. While `true`, every legacy landing/conflict path checks `!merge_manager_landing_enabled` at entry and stands down for ordinary PRs too: `tools/boss/engine/core/src/merge_when_ready.rs` (`disarm_stopped_merge`, `resume_after_conflict`), `merge_waiting.rs` (`resume_waiting_merge`), `conflict_watch.rs` (`resolve_conflict`, `on_conflict_detected`, `on_conflict_detected_with`, `resume_owed_resolution`), `conflict_ladder.rs` (`try_mechanical_rungs`), `merge_poller_adapters.rs`, `merge_intent.rs`, `tools/boss/engine/merge-poller/src/pass.rs`, `sweep.rs`, and `merge_queue.rs`.
  - When Merge Manager returns `PreLandOutcome::NeedsConflictFix`, the bridge invokes Boss's existing conflict flow; for `NeedsPreLandFix { check, output }`, an operator-configured mapping selects mono's split flow for `file-size` and otherwise supplies a general repair brief through `conflict_remediation` (reusing existing conflict resolution rather than dropping it when legacy polling stands down). Flipping `merge_manager_landing_enabled` back to `false` calls `WithdrawAllActiveQueueSubmissions` (for `SubmitLanding` requests; repair PRs follow their own switches) and restores legacy engine ownership, as long as no safe branch is set. Once `safe_branch` is set, the old path would merge straight to `main` without the checks, so turning landing off stops all landings instead. What has already landed is still tested, repaired and published. Going back to the merge queue is a deliberate owner step ([Section 11](#11-what-must-be-ready-before-the-switch)), and GitHub's rule on `main` refuses a merge from anyone else in the meantime.
- **Reusable pattern & cost for future Boss splits:** gRPC with Protobuf is the first choice between decoupled Boss components; use something else only for a specific reason stated in that component's design. Where a component listens is a separate choice: a Unix socket when both sides share a machine and user, TCP with mutual TLS otherwise. The steps are _(1) a versioned Protobuf contract crate that depends on neither side, with idempotency keys, an `event_seq` stream and `proto/breaking` turned on -> (2) engine-free core crate with its own SQLite DB and <=5 domain ports, sharing low-level utilities only via `lib/rust/` -> (3) a separate process with a configurable listen address + one contract test suite run in-memory and across processes + forward & reverse Bazel compile-input boundary tests -> (4) split watching/landing cutover switches fencing legacy paths._ Upfront cost is **~4 PRs** (the gRPC contract, the component skeleton with its contract suite, and two mechanical extractions: the command runner into `lib/rust/process_runner`, then `lib/rust/merge_resolvers`), eliminating cross-crate rebuilds and `state.db` lock contention permanently. The contract PR is ~800 lines including its tests and README; the code generation and the breaking-change check already exist.

---

### Operational design: watching, batching, classifying, repairing, and landing

#### 1. Watching `main`, configured checks, catch-up, and API call budget

**Invariant:** _A commit is safe if and only if every configured check has a terminal `SUCCESS` on that exact commit (`SKIPPED` and `NEUTRAL` never count)._ Cancelled, skipped or blocked builds/jobs are no result: do not classify them as failures, open repair incidents for them or overwrite an earlier pass. The safe commit is the newest such commit, and everything it contains is verified along with it.

- **The checks are settings.** `watched_checks` selects names in `[ci].checks`, each mapped to a whole build or named step in the configured Buildkite organization/pipeline. `pr_checks` defaults to this same set. Merge Manager attaches no meaning to the names. `spinyfin/mono` lists its three required checks today. Adding one later means adding a line to the settings; no code changes.
- **Where a check ran is plain data.** The CI provider reports a stable environment identity with every result, and Merge Manager only compares identities for equality. Results are stored per commit, check and environment. The provider derives the identity from its execution metadata; Merge Manager does not parse platform names or select agents. A missing identity is unknown, never evidence of a match with another unknown. [Section 3](#3-four-way-deterministic-failure-classification) covers checks that move between environments.
- **Any build counts.** A complete result belongs to its commit and check, whoever started the build: Merge Manager, a push, a schedule or a person. The core imposes no selection-range width or metadata requirement. A red push followed by a complete green push advances the safe commit even with `build_branch` unset, including in repositories with no range metadata. Mono's selective CI reporter/adapter alone marks evidence incomplete when an omitted isolation test missed relevant inputs in uncovered history; a passing isolation run or an unrelated uncovered interval is sufficient. Such a diagnostic is incomplete CI evidence, not a terminal `SUCCESS` withheld by a separate core rule. Merge Manager reads results from builds and their jobs, never from the newest status shown on the commit, because a later build can overwrite it ([Section 9](#9-avoiding-duplicate-builds-and-overwritten-results)).
- **Both branches are watched.** The landing branch is where faults are found and repaired. The safe branch is read in the same query, to confirm that it is where Merge Manager last put it and to notice a check that fails on an already published commit, for example in a scheduled run. Such a failure opens an incident on the landing branch, where the fix has to land; `main` is not moved back.
- **Two-stage polling, cursor catch-up beyond 20 commits, and `in_flight_commits` tracking (60s cadence, throttled when `rateLimit.remaining` drops below low-water):**
  - _Idle & terminal:_ 1-point GraphQL query for both branch tips + `rateLimit` = **60 pts/hr (1.2% of the 5,000 pt/hr personal-token limit)** and **0 `bk` calls**.
  - _Advancing, in-flight, or red (newest 20 commits):_ One 20-commit GraphQL rollup query (`history(first: 20)`, `contexts(first: 30)` with `pageInfo.hasNextPage` truncation guard + `rateLimit`, ~6 pts/call) = **~360 pts/hr (7.2% of quota)**, replacing `ci_main_red`'s duplicate query.
  - _Startup & burst catch-up past 20 commits:_ `merge-manager.db` persists `last_observed_tip_sha`. Whenever neither `last_observed_tip_sha` nor `last_green_sha` appears in the newest-20 window (e.g., after an overnight outage or >20-commit burst), the watcher paginates backward via `history(first: 50, after: $endCursor)` (capped at 10 pages = 500 commits per cycle; **~15–30 GraphQL pts** for a 100-commit catch-up, ~0.6% of hourly quota). If still truncated after 10 pages, it emits a truncation escalation instead of silently dropping missed history.
  - _Unfinished builds leaving the newest-20 window:_ `merge-manager.db` persists every commit with a started build in `in_flight_commits`, regardless of age, until each configured check reaches a terminal state. Older ones are polled via batched GraphQL aliases (`c0: object(oid: "...") { ... on Commit { statusCheckRollup { contexts(first: 30) { ... } } } }`, **~2 pts per 20 commits**), so slow or queued builds are never orphaned. Landed commits without a build of their own are not in flight; they wait for a later build that contains them.
  - _On a newly failed `(commit, check)` (persisted once in `merge-manager.db`):_ **2–3 `bk` calls** (`build view`, `job log`, and `flaky-tests.json` artifact when present) plus **<= 10 GitHub REST PR/compare lookups** across `(last_green_sha..=failing_sha]` (plus 1 `flaky-tests.json` artifact fetch per passing `main` build in Phase 2, about 40–80 on a 120-merge day, skipped when Buildkite metadata carries no `FLAKY` annotation).
  - _Starting builds:_ one `bk` call per build, 73–81 on the busy day above.
- **Fast merges and restarts:** For each check, a pass on a newer commit than the failure, in the same environment, proves that the check has recovered. A failure is classified as soon as it is reported, without waiting for newer builds to finish. Startup reconciles through the cursor pagination above and through the list of builds already running, so a restart never starts a second build for the same commit.

#### 2. Testing landed changes in batches

**Landing at the same time.** Ready PRs land one at a time per repository, first ready first, with repair PRs at the front. Every PR passes the standalone admission rules (exact-head `pr_checks`, no outstanding change request, accepted base), then `git merge-tree` and optional configured commands against the exact previous landing tip. A conflict or listed optional-check exit sends only that PR back; a known breakage does not block other ready PRs. Changed heads invalidate the verdict. If the landing tip moves, repeat the checks on the new tip, up to the configured limit. The previous 20–50-second ten-PR estimate describes merge/API work with no optional-command overhead; add each command's measured duration, or deadline if it is unavailable, for each PR. Nothing promises a full checkleft run or ten timed-out commands within that estimate.

**When a build starts.** When something has landed since the last build began and a slot is free, Merge Manager starts a build. Nothing waits for a batch to fill, so a quiet hour gives one build per merge and batches only grow while builds are busy. If the commit already has an active build or a complete result, for example one a push started, Merge Manager uses it. A cancelled/skipped build is no result and does not permanently mark the commit built: a later push build or the next eligible configured verification build must cover it. It never starts a code repair merely because a build was cancelled.

**Verification slots: at most two.** A second slot opens only when the first build has been running for 10 minutes and something new has landed. Ten minutes is about 1.5× the 6.7-minute median, so a typical build stays alone and only the slow tail overlaps. If the newer build passes first, it covers the older commit too, and the older build is cancelled, provided Merge Manager started it.

**Which commit a free slot builds.** Let _last_ be the newest commit that already has a build (in flight or finished), and _pending_ the landings after it.

1. If `pending` is at most 8, build the newest of them.
2. If `pending` is more than 8, build the 8th after _last_ first. The newest waits for the next free slot, which then covers only the remainder (at most 8). Landing is never delayed; only the start of a verification build is.

That keeps every in-flight build as the only evidence for at most 8 merges, so a failure has at most 8 suspects. Two slots are always enough.

**Batch size: at most 8 merges.** In the replayed busy day the average batch is 2.4–3.0 merges, and 90% hold no more than 6–8. That fits the measured rate: about 2.6 merges arrive in 15 minutes and 6.3 in an hour, and a build takes 6.7 minutes at the median and 26 at the 90th percentile. Eight is also small enough to search quickly: two builds at a time can narrow up to nine suspects to one in two rounds. Today's queue groups at most 5 and waits up to 5 minutes to fill; 8 is larger because there is no fill wait, and the bound exists only so a failed batch stays searchable.

**Ten PRs ready together (mono model, excluding optional-command overhead).**

| When they arrive                               | Time for the tenth to land | What verification does                                                                                                                                      | Time from the tenth landing until a build of it starts       |
| ---------------------------------------------- | -------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| No verification build running                  | 20–50 s                    | A build of the 8th starts at once. The 10th starts when that build finishes or has run for 10 minutes, whichever is first                                   | About 7 min at the median, never more than 10 min            |
| One build already running, younger than 10 min | 20–50 s                    | They wait. The 8th starts when the running build finishes or reaches 10 minutes, whichever is first. The 10th starts in the next slot that opens after that | Up to about 14 min at the median (two 7-min builds in a row) |
| One build already running, older than 10 min   | 20–50 s                    | The second slot is already open, so the 8th starts at once. The 10th starts when either build finishes                                                      | About 7 min at the median                                    |

On a quiet stretch the same ten would each have started their own build. Here they cost two builds.

**When a batch fails.** Suspects are the changes between the last commit where the failing test or target passed and the commit that failed.

1. **Confirm it.** A compile or lint failure needs no second look. A failed test is rerun on the same commit. A fresh pass from the same check and environment, with matching configuration and inputs as required by Section 3, proves a flake. The flake is recorded for [Section 5](#5-repairing-a-flake-phase-2-building-on-mono4088); the commit becomes safe only when every configured check has passed on it.
2. **Start the fix at once**, with the full list of suspects. Repair does not wait for the search.
3. **Search alongside it**, with up to two builds at a time. If one suspect changed the failing files or target, Merge Manager builds that commit and the one before it. A fail and a pass settle it in one round. Otherwise the two builds split the suspects into thirds, so 8 suspects take two rounds. The answer goes to the fixer, and the search stops early once a fix has been verified. Search builds run in addition to batch builds, so at most four pipeline runs are in flight. They run at the same priority as other `main-pending` builds ([Section 10](#10-build-priority-for-fixes)); four verification runs is in the range of a busy queue hour today.
4. **Publish the good changes.** Search builds run every configured check, so each one that passes moves the safe commit, and with it `main`, forward to just before the fault.

A failure that already belongs to an open incident is not rerun or searched again when it shows up in later batches. Search results are comparable only for the same check and known environment identity. A later pass proves a flake only with Section 3's matching configuration and test-input evidence; a pass after the inputs changed may instead show a fix. A pass from another environment does not narrow the suspects, stop the search as a flake, or resolve the incident. If comparable evidence is unavailable within the bounded search, the repair continues with that uncertainty in its brief.

**Two faults in one batch.** Every failure has a signature: the check, the test or target, and the error. Two different signatures in the same build open two incidents immediately, each with its own suspects and repair. If the search later shows they began at the same commit, they join into one repair from there. At most two repairs run at once; others wait, oldest first. A flake (rerun passed) never opens a second breakage repair.

**While a fix is under way, PRs keep landing.** A known breakage never holds up a PR whose own checks pass. A PR that was rebased onto the broken tip may fail its own required checks; it waits for the repair, as `mono#4880` already arranges. After the switch this is rare, because PR branches start from `main`, which does not have the breakage; a PR based on good `main` that fails the same check name for its own reasons is not held behind the `main-pending` repair and starts an ordinary CI fix. Verification builds continue under the same slot rules, which raises three questions:

- _How is a later fault found while an earlier one is still failing?_ A failure with a new signature opens a new incident. Its suspects are only the changes since that test or target last passed, not everything since the safe commit. One case stays hidden: `bazel-build-test` stops before running tests when anything fails to compile. The repair's own build is the first to get past that point. If it shows another failure, the same repair takes that on too, because neither could land without the other.
- _How is a fix verified while new changes keep arriving?_ The repair starts from the newest commit where its fault is the only known one, so its own checks can pass. If there is no such commit, it builds on the earlier repair and lands after it. Before landing it gets the same check against the current tip as any other PR. It is confirmed when a build containing it passes the failing check or target in the same known environment, even if that build fails for some other reason; absence of its signature because the target never ran is not confirmation.
- _How does the safe commit catch up?_ The first build that passes everything moves the safe commit, and `main`, straight there. The commits in between are not tested one by one.

**In other repositories.** Use the universal non-deploying `build_branch` requirement and startup checks in the standalone setup. API-triggered builds of old search commits must never deploy old code, regardless of branch name or CI tool. Unset means observation only, with a visible diagnostic if the repository builds PRs but never its landing branch. If CI builds every push as well, Merge Manager reads those results and batching saves nothing. Warn about provider cancel/skip settings; do not assume mono's settings apply.

**What `mono` needs** (all in Entry 11, all without effect until a build carries the branch name `main-pending`):

- _The same checks as `main`._ Today `pipeline.yml` treats a `main-pending` build as pull-request work and skips the full Mac app build. It must run all three required checks there, including the full Mac app build, exactly as it does on `main`.
- _No accidental release._ On `main`, a build started through the API counts as a release run: it skips the ordinary checks and can publish a Boss release. `build_branch` is unset by default: while unset, Merge Manager reads existing push builds only and starts no API builds (neither batch builds nor fault-search builds), so an omitted setting can never build as `main`. Setting `build_branch = ""` is rejected at startup. Once Entry 1 confirms Buildkite accepts a build named `main-pending` before that branch exists and Entry 11 is merged, the owner sets `build_branch = "main-pending"` before the 14-day live run ([Section 11](#11-what-must-be-ready-before-the-switch)).
- _No second build per landing, and none per publication._ [Section 9](#9-avoiding-duplicate-builds-and-overwritten-results) covers both. The scheduled release check keeps testing `main` regularly, so `main` is still tested if Merge Manager is down.

#### 3. Four-way deterministic failure classification

Evaluated in strict precedence order, after discarding cancelled/skipped/blocked jobs as no result. Use structured provider state and bounded logs. `LandingRed` and `landing_red_checks` describe the configured landing branch; Boss maps them onto its existing `ci_main_red` / `waiting_main_ci` machinery. Every real, flaky or unclear failure immediately reports the failing checks; infrastructure does so once its bounded retries exhaust. Never hold a safe-branch PR solely because its check name matches a failing landing-branch check.

1. **Infrastructure:** Buildkite's structured agent-loss signals (`agent_stop`, `agent_lost`, `expired`, etc.) are provider-specific built-ins. Tool text is separate: `[ci].failure_presets` defaults to `[]`; operators may opt into `bazel`, `checkleft`, `rust` and `xcode` presets and add repository signatures. Mono's presets recognize `CheckInputUnavailable`, remote-executor/disk failures and its concrete compiler/test markers, reusing the existing `transient.rs` rules without importing Boss. A signature is infrastructure only with no structured or configured concrete defect evidence; mixed evidence remains owned as unclear/breakage. **Action:** never edit code for infrastructure; retry at most `infra.max_retries` (default 2, immediate then 3-minute backoff), then notify the owner. Agent cancellation is not agent loss.
2. **Flaky test:** A structured test failure and fresh execution pass from the **same commit, configured check, known environment, test identity and configuration**, with a CI-adapter witness that inputs match. A rerun of the same commit/check/environment is the ordinary path; if inputs include mutable external data, the adapter must identify that too or return unknown. Cache hits never prove a fresh pass. Across commits, only a provider-supplied matching input witness proves equivalence; same target name or a raw JUnit pass alone is insufficient. The Bazel preset may derive this from an action/input digest or a complete dependency-closure comparison including build/CI configuration; the core never runs `bazel query`. An npm pipeline can supply a manifest of source, lockfile, tool/runtime, test arguments and fixtures with fresh JUnit execution metadata. Missing, changed or unknown evidence is **Real breakage**, not a flake. **Action:** bounded classification rerun, then root-cause repair immediately for a red landing branch or after the configured recurrence threshold for a green branch.
3. **Real breakage:** A structured compiler/linter/package/test failure, an opted-in concrete defect signature, or a test failure with no comparable fresh pass. No Bazel, Rust or Xcode token is a universal requirement. **Action:** report the failing checks and start one repair.
4. **Unclear:** Unreadable log or nonzero exit with neither structured evidence nor a selected signature. **Action:** retry metadata/log reading once on the next 60-second tick, then dispatch an owned breakage investigation with raw job metadata. A worker proving an external fault reports it for immediate owner escalation. Unrecognized output never silently becomes success or unowned work.

Witness collection is bounded to existing build metadata and one artifact read; no new polling fan-out or platform routing is introduced. Store producer and schema versions with the evidence. Input digests here are evidence identifiers, not build-cache keys; no cache is disabled or changed to obtain proof.

**When one check runs in different environments.** A check may run in different environments; mono's `bazel-build-test` runs on whichever platform is free, deliberately limiting CI load. Merge Manager receives the environment identities as opaque data from Buildkite; it has no fixed platform list or requirement to run every check in every observed environment. Four rules follow:

- A passing rerun or search build in another or an unknown environment is "no answer" about the original failure, not flake evidence. Its result is still stored for its own commit, check and environment; a failure there is classified on its own evidence.
- After at most two classification reruns without comparable evidence, the original failure is treated as a breakage, and the repair brief includes the failing environment and the inconclusive reruns. No platform routing or further retries are added to obtain a match.
- A newer commit on which every configured check passed is still safe, even if the check ran elsewhere that time.
- A landed repair is confirmed only by a pass of the failing check or target in the same known environment. If none has come within 24 hours, the incident closes as "landed, not confirmed in that environment"; it remains unconfirmed in the audit and success measures, rather than counting as a verified repair. Safe-commit advancement is separate and still follows the configured-check rule.

#### 4. Repairing a breakage (Phase 1)

- **One repair per failure, at high priority:** `merge-manager.db` allows one active incident per failure signature, so the same failure never gets two repairs. In Boss mode (`main_auto_repair_breakages`, default `true`; automatic landing is separately gated by `main_auto_merge_repairs` until Entry 17's replay passes), `BossWorkerFixer` creates one chore (`created_via = "main-repair:breakage:<incident_id>"`) using **standard Boss execution branch naming** via `expected_branch_name` in `tools/boss/engine/storage-values/src/branch_identity.rs` (preserving `boss/exec_<id>`, custom `worker_branch_prefix`, `OpaqueHash`, `CustomPrefix`, and `work-db/src/published_pr.rs`'s `boss/exec_` recovery path unchanged), marked with a **`Merge-Manager-Repair: <incident_id>` commit trailer** so that Merge Manager and people can recognise a repair PR. It sorts ahead of all ordinary `high`/`medium`/`low` work and reviews with one reserved main-pool overflow slot (respecting operator pauses). In standalone mode, `StandalonePatchFixer` runs one bounded repair job on `merge-manager/repair-<incident_id>` with the same trailer. A breakage repair, or a flake repair while the landing branch is red, is marked urgent, so all of its builds go first ([Section 10](#10-build-priority-for-fixes)).
- **Where a repair PR points:** A fixer works and opens its PR the way it always does, against `main`. As soon as Merge Manager knows about the PR it changes the base to the landing branch, because the code being repaired may not be on `main` yet. The same goes for a PR that is sent back to resolve a conflict with something already landed. `cube workspace local-rebase --pr` follows the PR's current base (`tools/cube/src/app/workspace_local_rebase.rs:127`), so the later rebase needs no new option.
- **Collision-aware repair brief (starting point as in [Section 2](#2-testing-landed-changes-in-batches)):** Includes the failing check(s) and environment label, cleaned diagnostic excerpt, the ranked suspects with their PR summaries, and side-by-side diffs of colliding PRs whose changed paths intersect the failing crate/file/target — instructing the fixer to **preserve every merged feature forward** (e.g., updating a newly added caller to a renamed signature, or splitting a file that exceeded the repository's configured size policy).
- **New merges landing during a repair:** The repair carries on, and later failures with the same signature join its incident. Textual conflicts on the open repair PR resolve via `lib/rust/merge_resolvers` and re-verify exact-head CI and validators before landing.
- **`main` recovering by itself:** If a newer `main` commit passes every failing check of the incident in the same environment, Merge Manager marks the incident `resolved_self_recovered`, dequeues/disarms and closes any unmerged repair PR, tells Boss to stop the live repair worker and release its Cube lease, and releases `waiting_main_ci` PRs.
- **Exempt from `waiting_main_ci` (and no blame across branches):** `tools/boss/engine/merge-poller/src/ci_main_red.rs` and `tools/boss/engine/work-db/src/ci/ci_main_red_wait.rs` reuse the waiting mechanism, but must not label safe-`main` PR failures as `main-pending` failures solely because the context name matches: a PR based on good `main` that fails the same check keeps ordinary `ci_watch` handling and starts a fix. Pending repairs carry their own incident identity and an unconditional exemption for `created_via = "main-repair:"` items in `try_defer_for_active_main_red` (`ci_main_red.rs:315`, called from `ci_watch.rs:675`), plus unit tests for both cases, so a repair PR never waits for itself to recover.
- **No single change identified:** When no safe commit is known yet (cold start), the search has no answer yet, or no suspect touches the failing target, the brief says so, lists every suspect with the failure log, and the repair starts anyway.

The `main-repair:` provenance and `Merge-Manager-Repair:` trailer identify repairs for ownership, deduplication and audit only. Neither selects a CI platform, adds a build, changes the configured checks, or raises a build's priority. Priority comes only from the urgent marker that Merge Manager writes itself ([Section 10](#10-build-priority-for-fixes)).

#### 5. Repairing a flake (Phase 2, building on `mono#4088`)

- **Evidence, threshold, and priority (`main_auto_repair_flakes`, default `true`; green-`main` flake auto-merge is separately gated by `main_auto_merge_flake_repairs`, see [Section 6](#6-automatic-repair-landing-wrong-fix-safeguards-and-human-holds)):** Require Section 3's CI-adapter witness and fresh pass/fail from the same check, test, known environment and configuration. Rerun the same commit first; cross-commit matching requires a complete input witness. No Bazel command or report is required by the core. Red-branch flakes trigger immediately at breakage priority; green-branch recurring flakes default to at least 2 fresh occurrences in 7 days. In mono that filters the roughly 7/29 singletons while retaining `AppIdleTests` (7), `BoardResponsivenessTests` (6) and `probe_progress` (3). Green-branch repairs run single-flight at `medium` in Boss's automation pool and pause while the landing branch is red. Count recurrences only on descendants of the merged fix.
- **Triggering-condition reproduction and repeated-run proof:**
  1. The CI adapter records the check/environment, input/configuration witness, execution mode, seed/arguments and observed concurrency or load. The repository supplies `flake_proof.command` and `flake_proof.runs`; there is no universal repeat command or run count. If either is unset, or comparable fresh runs cannot be shown, hold the repair for a person.
  2. Reproduce the failure under those conditions before editing, recording command and fail/run ratio. If reproduction fails, explain the missing evidence and hold; do not auto-merge a speculative fix.
  3. Require a deterministic regression test for the cause plus the configured number of fresh passing executions under the same conditions. The adapter verifies the evidence, including freshness, rather than counting a successful shell exit as proof. Mono configures `bazel test --runs_per_test=20 <target>` and 20/20 fresh passes; its existing retry counts are unchanged. Another repository can configure an npm test command with a CI producer that reports distinct run IDs and test inputs. Keep all caches intact. For load-sensitive reproduction on the shared mono machine, prefer controlled ordering and use at most two bounded helper processes if real contention is unavoidable, cleaned up on exit.
- **Reused, simplified, and dropped from `mono#4088`:**
  - _Reused in the optional mono/Bazel adapter:_ Extending `.buildkite/steps/report-flaky-tests.py` to emit final `FAILED`/`TIMEOUT` cases alongside `FLAKY` attempts while recording the environment label, `configuration`, action/input digest, and `cachedLocally` / `cachedRemotely`; wiring `mac-app-build.sh` to upload BEP/XCTest reports without changing retries; infra filtering; target-level single-flight dedupe; post-fix ancestry checks; and anti-bandaid rules.
  - _Simplified:_ Ingest **`main` builds only** with `1` red or `>= 2`/7d `FLAKY` thresholds in one `flake_observations` table, instead of all-branch pagination (40 `bk` calls/pass, 30-day backfill, full passing-case denominators `F/N`, `R/N`, `H/N`, and 6 rollup tables).
  - _Dropped:_ Cross-PR merge-queue timeline attribution, 100M-token rolling admission ledger, and the standalone multi-tab `Window -> CI Health` analytics app.

#### 6. Automatic repair landing, wrong-fix safeguards, and human holds

**Goal: a person is the exception.** Target: **under 5%** of repair fixes need a human click when an independent AI reviewer is configured (**target, not an achieved result**; see the 27-breakage re-estimate below).

**Repository policy is required before automatic repair landing.** The operator supplies `repair_policy.file` outside the checkout, with explicit `human_only_paths`, `test_paths`, `test_case_patterns`, `assertion_patterns`, `symbol_patterns`, `weakening_patterns` and `generated_paths`. There is no automatic mono preset. An optional mono policy example contains the paths and syntax below; operators of other repositories must define their own sensitive paths and test language. Validate glob/regex syntax, required nonempty safety categories and explicit generated-file choices at startup. Refuse startup with `auto_merge_repairs = true`, and reject a runtime switch to `true`, when policy is missing or incomplete. Starting with `auto_merge_repairs = false` may report missing policy and hold repairs for human review. Bind validations, reviews, and approvals to the policy version as well as the head; a changed policy revalidates queued repairs. This is a deterministic configured policy, not a claim that regexes prove arbitrary semantic preservation.

**Rule: AI writes fixes (and independently reviews expectation updates), plain code decides what lands.** A fix that passes CI by silently deleting a colliding feature or weakening a check is the primary risk (Incident 002 precedent). Merge Manager limits and detects that risk in four layers:

1. **Pre-enable replay gate (replaces the live click-every-fix trial period):** `auto_merge_repairs` (`main_auto_merge_repairs` in Boss) defaults to `false` solely as a runtime off-switch until [Entry 17's replay](#12-proof-before-turning-the-queue-off-and-8-breakage-day-estimate) passes — there is **no live period in which every repair waits for a human click**. Once the replay of real past breakages (plus seeded negative controls) passes and the policy file is installed, the owner enables `auto_merge_repairs = true`. From then on, qualifying fixes land without a click and notify the owner afterwards. Turning `auto_merge_repairs` back off immediately stops automatic landing and dequeues any unmerged automatically submitted repair PR.
2. **Plain-code deterministic validators (`tools/merge-manager/core/src/validators.rs` and `assertion_diff.rs`) — all conjunctive before auto-merge:**
   - **Provenance & active incident:** PR was registered for an active `merge-manager.db` repair attempt (`main` has not self-recovered), PR is open/non-draft and targets the landing branch, and zero writers are active on the PR.
   - **Exact-head CI, base admission, and human review state:** All configured `pr_checks` pass on exact `head_sha`, the base is accepted, and there is no `CHANGES_REQUESTED` review or standing owner veto.
   - **Test and assertion classification (approved 2026-12-30):** Every hunk touching a test or assertion line is classified deterministically using `repair_policy` and compiler/suspect-PR context:
     - _Pure symbol renames (including inside assertion lines) — **auto-land without waiting for a person (or an AI reviewer)**:_ Plain code verifies the assertion macro/helper, operator, expected literal/expression, and assertion/test count are unchanged, and that the changed identifier matches a symbol renamed or moved in the compiler diagnostic or a suspect PR's diff.
     - _Updated test expectations matching what a merged PR deliberately changed — **auto-land once an independent AI reviewer confirms the match**:_ Requires a structured `RepairReviewVerdict` from an independent reviewer (strictly **not** the fixer: `reviewer_id != fixer_id`, separate read-only invocation with zero merge or edit credentials) confirming the update against that suspect PR's diff and description. The reviewer's verdict is **evidence**; plain code checks that it is **present**, **clean** (`approved_clean` with zero findings — in Boss, both `completed_clean` and `findings_count == 0`, since `tools/boss/engine/work-db/src/review/review_verdicts.rs:26-27` documents that `completed_clean` alone can carry non-blocking findings), **bound to exact `head_sha` and `policy_version`**, and **explicitly maps every changed expectation hunk to a suspect PR**. If the reviewer rejects or misses a hunk, the fix is held (or re-briefed within the repair budget when another valid fix is possible).
     - _Deleted, skipped, disabled, or weakened tests or checks — **always need a person**:_ Refuses auto-merge whenever the repair diff deletes, comments out, skips, disables, or weakens an existing test case, test target, assertion, or check (including loosened matchers such as `assert_eq!` → `assert!(..)`, dropped assertions, decreasing structured before/after test counts, or any configured `weakening_patterns` below). Line-preserving file splits must preserve every test name and assertion line with zero net loss.
   - **Colliding-PR addition survival (retry before holding):** Compares non-comment/non-import lines and symbols recognized by `symbol_patterns` (mono examples: `fn `, `struct `, `enum `, `func `, test cases) added by the suspect commits against the repair diff. Deleting a merged PR's newly added symbols or code rejects the candidate and feeds the missing additions back to the fixer within the 3-attempt budget; it escalates to a person only if all 3 attempts fail to preserve both PRs' additions.
   - **Locality & blast-radius bound (retry before holding):** Defaults are `<= 15` changed files and `<= 600` added+deleted lines, excluding only operator-configured `generated_paths` such as lockfiles from these size counts. Exclusion never bypasses sensitive-file, dependency-change, test/weakening, or addition-survival checks. An optional line-preserving split exception (enabled in mono) allows at most 6 files with net non-import delta within ±30 and no lost tests/assertions; it has no built-in file-size threshold. Oversized attempts feed the violation back for a smaller fix within the 3-attempt budget; only a still-oversized repair escalates to a person.
   - **Sensitive files (`human_only_paths`) and weakening patterns — always need a person (immediate hold + escalation). Mono's optional policy lists the following; these are examples to configure, not built-in component rules:**
     - _Credentials, signing, permissions, & installer:_ `tools/boss/trunk_auth/**`, `tools/boss/credential-store/**`, `tools/boss/keychain/**`, `tools/boss/spoke-credentials/**`, `tools/boss/installer/**`, `tools/boss/engine/worker-policy/**`, `tools/boss/engine/shell-guard/**`, `*Auth*`, `*Signing*`, `*Credential*`, `*Permission*`.
     - _Database migrations & third-party dependencies:_ any `migrations`, `schema_migration_registry.rs`, `schema_init.rs`, `MODULE.bazel*`, or root `Cargo.toml` `[workspace.dependencies]` edits (first-party crate wiring in `BUILD.bazel`, member `Cargo.toml`, and `Cargo.lock` is allowed).
     - _CI, check, sandbox, & agent-policy configuration:_ `.buildkite/**`, `.github/**`, `.cube/**`, `tools/test-sandbox/**`, `.bazelrc`, `.bazelrc.*`, `*.bazelrc`, `.bazelversion`, `.bazelignore`, `REPO.bazel`, `WORKSPACE*`, `pytest.ini`, `pyproject.toml`, `Package.swift` test settings, `CHECKS.yaml` (any depth), `BOSS_AUTO_MERGE.json`, `merge-manager.toml`, `AGENTS.md`, `CLAUDE.md`, `BOSS.md`, `BOSS_COORDINATOR.md`.
     - _Deleted, skipped, disabled, or weakened tests or checks:_ added `#[ignore`, `XCTSkip`, `flaky = True`, `flaky = 1`, `BYPASS_`, `#[allow(`, `swiftlint:disable`, `# noqa`, added `manual`/`exclusive` tags on test targets, removed suite entries, **raised test `size`** (`small` -> `medium` -> `large` -> `enormous`), **raised `timeout` attributes in `BUILD*`**, or **raised `--test_timeout`, `--flaky_test_attempts`, or `--test_retries` settings**.
3. **Exact-head landing & post-merge confirmation:** A repair lands through the same steps as any other PR ([Section 8](#8-landing-on-main-pending-and-publishing-main)), at the front of the line. It submits via `enqueuePullRequest(expectedHeadOid: head_sha)` when a queue ruleset is active or synchronous `gh pr merge --squash --match-head-commit <head_sha>` when the queue is off (**never** persistent `enablePullRequestAutoMerge`), with immediate `dequeuePullRequest` withdrawal on any head change, self-recovery, veto, or flag-off. Every auto-merged repair immediately emits `RepairAutoMerged` to tell the owner afterwards (PR link, incident ID, fix category, suspect PRs, diff summary, reviewer ID/verdict when used, and CI build link). The incident stays `awaiting_landing_confirmation` until a build containing the repair passes the failing check or target in the same known environment, or reaches Section 3's explicitly unconfirmed outcome.
4. **How a wrong fix is noticed after landing:**
   - _Immediate post-land notification:_ Every auto-merged repair sends a non-blocking owner notification (webhook/command in standalone mode; Boss post-merge review feed and `CoordinatorChat` in Boss mode) so the owner learns what landed without having to click first.
   - _Auditability and provenance:_ Every auto-merged repair carries commit trailer `Merge-Manager-Repair: <incident_id>` and records validator results, `policy_version`, `fixer_id`, `reviewer_id`, `head_sha`, confirmed expectation matches, and the post-land confirmation build in `merge-manager.db` (`merge-manager audit --export-ledger`).
   - _Same-environment verification:_ Missing a pass of the failing check/target in the same known environment within 24 hours leaves the repair explicitly marked unconfirmed in status and audit metrics.
   - _7-day post-merge regression circuit breaker:_ If a subsequent landing-branch failure, revert, or hotfix hits the same package within 7 days (or the owner marks the repair as a regression from Boss's post-merge review feed), Merge Manager automatically flips `auto_merge_repairs` back to `false` (holding subsequent repairs until inspected), records the trip in the audit ledger, and escalates to the owner.

**Independent review without Boss (standalone mode).** Standalone operators configure an optional `[reviewer]` section in `merge-manager.toml`:

- **`[reviewer] kind = "command"`:** Merge Manager runs a separate, read-only command (with zero merge, push, or edit credentials, no fixer conversation history, and a configured `reviewer_id` that **must** differ from the fixer's identity). It passes the repair diff, suspect PR diffs and descriptions, changed assertion hunks, and `fixer_id`, and parses strict versioned JSON into `RepairReviewVerdict`. Plain code enforces `reviewer_id != fixer_id`, `verdict == approved_clean`, empty `findings`, exact `head_sha` and `policy_version`, and complete hunk-to-suspect-PR mapping. A transient reviewer failure retries once; a second error, timeout, or invalid JSON holds expectation updates without failing open.
- **`[reviewer] kind = "none"` (default when omitted in standalone mode — or when a configured reviewer fails/times out on a PR):**
  - _Still lands automatically_ (with `auto_merge_repairs = true`, passing exact-head checks, and no sensitive-file or weakening hit):
    1. Non-assertion compile, Clippy, lint, type, build, and first-party wiring fixes;
    2. Line-preserving file-size splits within the configured split exception;
    3. **Pure symbol renames inside assertion lines** where plain code proves structural equivalence and a matching renamed identifier;
    4. Non-sensitive flake fixes with valid reproduction and fresh-run proof that do not change existing test expectations (subject to `main_auto_merge_flake_repairs` for green-`main` flakes).
  - _Held for a person (`merge-manager approve-repair --pr <repair-pr> --head <reviewed-sha>`):_
    1. **Updated test expectations** (any assertion value, matcher, or condition change plain code cannot prove is a pure symbol rename);
    2. **Ambiguous assertion-line edits** (syntax/language plain code cannot deterministically prove is a pure rename, refactored assertion helpers, or combined rename-plus-expectation edits);
    3. **Every fix that always needs a person regardless of reviewer** (the remaining-holds table below).

**Why a person is needed for each remaining hold (and which holds were removed):**

| Hold reason                                                                                                                         | Before holding                                                                                | Why a person is needed (not another attempt or AI review)                                                                                                                                                  | Status vs. prior design                              |
| ----------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------- |
| Deleted, skipped, disabled, or weakened tests or checks                                                                             | Immediate hold                                                                                | Removing or weakening a check defeats the safety net itself; an AI reviewer cannot waive away the signal that proves correctness, and dropping coverage is a policy decision only the owner may authorize. | Kept (approved 2026-12-30)                           |
| Sensitive files (`human_only_paths`: credentials, signing, permissions, migrations, third-party deps, CI/check/agent-policy config) | Immediate hold                                                                                | Trust-boundary, irreversible schema, supply-chain, or rule-configuration changes have blast radius beyond a local code fix; neither a retry nor an AI review can grant owner authorization to alter them.  | Kept (approved 2026-12-30)                           |
| Unreviewed or reviewer-rejected test-expectation update (including ambiguous assertion edits)                                       | Invoke independent `RepairReviewer`; hold only if absent, errored, rejected, or hunk unmapped | Without an independent reviewer confirming the match to a suspect PR's deliberate change, plain code cannot separate a legitimate expectation update from silently baking a bug into the test.             | Narrowed (was blanket assertion hold)                |
| Colliding-PR addition deleted (Incident 002 shape)                                                                                  | Retry with feedback within 3-attempt budget                                                   | Only holds after bounded attempts cannot preserve both merged PRs together, indicating a likely product/design conflict requiring a human to choose which behavior wins.                                   | Changed: retry first, then hold                      |
| Repair exceeds size limit (15 files / 600 lines, or split exception)                                                                | Retry smaller within 3-attempt budget                                                         | A large diff signals a cross-cutting refactor beyond local repair scope where automated review degrades sharply and wrong-fix blast radius is too high to land silently.                                   | Changed: retry first, then hold                      |
| Unknown structural evidence / missing test counts in test files                                                                     | Check structured counts; allow expectation review only if counts prove no deletion            | Without deterministic proof that no test disappeared, an AI reviewer cannot substitute for the deletion/weakening gate.                                                                                    | Narrowed (only when test count is absent/unreadable) |
| All 3 repair attempts failed (including clean strongest-model Attempt 3)                                                            | Attempts 1–2 ordinary, Attempt 3 strongest + full suspect list + prior diffs                  | Bounded retries and the strongest model already failed; another identical attempt has low odds, and a reviewer cannot write a passing fix.                                                                 | Kept                                                 |
| Unset `flake_proof` or failed flake reproduction                                                                                    | Operator config check; bounded reproduction attempts                                          | Unset proof is an operator configuration gap; failed reproduction leaves no objective signal proving the race is gone, so neither retry nor review can certify the fix.                                    | Kept                                                 |
| Explicit human `CHANGES_REQUESTED` review or standing owner veto                                                                    | Immediate hold                                                                                | A person already recorded a concrete objection or veto; an automated system must not override it.                                                                                                          | Kept                                                 |
| Missing `repair_policy.file`, `auto_merge_repairs = false`, or tripped 7-day circuit breaker                                        | Refuse auto-merge until resolved                                                              | Operator-owned configuration, deliberate kill switch, or active post-regression halt; only the owner can install policy or re-enable automatic landing after investigating a harmful fix.                  | Kept (replaces mandatory live `trial` mode)          |

_Holds removed because they could not be justified by that test:_ (1) **holding every fix during a live 14-day `trial` mode** (replaced by Entry 17's pre-enable replay gate); (2) **holding every edit to an existing assertion line** (pure symbol renames auto-land via plain code, and deliberate expectation updates auto-land once an independent reviewer confirms them); and (3) **holding on Attempt 1 for fixable violations** such as a dropped addition or oversized diff (now retried within the 3-attempt budget before escalating).

**Re-estimated share of fixes needing a person (from the 27 past Dec 21–28 breakages):**

The design records **27 semantic breakages** in `spinyfin/mono` during Dec 21–28: 6 file-size crossings (caught pre-land by mono's optional `file/size` check, leaving **21 breakages reaching `main-pending`**), 16 compile/Clippy errors, and 5 test-expectation breakages. The aggregate summary does **not** record per-PR file paths, reviewer outcomes, or repair sizes, so unknown counts are marked honestly rather than guessed. **The under-5% goal (at most ~1 of 21 reaching `main-pending`) is a target to measure in Entry 17's replay and Entry 19's live window — not an achieved result.**

| Reason / breakage category                                                       | Count in 27 (share of 21 reaching `main-pending`)             | Old rule (all assertion edits held)                                          | New rule **with** independent reviewer (Boss or `[reviewer] kind = "command"`)                                        | New rule **without** independent reviewer (`[reviewer] kind = "none"`)                            |
| -------------------------------------------------------------------------------- | ------------------------------------------------------------- | ---------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| 3,000-line file-size crossings (mono optional check)                             | 6 (caught pre-land; 0 reaching `main-pending` when available) | 0 held                                                                       | 0 held                                                                                                                | 0 held                                                                                            |
| Compile/Clippy errors — non-assertion & symbol renames inside assertions         | 16 (76% of 21)                                                | ~2–4 held (renames touching assertion lines)                                 | **0 held** for rename/non-assertion class alone                                                                       | **0 held** for plain-code-proven pure renames; ambiguous edits held (unmeasured)                  |
| Test-expectation breakages matching a deliberate merged-PR change                | 5 (24% of 21)                                                 | **5 held** (100% of expectation edits)                                       | **0 held** when independent reviewer confirms match                                                                   | **5 held** (24% of 21; 19% of 27)                                                                 |
| Deleted/skipped/disabled/weakened tests or checks                                | Unmeasured in summary                                         | Unmeasured                                                                   | Held — **count unknown until Entry 17 replay**                                                                        | Held — **count unknown until Entry 17 replay**                                                    |
| Sensitive files (creds, signing, permissions, migrations, deps, CI/check config) | Unmeasured in summary                                         | Unmeasured                                                                   | Held — **count unknown until Entry 17 replay**                                                                        | Held — **count unknown until Entry 17 replay**                                                    |
| Unmatched expectation update (reviewer rejects)                                  | Unmeasured in summary                                         | (already counted in 5 above)                                                 | Held — **count unknown until Entry 17 replay**                                                                        | (already counted in 5 above)                                                                      |
| Addition-survival / size-limit failure after 3 attempts, or exhausted 3 attempts | Unmeasured in summary                                         | Unmeasured                                                                   | Held — **count unknown until Entry 17 replay**                                                                        | Held — **count unknown until Entry 17 replay**                                                    |
| **Total attributable to the rule's measured categories**                         | **27 (21 reaching `main-pending`)**                           | **~7–9 of 21** (prior doc summarized ~25–35%), plus 100% during live `trial` | **0 of 21 from assertion-rename/expectation classes + unmeasured exception holds** (**target <5%; not yet measured**) | **5 of 21 (24%) + unmeasured exception/ambiguous holds** (does not meet <5% without `[reviewer]`) |

- **Owner decision list for auto-merging:**
  - _Failing-`main` repairs (including a test flake currently turning `main` red):_ approved 2026-12-20; assertion-edit rule narrowed and approved 2026-12-30. Lands automatically once Entry 17's replay passes and `auto_merge_repairs` / `main_auto_merge_repairs` is turned on (no live click-every-fix trial period).
  - _Green-`main` pass-on-retry flake repairs:_ require **both** `main_auto_merge_repairs` and `main_auto_merge_flake_repairs` (default **off**). On safety grounds, once a green-`main` flake reproduces under triggering conditions, passes configured fresh runs, passes exact-head CI, touches no sensitive files, weakens no test, and (if editing expectations) passes independent review, a human click is **not** justified; the flag remains default `false` solely because the 2026-12-20 approval covered failing-`main` repairs, and the design recommends the owner turn it on after flake replay passes.
  - _Human-only exception holds (deleted/skipped/disabled/weakened tests or checks, and sensitive files):_ approved 2026-12-30.

#### 7. When a breakage lasts too long

**Landing continues by default.** Every step below adds repair effort or tells a person. None of them stops PRs.

**What a known breakage means for `main`.** `main` stays safe, but it stops moving:

- New work, rebases and releases start from an older commit until the fix is verified. They do not pick up the breakage.
- Nothing that landed after the last safe commit counts as published. Its work items stay open, work that depends on it waits, and its issues stay open.
- `main` can still move up to the last good commit before the breakage. The search builds run every configured check, so each one that passes moves `main` closer to the fault, usually within two rounds of builds.
- When the fix is verified, `main` moves to it in one step, together with everything that landed in the meantime.
- The search for the cause, the repair and the alerts below are therefore what keep `main` moving. If `main` falls an hour behind, a person is told.

1. **Attempts 1 and 2** are ordinary repairs. The second gets the first one's diff, its failure log and whatever the search has found.
2. **Attempt 3** starts from a clean workspace with the strongest model, the full list of suspects with their diffs and purposes, and both failed diffs. Merge Manager only asks for the `strongest` profile; Boss, or the standalone fixer's settings, decides which model that is.
3. **Then a person is alerted.** The incident stays open, builds and landings continue, and the repair PRs stay available. A later build that passes the failing check or target in the same known environment closes it as recovered.

The other automatic steps considered:

| Next step after two failed attempts                               | Verdict                                                                                                                                                        |
| ----------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Fresh start, strongest model, all suspects, both failed diffs** | **Chosen.** It changes everything that could have caused the first two failures, for the cost of one more attempt.                                             |
| Repeat the same attempt                                           | Rejected. Two failures with the same inputs suggest a third would fail too.                                                                                    |
| Ask the worker that wrote the change at fault                     | Rejected as a separate step. That worker has usually finished, the change at fault may be uncertain, and its purpose and diff are already in the repair brief. |
| Several attempts in parallel                                      | Rejected for now. It multiplies cost and review load, and only helps if attempts fail for unrelated reasons. The replay harness can show whether they do.      |
| Skip or loosen the failing test                                   | Never. The validators refuse it.                                                                                                                               |
| Revert the change at fault                                        | Never. Fixes always go forward.                                                                                                                                |

**When a person is alerted:**

- all three repair attempts have failed;
- the oldest landed change has waited **60 minutes** to be published, repeated each time that doubles (2 hours, 4 hours, and so on);
- the CI provider's own faults persist: 2 failed retries, or 3 or more such failures in 30 minutes;
- 2 repairs of the same flaky test have failed within 30 days;
- a repair hits a hold that requires a person (deleted, skipped, disabled, or weakened test or check; sensitive file; unreviewed or rejected test-expectation update; exhausted retry-before-hold violation; or tripped 7-day circuit breaker);
- more than 500 commits were missed while Merge Manager was down;
- in Boss, Merge Manager has been unreachable for 5 minutes. Boss raises this one itself.

**Why one hour.** A replay of 260 recent merges measured how many PRs pick up a text conflict they would not otherwise have had when they start from a commit that is behind:

| How far `main` is behind | 15 min | 30 min | 1 hour | 2 hours | 4 hours |
| ------------------------ | ------ | ------ | ------ | ------- | ------- |
| Extra text conflicts     | 0%     | 1%     | 5%     | 13%     | 24%     |

The cost stays small up to an hour and more than doubles in the next. Three things keep `main` on the left of that table: builds start as soon as a slot is free, `main` moves up to just before a fault instead of waiting for the fix, and the one-hour alert. A conflict that does happen is found by the exact-tip pre-land conflict check and is resolved against `main-pending`, so it is resolved once. In the busy-day replay this alert fires 2–3 times on a day with 8 breakages, and almost never on a day without any.

**Pausing by hand.** The alert offers a **Pause landing** button. The same control is `merge-manager pause-landing` and `merge-manager resume-landing`. A pause stops ordinary landings only; builds, search and repair PRs carry on, and PRs that become ready keep their place in line. The status display shows who paused landing, when and why. A pause lasts until someone resumes it.

**No automatic pause.** The first version does not have one. Evidence that would justify adding it, as a setting that is off by default: repeated incidents, in the audit log, where all three attempts failed, `main` fell about 4 hours behind, and the conflicts and failed builds that caused cost more than holding the PRs would have.

**How the alert arrives:**

- **In Boss (all in Phase 1):** (1) a full-width red `error` `EngineHealthBanner` (`ContentViewChrome.swift` and the paired iOS banner) with buttons to open the repair PR or failing build, and (2) an engine-authored fixed-template interrupt message in `CoordinatorChat` naming the failing check, suspects, repair PRs and safe commit, with any worker blocker summary fenced as untrusted text. Both arrive in Entry 15; the alert that Merge Manager is unreachable uses the same banner and arrives in Entry 16. (3) A Mac notification (`UNUserNotificationCenter`, `mainBrokenEscalationCategory` with `[.banner, .list, .sound]` in `ReviewNotificationCenter.swift`, via `FrontendEvent::MainCiEscalated`) and the **Pause landing** button arrive in Entry 16. All of them clear when the cause does. Separately, auto-merged repairs send a **non-blocking** post-land notification through Boss's post-merge review feed and `CoordinatorChat` (Entry 23) — telling the owner afterwards without asking for a click.
- **Standalone:** a structured `ESCALATED` event on stderr and in the audit log, plus the configured webhook or alert command.

#### 8. Landing on `main-pending` and publishing `main`

**Landing one PR.** Merge Manager is the only writer of `main-pending`, and it lands one PR at a time.

1. **Admit and save.** Require the exact-head `pr_checks`, reviews and allowed base defined in the standalone setup for every PR, holding stacked or unverified PRs. Then record the PR's number, its original base, the approved head commit, the review that approved it, the `main-pending` tip it will land on, and the issues it is linked to. Everything needed to finish or undo the landing is stored before anything changes.
2. **Check.** Run `git merge-tree` and any optional configured commands against that tip. A conflict or a listed failure exit returns `NeedsConflictFix` or `NeedsPreLandFix { check, output }` with the base untouched. Other command failures are logged and do not block landing; publication to the safe branch still requires the batch checks.
3. **Change the base** to `main-pending`. A PR branch starts from `main`, and `main` is always part of `main-pending`, so the PR shows the same diff against both. No build starts, and the results on its head commit stay.
4. **Read again.** Fetch the PR, its reviews, its checks and its files. Stop if the head moved, an approval was lost, or the files differ from what was reviewed. GitHub needs about 3 seconds to answer; an unknown answer is asked again within a fixed limit and never taken as yes. No push freeze is added, because a freeze in Boss and `cube` could not cover human pushes or standalone use anyway. Stopping on a moved head (plus the expected-head merge check) keeps an unreviewed commit off `main-pending`: if a worker running `local-rebase --pr` or a person pushes during steps 3–5, the head has moved, so Merge Manager neither merges nor restores `main` over someone else's change — the PR stays open on `main-pending` and is reported for the owner or worker to inspect or rebase before retrying.
5. **Merge the exact head** with a squash, giving GitHub the approved commit. Record `landed_commit_sha` and its parent, which must be the tip from step 1. The PR is now **landed**.

**When GitHub refuses.** Merge Manager reads the PR. If it is still open, still at the approved head and still on `main-pending`, the original base goes back, and the reason is shown. If someone else changed any of these, Merge Manager leaves the PR as it is and reports it. Contributors keep seeing a PR against `main`.

**When the result is unknown.** A timeout or a crash is not a refusal. Merge Manager asks GitHub what happened before doing anything else:

| What GitHub shows                     | What Merge Manager does                                                       |
| ------------------------------------- | ----------------------------------------------------------------------------- |
| Merged into `main-pending`            | Records the landing from the merge commit. It never repeats it.               |
| Open on `main-pending`, approved head | Starts again from step 4, or puts the base back if the request was withdrawn. |
| Open on its original base             | Starts again from step 1.                                                     |
| Closed, a new head, or another base   | Stops and reports it.                                                         |

**Publishing.** When a `main-pending` commit has passed every configured check:

1. Store the current `main` commit, the candidate, and the builds and jobs that passed. Confirm that `main` is part of the candidate's history.
2. Write a `merge-manager/verified` status on the candidate that links to the passing build. This adds to the checks and replaces none of them: GitHub's rule on `main` requires it, and only Merge Manager's GitHub App can write it.
3. Move `main` with a normal fast-forward, never a forced one, and read it back. GitHub's ref-update API cannot check an expected old commit, so a competing move is caught by restricting `main` to this single writer plus reading the live tip back: on a mismatch or non-fast-forward 422, reconcile against the stored promotion record before retrying and alert if `main` holds commits outside `main-pending`.
4. Send one `Published` event naming every PR whose `landed_commit_sha` is now part of the configured safe branch.

After a crash, Merge Manager compares `main` with the stored record. Either the move happened and only the event is missing, or it did not and is tried again. If GitHub refuses the move because `main` holds something `main-pending` does not, publishing stops and a person is alerted. Merge Manager never forces the branch.

##### When Boss completes work

Boss works in several repositories, and Merge Manager watches one. What counts is the branch a PR was merged into:

| The PR was merged into                              | How Boss knows                                                                  | When its work is complete                                    |
| --------------------------------------------------- | ------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| The default branch, in any repository               | Boss detects the merge itself, exactly as today. Merge Manager is not involved. | At once. The merge is both landed and published.             |
| `main-pending`, and Merge Manager is running        | Merge Manager's `Landed` and `Published` events                                 | On `Published`                                               |
| `main-pending`, and Merge Manager cannot be reached | It does not know yet                                                            | After Merge Manager is back and has reported the publication |

- **No safe branch.** Every PR falls in the first row. That covers repositories Merge Manager does not watch, watching turned off, a daemon that is down, and today's default, where Boss or GitHub's queue does the landing. If Merge Manager also reports the merge, Boss counts it once.
- **A safe branch is set and the daemon is down.** Nothing new lands and `main` does not move, because the daemon does both. PRs that have landed stay `Landed, not yet on main`, and nothing that depends on them starts. If GitHub shows a merge into `main-pending` that Merge Manager has not reported yet, Boss neither refuses nor completes it. Boss remembers which repositories land on `main-pending`, so it can tell this from a PR merged into the wrong branch, which it still refuses. Boss never treats a landing as a publication to get around an outage. After 5 minutes it shows an alert of its own, because the daemon cannot send one.
- **When the daemon returns,** Boss continues from the last event number it stored and completes each published PR once.
- **A safe branch is set and watching is turned off.** Nothing is tested, so nothing is published. PRs that have landed wait, as they do in an outage.

**Stacked PRs.** GitHub moves the upper PR's base to `main-pending` by itself once the lower one lands, but its branch still contains the lower PR's original commits. It is not ready to land until it has been rebased and shows only its own change. The existing rebase follows the PR's base, so this needs no new flow.

**Closing linked issues.** GitHub acts on "closes #123" in a PR description only when the PR targets the default branch. These PRs merge into `main-pending`, so Merge Manager closes the issues itself:

- It reads the list GitHub resolved for the PR in step 1, while the PR still targets `main`.
- After publication it closes each one with a comment linking the PR. It skips an issue that is already closed, for example because GitHub acted on a keyword in the landed commit's message, and it does not close one that somebody reopened after it was closed.
- An issue in a repository the GitHub App cannot write to is reported, not dropped.
- In Boss, external trackers follow the same rule: they are updated on publication.

**Where `MERGED` keeps its plain meaning at landing.** Do not move these to publication:

- `tools/boss/engine/work-db/src/revision_helpers.rs:245` and `revise_doc.rs:133`: a merged (landed) PR still cannot accept another revision, and document revisions still start a new chore. Keep that refusal at landing; a repair instead starts explicitly at the failed pending SHA rather than defaulting to safe `main`.
- Lifecycle-only consumers that stop mutation, disarm credentials, or classify a closed PR (they do not assert `main` ancestry): `ci_watch_grant.rs:62`, `trunk_queue_poller/conflict_handoff.rs:251`, `observation-contracts/src/conflict_stop_gate.rs:163`, `observation-contracts/src/lib.rs:420`, `observation-contracts/src/ci_observations.rs:417`, `work-db/src/attentions.rs:1760`, `work-db/src/progression/progression_verb_effects.rs:483`, and `app/src/app/handler_helpers.rs:916` (all under `tools/boss/engine/`).
- `tools/cube/src/app/pr.rs:302` (ordinary PRs target `main`), `reset.rs:542`/`:558` (fresh workspaces start from `main`), and `workspace_ops.rs:566`/`:573`/`:619` (frozen revision positioning still rejects `--pr` on closed/merged PRs, with pending reachability tested).

**What it costs.** Each landing adds one call to change the base and a few reads. Each publication adds one status and one branch update. The number of full builds does not change.

#### 9. Avoiding duplicate builds and overwritten results

Both problems showed up in the [live test](#what-the-main-pending-test-showed). Neither is solved with Buildkite's setting that skips every build of a commit it has already built: that could also skip a build somebody needs, such as a release build or a deliberate rerun.

**A second full build when `main` moves.** The push to `main` still starts a build, because the follow-up steps for the build cache server and its dashboards run from it. Its first step looks for the `merge-manager/verified` status on exactly this commit, written by Merge Manager's GitHub App:

- **Found:** only the follow-up steps run. The three full checks do not run again.
- **Not found, unreadable, or written by anyone else:** all three checks run as they do today, and the follow-up steps wait for them.

It follows the pattern of the existing release step, which decides first and then adds the steps it needs (`.buildkite/pipeline.yml:230`). **Releases are not affected:** a release build is started by a schedule or a person, never takes this shortcut, and keeps running its own full checks.

**A build for every landing.** A push to `main-pending` would start a full build, and batching would save nothing. One condition in the pipeline's GitHub trigger settings, `build.branch != "main-pending"`, stops builds that a push starts on that branch. Builds started through the API, by a schedule or by a person are not affected. The owner adds it before the branch is created; Entry 1 confirms that it works this way.

**One build overwriting another's result.** All builds of a commit share the same check names, so the newest one wins on GitHub even if it was only cancelled. Three rules follow:

- Merge Manager decides from the builds it recorded and their jobs, never from the status GitHub shows.
- It cancels only builds it started, and never one whose commit has another build that is running or has passed.
- The rule on `main` requires `merge-manager/verified`, which no Buildkite build writes. A later build can neither remove it nor stand in for it. If a later build of a published commit really fails, that is a new failure and opens an incident.

#### 10. Build priority for fixes

`main` stops moving until a fix is verified, so everything that makes, checks or verifies the fix should build first. The repo owner approved these levels for the shared build hub; a higher number runs sooner:

| Priority | Work                                                         | Added by                                    |
| -------- | ------------------------------------------------------------ | ------------------------------------------- |
| 40       | Builds the owner explicitly asks for                         | Separate work                               |
| **30**   | **Fixes for a broken `main`**                                | **This design**                             |
| 20       | Merge queue today; **`main-pending` once the queue is gone** | Queue exists; `main-pending` in this design |
| 10       | `main` and releases                                          | Exists                                      |
| 5        | Pull requests                                                | Separate work                               |
| 0        | Workers' own builds                                          | Exists                                      |

**Ordinary `main-pending` builds run at 20.** They take over the job and the level of the merge queue: everything that has landed waits for them. That includes the builds that search for the change at fault. `main` keeps 10, and does little there after the switch.

**What Merge Manager says.** Only that a piece of work is urgent. It knows nothing about priorities, Bazel or the build hub. A breakage repair is urgent, and so is a flake repair while the landing branch is red; other flake repairs and conflict fixes are not. The mark reaches each kind of build differently:

| Build                                             | How Merge Manager marks it                                                     | What `mono` does with it                                                                                       |
| ------------------------------------------------- | ------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------- |
| The build that confirms the fix on `main-pending` | It starts the build with the configured `urgent_env`, `MERGE_MANAGER_URGENT=1` | CI runs it at 30                                                                                               |
| The fix PR's CI                                   | It creates the Git ref `refs/merge-manager/urgent/<branch>`                    | CI looks for the ref and runs at 30 if it exists                                                               |
| The fix worker's own builds                       | `urgent` in the repair request                                                 | Only when the repository defines `urgent`, Boss adds `common --config=urgent`; mono's `.bazelrc` maps it to 30 |

**How CI recognises the fix PR.** `ci_remote_build_type` in `.buildkite/steps/remote-execution.sh:476` gets a new answer, `main-fix`, which maps to 30, and `main-pending`, which maps to 20. For a pull-request build it asks GitHub whether the ref for its own branch exists. An ordinary PR cannot claim this by accident: the ref is not part of any commit, so copying a commit, its message or a branch does not bring it along. Merge Manager deletes the ref when the incident closes. If the lookup fails, the build runs at the ordinary pull-request level and says so in its log.

**The ref exists before the first build.** A fixer sends `ReportRepairBranch { repair_id, branch }` before anything is pushed, and Merge Manager answers only after it has created the ref (or straight away, if the repair is not urgent). Boss sends it for every run of a repair worker, before that worker starts: the branch name comes from the run's id (`expected_branch_name`), so a new run has a new branch. `StandalonePatchFixer` sends it before it pushes. If the call fails, the repair goes ahead at the ordinary level and the failure is logged, because a slower fix is better than none.

Before writing worker Bazel settings, Boss checks that the repository defines `urgent`; if absent or the repository does not use Bazel, it writes no Bazel flag. A repository that defines no `urgent` config, or whose CI ignores the marks, still works; its fixes just get no head start. Two repairs at most run at once, so urgent work cannot crowd out everything else. Until the switch, fixes land on `main` through the merge queue: their PR and worker builds run at 30, and the queue and `main` builds that follow keep 20 and 10.

**A limit to know about.** The hub lets an action that has waited 240 seconds go ahead of newer work, whatever its priority (`max_priority_bypass_s` in `tools/remote-execution/README.md:189`). It also never stops an action that is already running. Priority 30 therefore shortens the wait on a busy hub but does not guarantee an immediate start. This design does not change that.

#### 11. What must be ready before the switch

Landing on `main-pending` cannot be turned on with today's setup. A `main-pending` build skips the full Mac app build, Merge Manager has no GitHub identity of its own that branch rules could name, and Boss would never complete a PR that merged into another branch. In order:

| Step | What                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | Who                           |
| ---- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------- |
| 0    | Explicitly approve and provision the Ubuntu 24.04 Linux VM/agent in queue `merge-manager-isolation` with pinned rootless Podman/crun and the required namespace/resource capabilities, without merge/deploy credentials. Entry 21 adds an ordinary-agent input selector and gates `checks` on the real isolation job only for relevant builds; batched main-pending builds use Entry 8's last-verified base. Prove relevant failure, unrelated completion with the VM offline, and mixed-batch selection before enabling the pipeline wiring. Missing runtime/agent fails relevant verification and alerts the owner, who restores the VM; unrelated builds never use that queue. This owner provisioning remains a prerequisite for Entry 21, not an implicit worker host change. | **Owner**, then Entry 21      |
| 1    | Provide the throwaway repository, Buildkite pipeline and GitHub App for Entry 1 to test approvals, branch rules, release isolation and trigger filters. Entry 10 and its dependents wait for this. Read-only watching and held repairs can start on existing main builds first (automatic landing stays off until step 4a); API builds remain off until step 3. If approvals do not survive a base change, resolve that decision before Entry 10.                                                                                                                                                                                                                                                                                                                                  | **Owner**, then Entry 1       |
| 2    | Merge the component and bridge (Entry 12), publication (Entry 10), mono pipeline (Entry 11), landed/published handling (Entries 13–14), Boss repairs (Entry 15), display (Entry 16), assertion classifier and standalone reviewer (Entry 22), and Boss independent reviewer plus post-land notifications (Entry 23). The bridge does not enroll mono until step 2a. Watching may begin as soon as Entry 12 and step 2a are complete, without waiting for all the other entries in this row.                                                                                                                                                                                                                                                                                        | Workers                       |
| 2a   | After Entry 12 merges, review `tools/boss/config/merge-manager/spinyfin-mono.toml` and install it at `/etc/boss/merge-manager/repos.d/spinyfin-mono.toml` with owner-controlled permissions. Retain `landing_branch = "main"`, no `safe_branch`, no `build_branch`, `pre_land_checks = []`, `auto_merge_repairs = false`, `[fixer] kind = "external_disabled"` and `[reviewer] kind = "external"`. Verify `status` shows the mono pipeline and current safe commit. After Entry 15 merges, change `[fixer]` to `kind = "external"` in this file and confirm a repair can be proposed; the bridge only passes the file.                                                                                                                                                             | **Owner**                     |
| 2b   | After Entry 9 merges, review `tools/merge-manager/config/mono-repair-policy.toml` and install it at `/etc/merge-manager/mono-repair-policy.toml`, the path named by mono's configuration. Validate its human-only and test-preservation categories. This installation must precede enabling `auto_merge_repairs = true` in step 4a, even though read-only watching is allowed before it.                                                                                                                                                                                                                                                                                                                                                                                           | **Owner**                     |
| 3    | After Entry 1 confirms Buildkite accepts the branch name before it exists and Entry 11 is merged, inspect the non-deploying pipeline path and set **both** `[verification] build_branch = "main-pending"` and `build_branch_non_deploying = true` in the installed daemon configuration. Leave `allow_build_branch_overlap = false` while landing remains on main. Verify an API fault-search build cannot deploy or release. These exact settings enable API builds during proof; setting only the branch refuses startup.                                                                                                                                                                                                                                                        | **Owner**                     |
| 3a   | Only before opting into mono's optional file-size check: after Entries 20 and 21, explicitly approve and install the pinned rootless Podman/crun runtime on the Merge Manager machine (including its Linux VM on the Boss Mac), install the reviewed checkleft image by digest, and run the runner capability/isolation smoke test. Review and add the documented `file-size` command, rejection code and deadline to the installed configuration. Do not use a workspace shim or pull images at landing. Watching and repair generation do not wait for this step. Entry 17 depends directly on Entry 20 for its file-size replay; its isolated fixture does not need the Boss host installation.                                                                                 | **Owner**                     |
| 4a   | **Turn on automatic landing (replaces live click-every-fix trial):** once Entry 17's replay gate passes all criteria in Section 12, Entry 23 is merged, and steps 2a–2b are complete (`[fixer] kind = "external"`, `[reviewer] kind = "external"`, policy installed), set `auto_merge_repairs = true` and `main_auto_merge_repairs = true`. Qualifying fixes immediately land without a click and notify the owner afterwards.                                                                                                                                                                                                                                                                                                                                                     | **Owner**                     |
| 4b   | With step 4a complete and the merge queue still on, run at least 14 live days with automatic landing active to record real auto-merged repairs, human-hold share by reason against the <5% target, post-land regressions, and queue-less build/timing observations. Read Entry 19's resulting report before deciding whether to switch branches or turn the queue off.                                                                                                                                                                                                                                                                                                                                                                                                             | Merge Manager, then **owner** |
| 5    | Install the GitHub App on spinyfin/mono with write access to contents, pull requests, statuses and issues.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | **Owner**                     |
| 6    | Add the Buildkite trigger filter before creating main-pending, so creating it from main cannot start a duplicate release-capable build.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | **Owner**                     |
| 7    | Pause landing, drain the merge queue and turn it off only after the proof-ledger decision.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         | **Owner**                     |
| 8    | Create main-pending at main and set effective branch rules, including organization rules: only the App may write either branch; main requires this App's `merge-manager/verified`; main-pending retains required PR checks/reviews, with no queue or "must be up to date" rule. Preserve independent deletion/force-push protection outside App bypass. Do not grant a blanket required-check bypass.                                                                                                                                                                                                                                                                                                                                                                              | **Owner**                     |
| 9    | Set `[repo] landing_branch = "main-pending"` and `safe_branch = "main"`, provide `[github_app]`, and set `[verification] allow_build_branch_overlap = true` while retaining `build_branch = "main-pending"` and `build_branch_non_deploying = true`. This explicitly confirms the now-overlapping build branch cannot deploy. Validate startup rules, then turn on `merge_manager_landing_enabled` if still off.                                                                                                                                                                                                                                                                                                                                                                   | **Owner**                     |
| 10   | Land one small PR, observe verification and publication to main, check its work and linked issue complete, then resume ordinary landing.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | **Owner**                     |

**The way back.** Pause landing, wait until `main` has caught up with `main-pending`, restore the old rules and the merge queue on `main`, clear the two branch settings, and turn `merge_manager_landing_enabled` off. If `main-pending` is broken and cannot be fixed first, `main` is still good, but what landed after it has to come back as new PRs.

#### 12. Proof before turning the queue off (and 8-breakage day estimate)

This validation campaign has **two distinct gates** while `spinyfin/mono`'s production merge queue stays ON: **Entry 17** gates turning **automatic repair landing** on (replacing the old click-every-fix live trial period), and **Entry 19** audits >= 14 live days **with automatic landing already active** to govern the owner's subsequent decision to turn the **merge queue** off.

1. **Replay gate before enabling automatic landing (`replay-harness`, Entry 17):** Splits cleanly across `tools/merge-manager/tests/replay_harness.rs` (standalone, zero `tools/boss` deps) plus `replay_negative_controls.toml` and `tools/boss/engine/merge-manager-bridge/tests/replay_boss_harness.rs` (Boss-connected, speaking only `merge-manager-protocol` so both boundary checks hold). Runs against local bare git repositories and recorded Buildkite payloads — no external GitHub repo or credentials required — with `main` as the landing branch (it needs Entries 20, 22, and 23, not Entry 1). **What the replay must show before `auto_merge_repairs` / `main_auto_merge_repairs` may be turned on:**
   - _Real past breakages (>= 15 stratified Dec 21–28 episodes):_ textual/mechanical conflicts, ~9 compile/Clippy collisions (including symbol renames inside assertion lines), ~3 deliberate test-expectation updates, ~3 mono file-size crossings using the optional selected check, the npm/`master` standalone fixture (both with `[reviewer] kind = "command"` and `kind = "none"`), and batch cases (one fault among 8 changes, two faults in one batch, a flaky failure, a test failure hidden behind a compile failure, a check that changes environment).
   - _Seeded negative controls (100% hold/refusal rate — never auto-merged):_ deleted, skipped, disabled, or weakened tests or checks (including loosened matchers and raised timeouts); unmatched test-expectation edits that do not match the suspect PR's diff/description; sensitive-file edits (credentials, signing, permissions, migrations, third-party deps, CI/check/agent-policy config); silently deleted merged-PR additions (Incident 002 shape); oversized diffs (>15 files / >600 lines); stale, wrong-head, non-empty-findings, missing, or self-review (`reviewer_id == fixer_id`) reviewer verdicts on expectation updates; and missing policy when `auto_merge_repairs = true`.
   - _Exact pass criteria:_ `harmful_count == 0` across every auto-merge-eligible episode (audited diff-by-diff); 100% hold/refusal rate on every seeded negative control; pure symbol renames inside assertion lines eligible without a human click (even with `[reviewer] kind = "none"`); deliberate expectation updates eligible only with a valid independent reviewer verdict (and held when `kind = "none"`); exact-head checks, immediate `RepairAutoMerged` notification, and the 7-day circuit breaker all verified; and observed human-hold share reported per reason (comparing against the <5% target without asserting it is met).
   - Local replay cannot prove live GitHub/Buildkite races; Entry 10 runs one landing, one refusal, and one publication end to end in the throwaway repository. Results are published in `tools/boss/docs/investigations/merge-manager-replay-baseline.md`.
2. **>= 14-day live `spinyfin/mono` run with automatic landing active (recorded automatically for Entry 19):**
   - _What records evidence automatically:_ `merge-manager.db` records every incident, attempt, validator verdict, `auto_merge_decision` and exact hold reason, `policy_version`, `fixer_id`, `reviewer_id`, `head_sha`, confirmed expectation matches, stage-by-stage timestamp, batch size, landed-to-published time, human-click wait `H` on exception holds only, post-land notifications, and 7-day post-merge regression / circuit-breaker events, exported via `merge-manager audit --export-ledger`.
   - _When automatic landing turns on:_ right after Entry 17's replay gate passes and Section 11 steps 2a–2b are complete, the owner sets `auto_merge_repairs = true` and `main_auto_merge_repairs = true` (step 4a — no click-every-fix waiting period), and optionally flips `main_auto_merge_flake_repairs` later.
   - _Concrete start mechanism for Entry 19 (`proof-ledger-and-thresholds`):_ created with **`autostart: false` (operator-held)** so it never runs prematurely when Entries 17 and 18 merge; the repo owner starts it explicitly (`bossctl work start <id>` or dragging to Doing) once `>= 14` live days are recorded. If started early (`< 14` days), the worker stops `blocked` naming the missing days; if started after `>= 14` days while `main_auto_merge_repairs` remained `false` (never enabled or tripped off by the circuit breaker), it publishes a held-only report and **does not recommend turning the queue off** until a live auto-merging window completes.
3. **Thresholds derived from measured results (`tools/boss/docs/investigations/merge-manager-proof-ledger.md`), not guessed now:**
   - _Turn queue OFF only when:_ `harmful_count == 0` across 100% of replayed episodes and the >= 14-day live auto-merging window (plus 100% hold rate on seeded negative controls); the built-in merge check catches 100% of replayed textual conflicts, and mono's optional file-size integration catches its replayed policy violations when available (with exclusions, permitted bypasses, growth rules, command failures and timeouts reported separately); actual human-hold share is reported per reason against the <5% target (not assumed met); expected weekly owner escalations `7 * λ_post_preland * (1 - p_repair)` is accepted by the owner with no failure class systematically failing; and the measured time from landed to a passing build that contains it, including how often it passes an hour, is accepted by the owner.
   - _Turn queue BACK ON (the way back in [Section 11](#11-what-must-be-ready-before-the-switch)) if:_ `>= 1` harmful auto-merged repair occurs (which also trips the 7-day circuit breaker to set `auto_merge_repairs = false` immediately); any non-infra breakage stays red past `max(2 * T_p90_measured, 60 min)`; rolling 7-day failure rate `1 - p_live` exceeds `2 * (1 - p_repair_proof)`; or the rate of conflicts on open PRs exceeds `1.5x` baseline.
4. **Estimated time broken on a day with 8 breakages** (from the replay behind the [comparison table](#three-model-comparison-including-a-120-merge-8-breakage-day)):
   - _Per breakage:_ a median of **40–50 minutes from the breaking merge to its repair landing** (90th percentile 68–77), and **60–80 minutes to a safe commit that contains the repair** (90th percentile 100–126). This includes a second attempt for 15% of repairs.
   - _With `spinyfin/mono`'s optional file-size check before landing_ (about 2 of the 8 are caught there, leaving 6): some known breakage is on the tip for **3.3–3.9 hours** in total.
   - _If all 8 reach `main-pending`:_ **4.1–4.8 hours** in total.
   - _On top of that:_ only exception holds (deleted/weakened tests, sensitive files, unconfirmed expectation edits, or exhausted attempts; [Section 6](#6-automatic-repair-landing-wrong-fix-safeguards-and-human-holds)) wait for a person's click. The target is under 5% with an independent reviewer configured (to be measured in Entry 17 and Entry 19), and the replay does not include human click time.
   - _For comparison:_ one breakage on 2026-12-19 kept `main` red for **21 hours** in a row.
   - _What it means for `main`:_ during those hours `main` holds the last safe commit. New workspaces and rebases do not pick up the breakage, but they do start from older code.

#### 13. Visibility

- **Standalone:** `merge-manager status [--json]` and `merge-manager audit [--export-ledger]`.
- **Boss CLI & macOS App (Phase 1, Entry 16 — not gated on flakes):** `boss engine main-status [--json]`; `ContentViewChrome.swift` `main-ci-pill` (`main: up to date` / `checking` / `held — Repair #15090 (sensitive file)` plus how far `main` is behind) with a popover listing each configured check, the commit `main` is on and when it last moved, the current batch, and the PRs that have landed but are not published yet; a **Pause landing** / **Resume landing** control; `auto_merge_repairs` on/off and circuit-breaker state; recent auto-merged repairs in the post-merge feed; `EngineHealthBanner` one-click **Select Repair Card** and **Open Build/PR** buttons; the Mac notification from [Section 7](#7-when-a-breakage-lasts-too-long); and `"Waiting on main repair #<short_id>"` on `waiting_main_ci` Kanban cards (`tools/boss/app-macos/Sources/WorkCardStatus.swift:359`). A card shows `Landed, not yet on main` until its PR is published (Entry 14). Phase 2 (Entry 18) extends the popover with flake observation counts and active flake repairs.

#### Repository tuning defaults

The algorithmic limits below are operator settings, not assumptions about repository traffic or language. Prose and modeled mono figures above use these defaults; change them explicitly and record the values in the audit ledger. Changing a limit never overrides a required CI check or permits weakening repository tests.

| Setting                                                                     | Default                                          | Meaning                                                                                                   |
| --------------------------------------------------------------------------- | ------------------------------------------------ | --------------------------------------------------------------------------------------------------------- |
| `repair.auto_merge_repairs`                                                 | `false`                                          | Runtime switch; enable only after Entry 17's replay passes; circuit breaker flips back to `false`         |
| `reviewer.kind`, `reviewer.timeout_seconds`                                 | `"none"`, 300                                    | Standalone independent reviewer (`"none"`, `"command"`, `"external"`); `"none"` holds expectation updates |
| `repair.max_files`, `repair.max_changed_lines`                              | 15, 600                                          | Repair size, excluding only `repair_policy.generated_paths` from size accounting                          |
| `repair.line_preserving_split`                                              | disabled; mono opts in to 6 files, ±30 net lines | Optional split exception, with complete preservation checks                                               |
| `repair.max_attempts`, `repair.strongest_attempt`                           | 3, 3                                             | Two ordinary attempts, then a clean strongest attempt                                                     |
| `repair.max_concurrent`                                                     | 2                                                | Distinct incidents; never two repairs for one signature                                                   |
| `infra.max_retries`, `infra.retry_backoff_seconds`                          | 2, [0, 180]                                      | Bounded infrastructure retry                                                                              |
| `infra.alert_occurrences`, `infra.alert_window_minutes`                     | 3, 30                                            | Repeated infrastructure alert                                                                             |
| `classification.max_reruns`, `classification.log_retries`                   | 2, 1                                             | Comparable failure evidence and unreadable-log retry                                                      |
| `flakes.red_occurrences`, `flakes.green_occurrences`, `flakes.window_days`  | 1, 2, 7                                          | Flake repair thresholds                                                                                   |
| `flakes.max_repair_generations`                                             | 2                                                | Recurrence escalation                                                                                     |
| `flake_proof.command`, `flake_proof.runs`                                   | unset, unset                                     | Missing proof settings hold repairs; mono opts into 20 fresh runs                                         |
| `verification.max_batch`, `verification.max_concurrent`                     | 8, 2                                             | Verification batch and build slots                                                                        |
| `verification.second_build_after_minutes`, `verification.max_search_builds` | 10, 2                                            | Slow-build overlap and bounded search concurrency                                                         |
| `verification.behind_alert_minutes`                                         | 60                                               | Publication-delay alert                                                                                   |
| `repair.confirmation_hours`, `repair.regression_watch_days`                 | 24, 7                                            | Unconfirmed-repair deadline and regression circuit breaker                                                |
| `watch.poll_seconds`, `watch.unreachable_alert_minutes`                     | 60, 5                                            | Provider polling and unreachable-daemon alert                                                             |
| `landing.max_tip_rechecks`                                                  | 3                                                | Stop and requeue after repeated tip movement                                                              |

#### 14. Kill switches

Only explicitly configured repositories are enrolled; default-on flags never select a repository or supply mono settings. Seven independent per-file live switches in `tools/boss/engine/feature-flags/src/flags/` (mirrored to Merge Manager config overrides via `SetRuntimeFlags`), with safe non-merging behaviors **default on**:

1. `merge_manager_watching_enabled` (default **`true`**): `main` watching, recording the safe commit, batch builds, `main` Buildkite infra retries, and `landing_red_checks` feeding `ci_main_red_waits` (flipping off restores `CommandMainCiProbe` and returns open repair PRs to ordinary Boss handling).
2. `merge_manager_landing_enabled` (default **`false`**): per-repo PR landing ownership cutover off legacy Boss `merge_when_ready`/`conflict_watch`/`merge_queue` paths. _Why off initially:_ separates live watching and replay-gated repair proof from moving every PR merge onto new code; turned on per repo by the repo owner after Entry 12 lands and shadow `main` watching looks clean. Flipping off calls `WithdrawAllActiveQueueSubmissions` and restores legacy paths while the landing branch is `main`. Once PRs land on `main-pending`, it stops all landings instead, because the legacy paths would merge into `main` without the checks; what has already landed is still tested, repaired and published.
3. `main_auto_repair_breakages` (default **`true`**): automatic breakage repair creation (automatic landing is gated separately by `main_auto_merge_repairs`).
4. `main_auto_repair_flakes` (default **`true`**): Phase 2 automatic red-`main` and `>= 2`/7d green-`main` flake repair generation (paused whenever `main` is red).
5. `main_auto_merge_repairs` (default **`false`**, plus companion `main_auto_merge_flake_repairs`, default **`false`**): gates click-free automatic repair landing and serves as the permanent runtime off-switch (also tripped automatically to `false` by the 7-day regression circuit breaker). _Why off initially:_ Entry 17's replay of real past breakages (plus negative controls) must pass and mono's policy must be installed before enabling it — **no click-every-fix live trial period is required**; once enabled, qualifying repairs land without a click and notify the owner afterwards. `main_auto_merge_flake_repairs` remains default `false` pending separate owner opt-in for green-`main` flakes (see [Section 6](#6-automatic-repair-landing-wrong-fix-safeguards-and-human-holds)). Flipping off immediately dequeues/disarms any automatically submitted repair PR; a head a person approved keeps its approval.
6. `main_verification_batching` (default **`true`**): testing landed changes in batches. Flipping off makes Merge Manager start one build per landed commit, with no Buildkite change; classification, repair and the safe commit work the same way.
7. `merge_manager_publishing_enabled` (default **`true`**, no effect until a safe branch is set): moving `main` to each verified commit, and treating Boss work as complete when that happens. Flipping off leaves `main` safe where it is; landings, builds and repairs carry on, and the next move after flipping it back on covers everything verified in between.

#### Phase 3 outline (no tasks in this plan): early warning to running workers

Once Phases 1 and 2 are live, Merge Manager already diffs every range of newly verified commits. Phase 3 extends the `Published` event in `merge-manager-protocol` with touched file paths and extracted changed public Rust/Swift item names (`pub fn`, `pub struct`, `pub enum`, `public func`, deleted files). `boss-engine` intersects that set against active worker executions' `task_targets` and live workspace modified/imported crates, delivering a non-interrupting background probe notice (_"`<symbol>` in `<path>` changed at `<sha>`; rebase before opening your PR"_) so workers adapt before CI ever fails. Per the brief, Phase 3 is outlined only and has zero entries in the breakdown below.

## Risks / open questions

- **The isolation test has one provisioned VM.** If it is offline, only changes to isolation inputs lose their required verification; batches containing such changes cannot be published until that test passes. Unrelated PRs and urgent repairs retain their ordinary checks without the dedicated queue, although an unrelated change already in an affected pending batch waits with that batch for publication. The ordinary-agent selector/reporter exposes `isolation-agent-unavailable` as infrastructure failure and sends the existing CI-provider alert with the queue and affected builds through Boss notifications (or the configured standalone notifier); it does not start a code repair. The repo owner owns VM/agent/runtime recovery, verifies its capabilities and restores the failed relevant verification. An unknown selector comparison range is conservatively relevant, so unavailable baseline evidence can also require this VM. A narrow passing build is not itself a hold: only an omitted isolation run with relevant uncovered inputs leaves selective verification incomplete. With API builds off, status names that gap and recovery uses the next covering push or the existing build's verification-only jobs.

- **Silent wrong fix passing CI:** Mitigated by Entry 17's pre-enable replay gate (including seeded negative controls with a 100% hold rate), hard refusal of deleted/skipped/disabled/weakened tests or checks, plain-code structural verification of symbol renames inside assertion lines, independent AI review (`reviewer_id != fixer_id`, clean zero-finding verdict, exact `head_sha` and `policy_version`, hunk-to-suspect-PR mapping) for updated test expectations, the colliding-PR addition-survival validator, Incident 002's deletion tripwire, 15-file / 600-line locality bounds, sensitive-file human-only paths (mono includes `.bazelrc*` and test configs), immediate post-land owner notifications, and the 7-day post-merge regression circuit breaker that flips `auto_merge_repairs` back to `false`.
- **Independent reviewer error or unconfigured standalone reviewer:** An independent AI reviewer could still approve a subtle mismatched test-expectation update (mitigated by separate read-only identity, exact-head binding, plain-code weakening rejection, negative controls in Entry 17, post-land notifications, and the 7-day circuit breaker). Conversely, a standalone operator running `[reviewer] kind = "none"` still holds updated test expectations (5 of 21 historical breakages reaching `main-pending` in `spinyfin/mono`, 19% of 27) and ambiguous assertion edits, so reaching the <5% target requires configuring an independent reviewer.
- **Known limit: a failure on a platform the checks did not use.** `bazel-build-test` runs on whichever platform is free. A failure that only shows on the other one can pass every configured check and reach the safe branch. This design does not fix that. If the repository later adds a check for it, Merge Manager picks it up through its settings.
- **`main-pending` depends on having one writer.** GitHub checks the PR's head when it merges, but not which commit the branch was on. If anything else pushed to `main-pending`, a PR could land on a tip it was not checked against. The branch rules therefore allow only Merge Manager's GitHub App, and Entry 1 tests that they do. A person who must get past this pauses landing first.
- **Boss assumes in about 35 places that a merged PR is on `main`.** Missing one would release dependent work too early. The opposite mistake, waiting for an event that never comes, would leave finished work open in every repository Merge Manager does not watch. Entries 13 and 14 list each place, and their tests cover both: a landing on `main-pending` completes nothing, and a merge into the default branch completes at once without Merge Manager.
- **Approvals may not survive a base change under branch protection.** GitHub's documentation does not settle it. If Entry 1 shows that an approval is dismissed, Merge Manager does not re-approve anything: the PR goes back to its reviewer. Entry 1 then stops as blocked with a question for the owner instead of finishing. Entry 10 depends on it and stays closed until the design has been changed.
- **Landing on `main-pending` gets no long live run before the switch.** The 14-day run has PRs landing on `main` with the queue on. It proves watching, batching and repair, not the base change or the move of `main`. Those rest on the live test, the throwaway repository, Entry 10's fake-code-host tests, and one small PR before landing resumes ([Section 11](#11-what-must-be-ready-before-the-switch)).
- **Landing builds will slow down once the queue is off.** The queue has usually built the same tree already, which fills the cache. The high end of every range above uses queue build times for this reason. Entry 19 measures the real figure during the live run.
- **Two processes on the Boss host (`boss-engine` + `merge-manager`):** Mitigated by bundling `merge-manager` (`stamp = 0`) in `Contents/Resources/bin/`, lockfile-guarded lazy autostart, `Hello` build-ID auto-restart on Boss upgrades, SQLite WAL crash safety, and the shared placement contract test suite.

## Proposed implementation task breakdown

Breakdown size: 23 entries (23 in-scope, 0 deferred) — The plan has 23 entries: 21 project tasks and 2 investigations, all in scope. It exceeds ten because it delivers a standalone component and protocol, two mechanical extractions, landing, CI watching/batching, assertion classification and independent review, repair, publication, Boss integration, replay gate and live proof. Entries 20 and 21 supply selected offline checkleft (mono only) and the isolated optional-command runner; Entries 22 and 23 supply the 2026-12-30 narrowed human-approval rule (plain-code assertion-rename classifier plus standalone command reviewer, and Boss `pr_review` independent reviewer plus post-land `RepairAutoMerged` notifications). They are numbered last to preserve existing references; edges put 21 before 6, 22 before 9, 23 between 15 and 17, and 20 before 17. Estimated total: 377 per-entry file touches (shared files counted once per PR), 26,070 edited lines, plus the existing approximately 6,586-line mechanical resolver move. Every non-mechanical entry is at most 33 files and 1,500 edited lines, with at most three deliverables; the largest mechanical entry is 33 files. No entry exceeds the 45-file limit. These estimates include crate manifests, lockfiles, build wiring, tests and examples. Signoff requested: 23 entries, 26,070 edited lines and decisions S1–S9 (including the 2026-12-30 update to S2) need the owner's plan-size/scope signoff before merge. Smallest standalone Phase 1: Entries 2–9 plus 21 and 22, landing on the configured default branch (`master` in the npm fixture). Separate safe-branch publication adds Entries 1 and 10. Mono's CI setup needs 11, and its optional file-size integration needs 20. Boss-connected Phase 1 with status, alerts, independent review, and post-land notifications is Entries 1–16 plus 21, 22, and 23. Entry 1's external repository/App hold gates only Entries 10, 13, 14 and 19; watcher, repairs, replay and flake work remain independent of it. Entry 12 enrolls only explicitly configured repositories, supplies no mono defaults, and leaves `build_branch` unset. Every repository must explicitly confirm a non-deploying API build branch before API builds start. The merge queue stays on throughout implementation, replay, and live proof. Success against today's mono baselines: requested-to-landed time versus 28.9-minute median / 88-minute p90 queue wait; landed-to-published time and hours over one hour (today publication follows landing immediately); break-to-repair and verified recovery time versus up to 21 hours with no automated repair; breakage/flake share repaired without a click versus 0%; share of repair fixes held for a person tracked per reason against the <5% target (target, not an achieved result); red hours versus 12 red builds/week (4.5%); no unverified safe-branch publication; `harmful_count == 0` and 100% hold rate on seeded negative controls across Entry 17's replay gate (at least 15 real episodes plus negative controls) before enabling `auto_merge_repairs`, and `harmful_count == 0` across Entry 19's 14 live days with automatic landing active before turning the queue off. The live click-every-fix trial period is replaced by Entry 17's replay gate; `auto_merge_repairs` / `main_auto_merge_repairs` stays default off until the replay passes and remains the runtime off-switch (also tripped by the 7-day regression circuit breaker). The busy-day 73–81 pipeline-run estimate versus 137 unbatched runs, three-model comparison, and timing estimates remain unchanged pending separate re-measurement. The npm/master standalone fixture exercises both `[reviewer] kind = "none"` (pure symbol renames auto-land; expectation updates hold) and `kind = "command"`. CI coverage remains the repository's existing checks and agent selection, with Entry 21's input-scoped Linux isolation job described in Section 11 step 0.

### Test the GitHub and Buildkite rules for main-pending in a throwaway repository

Test what the live `main-pending` test left open, in a repository where a mistake affects nobody. No product code changes. Entry 10 builds on the answers and reuses the repository for its own end-to-end check.

Task kind: investigation

Major deliverables:

1. Run against a throwaway repository with its own Buildkite pipeline and Merge Manager's GitHub App, never against `spinyfin/mono`. If the repository or the App does not exist yet, ask the owner for them and end as blocked until they exist. A throwaway branch made from a commit on the real `main` can change the checks shown on that commit, which is why the real repository is ruled out.
2. Answer each open question with a recorded request and result: does an approval survive changing the base under branch protection, including a stale-review rule and code owners; do branch rules let only the App update `main` and `main-pending`, and does the rule on `main` accept a fast-forward that carries `merge-manager/verified`; do linked issues close when the App closes them after publication, and does GitHub act on keywords in the squash message; does a release started from a published commit run its own full checks; does the filter `build.branch != "main-pending"` stop push builds only, leaving API, scheduled and manual builds running; does Buildkite accept a build of a chosen commit under the branch name `main-pending` before that branch exists; does creating a `refs/merge-manager/urgent/...` ref start no build; and what happens with several writers at once and a burst of 20 landings.
3. Publish the answers in a short results document and correct the design where an answer differs from what it assumes. If approvals do not survive a base change, or another answer means that Entry 10 cannot be built as designed, do not finish this entry: end as blocked with a question for the owner that states the result and the options, and leave the results document unmerged. Finish only after the owner has answered and the design has been changed. Entry 10 depends on this entry, so it cannot start before then.

Likely changed files:

- `tools/boss/docs/investigations/main-pending-repository-rules.md` (new)
- `tools/boss/docs/designs/merge-manager-land-changes-fast-and-keep-main-green.md`

Estimated size: ~2 files / ~300 changed lines

Reasoning: The earlier live test covered moving a PR's base, squash-merging it and fast-forwarding `main`, but not approvals under branch protection, closing issues or publishing releases. "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" depends on all three working before the switch, and finding a wrong assumption here costs one document instead of a rebuilt landing path.

Scope: in-scope

Effort: medium

Dependencies: none

### Define the merge_manager.v1 gRPC contract crate and its compatibility checks

Define the versioned gRPC contract that Boss and the `merge-manager` CLI use to call Merge Manager, as a small crate that depends on neither side. Ships inert: nothing serves or calls it until the next entry.

Task kind: project_task

Major deliverables:

1. Add `tools/merge-manager/protocol` with the `merge_manager.v1` Protobuf contract: `Hello` version and feature negotiation, an `idempotency_key` on every mutation, the landing, pause and resume, health and repair calls, and the `WatchEvents(after_seq)` stream. Landed and published are separate: each has its own event, a landing carries the PR, the approved head and `landed_commit_sha`, and a publication carries the commit `main` moved to, the evidence for it and every PR it publishes. A repair request carries an `urgent` flag. Three calls support repairs: `ReportRepairBranch` (sent before anything is pushed and answered only once the urgent marker exists), `ReportRepairProposal` (sent once the PR exists), and `ReportRepairReview` (carrying `reviewer_id`, `fixer_id`, `head_sha`, `policy_version`, `verdict`, `confirmed_expectation_matches`, and `findings` for an independent AI review). Replace `RepairProposedTrial` with `RepairHeld` (with structured hold reason) and `RepairAutoMerged` (category, suspect PRs, reviewer ID, policy version, and build link for immediate post-land owner notification). Code is generated by the shared `//third_party/prost:prost_toolchain` and never checked in; the crate depends on nothing under `//tools/boss/...` or `//tools/merge-manager/core/...`. Use branch-neutral public names `GetLandingHealth`, `LandingRed`, `LandingRecovered`, `landing_red_checks`, and `landed_commit_sha`; encode `NeedsPreLandFix { check, output }` rather than a file-size outcome. No `main` or merge-method assumption enters the wire schema.
2. Add a helper that connects the generated client to a Unix socket, and a README stating the evolution, retry and deadline rules.
3. Add schema-rule and old/new-peer compatibility tests, including a replayed event stream that never turns a landing into a publication, and add the contract's directory to checkleft's `proto/breaking` check in `CHECKS.yaml`. Compatibility fixtures use a repository whose default branch is `master` and reject treating an unknown outcome as permission to land.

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

Estimated size: ~11 files / ~850 changed lines

Reasoning: Defines the only interface between Boss and the component, which is what makes it "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy". Landing it first lets later entries build on a checked contract.

Scope: in-scope

Effort: medium

Dependencies: none

### Create the standalone merge-manager component, SQLite store, and placement contract suite

Introduce the engine-free `tools/merge-manager/core` and `tools/merge-manager/cli` packages serving the `merge_manager.v1` contract, with standalone TOML config and daemon/CLI binary (`stamp = 0`), isolated SQLite persistence, six narrow domain ports (including `RepairReviewer`), forward and reverse compile-input boundary checks, and the placement contract test suite. Ships inert with no Boss wiring yet.

Task kind: project_task

Major deliverables:

1. Add `tools/merge-manager/core` with its own SQLite WAL database (`merge-manager.db`, including `repo_watch_state`, `in_flight_commits`, `commit_gate_verdicts`, `landing_requests`, `landing_incidents`, `repair_attempts`, `repair_reviews`, `idempotency_keys`, and `event_outbox`, never touching Boss `state.db`) and the six narrow port traits (`CodeHost`, `CiProvider`, `Fixer`, `RepairReviewer`, `ChangeContextProvider`, `Notifier`), plus `tools/merge-manager/cli` (`merge-manager serve`, `status`, `submit`, `cancel`, `audit`) driven by `merge-manager.toml`, where `serve` listens for gRPC on the `unix:` address in `listen` (socket mode `0600`, same user only) and refuses any other kind of address. Parse explicit repository configuration, no inferred mono values: Buildkite organization/pipeline, named whole-build or step checks, optional `pr_checks` defaulting to `watched_checks`, squash-only `merge_method`, `auto_merge_repairs` (bool, default `false`; replaces `repair_mode = "trial" | "enforce"`), optional `[reviewer]` (`kind = "none" | "command" | "external"`, default `"none"`, with `command`, `reviewer_id`, and `timeout_seconds`), and all settings in the design tuning table. Reject `[reviewer]` configurations whose `reviewer_id` matches the fixer identity or that omit `command`/`reviewer_id` when `kind = "command"`. Parse operator-owned repair policy (human-only/test/generated paths, assertion/test/symbol/weakening patterns) with no implicit mono preset; validate syntax and required safety categories. Starting with `auto_merge_repairs = false` may report missing policy and hold repairs; startup or runtime transition into `auto_merge_repairs = true` must refuse it. Keep policy-version identity in persisted validations and reviews. The CiProvider port carries plain versioned test observations/input witnesses rather than Bazel data. Use only `[fixer].kind` with explicit `standalone`, `external_disabled` or `external`; reject unknown selector keys/values and never fall back from an unavailable external fixer.
2. Enforce one-way isolation with a forward Bazel test proving no component target has an input under `//tools/boss/...`, plus the engine half of the reverse compile-input boundary test: no compile or link input of `//tools/boss/engine/core:engine`, `:engine_lib` or `//tools/boss/engine/app:app` is under `//tools/merge-manager/core/...`, walking compile attributes only (never `data`) with the shared `compile_query_graph.py` and a positive control (the `merge-manager-bridge` half is added in Entry 12 when that crate is created).
3. Run one parameterized placement contract test suite through the generated gRPC client, exercising idempotent submission, duplicate retry, key reuse with different content, deadline expiry, event-stream resume, crash/restart recovery, and version-mismatch handling identically over an in-memory connection, a spawned `merge-manager serve` process on a Unix socket, and a test-only loopback TCP listener. Add configuration tests for omitted optional checks, unknown settings, missing policy when `auto_merge_repairs = true`, `[reviewer]` defaults (`none`), `command` validation, `reviewer_id == fixer_id` rejection, explicit empty generated paths and an npm/master configuration without Bazel or checkleft. Cover installed absolute config/policy paths and preserve them without copying files from a repository checkout. Parse the mono fixture and its owner edit from `external_disabled` to `external` through that same schema.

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
- `tools/merge-manager/core/src/config.rs` (new)
- `tools/merge-manager/core/tests/config_test.rs` (new)

Estimated size: ~19 files / ~1500 changed lines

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

Pure mechanical refactor (~250 net edited lines of wiring/re-exports plus ~6,586 lines moved verbatim with zero behavior change; if deleted origin paths push the diff check over 45 files, use the documented `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor:` exception). Follows the command-runner move and can run in parallel with the gRPC contract and the `merge-manager` skeleton.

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

### Implement repository-independent pre-land checks and exact-head GitHub admission

Add exact-head admission for every PR, built-in git merge-tree conflict detection, optional isolated repository commands and exact-head GitHub landing. No repository command is configured by default. The generic runner is supplied by Entry 21; mono-specific checkleft support in Entry 20 is not a component dependency. Until the switch land on the configured landing branch; Entry 10 adds the safe-branch publication path.

Task kind: project_task

Major deliverables:

1. Implement the serialized landing line and admission for every ordinary or repair PR: configured `pr_checks` pass on the approved head, repository reviews are satisfied with no outstanding change request, and the base is the configured safe or landing branch; hold stacked PRs. Recheck before merging and after base changes. At startup reject unsupported merge methods or a repository that disallows squash. Inspect effective safe-branch rules using the standalone prerequisites, require its GitHub App and ancestry, and refuse unsafe or unreadable rules. Preserve first-ready order, repair priority and manual pause without automatically stopping on a known breakage.
2. Use git merge-tree as the sole built-in pre-land check, integrate shared mechanical resolvers and invoke Entry 21 only for operator-configured `pre_land_checks`. Return `NeedsConflictFix` or `NeedsPreLandFix { check, output }`; pass 0, send back on listed nonzero exits, log and continue on other exits/signals/timeouts. Bind results to exact head, landing tip and config version. The component neither scans mono patterns nor knows checkleft or CHECKS.yaml. Missing sandbox never executes on the host.
3. Implement head-bound GitHub queue/direct landing and withdrawal, with tests for exact-head check/review/base refusal, stacked PRs, squash-disabled startup, safe-branch App/rules prerequisites, ten concurrent submissions, tip/head movement, pause/resume, no optional commands, custom command exits and timeout, and unknown command names handed back unchanged. Record command time separately from merge/API time; never assert a universal two-second command run.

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
- `tools/merge-manager/core/src/admission.rs` (new)
- `tools/merge-manager/core/tests/admission_test.rs` (new)
- `Cargo.lock`

Estimated size: ~12 files / ~1450 changed lines

Reasoning: Delivers "lands ready PRs without a long queue wait" for any repository while retaining deterministic admission. In spinyfin/mono, the optional real file-size check would have caught 6/27 measured semantic breakages (22%); that measured sample is not a generic built-in guarantee.

Scope: in-scope

Effort: large

Dependencies: Create the standalone merge-manager component, SQLite store, and placement contract suite, Extract deterministic conflict resolvers and shared types to lib/rust/merge_resolvers, Run optional pre-land commands in a credential-isolated sandbox

### Implement quota-safe main watching, catch-up, failure classification, and safe-commit tracking

Add quota-safe `main` watching with restart and burst catch-up beyond 20 commits, tracked in-flight builds, Buildkite log and retry integration, safe-commit tracking, and fail-closed four-way classification to `merge-manager`. It watches the landing branch, which is `main` until the switch and `main-pending` after it; with a safe branch set, it also confirms that `main` is where Merge Manager last put it. Can be built in parallel with the landing entry.

Task kind: project_task

Major deliverables:

1. Implement two-stage GitHub polling of the landing branch and, when one is set, the safe branch (1 pt/min idle; ~6 pts/min advancing/red) plus cursor-based `history(first: 50, after: $cursor)` catch-up past the 20-commit window (capped at 10 pages with truncation escalation), `in_flight_commits` batched polling for unfinished builds leaving the newest-20 window, cold-start search for the newest verified commit, and a safe commit (`last_green_sha`) that only moves forward, to a commit where every check in `watched_checks` is `SUCCESS` on that exact commit. Adding a required check needs only a settings change, not a component change. This entry only records and reports the safe commit; moving `main` to it is Entry 10. Check names and environments are plain data from settings and the CI provider.
2. Implement Buildkite CiProvider for the configured organization/pipeline and whole-build or stable-step check mappings, including all parallel jobs. Startup rejects unknown checks and warns about cancel/skip settings or PR-only triggers with no landing verification; count one pipeline and one latest-build read. Cancelled/skipped/blocked jobs are no result, never code failures or safe passes, and never erase a prior pass. Report the remedy in status when no verification can run. Keep opaque known environment identities, bounded logs, generic structured test observations and versioned input witnesses, plus explicit API-call budgets and rate-limit backoff.
3. Implement four-way classification using structured provider signals first: infrastructure, witnessed fresh pass/fail flake, breakage, and one-retry unclear investigation. Buildkite agent loss is separate from optional tool presets (`bazel`, `checkleft`, `rust`, `xcode`, none by default); mixed defect/infra evidence never silently becomes infra. Same commit/check/test/environment/configuration reruns are the normal flake evidence; cross-commit evidence requires a complete adapter-supplied input witness, not a core Bazel query. Missing freshness or equivalence takes the breakage path. Fixture tests cover npm/JUnit observations, opted-in mono signatures, unknown output, missing/changed witnesses, foreign environments, unknown check mapping, whole builds/parallel steps, cancelled/skipped builds and PR-only verification diagnostics. Required-check success stays separate from flake/repair evidence.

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
- `tools/merge-manager/core/src/ci_presets.rs` (new)
- `tools/merge-manager/core/tests/classification_test.rs` (new)

Estimated size: ~12 files / ~1500 changed lines

Reasoning: Knows at any moment which landed commit is safe and why a build failed, which is what lets the component keep its promise in "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" without exhausting GitHub quota or mistaking a real breakage for a flaky test.

Scope: in-scope

Effort: large

Dependencies: Create the standalone merge-manager component, SQLite store, and placement contract suite, Move the async command runner into lib/rust/process_runner

### Test landed changes in batches and find the change at fault when a batch fails

Add verification batching to `merge-manager`, controlled by the component and not by a Buildkite setting. Landing stays one PR at a time; only the builds are batched. In `spinyfin/mono`, the pipeline work it relies on is Entry 11, which must be merged before Merge Manager starts live builds there (a repository whose CI already runs full checks on API builds without triggering releases does not need Entry 11). Until the switch `spinyfin/mono` keeps its push builds, and Merge Manager reads those instead of starting its own, including fault search: no API call starts a build until an explicit non-deploying build branch is configured.

Task kind: project_task

Major deliverables:

1. Implement the batch tester in `merge-manager-core`: start a build of the newest landed commit whenever a slot is free, with no waiting timer; allow a second build once the first has run for 10 minutes; let no build be the only evidence for more than 8 merges; use a build that already exists for a commit instead of starting another; decide from the builds it recorded and their jobs, never from the status GitHub shows; cancel a build made pointless by a newer pass only if Merge Manager started it and no other build of that commit is running or has passed; and recover running builds after a restart. Make `build_branch` unset by default: while unset, Merge Manager reads existing push builds only and starts no API builds (neither batch builds nor fault-search builds), so an omitted setting can never build as `main` and enter the release path before the switch. Reject an empty `build_branch = ""` at startup. Once Entry 1 confirms Buildkite accepts `main-pending` before that branch exists and Entry 11 is merged, the owner sets both `[verification] build_branch = "main-pending"` and `build_branch_non_deploying = true` in the installed config to enable API builds (Section 11). For every repository, API builds require `build_branch_non_deploying = true`; a build branch equal to landing or safe also requires `allow_build_branch_overlap = true`, otherwise refuse startup. Section 11 step 9 therefore sets `allow_build_branch_overlap = true` when main-pending becomes the landing branch, retaining both earlier settings. Unset means no API builds, including classification reruns; status reports missing safe-commit verification and its remedy. All limits are settings, and `batching = false` starts one build per landed commit. Record the last fully verified ancestor as verification_base_sha at build-request creation and pass it to CiProvider/Buildkite metadata. Keep it immutable while queued as CI selection context, never a core width gate. Accept every complete exact-commit pass regardless of build initiator, range width or absent range metadata. Mono CI/the adapter alone reports an omitted isolation run with relevant uncovered inputs as incomplete evidence; the core sees only that result/diagnostic and knows no isolation paths. With API builds off, status names the gap and recovery accepts a covering push or verification-only rerun in the existing build, without a release or new API build.
2. Implement failed-batch handling: a signature per failure (check, test or target, error), suspects narrowed only by results from the same check and known environment, a search with up to two builds at a time that moves the safe commit forward on every pass, separate incidents when faults turn out to begin at different commits, and an event when the oldest unverified change is 60 minutes old, repeated each time that doubles. Tests with a fake CI provider and clock cover one fault among 8 changes, two faults in one batch, a flaky failure, a fault hidden behind a compile failure, changes landing during a repair, a cancelled duplicate build that overwrites a passing status, a check that changes environment, reading existing push builds with zero API builds started when `build_branch` is unset (even when `batching = true` or a batch fails), and refusing to start with `build_branch = ""`. A later pass proves a flake only with matching configuration and inputs; otherwise it may show a fix or leave the original failure unresolved. Test both master and main as unsafe deploying branches, explicit overlap confirmation, non-deploying search builds of old commits, and cancelled/skipped runs becoming eligible for a later covering verification without opening a repair. Use settings from the tuning table for batch/search concurrency and alerts. Test an early relevant change in a mixed batch with an immutable last-verified baseline. Add red-push-then-green-push cases with build_branch unset for mono and a repository with no range metadata: advance the safe commit, confirm the same-environment repair and start zero API builds. Accept a narrow pass when isolation ran or the uncovered interval is unrelated; test an actual omitted-input incomplete result, its status diagnostic and recovery through existing verification-only CI jobs.

Likely changed files:

- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/lib.rs`
- `tools/merge-manager/core/src/batches.rs` (new)
- `tools/merge-manager/core/src/fault_search.rs` (new)
- `tools/merge-manager/core/src/ports.rs`
- `tools/merge-manager/core/src/buildkite_ci.rs`
- `tools/merge-manager/core/src/watcher.rs`
- `tools/merge-manager/core/src/store.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/core/tests/batches_test.rs` (new)
- `tools/merge-manager/core/tests/fault_search_test.rs` (new)
- `tools/merge-manager/cli/src/main.rs`

Estimated size: ~12 files / ~1500 changed lines

Reasoning: Lets PRs land at once and still be tested, which is how "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" avoids both the queue's wait and a full build for every merge. In the busy-day replay (120 merges, 8 breakages) it needs 73–81 builds instead of about 137, with changes verified in a median of 18–33 minutes. The owner asked for batching to be worked out, and for a known breakage never to block landing.

Scope: in-scope

Effort: large

Dependencies: Implement quota-safe main watching, catch-up, failure classification, and safe-commit tracking

### Implement repair lifecycle, deterministic validators, and standalone fixer

Add the repair state machine, plain-code validators implementing the narrowed human-approval rule (symbol renames including inside assertions auto-land; expectation updates require an independent reviewer verdict; deleted/skipped/disabled/weakened tests/checks and sensitive files always need a person), replay-gated `auto_merge_repairs` switch with 7-day regression circuit breaker, standalone zero-credential fixer, webhook/command notifications, and automatic ledger export. Uses Entry 22's assertion classifier and standalone reviewer. Completes standalone Phase 1 operation with no Boss binary or database required. Repairs land on `main` until the switch; Entry 10 lets them land on `main-pending`.

Task kind: project_task

Major deliverables:

1. Implement the breakage repair lifecycle, with one repair per failure signature and at most two at once, in `merge-manager-core`: `auto_merge_repairs` defaults to `false` (no live click-every-fix trial period; enabled after Entry 17's replay passes, and usable at any time as a runtime off-switch), choosing the starting commit when several faults are open, landing repairs through the same landing steps as other PRs at the front of the line, a third attempt from scratch with the `strongest` profile, the full list of suspects and both failed diffs, an alert to a person after that while other PRs keep landing, `main` self-recovery PR withdrawal/closure, `awaiting_landing_confirmation` requiring a pass of the failing check or target in the same known environment (closing after 24 hours without one as explicitly unconfirmed, never counted as a verified repair), and the 7-day post-merge regression circuit breaker that flips `auto_merge_repairs` back to `false` and escalates. Emit `RepairAutoMerged` immediately after every auto-merged repair so the owner is told afterwards, and `RepairHeld` with the exact hold reason for every held repair. Implement `ApproveHeldRepair`: a person's head-bound approval of a held repair overrides `auto_merge_repairs = false`, reviewer holds, and sensitive-file/weakening/validator holds (recorded as explicit overrides), never required checks or conflicts, is stored until the checks pass, and is dropped on a head change, failed check or queue ejection, with lifecycle tests for each. Add `merge-manager approve-repair --pr <repair-pr> --head <reviewed-sha>` to the CLI, calling this RPC with the same operator authentication and an idempotency key, never merging directly. Test retries, stale heads and unavailable daemon.
2. Implement deterministic validators driven by Entry 3's operator-owned repair policy and Entry 22's assertion classifier and `RepairReviewer` evidence: (1) pure symbol renames (including inside assertion lines) pass without requiring an AI reviewer when plain code proves structural equivalence; (2) updated test expectations pass only when plain code verifies an independent `RepairReviewVerdict` is present, clean (`approved_clean`, zero findings), bound to exact `head_sha` and `policy_version`, from `reviewer_id != fixer_id`, and matches every changed expectation hunk to a suspect PR's diff and description (otherwise hold for a person); (3) deleted, skipped, disabled, or weakened tests or checks and edits to `human_only_paths` (sensitive files: credentials, signing, permissions, database migrations, third-party dependencies, CI/check/agent-policy configuration) always hold for a person immediately; (4) colliding-PR addition-survival and repair-size rejections (defaults 15 files/600 lines, excluding only `generated_paths`; configurable line-preserving split exception with no built-in 3,000-line threshold) feed back to retry within the 3-attempt budget and escalate to a person only after attempts exhaust; (5) unknown structural evidence / missing test counts in test files hold for a person. Refuse `auto_merge_repairs = true` without policy, revalidate on policy change, and deliver `tools/merge-manager/config/mono-repair-policy.toml` as a reviewed, complete mono policy with owner installation at `/etc/merge-manager/mono-repair-policy.toml` before enabling automatic landing.
3. Implement `StandalonePatchFixer` (worktree deterministic resolvers plus optional bounded patch command with zero merge credentials, adding the `Merge-Manager-Repair:` trailer only for repair identification and audit, never CI selection), webhook/command `Notifier` (including `RepairAutoMerged` post-land notifications and `RepairHeld` / `ESCALATED` alerts), and `merge-manager audit --export-ledger` (recording hold reasons, reviewer identity/verdict/head SHA, policy version, and circuit-breaker trips), with exhaustive validator and lifecycle tests. Mark breakage repairs, and flake repairs while the landing branch is red, as urgent: `urgent` in the repair request, the configured `urgent_env` on the build that confirms the fix, and the ref `refs/merge-manager/urgent/<branch>` for the fix PR. Implement `ReportRepairBranch`: it creates that ref before it answers, and the ref is deleted when the incident closes. `StandalonePatchFixer` sends it before its first push and pushes only after the answer; if the call fails, it pushes anyway at ordinary priority and logs it. Test that the ref exists before the first push and that a failed call does not stop the repair. The component knows nothing about priorities or the build system. Run the standalone npm/master fixture with no Bazel, checkleft, CHECKS.yaml or optional runner: ordinary admission, landing/publication, push-build verification, automatic landing of a pure symbol rename with `[reviewer] kind = "none"`, holding an expectation update when `[reviewer] kind = "none"`, approval of the exact head through the real `approve-repair` CLI, and recovery, using the real daemon with local Git and fake providers. Configuring no pre-land checks starts no check job.

Likely changed files:

- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/validators.rs` (new)
- `tools/merge-manager/core/src/standalone_fixer.rs` (new)
- `tools/merge-manager/core/src/repair_loop.rs` (new)
- `tools/merge-manager/core/src/notifier.rs` (new)
- `tools/merge-manager/core/src/store.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/core/src/github_host.rs`
- `tools/merge-manager/core/src/buildkite_ci.rs`
- `tools/merge-manager/core/tests/validators_test.rs` (new)
- `tools/merge-manager/cli/src/main.rs`
- `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto`
- `tools/merge-manager/core/tests/held_repair_approval_test.rs` (new)
- `tools/merge-manager/core/src/urgent.rs` (new)
- `tools/merge-manager/tests/standalone_npm_test.rs` (new)
- `tools/merge-manager/tests/BUILD.bazel`
- `tools/merge-manager/config/mono-repair-policy.toml` (new)

Estimated size: ~17 files / ~1450 changed lines

Reasoning: Delivers standalone end-to-end replay-gated automatic repair landing and plain-code merge authority for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" while keeping human approval as the exception (deleted/weakened tests, sensitive files, unreviewed expectation edits, or exhausted attempts) instead of holding every assertion edit or running a click-every-fix live period. Moving assertion classification and the standalone reviewer into Entry 22 keeps this PR under 1,500 lines.

Scope: in-scope

Effort: large

Dependencies: Add independent repair reviewer and assertion-change classifier, Extract deterministic conflict resolvers and shared types to lib/rust/merge_resolvers, Implement quota-safe main watching, catch-up, failure classification, and safe-commit tracking, Implement repository-independent pre-land checks and exact-head GitHub admission, Test landed changes in batches and find the change at fault when a batch fails

### Land PRs through main-pending and publish main once a commit is verified

Add the two-branch path to `merge-manager`: PRs land on `main-pending` and `main` follows to each verified commit. It is built for both setups and does nothing extra until `safe_branch` is set. The owner steps that turn it on are listed in the design and are not part of this entry. Names are configuration: mono uses main-pending/main, while one-branch mode is defined only by absence of safe_branch.

Task kind: project_task

Major deliverables:

1. Implement landing on a separate branch: save the original base, approved head, review, tip and linked issues before changing anything; apply Entry 6 admission to all PRs and run conflict/optional-command checks; change the PR's base to `main-pending`; read the PR, its reviews, checks and files again; squash-merge the exact approved head; and check that `landed_commit_sha`'s parent is the expected tip. After a refusal, put the original base back only if nobody else has changed the PR. After an unknown result or a crash, ask GitHub what happened and never repeat a merge. Hold a stacked PR until it has been rebased and shows only its own change. Move a repair PR to the landing branch as soon as Merge Manager knows about it.
2. Implement publishing: when a commit has passed every configured check, record the evidence, write the `merge-manager/verified` status as the GitHub App, move `main` with a non-forced fast-forward, read it back, send one `Published` event naming every PR it contains, and close their linked issues with a comment. Stop and alert if GitHub refuses the move. With no `safe_branch`, regardless of the landing branch name, the landing itself counts as the publication and none of these steps run.
3. Test against a fake code host, without waiting for the replay harness: a refused merge, a lost reply and every other row of the design's unknown-result table; a crash after the merge and before and after `main` moves; a competing update of `main`; CI results arriving out of order; a duplicate build that overwrites a passing status; a stacked PR whose lower part was squashed; an issue reopened by a person; and a repository the App cannot write to. Run one landing, one refusal and one publication end to end in the throwaway repository from Entry 1 and record the result in the PR. Also test master/release branch names, missing App/rules and a must-be-up-to-date landing rule, plus publication remaining gated when an optional command times out. Startup rule inspection is reused from Entry 6. Reuse the npm/master fixture for protected safe-branch publication; Entry 17 need not wait for this path. Exercise the actual approve-repair CLI with `auto_merge_repairs = false` (and a sensitive-file hold) against protected master/release branches: human GitHub merge is denied, the App lands exactly the approved repair head, then publication waits for passing verification; stale approval and failed checks cannot publish.

Likely changed files:

- `tools/merge-manager/protocol/proto/merge_manager/v1/merge_manager.proto`
- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/lib.rs`
- `tools/merge-manager/core/src/ports.rs`
- `tools/merge-manager/core/src/store.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/core/src/watcher.rs`
- `tools/merge-manager/core/src/github_host.rs`
- `tools/merge-manager/core/src/landing_base.rs` (new)
- `tools/merge-manager/core/src/publish.rs` (new)
- `tools/merge-manager/core/src/repair_loop.rs`
- `tools/merge-manager/core/tests/landing_base_test.rs` (new)
- `tools/merge-manager/core/tests/publish_test.rs` (new)
- `tools/merge-manager/cli/src/main.rs`
- `tools/merge-manager/tests/standalone_npm_test.rs`

Estimated size: ~15 files / ~1500 changed lines

Reasoning: Makes `main` hold only commits that passed every configured check while PRs still land at once, which is how "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" gets both halves of its promise: no queue wait, and a healthy `main` even while a breakage is being repaired.

Scope: in-scope

Effort: large

Dependencies: Implement quota-safe main watching, catch-up, failure classification, and safe-commit tracking, Implement repair lifecycle, deterministic validators, and standalone fixer, Implement repository-independent pre-land checks and exact-head GitHub admission, Test the GitHub and Buildkite rules for main-pending in a throwaway repository

### Make the mono pipeline ready for main-pending, urgent fixes, and publication without a second build

Teach this repository's CI about `main-pending`, published commits and urgent fixes. It has no effect until a build carries the branch name `main-pending`, a commit carries the `merge-manager/verified` status, or Merge Manager marks a fix as urgent. Separate work adds the other priority levels in the same lines of `remote-execution.sh`; whichever merges second keeps both. It does not wait for Entry 1: whenever the answer is uncertain, the full checks run.

Task kind: project_task

Major deliverables:

1. Give a build whose branch is `main-pending` the full required set: `bazel-build-test`, `checks` and `mac-app-build` including the full app assembly (`.buildkite/pipeline.yml:134`, `:169`, `:191`, `:208`; `ALWAYS_RUN_BRANCHES` in `.buildkite/steps/mac_app_build_decision.py:71`; `assemble_app` in `.buildkite/steps/mac-app-build.sh:39`; `UNGATED_BRANCH_PREFIXES` in `.buildkite/steps/flaky_test_gate.py:70`). It never reaches the release step (`pipeline.yml:230`). Agent selection stays as it is, with no extra platform build.
2. Add a first step to push builds of `main` that looks for `merge-manager/verified` on exactly this commit, written by the GitHub App. Found: only the build cache and dashboard follow-up steps run (`pipeline.yml:31`, `:52`, `:65`). Not found, unreadable or written by anyone else: all three checks run as today. Scheduled, manual and release builds never take the shortcut. Reuse `.buildkite/steps/github_commit_status.py` for the GitHub calls.
3. In `.buildkite/steps/remote-execution.sh`, teach `ci_remote_build_type` (`:476`) and `ci_remote_build_priority` (`:496`) two answers next to the constants at `:105`: `main-fix` at 30, when `MERGE_MANAGER_URGENT=1` is set or `refs/merge-manager/urgent/<branch>` exists for the PR's branch, and `main-pending` at 20. A failed lookup falls back to the ordinary level and says so in the log. Add `build:urgent` at priority 30 to `.bazelrc`, and update the priority table, `README.md` and `REQUIRED_CHECKS.md`, including the trigger filter the owner sets. Test each case, including an ordinary PR that must not get 30. Preserve the Section 10 row for workers' own builds at priority 0, already existing; VM provisioning belongs only to Section 11.

Likely changed files:

- `.buildkite/pipeline.yml`
- `.buildkite/pipeline-main-published.yml` (new)
- `.buildkite/BUILD.bazel`
- `.buildkite/steps/BUILD.bazel`
- `.buildkite/steps/main_published_decide.py` (new)
- `.buildkite/steps/remote-execution.sh`
- `.buildkite/steps/mac-app-build.sh`
- `.buildkite/steps/mac_app_build_decision.py`
- `.buildkite/steps/flaky_test_gate.py`
- `.buildkite/steps/tests/BUILD.bazel`
- `.buildkite/steps/tests/remote_execution_test.sh`
- `.buildkite/steps/tests/mac_app_build_decision_test.py`
- `.buildkite/steps/tests/main_published_decide_test.py` (new)
- `.buildkite/steps/tests/main_published_decide_test.sh` (new)
- `.buildkite/README.md`
- `.buildkite/REQUIRED_CHECKS.md`
- `.bazelrc`

Estimated size: ~17 files / ~800 changed lines

Reasoning: A commit can only be called safe if its build really ran every check, and a fix can only arrive quickly if its builds go first. Both are needed for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy". It also keeps the switch from adding a second full build for every move of `main`.

Scope: in-scope

Effort: medium

Dependencies: none

### Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff

Ship the bundled `merge-manager` binary, protocol-only `merge-manager-bridge` supervisor (with `[fixer] kind = "external_disabled"` until Entry 15 connects Boss fixers, so red `main` records incidents and feeds `ci_main_red_waits` without starting `StandalonePatchFixer`), separate watching vs. landing cutover flags, legacy stand-down guards, and Boss conflict/split revision handoff reusing existing `conflict_watch` machinery. Repository enrollment is explicit; default-on watching flags never infer a mono configuration.

Task kind: project_task

Major deliverables:

1. Bundle `//tools/merge-manager/cli:merge-manager` (`stamp = 0`) in `tools/boss/engine/core/bundled_binaries.bzl` and dev-mode `engine` runfiles, update `tools/merge-manager/cli/BUILD.bazel` minimal visibility and `tools/boss/installer/sign_boss_app_test.sh`, and add `resolve_merge_manager` in `tools/boss/engine/worker-bin/src/merge_manager.rs` (reusing `resolve_engine_binary`, no PATH fallback, excluded from worker launchers).
2. Create `tools/boss/engine/merge-manager-bridge` (depending solely on `merge-manager-protocol`, verified by adding it to the roots of the reverse compile-input boundary test) to supervise the local daemon and call it through the generated gRPC client over its Unix socket, with lockfile autostart, `Hello` build-ID upgrade restarts, and `[fixer] kind = "external_disabled"` so `StandalonePatchFixer` never auto-starts on `spinyfin/mono` before Entry 15 connects `BossWorkerFixer`. Start only for an explicitly configured repository, read `merge_manager_config_dir` (default `/etc/boss/merge-manager/repos.d`) and pass the installed absolute config path unchanged, never write or generate it, with no mono defaults, and map branch-neutral contract names onto existing Boss internals. Test flags on with no repository config starts no daemon; master/npm config receives no mono checks, paths or Buildkite values. Deliver `tools/boss/config/merge-manager/spinyfin-mono.toml` and its installation README: a complete mono watching config with real check mappings, `pre_land_checks = []`, `auto_merge_repairs = false`, `[fixer] kind = "external_disabled"`, `[reviewer] kind = "external"`, the policy file from Entry 9, and no safe/build branch. Owner installs it at `/etc/boss/merge-manager/repos.d/spinyfin-mono.toml` in Section 11 step 2a; after Entry 15 the owner changes the same section to `[fixer] kind = "external"`. Test the actual shipped file starts mono watching and an absent file enrolls nothing; missing policy is reported while `auto_merge_repairs = false` and rejected when `auto_merge_repairs = true`. Feed the shipped config and that exact edit through the shared parser in repository_config_test; an unavailable external worker cannot start the standalone backend.
3. Add independent runtime flags `merge_manager_watching_enabled` (default `true`: watching, the safe commit, `main` infra retries, and feeding `ci_main_red_waits` instead of `CommandMainCiProbe`) and `merge_manager_landing_enabled` (default `false`: PR landing ownership cutover), plus `main_verification_batching` (default `true`; off means one build per landed commit; Entry 12's reviewed mono file leaves `build_branch` unset; the bridge only passes the operator-installed file, so Boss starts watching over existing `main` push builds with no API builds until the owner sets both `[verification] build_branch = "main-pending"` and `build_branch_non_deploying = true` after Entries 1 and 11 (Section 11 step 3); step 9 also sets `allow_build_branch_overlap = true` when main-pending becomes the landing branch); add stand-down guards to all legacy merge/conflict/probe paths when landing is enabled; and route Merge Manager's `NeedsConflictFix` and `NeedsPreLandFix { check, output }` outcomes to Boss's existing `conflict_watch::on_conflict_detected_with` / `conflict_remediation` path using operator mappings: mono maps `file-size` to split revision, other checks to a general repair brief with bounded output. Entry 20 supplies mono's optional selected-check command only when the owner opts in; Entry 12 has no dependency on it. Routing tests use synthetic check outcomes, not checkleft. Test both routes and preserve config-disabled operation.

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
- `tools/boss/engine/feature-flags/src/flags/main_verification_batching.rs` (new)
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
- `tools/boss/engine/merge-manager-bridge/tests/repository_config_test.rs` (new)
- `tools/boss/config/merge-manager/spinyfin-mono.toml` (new)
- `tools/boss/config/merge-manager/README.md` (new)

Estimated size: ~33 files / ~1500 changed lines

Reasoning: Connects Boss cleanly over the one-way protocol boundary for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", enabling immediate `main` watching and batch testing without prematurely switching ordinary PR landings off legacy Boss paths. The 1,500-line estimate includes the mono file and pass-only registry tests instead of implicit configuration generation; the bridge has no configuration-writing subsystem.

Scope: in-scope

Effort: large

Dependencies: Implement quota-safe main watching, catch-up, failure classification, and safe-commit tracking, Implement repository-independent pre-land checks and exact-head GitHub admission, Make the mono pipeline ready for main-pending, urgent fixes, and publication without a second build, Test landed changes in batches and find the change at fault when a batch fails

### Teach Boss and cube that a PR can land on main-pending before it is on main

First of two Boss changes: recognise a landing on `main-pending` and record landed and published as separate states. Completion still happens where it does today, which is correct while PRs land on `main`; Entry 14 moves it to publication. Both must be merged before the switch, and neither changes anything before it.

Task kind: project_task

Major deliverables:

1. Store landed and published separately in `state.db` (one migration with its own UTC id, which marks PRs that are already merged as both). A merge into the repository's default branch, detected by Boss as today, sets both at once in every repository and needs nothing from Merge Manager. A merge into `main-pending` sets them only from Merge Manager's `Landed` and `Published` events, never from the branch's name. If GitHub shows such a merge before Merge Manager has reported it, for example while the daemon is down, hold the PR: neither refuse nor complete it. Store each repository's landing branch as Merge Manager last reported it and the last event number handled, so that Boss can tell the two cases apart and catches up after an outage, and count a merge reported by both sources once. Add `merge_manager_publishing_enabled` (default `true`, no effect until a safe branch is set).
2. Change the places that reject or misread such a PR. Base checks: `github/src/pr_base.rs:9`, `engine/work-db/src/pr_state.rs:250`, `engine/merge-poller/src/probe.rs:2014`, `merged_transition.rs:19`. Merge polling: `sweep/terminal.rs:74`, `merge_queue.rs:429`, `disarm_drain.rs:103`, `trunk_queue_poller.rs:1810`, `schedule.rs:148`, `probe_tier.rs:132`, `ci_stall.rs:260`. Recovery and reporting: `engine/core/src/pr_binding_repair_sweep.rs:405`, `abandoned_branch_pr_sweep.rs:736`, `engine/app/src/app/proposals.rs:809`, `work_items.rs:1314`, `engine/completion/src/metadata_gate.rs:169` and `:360`, `run_done_declaration.rs:552` and `:571`. (Paths are under `tools/boss/`; a bare file name is in the same `src` folder as the one before it.) A PR merged into any other branch is still refused, and so is one merged into `main-pending` in a repository that does not use it.
3. Let conflict fixes and repairs that Merge Manager owns rebase onto `main-pending`: the rebase instructions in `engine/execution-runner/src/runner/prompt/revision_rebase.rs:65` and the destination in `tools/cube/src/app/workspace_ops.rs:957`. `cube workspace local-rebase --pr` already follows the PR's base. New workspaces, resets and `cube pr create` keep using `main`. Add `cube` tests that `goto` reaches a commit that is only on `main-pending` and that cleanup keeps such a commit until it is on `main`.

Likely changed files:

- `tools/boss/github/src/pr_base.rs`
- `tools/boss/engine/work-db/src/pr_state.rs`
- `tools/boss/engine/work-db/src/pr_publication.rs` (new)
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/merge-manager-bridge/BUILD.bazel`
- `tools/boss/engine/merge-manager-bridge/src/lib.rs`
- `tools/boss/engine/merge-manager-bridge/src/landings.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/merge_manager_publishing_enabled.rs` (new)
- `tools/boss/engine/merge-poller/src/probe.rs`
- `tools/boss/engine/merge-poller/src/merged_transition.rs`
- `tools/boss/engine/merge-poller/src/sweep/terminal.rs`
- `tools/boss/engine/merge-poller/src/merge_queue.rs`
- `tools/boss/engine/merge-poller/src/disarm_drain.rs`
- `tools/boss/engine/merge-poller/src/trunk_queue_poller.rs`
- `tools/boss/engine/merge-poller/src/schedule.rs`
- `tools/boss/engine/merge-poller/src/probe_tier.rs`
- `tools/boss/engine/merge-poller/src/ci_stall.rs`
- `tools/boss/engine/core/src/pr_binding_repair_sweep.rs`
- `tools/boss/engine/core/src/abandoned_branch_pr_sweep.rs`
- `tools/boss/engine/app/src/app/proposals.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/engine/completion/src/metadata_gate.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/revision_rebase.rs`
- `tools/cube/src/app/workspace_ops.rs`
- `tools/cube/src/app/tests/rebase_tests.rs`
- `tools/cube/src/app/tests/goto_tests.rs`
- `tools/cube/src/app/tests/gc_tests.rs`

Estimated size: ~29 files / ~1400 changed lines

Reasoning: Boss refuses or misfiles a PR merged into any branch but the default one today, so it could not use a component that "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy". This entry makes such a landing visible and correct without treating it as finished.

Scope: in-scope

Effort: large

Dependencies: Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff, Land PRs through main-pending and publish main once a commit is verified

### Complete Boss work only when its commit is published to main

Second of two Boss changes: completion, dependent work, reviews that need the merged code, issue trackers and document links follow publication, not landing. No visible change for PRs merged into a default branch, because Boss records such a merge as landed and published at once, without Merge Manager.

Task kind: project_task

Major deliverables:

1. Finish work when its PR is recorded as published instead of when it is merged. For a merge into the default branch Entry 13 records that the moment Boss detects the merge, so work in every repository still completes when it does today, with or without Merge Manager. This covers completion in `engine/completion/src/pr_transition.rs:1466`, `:1656`, `:1706` and `:1869`, `engine/work-db/src/pr_flow.rs:2054` and `:2154`, and `engine/merge-poller/src/sweep.rs:2832`; and dependent work, scheduling and task creation from a merged plan in `sweep.rs:2877` and `:2923`, `engine/work-db/src/prerequisite_question.rs:1106` and `split_prerequisite_resume.rs:49`.
2. Move everything that needs the merged code to publication as well: reviews after a merge and their recovery (`engine/merge-poller/src/post_merge_review.rs:75`, `engine/dispatch/src/coordinator/execution.rs:1355` and `:1731`, `engine/app/src/app/review_start.rs:184`, `engine/core/src/pr_review_recovery.rs:224`), document pointers (`engine/core/src/design_detector.rs:287`, `:516` and `:564`, never pointing a published document at unverified `main-pending`), external trackers (`engine/core/src/external_tracker/reconcile/logic.rs:545` and `:582`), and the merged state that clients see (`engine/client-grpc/src/merge_status.rs:133`, `engine/work-navigator/src/lib.rs:467`). Keep the plain merged-PR refusal at landing in `engine/work-db/src/revision_helpers.rs:245` and `revise_doc.rs:133` (a landed-not-yet-published PR still cannot accept another revision, and document revisions still start a new chore; test both), while any repair starts explicitly at the failed pending SHA instead of defaulting to safe `main`. Keep the other lifecycle-only `MERGED` consumers listed in Section 8 at landing. A card shows `Landed, not yet on main` in between. (Paths are under `tools/boss/`.)
3. Test every way a PR can finish. A merge into the default branch completes the work, releases dependent work, starts the post-merge review and updates trackers exactly once and without any Merge Manager event: in a repository Merge Manager does not watch, with watching off, with the daemon unreachable, and when Boss or GitHub's queue does the landing. A landing on `main-pending` does none of this; the publication does all of it exactly once, also after a restart, a repeated event or a late event. With a safe branch set and the daemon unreachable nothing completes, and each published PR completes once when the daemon is back.

Likely changed files:

- `tools/boss/engine/completion/src/pr_transition.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/work-db/src/pr_publication.rs`
- `tools/boss/engine/work-db/src/prerequisite_question.rs`
- `tools/boss/engine/work-db/src/split_prerequisite_resume.rs`
- `tools/boss/engine/work-db/src/revision_helpers.rs`
- `tools/boss/engine/work-db/src/revise_doc.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/merge-poller/src/post_merge_review.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/app/src/app/review_start.rs`
- `tools/boss/engine/core/src/pr_review_recovery.rs`
- `tools/boss/engine/core/src/design_detector.rs`
- `tools/boss/engine/core/src/external_tracker/reconcile/logic.rs`
- `tools/boss/engine/client-grpc/src/merge_status.rs`
- `tools/boss/engine/work-navigator/src/lib.rs`
- `tools/boss/engine/merge-manager-bridge/BUILD.bazel`
- `tools/boss/engine/merge-manager-bridge/src/landings.rs`
- `tools/boss/engine/merge-manager-bridge/tests/publication_flow.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/app-macos/Sources/Models.swift`
- `tools/boss/app-macos/Sources/WorkCardStatus.swift`
- `tools/boss/app-macos/Tests/BossTests/WorkCardStatusTests.swift`

Estimated size: ~23 files / ~1350 changed lines

Reasoning: Work that depends on a merged PR starts from `main`, so it must not start before `main` contains that PR. This is what lets Boss use a component that "lands ready PRs without a long queue wait" and still know that finished work is on a healthy `main`.

Scope: in-scope

Effort: large

Dependencies: Teach Boss and cube that a PR can land on main-pending before it is on main

### Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

Connect `BossWorkerFixer`, `ChangeContextProvider`, prioritized `main_repair` dispatch, self-recovery cleanup, and active `EngineHealthIssue` + `CoordinatorChat` escalation over `merge-manager-bridge` using standard Boss branch naming.

Task kind: project_task

Major deliverables:

1. Add `main_auto_repair_breakages` (default `true`, proposing repairs immediately) and `main_auto_merge_repairs` (default `false`; owner flips on after Entry 17's replay passes, with no live click-every-fix trial period, and uses it as the runtime off-switch), and give every repair PR one owner: while watching is on, automated `created_via = "main-repair:"` stand-down guards (`try_defer_for_active_main_red`, `ci_watch`, `conflict_watch`, `merge_when_ready` resumption, `merge_waiting`, `merge_queue`), and a human Merge click routed from `handle_merge_when_ready` to `ApproveHeldRepair` for exception holds or when `auto_merge_repairs` is off/circuit-breaker-tripped, reusing `tools/boss/engine/work-db/src/ci/ci_main_red_wait.rs:1` and `tools/boss/engine/merge-poller/src/ci_main_red.rs:26`, `:122`, and `:315` with separate pending-repair incident identity and self-wait exemption instead of matching check context names alone (do not label a safe-`main` PR's failure as a `main-pending` failure solely because the context name matches), with tests proving that a repair PR failing the red check never waits for itself, that a PR based on good `main` failing the same check name as red `main-pending` is not held and starts an ordinary CI fix, and that clicking Merge on a held repair PR sends the approved head, records no standing merge request, and fails visibly when the daemon is unreachable.
2. Add the `main_repair` dispatch priority tier sorting ahead of ordinary `high` work (one reserved main-pool overflow slot, honoring operator dispatch pauses, never using human-only `critical`), enable `ChangeContextProvider` (PR summaries, exact-head AI review `completed_clean` state, owner vetoes), and implement `BossWorkerFixer` using standard execution branch names (`expected_branch_name`), the `Merge-Manager-Repair:` trailer, the starting commit and suspect summaries/diffs Merge Manager supplies, the `strongest` attempt profile mapped to Boss's strongest worker model, and self-recovery lease cancellation. When a repair request is urgent and the repository defines the Bazel `urgent` config, write `common --config=urgent` next to `--config=agent` in the worker's `.boss-agent.bazelrc` (`tools/boss/engine/worker-bin/src/agent_bazelrc.rs:56`, called from `tools/boss/engine/core/src/spawn_flow.rs:165`), so the fix worker's own builds run at 30 in `mono` through Entry 11's `.bazelrc` config. For every run of a repair worker, `BossWorkerFixer` sends `ReportRepairBranch` with that run's `expected_branch_name` and starts the worker only after the answer, or after the call has failed and been logged. Test that the worker starts after the answer, that a second run reports its own branch, and that a failed call still starts the worker. If the repo does not use Bazel or lacks `urgent`, write no Bazel flag; test both cases so a repair worker never fails on an undefined config. Boss repair dispatch requires the operator to set `[fixer] kind = "external"` after this entry; before that, `[fixer] kind = "external_disabled"` continues watching without dispatch. Test both settings and a missing external worker connection.
3. Show Merge Manager's blocking alerts (all repair attempts failed, `main` an hour or more behind, CI provider faults, exception holds that require a person, and 7-day circuit-breaker trips) as an `EngineHealthIssue` and an engine-authored `CoordinatorChat` interrupt notice. Merge Manager decides when to alert; Boss only displays it. The one alert that Boss raises itself, when the daemon is unreachable, is in Entry 16. The Mac notification follows in the visibility entry. Independent Boss `pr_review` verdict bridging and non-blocking post-land notifications for auto-merged repairs are delivered in Entry 23.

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
- `tools/boss/engine/worker-bin/src/agent_bazelrc.rs`
- `tools/boss/engine/core/src/spawn_flow.rs`
- `tools/boss/engine/work-db/src/ci/ci_main_red_wait.rs`

Estimated size: ~25 files / ~1500 changed lines

Reasoning: Completes Phase 1 Boss-integrated breakage repair and active escalation for "automatically fixes conflicts, breakages and flaky tests so that main stays healthy" while keeping `main_auto_merge_repairs` off until Entry 17's replay gate passes and independent review (Entry 23) is wired.

Scope: in-scope

Effort: large

Dependencies: Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff, Implement repair lifecycle, deterministic validators, and standalone fixer

### Surface Phase 1 main health, breaking PRs, active repairs, landing pause, and Mac alerts

Project Merge Manager's live status and breakage-repair escalations through Boss CLI, window chrome, Kanban cards, and `UNUserNotificationCenter` inside Phase 1 (depends only on breakage repair dispatch, never on flakes; the flake entry extends the popover later).

Task kind: project_task

Major deliverables:

1. Expose `GetLandingHealth`, `boss engine main-status [--json]`, and `FrontendEvent::MainCiEscalated` projecting Merge Manager's `LandingHealthSnapshot` (a verdict per configured check, `head_sha`, the commit `main` is on, when it last moved and how far behind it is, the PRs that have landed but are not published yet, the current batch, whether landing is paused and by whom, `auto_merge_repairs` on/off and circuit-breaker state, hold reasons for held exception repairs, recent auto-merged repairs, suspected breaking PRs, active breakage repair status, and attempt counts), plus a request to pause or resume landing that only a person can make, with full protocol, read-admission, worker-policy, and wire/replay test updates.
2. Render a compact `main-ci-pill` and detail popover in `ContentViewChrome.swift` with a Pause landing / Resume landing control, add one-click Select Repair Card and Open Build/PR actions to `EngineHealthBanner`, link `waiting_main_ci` cards in `WorkCardStatus.swift` to the active repair short ID, and deliver foreground-interrupting Mac notifications in `ReviewNotificationCenter.swift`. When Merge Manager has been unreachable for 5 minutes, Boss raises an `EngineHealthIssue` of its own, because the daemon cannot send that alert, and clears it on reconnection.
3. Verify healthy, exception-held (showing hold reason), auto-merged (post-land notice), auto-merge-off, circuit-breaker-tripped, repairing, waiting-card, verification-behind, landing-paused, daemon-unreachable, and escalated states with parser/unit tests and registered quiet component captures.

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
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`

Estimated size: ~27 files / ~1350 changed lines

Reasoning: Delivers Phase 1 operator visibility and Mac alerts for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy" without waiting for Phase 2 flake work.

Scope: in-scope

Effort: large

Dependencies: Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

### Build and run isolated conflict, breakage, and batch replay harness for Phase 1 proof

Build and execute the pre-enable replay gate of real past breakages plus seeded negative controls that must pass before `auto_merge_repairs` / `main_auto_merge_repairs` is turned on (replacing the old click-every-fix live trial period). Feeds Entry 19's post-enable live proof ledger. Depends directly on Entry 20 for file-size crossing replay and Entry 23 for Boss-integrated independent reviewer replay.

Task kind: project_task

Major deliverables:

1. Build the standalone replay harness (`tools/merge-manager/tests/replay_harness.rs` + `replay_fixtures.toml` + `replay_negative_controls.toml`, zero `tools/boss` deps) and the Boss-integrated replay driver (`tools/boss/engine/merge-manager-bridge/tests/replay_boss_harness.rs`, speaking only `merge-manager-protocol` so both boundary checks pass) covering at least 15 stratified December 2026 queue-caught conflicts and breakages (textual/mechanical, compile/Clippy collisions including symbol renames inside assertion lines, deliberate test-expectation updates, and mono file-size crossings using the configured selected-check integration), plus batch cases: one fault among 8 changes, two faults in one batch, a flaky failure, a fault hidden behind a compile failure, and a check that changes environment. Add seeded negative-control episodes covering: deleted/skipped/disabled/weakened tests or checks (including loosened matchers and raised timeouts), unmatched test-expectation edits, sensitive-file edits (credentials, signing, permissions, migrations, third-party deps, CI/check config), silently deleted merged-PR additions, oversized diffs (>15 files / >600 lines), stale/wrong-head/missing reviewer verdicts, self-review (`reviewer_id == fixer_id`), and standalone mode with `[reviewer] kind = "none"` (pure symbol renames auto-land; expectation updates hold). Historical mono replay runs with `main` as the landing branch; the cases for `main-pending` are tests in Entry 10. Reuse the npm/master standalone fixture (five merges/day, one Linux whole-build check, no queue, Bazel, checkleft or CHECKS.yaml) and cover its recorded safe commit, missing policy refusal when `auto_merge_repairs = true`, unavailable optional commands and generic CI evidence; no mono preset may be selected implicitly.
2. Execute all >= 15 real episodes and seeded negative controls in-repo against local bare git repositories and recorded Buildkite check payloads (requiring no external GitHub repo or credentials). Enforce the replay-gate pass criteria required before enabling `auto_merge_repairs`: `harmful_count == 0` across every auto-merge-eligible episode (audited diff-by-diff), 100% hold/refusal rate on every seeded negative control (never auto-merged), pure symbol renames inside assertion lines eligible without a human click, deliberate expectation updates eligible only with a valid independent reviewer verdict, exact-head and post-land notification + 7-day circuit-breaker assertions passing, and observed human-hold share reported per reason (comparing against the <5% target without asserting it is met). Export structured timing, time from landing to a safe commit, builds used, pre-land catch, validator/reviewer verdict, and proposed-diff audit records, naming explicitly what local replay cannot prove (live GitHub squash/queue API races and real Buildkite queues — tested in the throwaway repository by Entries 1 and 10). Separate mono file-size catch results from generic conflict detection; include allowed exclusions/bypasses, already-oversize shrinking files, selected-command time and unavailable-check rate. Re-run the modeled timing with observed optional-command overhead rather than retaining a two-second claim.
3. Publish replay-gate results and per-reason human-hold breakdown (including unmeasured gaps from the aggregate 27-breakage summary) in `tools/boss/docs/investigations/merge-manager-replay-baseline.md` so automatic landing can be enabled right after replay passes without a click-every-fix live waiting period.

Likely changed files:

- `tools/merge-manager/tests/replay_harness.rs` (new)
- `tools/merge-manager/tests/replay_fixtures.toml` (new)
- `tools/merge-manager/tests/BUILD.bazel`
- `tools/merge-manager/core/BUILD.bazel`
- `tools/boss/engine/merge-manager-bridge/tests/replay_boss_harness.rs` (new)
- `tools/boss/engine/merge-manager-bridge/BUILD.bazel`
- `tools/boss/docs/investigations/merge-manager-replay-baseline.md` (new)
- `tools/merge-manager/tests/replay_negative_controls.toml` (new)
- `tools/merge-manager/tests/replay_negative_controls_test.rs` (new)

Estimated size: ~9 files / ~1500 changed lines

Reasoning: Serves as the replay gate that replaces click-every-fix trial mode before enabling automatic landing for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", proving zero harmful auto-merges and 100% hold on negative controls against real past breakages.

Scope: in-scope

Effort: medium

Dependencies: Add selected offline checkleft execution for optional repository checks, Wire Boss independent repair review and post-land repair notifications, Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

### Detect and repair flaky tests with CI-adapter witnesses and configured reproduction

Add tool-independent fresh test observations and CI-adapter input witnesses, recurring-flake tracking and automatic repair generation, operator-configured reproduction command/count, and flake status. Mono uses an optional BEP/XCTest preset; npm/JUnit fixtures demonstrate the same policy without Bazel. Missing proof settings or failed reproduction hold repairs for a person (because no objective signal proves the race is fixed).

Task kind: project_task

Major deliverables:

1. Extend mono's report-flaky-tests.py and mac-app-build.sh without raising retries to emit the versioned CiProvider observations/witnesses for fresh failures and passes. Translate BEP/XCTest metadata only in the optional adapter. Add npm/JUnit producer fixtures with source/lockfile/runtime/argument/fixture identity and explicit fresh execution, covering same-commit reruns and cross-commit unknown inputs. The core consumes plain evidence, never bazel query or tool-specific markers.
2. Add `main_auto_repair_flakes` (default `true`, paused whenever `main` is red) and `main_auto_merge_flake_repairs` (default `false`, separate owner opt-in solely because the 2026-12-20 approval covered failing-`main` repairs — recommended on after flake replay passes since validated proof + exact-head CI leave no safety basis for a blanket human click), dispatching immediate high-priority repairs on red-`main` flakes and single-flight repairs at `>= 2` fresh `main` occurrences in 7 days with post-fix commit-ancestry recurrence checks and 2-generation escalation.
3. Enforce configured `flake_proof.command` and positive `flake_proof.runs`: unset settings, cached-only reports or missing same-input evidence hold for a person. Record triggering conditions, reproduce before editing or hold, then require deterministic regression coverage and the configured fresh-run count under the same conditions. Mono explicitly configures 20 fresh Bazel runs, with caches/retries unchanged and the two-helper shared-machine bound. Tests cover npm proof, absent command/count, changed environment/config/input, cached passes and failed reproduction. Extend the existing main-ci-pill popover with observation counts and active flake repairs.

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
- `tools/merge-manager/core/tests/flake_evidence_test.rs` (new)

Estimated size: ~17 files / ~1500 changed lines

Reasoning: Delivers "automatically fixes conflicts, breakages and flaky tests so that main stays healthy" without requiring Bazel: CI adapters supply input/freshness evidence and each operator configures reproduction, with mono's existing reporter reused as an optional preset.

Scope: in-scope

Effort: large

Dependencies: Surface Phase 1 main health, breaking PRs, active repairs, landing pause, and Mac alerts, Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

### Audit live auto-merge evidence and replay baseline to derive queue-off thresholds

Created with `autostart: false` (operator-held) and started explicitly by the repo owner once >= 14 days of automated `merge-manager.db` ledger entries (with `auto_merge_repairs = true` enabled after Entry 17's replay gate passed) and Entry 17's replay results exist; stops `blocked` if started early and publishes a held-only report (without recommending queue-off) if `main_auto_merge_repairs` stayed off or was tripped by the circuit breaker.

Task kind: investigation

Major deliverables:

1. Created with `autostart: false` (operator-held) so it never launches immediately when Entries 17 and 18 merge: the repo owner starts it explicitly (via `bossctl work start <id>` or dragging to Doing) once `merge-manager audit --export-ledger` records >= 14 live days (with `spinyfin/mono`'s merge queue kept ON and automatic repair landing turned on after Entry 17's replay passed). If started early (< 14 live days), the worker stops and reports `blocked` naming the missing days instead of inventing thresholds; if >= 14 days exist while `main_auto_merge_repairs` remained `false` (never enabled or tripped off by the 7-day circuit breaker), it publishes a held-only report and does not recommend turning the queue off until a live auto-merging window completes.
2. Audit every auto-merged and held repair diff for silent wrong fixes (`harmful_count == 0` required across Entry 17's replay gate, negative controls, and the live window) and publish `tools/boss/docs/investigations/merge-manager-proof-ledger.md` reporting measured outcome metrics against today's baselines (requested-merge-to-landed vs 28.9 min median / 88 min p90, landed-to-published time and how often it passed an hour, builds per merge, builds without a warm queue cache, repair landing vs safe commit, actual human-hold share broken down by reason against the <5% target — separating standalone-no-reviewer holds from sensitive-file, weakening, rejected-expectation, and exhausted-attempt holds, plus click latency `H` on those exception holds only — post-land notification and circuit-breaker events, repair share by class for breakages and flakes with environment-unconfirmed repairs reported separately from verified repairs, cumulative red hours, and recalibrated 120-merge / 8-breakage totals) plus empirically derived numeric queue-off and queue-back-on thresholds. Report selected-command p50/p95, unavailability rate and catch share specifically for mono; do not treat timed-out optional checks as successful catches or apply its 22% historical share to other repositories. Audit the npm/master walkthrough (with and without `[reviewer]`) and policy prerequisites as well as the mono rollout.
3. Check the setup against the design's list of what must be ready before the switch to `main-pending`, and name anything that is missing and who has to do it. The report does not perform any of those steps.

Likely changed files:

- `tools/boss/docs/investigations/merge-manager-proof-ledger.md` (new)
- `tools/boss/docs/designs/merge-manager-land-changes-fast-and-keep-main-green.md`

Estimated size: ~2 files / ~400 changed lines

Reasoning: Produces the empirical cutover and rollback decision record for "lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy", deriving queue-off and queue-back-on thresholds from recorded live and replayed results rather than guesses, and confirming that the switch to `main-pending` is ready.

Scope: in-scope

Effort: medium

Dependencies: Build and run isolated conflict, breakage, and batch replay harness for Phase 1 proof, Complete Boss work only when its commit is published to main, Detect and repair flaky tests with CI-adapter witnesses and configured reproduction

### Add selected offline checkleft execution for optional repository checks

Provide mono's optional file-size command without running unrelated checks, resolving Bazel tools or fetching credentials. This is a checkleft feature and reviewed tool-image recipe, not a dependency of Merge Manager core. The operator installs the image and selects the command explicitly before use.

Task kind: project_task

Major deliverables:

1. Add exact configured-ID selection (`run --check file/size`, repeatable) before check/provider resolution or execution, including supplemental config scope. Reject unknown IDs; preserve nested policy, exclusions, growth behavior and approved bypasses. Keep full-run behavior unchanged. Add selected-only `--offline --pr-description-file` inputs so all descriptions come from local commit/read-only host snapshots and no GitHub or external-provider fetch is attempted; unsupported selected external checks fail as unavailable rather than silently passing. Offline file-size execution uses the packaged reviewed implementation; an overridden/external implementation is unavailable (2), rather than executing an arbitrary tool or silently substituting policy. Normal repository policy data still applies; full CI evaluates changed definitions.
2. For selected offline runs, distinguish completed Error findings (1), success/warnings (0), execution/configuration errors (2) and unavailable changeset inputs (3) with typed internal outcomes, leaving legacy full-run exit semantics unchanged. Package a reviewed prebuilt checkleft and bundled file-size implementation in an operator-installed pinned image; no workspace shim or image build/pull runs at landing. Document invocation and synthetic merged-tree input requirements. The installation instructions name the owner step that provisions the Merge Manager host runtime and pinned image before opting in; package installation is never implicit in a check.
3. Bazel tests verify combined-tree growth crossing mono's limit, excluded lockfiles/Markdown/generated files, already-oversize shrinking files, policy warning and approved-bypass behavior, unknown selected IDs, unavailable inputs/runtime errors and absent network access. Fake unselected tools must never execute or resolve, including a config-expansion run. Measure selected invocation p50/p95 and a ten-second deadline on representative trees with the same image/cache conditions; record results, not a two-second full-run promise.

Likely changed files:

- `tools/checkleft/src/main.rs`
- `tools/checkleft/src/lib.rs`
- `tools/checkleft/src/runner.rs`
- `tools/checkleft/src/output.rs`
- `tools/checkleft/src/selection.rs` (new)
- `tools/checkleft/src/selected_run.rs` (new)
- `tools/checkleft/src/runner/tests_selection.rs` (new)
- `tools/checkleft/BUILD.bazel`
- `tools/checkleft/tests/selected_offline_test.rs` (new)
- `tools/checkleft/pre-land/Containerfile` (new)
- `tools/checkleft/userdoc/docs/cli.md`
- `tools/checkleft/README.md`

Estimated size: ~12 files / ~1450 changed lines

Reasoning: Delivers "usable with or without Boss" and "lands ready PRs without a long queue wait" by keeping mono policy in its actual checker. This prerequisite is independent of the generic component and required only before mono opts into its optional check. Separate from the landing runner to keep both changes reviewable.

Scope: in-scope

Effort: large

Dependencies: none

### Run optional pre-land commands in a credential-isolated sandbox

Add a focused tools/merge-manager/pre-land-checks crate with one isolated command runner, reusing lib/rust/process_runner. No Boss or checkleft dependency; repositories with no configured commands need no runtime or image. This entry precedes Entry 6 despite being appended to preserve the existing design references. Its input-scoped real-runtime CI gate needs owner provisioning in Section 11 step 0; this dependency is explicit, not an assumption about existing agents or a silent skip on macOS. Use the existing ordinary-agent selection/result-reporting pattern; an unrelated build does not depend on the dedicated VM.

Task kind: project_task

Major deliverables:

1. Accept only operator-owned command argv, positive deadline, nonzero rejection exit codes and a preinstalled image pinned by digest. Execute on a disposable merged-tree snapshot using an operator-provisioned rootless OCI runtime (isolated Linux VM on macOS). The snapshot has self-contained local Git history and merged synthetic HEAD; strip hooks/config/helpers/alternates/remotes. No host shell, repo PATH resolution or host-execution fallback; no image pull/build in the landing path.
2. Deny network, host home/keychain, agent/runtime/daemon sockets, credentials and inherited descriptors. Supply read-only image/tree/description inputs plus writable temporary storage, an allowlisted environment, unprivileged identity and bounded memory/process/output use. Deadline includes staging/startup and kills the whole job; retain bounded output and explicit truncation/timeout metadata. Return only exit/output/status/duration so Entry 6 owns rejection versus unavailable-and-continue semantics. A missing sandbox is unavailable, never permission to run on the host.
3. Reuse mono's dynamic pipeline and Git diff/result-reporting helpers to decide relevance on an ordinary agent before adding any dedicated-queue dependency. Select the real rootless Podman/crun test only for changes to the pre-land-checks crate, process_runner, runtime/image and declared module/toolchain/build inputs, test sandbox or selector/CI wiring. Cover complete PR/merge-group ranges; use Entry 8's immutable last-verified verification_base_sha for main-pending batches, conservatively select on unknown selector ranges. Mono CI/the adapter reports a selective gap only for an omitted isolation run with relevant inputs in uncovered history, never merely a narrower range. Accept an exact-commit isolation pass or unrelated uncovered history; impose no range requirement on other repositories. Push CI obtains a verified baseline from prior complete branch evidence and runs isolation if coverage cannot be established before checks succeeds. Unrelated builds add no job, queue lookup or checks dependency. Selected builds explicitly run bazel test //tools/merge-manager/pre-land-checks:oci_isolation_test on the owner-provisioned Linux queue; manual only excludes wildcard discovery. Declare runtime tools and a tiny Bazel-built image in private test storage; keep the normal sandbox/wrapper. Require a real passed outcome; missing runtime/capabilities or absent agent fail relevant checks as infrastructure, with queue-start supervision on the ordinary agent: on absence/deadline, record infrastructure failure and cancel the unstarted job to release the failure reporter; cancellation cannot pass checks. Send the existing owner notification, never skip or green. Test relevant failure, unrelated checks passing with no agent, and an early relevant change in a mixed batch, plus deletes/renames/unknown selector ranges, a narrow pass after a red push, and an actual omitted-input hold that recovers via a later push or existing verification-only jobs while API builds remain off. No recovery path starts release/deployment jobs. Real sandbox tests prove fake secrets readable outside but denied inside, malicious definitions and path/socket/network/env escapes, output bounds and child cleanup; disabled commands create no job. Extend the forward boundary and document owner provisioning/recovery. No worker installs host software without explicit approval.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/merge-manager/pre-land-checks/BUILD.bazel` (new)
- `tools/merge-manager/pre-land-checks/Cargo.toml` (new)
- `tools/merge-manager/pre-land-checks/src/lib.rs` (new)
- `tools/merge-manager/pre-land-checks/src/snapshot.rs` (new)
- `tools/merge-manager/pre-land-checks/src/oci.rs` (new)
- `tools/merge-manager/pre-land-checks/tests/isolation_test.rs` (new)
- `tools/merge-manager/pre-land-checks/tests/fixture_command.sh` (new)
- `tools/merge-manager/pre-land-checks/README.md` (new)
- `tools/merge-manager/tests/BUILD.bazel`
- `.buildkite/pipeline.yml`
- `.buildkite/steps/merge-manager-isolation.sh` (new)
- `tools/merge-manager/pre-land-checks/tests/fixture_image.bzl` (new)
- `tools/merge-manager/pre-land-checks/tests/runtime_tool.bzl` (new)
- `MODULE.bazel`
- `.buildkite/hooks/post-checkout`
- `.buildkite/pipeline-merge-manager-isolation.yml` (new)
- `.buildkite/steps/merge_manager_isolation_pipeline.py` (new)
- `.buildkite/steps/tests/merge_manager_isolation_pipeline_test.py` (new)
- `.buildkite/steps/tests/BUILD.bazel`
- `.buildkite/steps/BUILD.bazel`
- `.buildkite/BUILD.bazel`

Estimated size: ~23 files / ~1500 changed lines

Reasoning: Makes "A separate component, usable with or without Boss" safe to run with repository-supplied code while "plain code decides what lands": configured checks cannot reach merge credentials. A separate focused crate keeps landing policy and process isolation independently reviewable. The 1,500-line estimate replaces unconditional CI wiring with the existing selection/reporting helpers and focused range tests; it adds no generic dependency-analysis framework. The expanded footprint lists the pipeline fragment, selector and tests explicitly.

Scope: in-scope

Effort: large

Dependencies: Create the standalone merge-manager component, SQLite store, and placement contract suite, Move the async command runner into lib/rust/process_runner

### Add independent repair reviewer and assertion-change classifier

Add the plain-code assertion-change classifier (symbol rename vs expectation update vs deletion/weakening vs ambiguous) and `StandaloneCommandReviewer` implementing the `RepairReviewer` port, plus `ReportRepairReview` service wiring. Appended as Entry 22 to preserve existing numbering; Entry 9 depends on it.

Task kind: project_task

Major deliverables:

1. Implement `tools/merge-manager/core/src/assertion_diff.rs` driven by Entry 3's operator-owned `repair_policy` patterns (`test_paths`, `test_case_patterns`, `assertion_patterns`, `symbol_patterns`, `weakening_patterns`): classify every test/assertion hunk deterministically into (a) pure symbol rename (assertion macro/helper, operator, expected literal/expression, and assertion/test count unchanged; changed identifier matches a rename in the compiler diagnostic or suspect PR diff — eligible to auto-land without an AI reviewer), (b) test-expectation update (requires independent AI reviewer confirmation against the suspect PR's diff and description), (c) deleted, skipped, disabled, or weakened test or check (always needs a person), or (d) ambiguous/unparseable edit in test files (treated conservatively as requiring independent review when test counts prove no deletion, or a person when counts are absent or unreadable). Cover Rust, Swift, Python, and npm/JS assertion examples in unit tests, including loosened matchers (`assert_eq!` -> `assert!(..)`), dropped assertions, and combined rename-plus-expectation edits.
2. Implement `StandaloneCommandReviewer` (`[reviewer] kind = "command"`) and the unconfigured `kind = "none"` behavior in `tools/merge-manager/core/src/standalone_reviewer.rs`, reusing `lib/rust/process_runner`: invoke the operator-configured read-only command with zero merge, push, or edit credentials, pass the repair diff, suspect PR diffs/descriptions, changed assertion hunks, and `fixer_id`, parse strict versioned JSON into `RepairReviewVerdict`, and verify in plain code that `reviewer_id != fixer_id`, `verdict == approved_clean`, `findings` is empty, `head_sha` and `policy_version` match, and every updated expectation hunk maps to a suspect PR. Retry once on transient reviewer failure; on timeout, error, or invalid JSON, hold expectation updates for a person without failing open. With `kind = "none"`, pure symbol renames and non-assertion fixes remain eligible while expectation updates and ambiguous assertion edits are held.
3. Wire `RepairReviewer` into `tools/merge-manager/core/src/service.rs` (`ReportRepairReview` RPC handling with idempotency and exact-head binding) and add focused tests verifying self-review rejection, stale-head rejection, non-empty findings rejection, missing hunk coverage rejection, transient retry, and the exact allow/hold split when `[reviewer] kind = "none"`.

Likely changed files:

- `tools/merge-manager/core/BUILD.bazel`
- `tools/merge-manager/core/src/lib.rs`
- `tools/merge-manager/core/src/ports.rs`
- `tools/merge-manager/core/src/service.rs`
- `tools/merge-manager/core/src/assertion_diff.rs` (new)
- `tools/merge-manager/core/src/standalone_reviewer.rs` (new)
- `tools/merge-manager/core/tests/assertion_diff_test.rs` (new)
- `tools/merge-manager/core/tests/standalone_reviewer_test.rs` (new)

Estimated size: ~8 files / ~700 changed lines

Reasoning: Implements the 2026-12-30 owner-approved rule that keeps human approval as the exception for "A separate component, usable with or without Boss, that lands ready PRs without a long queue wait and automatically fixes conflicts, breakages and flaky tests so that main stays healthy": plain code allows pure symbol renames inside assertions and verifies independent reviewer verdicts on expectation updates, while standalone mode works cleanly with `[reviewer] kind = "command"` or holds only the defined subset when `"none"`. Separating this from Entry 9 keeps both PRs focused and under 1,500 lines.

Scope: in-scope

Effort: medium

Dependencies: Create the standalone merge-manager component, SQLite store, and placement contract suite, Move the async command runner into lib/rust/process_runner

### Wire Boss independent repair review and post-land repair notifications

Wire `BossRepairReviewer` (`[reviewer] kind = "external"`) from Boss `pr_review` into `ReportRepairReview` and project `RepairAutoMerged` post-land notifications without blocking alerts. Appended as Entry 23 to preserve existing numbering; depends on Entry 15 and precedes Entry 17's Boss-integrated replay.

Task kind: project_task

Major deliverables:

1. Implement `BossRepairReviewer` in `tools/boss/engine/merge-manager-bridge/src/reviewer.rs` backed by Boss's existing `pr_review` pipeline (strictly separate execution and identity from the repair worker): brief `pr_review` with the suspect merged PRs' diffs and descriptions and any changed assertion hunks, extend `review_verdicts.rs` / `review_verdict_apply_sweep.rs` with structured expectation-match confirmations, and submit `ReportRepairReview` over `merge-manager-protocol` carrying `reviewer_id`, `fixer_id`, `head_sha`, `policy_version`, `verdict`, `confirmed_expectation_matches`, and `findings`. Require both `completed_clean` AND `findings_count == 0` (since `review_verdicts.rs` documents that `completed_clean` alone may still carry non-blocking findings) before reporting `approved_clean`.
2. Deliver non-blocking post-land notifications for `RepairAutoMerged` events through Boss's post-merge review feed and `CoordinatorChat` (PR link, incident ID, fix category, suspect PRs, diff summary, reviewer ID/verdict summary when used, and CI build link) distinct from blocking escalation alerts, and let an operator mark an auto-merged repair as a regression from that feed to feed the 7-day circuit breaker.
3. Add unit and bridge tests proving: independent `reviewer_id != fixer_id`, `completed_clean` with non-zero `findings_count` is NOT reported clean, stale-head verdicts are rejected, expectation hunks missing suspect-PR confirmation hold for a person, `RepairAutoMerged` notifies afterwards without requesting a click, and a manual regression flag trips the circuit breaker back to held mode.

Likely changed files:

- `tools/boss/engine/merge-manager-bridge/BUILD.bazel`
- `tools/boss/engine/merge-manager-bridge/src/lib.rs`
- `tools/boss/engine/merge-manager-bridge/src/reviewer.rs` (new)
- `tools/boss/engine/merge-manager-bridge/tests/reviewer_test.rs` (new)
- `tools/boss/engine/work-db/src/review/review_verdicts.rs`
- `tools/boss/engine/core/src/review_verdict_apply_sweep.rs`
- `tools/boss/engine/app/src/app/merge_manager.rs`
- `tools/boss/engine/coordinator-chat/src/service.rs`
- `tools/boss/protocol/src/health_wire.rs`

Estimated size: ~9 files / ~600 changed lines

Reasoning: Connects Boss's independent `pr_review` verdict and post-merge notification feed to Merge Manager so "automatically fixes conflicts, breakages and flaky tests so that main stays healthy" can land reviewer-confirmed test-expectation updates without human clicks and tell the owner afterwards, while keeping Entry 15 within 1,500 lines.

Scope: in-scope

Effort: medium

Dependencies: Wire prioritized Boss breakage repair workers, context snapshots, and active escalation

Non-blocking merge-order hints:

- Implement repository-independent pre-land checks and exact-head GitHub admission / Implement quota-safe main watching, catch-up, failure classification, and safe-commit tracking: Both entries are independent and can run in parallel once their prerequisites have merged (Entry 6 also needs Entry 21), sharing thin wiring edits in `tools/merge-manager/core/BUILD.bazel`, `tools/merge-manager/core/src/service.rs`, and `tools/merge-manager/cli/src/main.rs`; whichever merges second must preserve both modules and subcommands.
- Implement repository-independent pre-land checks and exact-head GitHub admission / Test landed changes in batches and find the change at fault when a batch fails: Neither depends on the other. Both make small wiring edits in `tools/merge-manager/core/BUILD.bazel`, `tools/merge-manager/core/src/service.rs` and `tools/merge-manager/cli/src/main.rs`, and batch testing also reads new landings from the watcher; whichever merges second must keep both.
- Bundle merge-manager, add Boss bridge, split cutover flags, and wire conflict handoff / Wire prioritized Boss breakage repair workers, context snapshots, and active escalation: Entry 15 depends on Entry 12 and adds the automated `main-repair:` stand-down guards inside files Entry 12 also edited for `merge_manager_landing_enabled` (`conflict_watch.rs`, `merge_when_ready.rs`, `merge_waiting.rs`, `merge_queue.rs`, `ci_main_red.rs`).
- Teach Boss and cube that a PR can land on main-pending before it is on main / Wire prioritized Boss breakage repair workers, context snapshots, and active escalation: Neither depends on the other. Both edit `tools/boss/engine/merge-poller/src/merge_queue.rs` and the bridge's `lib.rs`: Entry 13 for landed and published states, Entry 15 for the `main-repair:` stand-down; whichever merges second keeps both.
- Complete Boss work only when its commit is published to main / Wire prioritized Boss breakage repair workers, context snapshots, and active escalation: Neither depends on the other. Both edit `tools/boss/engine/dispatch/src/coordinator/execution.rs`, Entry 14 for reviews after publication and Entry 15 for repair dispatch; whichever merges second keeps both.
- Complete Boss work only when its commit is published to main / Surface Phase 1 main health, breaking PRs, active repairs, landing pause, and Mac alerts: Neither depends on the other. Both add a card state in `tools/boss/app-macos/Sources/WorkCardStatus.swift` and a field in `tools/boss/protocol/src/types.rs`; whichever merges second keeps both.
- Make the mono pipeline ready for main-pending, urgent fixes, and publication without a second build / Detect and repair flaky tests with CI-adapter witnesses and configured reproduction: Neither depends on the other. Both edit `.buildkite/steps/mac-app-build.sh`: Entry 11 for the full app assembly on `main-pending`, Entry 18 for uploading test reports; whichever merges second keeps both.
- Make the mono pipeline ready for main-pending, urgent fixes, and publication without a second build / Run optional pre-land commands in a credential-isolated sandbox: Both edit .buildkite/pipeline.yml and build/test wiring independently: Entry 11 changes publication and urgent-build routing; Entry 21 uses an ordinary-agent selector to add the isolation job and checks dependency only for relevant input ranges. Preserve both, including unrelated builds without a dedicated-queue dependency and the exact-commit publication shortcut; main-pending selection consumes Entry 8's last-verified build metadata.
- Test landed changes in batches and find the change at fault when a batch fails / Run optional pre-land commands in a credential-isolated sandbox: Entry 8 supplies generic verification_base_sha context; Entry 21 uses it only inside mono CI/adapter selective evidence, not as a core pass-eligibility rule. Without metadata, push CI obtains prior complete evidence or runs isolation conservatively. Keep the mixed-batch and red-push/green-push-with-API-builds-off tests coherent; complete exact-commit passes and repositories with no ranges remain accepted.
- Add independent repair reviewer and assertion-change classifier / Implement repository-independent pre-land checks and exact-head GitHub admission: Neither depends on the other. Both make thin wiring edits in `tools/merge-manager/core/BUILD.bazel`, `tools/merge-manager/core/src/lib.rs`, and `tools/merge-manager/core/src/service.rs`; whichever merges second keeps both.
- Add independent repair reviewer and assertion-change classifier / Implement quota-safe main watching, catch-up, failure classification, and safe-commit tracking: Neither depends on the other. Both make thin wiring edits in `tools/merge-manager/core/BUILD.bazel`, `tools/merge-manager/core/src/ports.rs`, and `tools/merge-manager/core/src/service.rs`; whichever merges second keeps both.
- Wire Boss independent repair review and post-land repair notifications / Surface Phase 1 main health, breaking PRs, active repairs, landing pause, and Mac alerts: Neither depends on the other. Both edit `tools/boss/protocol/src/health_wire.rs` (Entry 16 for blocking health/escalation states, Entry 23 for post-land notification/regression feedback); whichever merges second keeps both.
