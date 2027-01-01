# Feature flags: classify, expire and clean up

- **Date:** 2026-12-29 (owner decisions on the open flags added 2026-12-30)
- **Status:** Proposed design
- **Related PRs:** `mono#5148`, `mono#5214`, `mono#5278`, `mono#5280`, `mono#5652`

Runtime kill switches currently accumulate in Boss with no exit rule, keeping dead fallback branches and duplicate tests alive across 1.90M lines of Rust. This design gives every flag a compile-time kind in its owning crate, expires kill switches after 7 continuous days on using Boss's existing `feature-flags-state.toml` timestamps, removes the 153 settled switches and one dropped experiment now, and relocates the non-expiring survivors out of `boss-feature-flags`. When complete, lasting options and experiments stay protected while temporary kill switches retire automatically in small batched pull requests.

**TL;DR:** Every flag is typed as `LastingOption`, `KillSwitch`, `ExperimentFlag`, or `RouteTrialFlag` in its owning crate (`flags.is_enabled(&SOME_FLAG)`). A `KillSwitch` expires once `feature-flags-state.toml` shows it continuously `on` for **7 days** (never expiring `LastingOption`s or experiments), and a 6-hour engine sweep (`AUTO_FLAG_CLEANUP`, on by default) files batched removal PRs — including deleting the 132 `< 7d` legacy switches in place without moving them first.

## Scope vs. the ask

1. **What was asked** — Goal: _"Every flag is either a lasting option or a kill switch that expires and is removed automatically, for new and existing flags, and the current backlog of settled flags is gone."_ Direction update (2026-12-29): _"One rule: a kill switch that has been on for 7 days straight is expired (threshold set by the owner). This applies to kill switches only; lasting options and experiments are never expired by it. The engine applies the rule, because it owns the recorded times. It files removal tasks in batches, with the flag names and their time on written into the brief, so no worker or CI job has to read the owner's installation. The first cleanup removes the kill switches already past 7 days, in a few batches... Moves: move whatever flags are left after the cleanup, with no waiting period or gate. Do not move a switch that is already due for removal. Lasting options must be protected before anything is removed automatically."_ Binding constraints: _"Keep the plan to the fewest PRs that deliver this"_, and Forbidden: _"Removing a flag by keeping both paths, or leaving the losing path unused"_, _"Removing a lasting option because its value has not changed"_, and _"Changing current behaviour on the owner's installation as a side effect of cleanup. Where the live value differs from the default, the live value wins unless the owner says otherwise."_ Owner decisions on the eight flags this design had left open (review comments on `mono#5700`, 2026-12-30): `conflict_resolution_deferral`: _"Remove as permanently on."_ `review_quota_hold`: _"turn it back on"_ `editorial_controls`: _"Keep as a LastingOption - I haven't had the chance to evaluate this, and don't currently need it, but would need it in e.g. a work environment."_ `worker_rpc_tier`: _"Could we classify this as an experiment? I feel like it's the right thing to do, but didn't have the bandwidth yet to deal with what problems might be caused by it."_ `codex_sandbox_enforced`: _"Same as prior item - this is probably an experiment."_ `gatekeeper_pickup_deadlines`: _"we should soak."_ `candidate_tasks`: _"Remove as permanently off."_ `blocking_waits`: _"remove the flag."_

2. **What this design solves** — Gives every new and existing flag a compile-time kind in its owning crate, removes all 148 already-expired `>= 7d` kill switches, 5 `off` switches and the `blocking_waits` experiment in First Cleanup, leaves the 132 `< 7d` switches and the 2 switches the owner wants soaked in `feature-flags/src/flags/` for the 7-day automatic sweep to delete in place, moves only the remaining experiments and 22 non-expiring subsystem flags, and then deletes the legacy central mechanism.

3. **Scope changes** —
   - **Decision S1 (Approve 30 project-plan PRs + ~14–17 automatic cleanup PRs = ~44–47 PRs total):** The ask calls for removing the switches already past 7 days _"in a few batches"_, whereas First Cleanup here is **17 batches**. Why 17 instead of 3–4: the 153 switches and the `blocking_waits` experiment delete 154 files in `tools/boss/engine/feature-flags/src/flags/` and edit ~285 distinct production and test files in batches 1–15 plus up to ~55 in batches 16–17 (~600 per-batch file touches once shared files such as `app.rs`, `pane_spawn.rs`, and `work-db` modules appear in more than one batch, and ~16,451 changed lines). Under `planner-validation`'s enforced `<= 40` listed-file (`PR_FILE_TARGET`, counting deleted flag files) and `<= 1,500` changed-line limits (`tools/boss/engine/planner-validation/src/footprint.rs:8-10`), 3–4 batches would exceed both caps (~150 files and ~4,100 lines per PR). Batches 1–15 hold the flags that were settled before the owner's 2026-12-30 decisions; the three removals the owner then decided (`blocking_waits`, `conflict_resolution_deferral`, `candidate_tasks`) touch ~57 files together, so they take batches 16 and 17. The Move stage is **9 PRs**, not 2: the experiment declarations, their tests, their retired records and every importer come to far more than one PR's 1,500 changed lines. Together with **2** foundation/sweep PRs, **1** experiment reclassification PR and **1** final teardown PR, the project plan is **30 PRs**, plus **~14–17 automatic cleanup PRs** (8–10 switches/PR) as the 132 `< 7d` switches and the 2 soaking switches expire (**~44–47 PRs total**, retiring 289 of 346 engine flags [84%]).

4. **Not delivered** — Unattended auto-merging of flag-removal PRs: the engine files batched removal tasks automatically, and the repo owner still reviews and merges each PR. Turning on `worker_rpc_tier` or `codex_sandbox_enforced`: both stay `off` as experiments, and fixing whatever stands in their way is separate work. Turning `review_quota_hold` back on: it is `off` because of a saved setting on the owner's installation, so no PR can do it (see "Owner decisions on the open flags" in Section 6).

## Goals

- Require a compile-time kind on every flag declaration so lasting options, experiments, route trials, and temporary kill switches cannot be confused.
- Retire kill switches automatically once continuously `on` for 7 days on the owner's installation, reusing Boss's existing `feature-flags-state.toml` timestamps and `flag_cleanup` task flow, while guaranteeing lasting options and experiments are never queued for removal.
- Remove the 153 settled switches and the `blocking_waits` experiment in First Cleanup, let the automatic sweep drain the 132 `< 7d` switches and 2 soaking switches in place without moving them, move only the experiments and 22 non-expiring subsystem flags into owning crates, and delete the central `src/flags/` codegen mechanism.

### Goal metrics

- **Legacy central flag files:** `0` files in `tools/boss/engine/feature-flags/src/flags/` and `src/retired/` (today, on `main` as of 2026-12-31: `347` + `27` files).
- **Runtime string flag lookups:** `0` production `is_enabled("...")` string lookups (today: `~880` across `tools/boss`).
- **Initial backlog removed:** `155` settled registry entries (`148` `on >= 7d` + `5` `off` + `2` `blocking_waits` experiment entries) deleted in First Cleanup (~16,451 changed lines; today: `0` removed).
- **Ongoing automatic retirement:** 6-hour sweep (`AUTO_FLAG_CLEANUP`, **on by default**) batching expired `>= 7d`-on kill switches (`<= 10` switches/PR, max `1` open auto-cleanup task) with `0` lasting options or experiments eligible (today: manual single-flag cleanup only).

## Non-goals

- Branch-execution use counting, separate routine vs. rare switch thresholds, or holds on the Move PRs (superseded by the 7-day-on rule).
- Changing experiment arm assignment, lane priority, or historical readout retention (`RetiredExperiment` records remain intact).
- Moving the two macOS app-local `UserDefaults` lasting options (`boss.uiStalls.monitoring` and `boss.engine.lockRecovery`) into Rust.

## Alternatives considered

1. **Branch-execution use counting with separate routine (14d) and rare (21d) thresholds.** Rejected: proving that each guarded branch executed requires invasive instrumentation across `WorkDb`, background sweeps, worker hooks, and a new Mac-app RPC, plus a multi-week hold before moving surviving flags. Boss already persists `enabled` and `state_since_epoch_s` in `feature-flags-state.toml`, and 7 continuous days `on` gives sufficient soak time without cross-cutting telemetry.
2. **Keep all flag declarations centralized in `boss-feature-flags` and only add a `kind` field.** Rejected: `boss-feature-flags` sits below nearly half of all workspace compile units, encourages string-key lookups far from the code a flag controls, and was explicitly rejected by the owner's 2026-12-28 decision to colocate typed flags with their owning crates.
3. **Move the 132 `< 7d` kill switches (or all 346 flags) into owning crates before they expire.** Rejected: the 132 `< 7d` switches all reach 7 days within a week and would be moved across extra PRs (more than 5,000 wasted lines) only to be deleted days later, violating _"Do not move a switch that is already due for removal"_. Leaving them in `feature-flags/src/flags/` lets Row 2's sweep delete them in place while the Move PRs relocate only the experiments and 22 non-expiring flags.

## Chosen approach

### 1. Flag kinds as types and per-crate declarations

`tools/boss/engine/feature-flags` shrinks to a small, stable crate containing only the typed flag definitions, `FeatureFlagsStore`, and `CapabilityRegistry`. Four distinct structs implement a sealed `TypedFlag` trait:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagDate { pub year: u16, pub month: u8, pub day: u8 }

pub struct LastingOption {
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
    pub capability_id: Option<&'static str>,
    /// Required owner-facing justification (>= 15 non-placeholder chars); never auto-expires.
    pub keep_reason: &'static str,
}

pub struct KillSwitch {
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
    pub capability_id: Option<&'static str>,
    /// UTC declaration date for the >45-day mono-integrity backstop check.
    pub added_on: FlagDate,
}

pub struct ExperimentFlag { pub spec: ExperimentSpec, pub description: &'static str, pub split_description: Option<&'static str> }
pub struct RouteTrialFlag { pub spec: RouteTrialSpec, pub description: &'static str }
```

- **Lookup and coexistence during migration:** Each crate declares its flags in `<crate>/src/flags.rs` via `declare_flags!`, which emits typed `pub const` values and `pub const FLAGS: &[FlagEntry]`. `FeatureFlagsStore::is_enabled(&self, flag: impl FlagQuery) -> bool` takes a sealed `FlagQuery` trait implemented in Row 1 for `&'static T where T: TypedFlag` **and** temporarily for `&str`, so new and migrated callers write `flags.is_enabled(&SOME_FLAG)` while all ~880 existing `flags.is_enabled("legacy_name")` call sites keep compiling untouched until Row 30 deletes `impl FlagQuery for &str` (making string lookups a hard compile error). Lookups whose flag name is only known at run time (CLI and RPC input, and the experiment machinery walking a joined list) use a separate `is_enabled_by_name(&str)`, added in Row 21. Changing a flag's kind (for example promoting a `KillSwitch` to a `LastingOption`) is a reviewed one-file edit in `<crate>/src/flags.rs` replacing `added_on` with a `keep_reason` (or retiring an `ExperimentFlag` into `RETIRED_EXPERIMENTS`).
- **Crate destinations and joined registry:** Only the 22 non-expiring subsystem flags (`18` engine `LastingOption`s excluding `token_experiments`, and `4` dark-launched `off` switches) move into `<owning-crate>/src/flags.rs` (Rows 28–29; the owning crate of each is fixed in "Owning crates of the 22 non-expiring flags" in Section 6, checked acyclic against workspace `Cargo.toml` dependencies), while the 132 `< 7d` switches and the 2 soaking switches (`review_quota_hold`, `gatekeeper_pickup_deadlines`) remain in `feature-flags/src/flags/` until deleted in place by Row 2's sweep. Cross-crate experiments (including `worker_rpc_tier` and `codex_sandbox_enforced`, reclassified first by Row 20), `token_experiments`, `bedrock_opencode_trial_5pct`, and the 28 `RetiredExperiment` records (today's 27 plus `blocking_waits`) move in Rows 22–27 into `tools/boss/engine/experiments` (stubbed in Row 1 so new or newly retired experiments have an immediate home once `feature-flags/src/flags/` is frozen). The 14 files in `src/flags/` that declare no flag (`batched_search`, `ci_as_build`, `claude_lean_environment_v2`, `codex_review_sol`, `delta_rereview`, `investigation_routing`, `post_merge_review_slim`, `post_merge_review_sonnet`, `ranged_reads`, `review_guide_when_ready`, `revision_gate_bar`, `supervisor_standard_tier`, `terse_worker_output`, `worker_autocompact`) are **not dead**: they hold experiment key constants and tests that the retired records, other flag files and production code import. They move with those records in Rows 22–27; First Cleanup deletes none of them. `boss-experiments` depends on `boss-feature-flags`, so the old crate cannot re-export a moved constant and each relocation PR edits every importer and adds the crate dependency (`Cargo.toml`, `BUILD.bazel`) where needed. `tools/boss/engine/app/src/flags.rs` joins every crate's `FLAGS` slice into `ENGINE_FLAGS` (plus `ENGINE_EXPERIMENTS`, `ENGINE_RETIRED_EXPERIMENTS` and `ENGINE_ROUTE_TRIALS`) and injects them into `FeatureFlagsStore::with_registries`, `core`, `execution-runner`, `rpc-reporting`, and `work-db` (`Arc<FeatureFlagsStore>`). The experiment assignment machinery stays in `boss-feature-flags` and reads only the injected lists.
- **Saved settings and wiring tests:** `feature-flags.toml` (`name = bool`) and `feature-flags-state.toml` (`enabled`, `since_epoch_secs`, `exact`) keep their exact TOML schemas. `flag_wiring_test` (Row 1) fails on any `declare_flags!` block missing from `ENGINE_FLAGS`, any duplicate flag name, any placeholder `keep_reason`, or any saved-settings round-trip regression.
- **Four-stage rollout and build benchmark:** (1) Land typed flags (`FlagQuery`), `flag_wiring_test`, the `CHECKS.yaml` freeze on new files in `feature-flags/src/flags/`, the 7-day rule in `BOSS_COORDINATOR.md` and `AGENTS.md`, and the 7-day automatic sweep (`Rows 1–2`); (2) remove all 153 settled switches and the `blocking_waits` experiment, and turn `gatekeeper_pickup_deadlines` on to soak (`Rows 3–19`); (3) reclassify the two new experiments (`Row 20`), then move the experiments and 22 non-expiring subsystem flags in 9 mechanical PRs (`Rows 21–29`) while Row 2's sweep deletes the 132 `< 7d` switches in place; (4) once Row 2's sweep has drained the legacy `< 7d` and soaking switches, relocate the few leftovers, delete `generated_flags`, `build.rs`, `REGISTRY`, and `impl FlagQuery for &str`, and record like-for-like incremental Bazel build timings reproducing `mono#5652` and `mono#5214` (`Row 30`).

### 2. Expiry rule for kill switches: 7 days continuously on

A flag is expired if and only if:

1. It is either a typed `FlagKindTag::KillSwitch` (from `declare_flags!`) or a legacy `src/flags/*.rs` entry listed in `CLASSIFIED_LEGACY_KILL_SWITCHES` (the 138 surviving legacy `KillSwitch`es from this design's table: 132 `< 7d`, 4 dark-launched `off`, and the 2 the owner wants soaked, plus any classified under the rule below), and its name is **not** in `PROTECTED_NON_KILL_SWITCH_FLAGS` (which enumerates every `LastingOption`, `ExperimentFlag`, `RouteTrialFlag`, and every flag still awaiting an owner answer). Requiring legacy membership in `CLASSIFIED_LEGACY_KILL_SWITCHES` guarantees that no lasting option, experiment, or unclassified legacy flag merged just before Row 1's freeze can ever be auto-removed before Row 30 deletes the legacy lists.
2. `FeatureFlagsStore` reports `enabled == true` and `state_since_epoch_s.is_some_and(|since| now_epoch_s - since >= 7 * 86_400)` from `feature-flags-state.toml` (the same fields exposed by `bossctl flags list --json`).

**Flags added between this design and the freeze.** This table covers `main` as of 2026-12-31. Flags keep landing until Row 1 freezes `src/flags/`, so Row 2 classifies every name in `REGISTRY` as it stands when Row 2 lands, into exactly one of three lists: `CLASSIFIED_LEGACY_KILL_SWITCHES`, `PROTECTED_NON_KILL_SWITCH_FLAGS`, or `FIRST_CLEANUP_FLAGS` (the kill switches Rows 3–19 delete; the sweep ignores them, and a name that has already been deleted is harmless, so those PRs never edit the list). A unit test walks `REGISTRY` and fails on any name in none of the three or in more than one. A new name is a legacy `KillSwitch` if it is a default-on off switch for a behaviour; it is protected if it is an experiment, a route trial, or a budget, traffic or provider control, and also when it is unclear, in which case Row 2's PR asks the owner. Row 2 updates this table with the names it adds. Each extra kill switch is drained by the sweep at no extra planned PR; each extra protected flag goes to the Move PR for its owning crate, or to the teardown.

A record with `state_since_exact == false` means the engine first observed the flag already `on` at `since_epoch_secs` ("on for at least this long"), which is a safe lower bound for a `>= 7d` threshold. Flipping a switch `off` writes a new `enabled: false` timestamp, so flipping it back `on` starts a fresh 7-day clock from zero. Switches that are `off` are never auto-removed; instead, `bossctl flags list` appends a short `disabled kill switches:` summary naming every `KillSwitch` currently `off` and how long it has been `off`, matching the debug pane's off-state filter so the owner can decide whether to fix them, delete them or keep them as lasting options (Section 3).

### 3. Automatic batched cleanup and enforcement

- **6-hour engine sweep and final-teardown drain gating:** Controlled by `AUTO_FLAG_CLEANUP: LastingOption` (**default `true`**). Every 6 hours (and 60s after engine boot), the engine queries `store.expired_kill_switches(now)` and checks `WorkDb` for any active (`TaskStatus::Todo`, `Active`, `InReview` or `Blocked`) automatic flag-cleanup task. While one is active (`MAX_ACTIVE_AUTO_FLAG_CLEANUPS = 1`), the sweep waits so slow merges never pile up competing cleanup PRs. When none is active, it groups up to **10** expired switches (preferring switches sharing the same crate and capping each batch at `<= 35` estimated non-deleted files) into one chore via `WorkDb::flag_cleanup_tasks_batch` (`created_via = "feature-flag-cleanup:<sorted_comma_names>"` in an `IMMEDIATE` transaction that also skips any flag already claimed by a manual single-flag UI cleanup). Only the final teardown task (`Row 30`, tagged `[teardown-after-legacy-drain]`) waits for the 132 `< 7d` legacy switches and the 2 soaking switches to drain: Row 2 stamps `autostart = false` on `[teardown-after-legacy-drain]` once at task creation/release (never re-stamping once released or started by a human), links each auto-filed legacy cleanup task as a `work_dependencies` prerequisite of it, and flips `autostart = true` once zero `on` switches from `CLASSIFIED_LEGACY_KILL_SWITCHES` remain in `REGISTRY` and all legacy cleanup tasks are `done`. Any switch turned `off` during soak, and any flag still protected while awaiting an owner answer, is relocated into `<owning-crate>/src/flags.rs` by Row 30 before deleting `generated_flags`.
- **Self-contained worker briefs:** Reusing `engine/app/src/app/flag_cleanup.rs`, the engine writes each expired flag's name, registration path, description, live state (`ON`), and recorded days-on (`on for Nd` / `on since at least YYYY-MM-DD`) directly into the chore brief. Neither workers nor CI ever read `~/Library/Application Support/Boss/`. Where a switch's live state (`ON` for `>= 7d`) differs from a `default_enabled: false` code default, the live `ON` state wins and the `OFF` fallback is deleted.
- **Enforcement without blocking unrelated PRs:**
  1. `tools/boss/CHECKS.yaml` adds `file/forbidden-path` (`when: [added, renamed]`) on `engine/feature-flags/src/flags/**`, rejecting new legacy flag files at push time while allowing edits and deletions of existing files.
  2. `flag_wiring_test` rejects `.is_enabled("<name>")` string literals for any flag name not in the remaining legacy `src/flags/*.rs` set (until Row 30 deletes `impl FlagQuery for &str` outright), so unrelated PRs editing lines near legacy lookups never fail.
  3. Overdue backstop: `bossctl flags list` highlights any legacy or typed `KillSwitch` continuously `on` for `> 21 days` that is not already claimed by an open `flag_cleanup` task, and `.buildkite/pipeline-integrity.yml` (`mono-integrity`, scheduled on `main` and never run on PRs) runs `bazel test //tools/boss/engine/app:overdue_kill_switches_integrity_test` (`tags = ["manual"]`), which fails if any `default_enabled: true` **typed** `KillSwitch` remains in git more than **45 days** after `added_on`. The test covers typed declarations only, because legacy `src/flags/` switches carry no start date; those are covered by the sweep, the teardown drain gate and the 21-day highlight. A legacy switch that Row 30 converts to a typed declaration takes the conversion date as `added_on`.
- **A default-on switch that stays off:** the sweep never removes an `off` switch, and the integrity test cannot read live state, so the owner has to decide what the declaration becomes. A short incident switch-off does not count. Only when a typed `default_enabled: true` `KillSwitch` has been continuously `off` for at least 7 days **and** is 30 or more days past `added_on` (within 15 days of the 45-day backstop, or past it) does the sweep file one decision chore. The chore changes nothing until the owner picks one of three: keep it as a `LastingOption` (with `keep_reason` "owner keeps this off since <date>"); remove it as `off`, deleting the flag and the guarded behaviour; or fix it and turn it back on. The fix PR sets `added_on` to its own date, which restarts the backstop, and the 7-day clock starts when the switch is turned on. Until the owner answers, the saved `off` setting and both code paths stay as they are. The chore is filed once per switch-off and does not count against the cleanup cap. The integrity test's failure message names the same three choices, which also covers a switch turned off too late for the chore to arrive before day 45.

### 4. Replacement kill-switch rule in `BOSS_COORDINATOR.md` and `AGENTS.md`

Both files state the rule, and workers follow `AGENTS.md` (`CLAUDE.md` links to it), so Row 1 changes both. It replaces `## Kill switches` in `BOSS_COORDINATOR.md` verbatim with:

> ## Kill switches
>
> - **Potentially breaking runtime behaviour changes ship behind a typed `KillSwitch` (`declare_flags!` in `<owning-crate>/src/flags.rs`), and retire automatically after 7 days continuously on.** Require a `KillSwitch` (default `true`, read via `flags.is_enabled(&SOME_FLAG)`) on any change that could break or degrade Boss at runtime and needs an immediate no-rebuild off switch: blocking, gating, rerouting or refusing work; quota, budget or admission enforcement; routing changes; new or changed external service calls (GitHub, providers, polling, sweeps, watchers and their rates); new periodic background activity; and changes to merge, review, CI or dispatch control flow. Default `false` only when the brief explicitly asks for a dark launch; use `ExperimentFlag` / `RouteTrialFlag` for A/B evaluations, and `LastingOption` (with an owner-facing `keep_reason`) only for permanent optional capabilities or emergency traffic stops meant to stay indefinitely.
> - **Exit condition (7 days on):** Once a `KillSwitch` has been continuously `on` for 7 days in `feature-flags-state.toml`, the engine's automatic cleanup sweep files a batched removal chore that deletes the flag, the `off` fallback branch, and `off`-branch tests (where the live value differs from the code default, the live value wins). Never remove a flag by leaving dead branches behind. A `KillSwitch` turned `off` resets its clock and appears under `disabled kill switches` in `bossctl flags list` so it is fixed, removed as `off`, or kept as a `LastingOption` by the owner's choice, not left dormant.
> - **Changes that do NOT need a kill switch:** Documentation, comments, and test-only changes; purely mechanical refactors, file moves, and crate extractions with no behaviour change; narrow bug fixes restoring an already-documented contract without adding new gating, external traffic, or background loops; and additive read-only UI/CLI display fields that do not alter dispatch, merge, review, or CI decisions.

It replaces `## Kill switches for engine changes` in `AGENTS.md` with:

> ## Kill switches for engine changes
>
> **Every potentially breaking new behaviour in the Boss engine ships behind a runtime kill switch.** Even when the task does not explicitly ask for one, declare a typed `KillSwitch` (`declare_flags!` in `<owning-crate>/src/flags.rs`, listed by `bossctl flags`, read via `flags.is_enabled(&SOME_FLAG)`) for any change that could break or degrade Boss in production, so it can be turned off at runtime with no code change, restart, or database edit, restoring the previous behaviour. This includes: blocking, gating, rerouting, or refusing work; quota and limit enforcement; admission control; routing changes; new or changed calls to GitHub or other external services (including polling, sweeps, watchers, and their rates); new background or periodic activity; and changes to merge, review, CI, or dispatch flow. Do not add files under `tools/boss/engine/feature-flags/src/flags/`.
>
> - **Default the flag ON** when the change is an ordinary improvement. It is an emergency off switch, not a launch gate. Default it OFF only for changes the task explicitly says to launch dark. Use `ExperimentFlag` / `RouteTrialFlag` for experiments, and `LastingOption` (with an owner-facing `keep_reason`) only for options meant to stay indefinitely.
> - **Exit condition (7 days on):** a `KillSwitch` continuously `on` for 7 days is removed by the engine's cleanup sweep, together with its `off` branch and tests. A switch turned `off` restarts the clock.
> - **Name the flag in the PR body** (and whether it defaults on or off) so reviewers and operators can find and toggle it immediately.

### 5. First cleanup estimate and batch ordering

Measured historical single-flag removals on `main` (`mono#5278`: `6` files, `+13/-62` = `75` changed lines [`38` prod, `29` test, `4` doc]; `mono#5148`: `5` files, `+8/-74` = `82` changed lines [`78` prod, `4` test]; `mono#5280`: `12` files, `+185/-324` = `509` changed lines [`275` prod, `188` test, `46` doc]) match a per-call-site audit across all **148** `>= 7d`-on kill switches (`remove as on`), **5** `off` switches (`remove as off`) and the `blocking_waits` experiment (`drop`): **~16,451 changed lines (~10,191 production, ~6,260 test)** across **17** parallelizable batches. Batches 1–15 are ordered strictly by lines removed per PR. The files that declare no flag are not part of any batch (Section 1); batches 16–17 carry the removals the owner decided on 2026-12-30 and are numbered last so the earlier batches keep their numbers:

|     Batch | Removed files (`src/flags/*.rs`)                                                                                             | Est. files | Est. prod lines | Est. test lines | Est. total lines |
| --------: | :--------------------------------------------------------------------------------------------------------------------------- | ---------: | --------------: | --------------: | ---------------: |
|         1 | 9 (`speculative_conflict_prediction`, `merge_bounce_auto_review`, `merge_intent_compare_renames` +6 more)                    |        ~21 |            ~758 |            ~648 |            ~1406 |
|         2 | 2 (`stacked_pr_auto_structuring`, `github_api_traffic`)                                                                      |        ~11 |            ~701 |            ~620 |            ~1321 |
|         3 | 11 (`attentions_questions_backstop`, `bg_cross_product_creation`, `cross_product_dependencies` +8 more)                      |        ~37 |            ~787 |            ~437 |            ~1224 |
|         4 | 11 (`automation_outcome_proposals_seam`, `claude_noninteractive_workers`, `design_plan_completion_gate` +8 more)             |        ~40 |            ~787 |            ~418 |            ~1205 |
|         5 | 3 (`worker_proposals`, `run_done_proposals_seam`, `pr_created_proposals_seam`)                                               |        ~40 |            ~328 |            ~847 |            ~1175 |
|         6 | 15 (`bg_coordinator_infra_ci_rerun`, `bg_coordinator_pr_binding`, `bg_coordinator_resume_answers` +12 more)                  |        ~40 |            ~922 |            ~165 |            ~1087 |
|         7 | 16 (`agy_helium_default`, `bedrock_usage_capture`, `cost_review_attribution` +13 more)                                       |        ~40 |            ~803 |            ~264 |            ~1067 |
|         8 | 11 (`bg_coordinator_conversation_read`, `bg_coordinator_dependency_removal`, `bg_coordinator_followup_triage` +8 more)       |        ~40 |            ~717 |            ~286 |            ~1003 |
|         9 | 12 (`codex_child_launch_mode`, `codex_coordinator_inline_handoff_write`, `coordinator_attach_during_history_import` +9 more) |        ~39 |            ~740 |            ~187 |             ~927 |
|        10 | 9 (`bedrock_adaptive_concurrency`, `bedrock_throttle_telemetry`, `declared_incomplete_decisions` +6 more)                    |        ~39 |            ~619 |            ~253 |             ~872 |
|        11 | 10 (`agy_overflow_output_reads`, `ci_fix_main_red_wait`, `completion_respects_declared_wait` +7 more)                        |        ~39 |            ~480 |            ~385 |             ~865 |
|        12 | 13 (`agent_bazel_config`, `bg_coordinator_ci_verbs`, `ci_classifier_early_failure_lines` +10 more)                           |        ~40 |            ~535 |            ~253 |             ~788 |
|        13 | 11 (`append_fix_commits`, `auto_apply_effort_escalation`, `conflict_divergence_repair` +8 more)                              |        ~38 |            ~459 |            ~231 |             ~690 |
|        14 | 12 (`claude_quota_phased_probe`, `driver_traffic_levels`, `experiment_completed_run_verdict` +9 more)                        |        ~37 |            ~527 |            ~143 |             ~670 |
|        15 | 6 (`ci_fix_failing_test_lines`, `conflict_ladder_mechanical_rebase`, `declared_wait_resume` +3 more)                         |        ~34 |            ~418 |            ~143 |             ~561 |
|        16 | 1 (`blocking_waits` with its `blocking_waits_ab_split` companion)                                                            |        ~27 |            ~250 |            ~400 |             ~650 |
|        17 | 2 (`conflict_resolution_deferral`, `candidate_tasks`; also turns `gatekeeper_pickup_deadlines` on)                           |        ~30 |            ~360 |            ~580 |             ~940 |
| **Total** | **154 files** (`148` on + `5` off + `1` experiment)                                                                          |          — |     **~10,191** |      **~6,260** |      **~16,451** |

### 6. Classification of all existing flags

#### Evidence for `off` switches removed vs. kept

- **Removed as `off` (4 superseded switches and 1 owner decision):**
  - `stacked_pr_auto_structuring`: Merge-poller pass for auto-stacking overlapping PR branches (`engine/core/src/stacked_pr_structuring.rs`), superseded by Boss's single-base policy forbidding stacked PRs (`AGENTS.md`: _"Stacked changes are not supported"_).
  - `speculative_conflict_prediction`: Scratch-workspace speculative rebase pass on in-review PRs (`engine/core/src/speculative_conflict.rs`), superseded by just-in-time conflict deferral (`conflict_resolution_deferral`, itself removed as permanently `on` in Batch 17; `tools/boss/docs/conflict-resolution-deferral.md`).
  - `attentions_questions_backstop`: Lower-trust prose-scraping fallback for design questions when no `.attentions.json` is present (`attentions_questions_backstop.rs`), superseded by `.attentions.json` manifests and typed `boss propose done --outcome blocked` question flags and never enabled since landing on 2026-09-25.
  - `followup_proposals_seam`: Gated only the `worker_proposals.fallback_hit.followup_task` fallback counter while `worker_proposals` was migrating (`followup_proposals_seam.rs` notes follow-up proposals themselves are already unconditional); obsolete once `worker_proposals` is removed as permanently `on` in Batch 5.
  - `candidate_tasks`: Stores ordinary follow-up proposals as unreviewed candidates instead of attention-group members; never enabled since landing on 2026-12-12, and the owner decided to remove it. See "Owner decisions on the open flags" below for what stays.
- **Kept as `off` (4 dark-launched switches awaiting trial):**
  - `bedrock_opencode_skip_low_reasoning_effort`: Landed on 2026-12-27 (`default_enabled: false`) to strip Amazon Nova `maxReasoningEffort="low"` parameters; awaiting Bedrock OpenCode validation before switching on.
  - `ci_stall_detection`: Landed on 2026-12-19 (`default_enabled: false`) for multi-PR Buildkite queue-stall alerts; held off for threshold verification before enabling live notifications.
  - `fleet_episode_review`: Landed on 2026-12-18 (`default_enabled: false`); `SPEC` notes passive episode history is intentionally collected while off before enabling active episode reviews.
  - `kiro_early_compaction`: Landed on 2026-12-16 (`default_enabled: false`); `SPEC` notes it is held off for a planned comparison of 20%-context Kiro compaction against Kiro defaults.

#### Lasting options and their owner-facing reasons

Row 26 (for `token_experiments`), Rows 28–29 (for the 18 other engine options), and Row 2 (for `auto_flag_cleanup`) copy these exact `keep_reason` strings into `LastingOption`:

- `auto_flag_cleanup` (added by Row 2, default `true`): _"Operational pause switch for automatic 7-day kill-switch cleanup task creation during merge freezes."_
- `agy_credit_aware`: _"Operational toggle allowing payable Antigravity overage AI credits to cover exhausted plan quota."_
- `background_coordinator`: _"Subsystem toggle enabling unattended background-coordinator triage of worker questions and blocked runs."_
- `bedrock_concurrency_cap`: _"Operational toggle enforcing Amazon Bedrock concurrency caps and HTTP 429 retry budgets."_
- `bedrock_monthly_budget`: _"Operational toggle enforcing the monthly Amazon Bedrock list-price dollar budget cap."_
- `bedrock_traffic_allocation`: _"Operational toggle to include or exclude Amazon Bedrock from percentage traffic allocation without losing saved shares."_
- `claude_credit_aware`: _"Operational toggle allowing payable Claude extra-usage credits to cover plan quota and pacing holds."_
- `client_network_api`: _"Operational toggle to accept or close remote Tailscale client API connections while keeping local sockets active."_
- `codex_credit_aware`: _"Operational toggle allowing payable ChatGPT/Codex credits to cover plan quota and pacing holds."_
- `coordinator_codex_auto_review`: _"Optional Codex auto_review approval reviewer policy for coordinator and research child requests."_
- `coordinator_native_chat`: _"Backend selector choosing the ACP native chat backend versus terminal backend for coordinator sessions."_
- `driver_quota_background_sample`: _"Operational toggle for 15-minute background provider quota sampling across zero-token probes."_
- `editorial_controls`: _"Optional editorial rules for agent-written PRs and GitHub comments; not needed on a personal installation, but needed in a work environment."_
- `merge_poller_sweep`: _"Operational pause switch for periodic background GitHub polling when the GitHub account is rate-limited."_
- `openrouter_opencode_acp`: _"Provider toggle permitting or refusing OpenRouter coding workers via opencode ACP."_
- `openrouter_traffic_allocation`: _"Operational toggle to include or exclude OpenRouter from percentage traffic allocation without losing saved shares or explicit pins."_
- `openrouter_weekly_budget`: _"Operational toggle enforcing the weekly OpenRouter dollar budget cap."_
- `progression_agents`: _"Subsystem toggle enabling autonomous progression agents on stuck non-parked work items."_
- `remote_screenshot_capture`: _"Operational toggle admitting remote fleet screenshot capture jobs and host health probes."_
- `token_experiments`: _"Master emergency stop for all A/B token experiments without altering individual experiment flags."_
- `boss.engine.lockRecovery` (macOS app-local `UserDefaults`): _"Pre-connection app-local emergency toggle in UserDefaults so lock-holder adoption and launch retries can be disabled when the engine binary itself cannot start or serve RPCs."_
- `boss.uiStalls.monitoring` (macOS app-local `UserDefaults`): _"App-local diagnostic toggle enabling main-thread heartbeat sampling and backtrace capture on demand with zero background timers while off."_

#### Owning crates of the 22 non-expiring flags

This table is the split between the two relocation PRs: Row 28 (Move 8) takes the `work-db` and `driver` rows, and Row 29 (Move 9) takes the rest. Each crate is one that every typed consumer of its flags already depends on, or is that consumer. `storage-values` is the only one that does not depend on `boss-feature-flags` yet. `engine/core` means the runtime library built from `engine/core/src` (`boss-engine-runtime`).

| Owning crate              | Flags                                                                                                                                                                                       | Count | PR     |
| :------------------------ | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----: | :----- |
| `engine/work-db`          | `bedrock_concurrency_cap`, `bedrock_monthly_budget`, `bedrock_traffic_allocation`, `claude_credit_aware`, `codex_credit_aware`, `openrouter_traffic_allocation`, `openrouter_weekly_budget` |     7 | Move 8 |
| `engine/driver`           | `agy_credit_aware` (the driver reads it and cannot depend on `work-db`), `bedrock_opencode_skip_low_reasoning_effort`, `openrouter_opencode_acp`                                            |     3 | Move 8 |
| `engine/app`              | `coordinator_codex_auto_review`, `coordinator_native_chat`, `driver_quota_background_sample`, `merge_poller_sweep`, `remote_screenshot_capture`                                             |     5 | Move 9 |
| `engine/execution-runner` | `editorial_controls`, `kiro_early_compaction`                                                                                                                                               |     2 | Move 9 |
| `engine/storage-values`   | `background_coordinator` (read by `completion`, `merge-poller`, `core` and `app`), `progression_agents`                                                                                     |     2 | Move 9 |
| `engine/client-grpc`      | `client_network_api`                                                                                                                                                                        |     1 | Move 9 |
| `engine/core`             | `fleet_episode_review`                                                                                                                                                                      |     1 | Move 9 |
| `engine/merge-poller`     | `ci_stall_detection`                                                                                                                                                                        |     1 | Move 9 |

#### Owner decisions on the open flags

The owner answered all eight open flags (`9` registry entries including `blocking_waits_ab_split`) on 2026-12-30; the comments are quoted in "Scope vs. the ask". Three flags added since then are still open; they are listed under "Open for the owner" below.

| Flag                                         | Decision                    | What happens                                                                   | Where             |
| :------------------------------------------- | :-------------------------- | :----------------------------------------------------------------------------- | :---------------- |
| `conflict_resolution_deferral`               | Remove as permanently `on`  | Deferral becomes the only path; live behaviour is unchanged (`on` for 14 days) | Batch 17          |
| `candidate_tasks`                            | Remove as permanently `off` | Follow-up proposals always go to attention groups, as they do today            | Batch 17          |
| `blocking_waits` + `blocking_waits_ab_split` | Remove                      | The experiment is retired as `Dropped`; workers keep today's prompt            | Batch 16          |
| `gatekeeper_pickup_deadlines`                | Turn on and soak            | Code default becomes `true`; the sweep removes the switch after 7 days `on`    | Batch 17          |
| `review_quota_hold`                          | Turn back on                | The saved `off` setting is flipped; the sweep removes the switch after 7 days  | Setting, not a PR |
| `editorial_controls`                         | Keep as `LastingOption`     | Stays `off`; never expires                                                     | Row 28 or 29      |
| `worker_rpc_tier`                            | Reclassify as an experiment | Stays `off`; never expires; kept for a later trial                             | Row 20            |
| `codex_sandbox_enforced`                     | Reclassify as an experiment | Stays `off`; never expires; kept for a later trial                             | Row 20            |

- **`conflict_resolution_deferral`:** Batch 17 deletes the `ConflictDeferralArm` choice and the resolve-on-detection branch it guards. Some callers and tests pass the `Off` arm to mean "resolve this conflict now"; those become direct calls to the resolve step, not a renamed flag.
- **`candidate_tasks`:** Only the flag and the two paths it gates go: ordinary and post-mortem follow-up intake as candidates, and the sweep that reviews those candidates. The `candidate_tasks` table, its module and its migrations stay, because deferred-scope items, the owner's candidate decisions and finding confirmation use them without this flag. Tests that reach the candidate code through follow-up proposals switch to the deferred-scope intake.
- **`blocking_waits`:** The trial was paused on 2026-12-03 and no outcome was called. Its last readout (21 treatment and 20 control families) pointed the wrong way: about 5.2M more tokens per merged family, 2h 34m longer to merge, and a merge rate 9.5 points lower (`tools/boss/docs/token-experiments-outcomes.md`). A `Dropped` record keeps past runs readable in cost reports, as it did for `ranged_reads`.
- **Soaking switches:** Both 7-day clocks start when the switch is actually turned on, not on the decision date. If one misbehaves, turning it `off` restores today's behaviour and resets its clock. `gatekeeper_pickup_deadlines` has no saved setting on the owner's installation, so the new default turns it on when Batch 17 ships. `review_quota_hold` already defaults to `true` but has a saved `off` setting that a code change cannot override, so it needs one manual step at any time: switch it on in the app's feature-flag debug pane or run `bossctl flags set review_quota_hold on`. Until then it stays `off` and the sweep leaves it alone.
- **The two new experiments:** Neither is a token-cost trial. Each is registered with no lane, no A/B split and no companion flag, so it applies to everything while on, and it is read through the same experiment state as the others, so turning `token_experiments` off also stops it. Each ends the way any experiment does, as `Adopted` or `Dropped`:
  - `worker_rpc_tier` must show that confining worker connections to the worker verb policy does not break legitimate use. Turning it on newly refuses any script or debugging session that runs a mutating command from inside a worker pane.
  - `codex_sandbox_enforced` must show that Codex workers can build this repo inside the `workspace-write` sandbox. Today they cannot: the sandbox blocks LaunchServices, so `xcode-locator` fails and so do the Bazel builds that depend on it. The trial waits for that gap to be fixed upstream.

#### Open for the owner

Each of these stays protected from the sweep until answered; the teardown (Row 30) declares it with the answered kind in `engine/work-db/src/flags.rs`, the lowest crate that every typed consumer of the three already depends on.

| Flag                        | Question                                                                                  | Recommendation                                                         |
| :-------------------------- | :---------------------------------------------------------------------------------------- | :--------------------------------------------------------------------- |
| `db_schema_floor_check`     | Keep a permanent way to skip the database migration floor check, to recover a stuck boot? | Keep as a `LastingOption`: it is a recovery control, not a launch.     |
| `router_shadow`             | Should recording shadow router decisions expire into always-on after 7 days?              | Keep as a `LastingOption` until the router work has used the readings. |
| `kiro_experiment_enrolment` | Should Kiro's participation in experiments stay switchable?                               | Keep as a `LastingOption`.                                             |

#### Full classification table (346 engine flags on `main` + 2 macOS app-local flags)

In addition to the 348 flags below, `tools/boss/engine/feature-flags/src/flags/` contains 14 files that declare no flag (listed in Section 1; they move in Rows 22–27) and 1 `#[cfg(test)]` genrule fixture (`route_trial_fixture`, deleted with the genrule in Row 30). The table reflects `main` as of 2026-12-31. It also includes the six
flags that landed between that baseline and the Row 2 implementation
(`left_out_work_outcomes`, `mac_shared_merge_gates`,
`opencode_text_progress_batching`, `openrouter_model_scoped_holds`,
`openrouter_response_host_check`, `openrouter_week_scoped_spend_read`):
The work-outcome, shared-merge-gate and text-progress-batching switches are temporary rollout fallbacks and are classified as legacy kill switches. The three OpenRouter switches affect provider eligibility, host verification or budget accounting; they remain protected pending the repo owner's classification decision. Recorded states are the 2026-12-28 live snapshot; flags added after it show their code default. Three flags the snapshot listed have since been removed and have no row: `bedrock_opencode_acp` (`mono#5736`) and `ci_fix_detailed_brief` with its split flag (`mono#5740`).

| Flag                                            | Kind             | Recorded state                        | Action        |
| :---------------------------------------------- | :--------------- | :------------------------------------ | :------------ |
| `acp_skip_ended_run_takeover`                   | `KillSwitch`     | on <7d                                | keep          |
| `activity_events`                               | `KillSwitch`     | on <7d                                | keep          |
| `activity_feed`                                 | `KillSwitch`     | on <7d                                | keep          |
| `agent_bazel_config`                            | `KillSwitch`     | on 11d                                | remove as on  |
| `agy_credit_aware`                              | `LastingOption`  | on 13d                                | keep          |
| `agy_file_safe_calls_do_not_block_no_op`        | `KillSwitch`     | on <7d                                | keep          |
| `agy_helium_default`                            | `KillSwitch`     | on 7d                                 | remove as on  |
| `agy_overflow_output_reads`                     | `KillSwitch`     | on 11d                                | remove as on  |
| `agy_running_commands_persist_no_op_block`      | `KillSwitch`     | on <7d                                | keep          |
| `app_human_step_completion`                     | `KillSwitch`     | on <7d                                | keep          |
| `append_fix_commits`                            | `KillSwitch`     | on 8d                                 | remove as on  |
| `attentions_questions_backstop`                 | `KillSwitch`     | off (def off)                         | remove as off |
| `auto_apply_effort_escalation`                  | `KillSwitch`     | on 14d                                | remove as on  |
| `automation_outcome_proposals_seam`             | `KillSwitch`     | on 14d                                | remove as on  |
| `background_coordinator`                        | `LastingOption`  | on 14d                                | keep          |
| `bedrock_adaptive_concurrency`                  | `KillSwitch`     | on 11d                                | remove as on  |
| `bedrock_concurrency_cap`                       | `LastingOption`  | on 11d                                | keep          |
| `bedrock_monthly_budget`                        | `LastingOption`  | on <7d                                | keep          |
| `bedrock_opencode_skip_low_reasoning_effort`    | `KillSwitch`     | off (def off)                         | keep          |
| `bedrock_opencode_trial_5pct`                   | `RouteTrialFlag` | off (def off)                         | keep          |
| `bedrock_request_confirmed_crediting`           | `KillSwitch`     | on <7d                                | keep          |
| `bedrock_throttle_telemetry`                    | `KillSwitch`     | on 12d                                | remove as on  |
| `bedrock_traffic_allocation`                    | `LastingOption`  | on 14d                                | keep          |
| `bedrock_usage_capture`                         | `KillSwitch`     | on 12d                                | remove as on  |
| `bg_coordinator_ci_verbs`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_coordinator_conversation_read`              | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_coordinator_cross_product_edge_removal`     | `KillSwitch`     | on <7d                                | keep          |
| `bg_coordinator_dependency_removal`             | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_coordinator_evidence_parking_policy`        | `KillSwitch`     | on <7d                                | keep          |
| `bg_coordinator_followup_triage`                | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_coordinator_human_gates`                    | `KillSwitch`     | on <7d                                | keep          |
| `bg_coordinator_infra_ci_rerun`                 | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_coordinator_pr_binding`                     | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_coordinator_pr_file_read`                   | `KillSwitch`     | on 12d                                | remove as on  |
| `bg_coordinator_resume_answers`                 | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_coordinator_resume_question_repair`         | `KillSwitch`     | on <7d                                | keep          |
| `bg_coordinator_workspace_retry`                | `KillSwitch`     | on 14d                                | remove as on  |
| `bg_cross_product_creation`                     | `KillSwitch`     | on 7d                                 | remove as on  |
| `blocking_waits`                                | `ExperimentFlag` | off (def off, set)                    | drop          |
| `blocking_waits_ab_split`                       | `ExperimentFlag` | on (companion of off blocking_waits)  | drop          |
| `bounded_tool_hang_probe`                       | `KillSwitch`     | on <7d                                | keep          |
| `candidate_decisions`                           | `KillSwitch`     | on 14d                                | remove as on  |
| `candidate_tasks`                               | `KillSwitch`     | off (def off)                         | remove as off |
| `checkleft_no_progress_ui`                      | `KillSwitch`     | on 11d                                | remove as on  |
| `churn_guard_ignores_accepted_splits`           | `KillSwitch`     | on <7d                                | keep          |
| `ci_as_checkleft`                               | `ExperimentFlag` | off (def off)                         | keep          |
| `ci_as_checkleft_ab_split`                      | `ExperimentFlag` | on (split default)                    | keep          |
| `ci_bg_coordinator_judgement`                   | `KillSwitch`     | on 14d                                | remove as on  |
| `ci_classifier_early_failure_lines`             | `KillSwitch`     | on 14d                                | remove as on  |
| `ci_fix_failing_test_lines`                     | `KillSwitch`     | on 11d                                | remove as on  |
| `ci_fix_main_red_wait`                          | `KillSwitch`     | on 14d                                | remove as on  |
| `ci_fix_standard_tier_v2`                       | `ExperimentFlag` | off (def off)                         | keep          |
| `ci_fix_standard_tier_v2_ab_split`              | `ExperimentFlag` | on (split default)                    | keep          |
| `ci_flaky_test_history`                         | `KillSwitch`     | on 13d                                | remove as on  |
| `ci_infra_failure_retry`                        | `KillSwitch`     | on 14d                                | remove as on  |
| `ci_retry_requires_repair`                      | `KillSwitch`     | on <7d                                | keep          |
| `ci_rollup_pagination_completeness`             | `KillSwitch`     | on <7d                                | keep          |
| `ci_stall_detection`                            | `KillSwitch`     | off (def off)                         | keep          |
| `claude_credit_aware`                           | `LastingOption`  | on 12d                                | keep          |
| `claude_noninteractive_workers`                 | `KillSwitch`     | on 11d                                | remove as on  |
| `claude_quota_phased_probe`                     | `KillSwitch`     | on 9d                                 | remove as on  |
| `client_agent_roster`                           | `KillSwitch`     | on <7d                                | keep          |
| `client_answer_owner_questions`                 | `KillSwitch`     | on <7d                                | keep          |
| `client_api_limits`                             | `KillSwitch`     | on <7d                                | keep          |
| `client_merge_when_ready`                       | `KillSwitch`     | on <7d                                | keep          |
| `client_network_api`                            | `LastingOption`  | on <7d                                | keep          |
| `client_operator_api`                           | `KillSwitch`     | on <7d                                | keep          |
| `client_owner_questions`                        | `KillSwitch`     | on <7d                                | keep          |
| `client_review_guide`                           | `KillSwitch`     | on <7d                                | keep          |
| `client_work_item_document`                     | `KillSwitch`     | on <7d                                | keep          |
| `client_work_item_screenshots`                  | `KillSwitch`     | on <7d                                | keep          |
| `coalesce_rejected_work_tree_refetch`           | `KillSwitch`     | on <7d                                | keep          |
| `codex_batched_command_results`                 | `KillSwitch`     | on <7d                                | keep          |
| `codex_child_launch_mode`                       | `KillSwitch`     | on 7d                                 | remove as on  |
| `codex_coordinator_inline_handoff_write`        | `KillSwitch`     | on 9d                                 | remove as on  |
| `codex_credit_aware`                            | `LastingOption`  | on 11d                                | keep          |
| `codex_reasoning_effort`                        | `ExperimentFlag` | on (active experiment)                | keep          |
| `codex_reasoning_effort_ab_split`               | `ExperimentFlag` | on (active experiment)                | keep          |
| `codex_sandbox_enforced`                        | `ExperimentFlag` | off (def off)                         | keep          |
| `compact_build_output_v1`                       | `ExperimentFlag` | off (def off)                         | keep          |
| `compact_build_output_v1_ab_split`              | `ExperimentFlag` | on (split default)                    | keep          |
| `completion_respects_declared_wait`             | `KillSwitch`     | on 11d                                | remove as on  |
| `conflict_divergence_repair`                    | `KillSwitch`     | on 11d                                | remove as on  |
| `conflict_ladder_mechanical_rebase`             | `KillSwitch`     | on 14d                                | remove as on  |
| `conflict_resolution_deferral`                  | `KillSwitch`     | on 14d (def off)                      | remove as on  |
| `containing_project_slim_v2`                    | `ExperimentFlag` | off (def off)                         | keep          |
| `containing_project_slim_v2_ab_split`           | `ExperimentFlag` | on (split default)                    | keep          |
| `coordinator_accepted_send_cap`                 | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_attach_during_history_import`      | `KillSwitch`     | on 13d                                | remove as on  |
| `coordinator_autocompact`                       | `ExperimentFlag` | off (def off)                         | keep          |
| `coordinator_chat_agent_status_clock`           | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_chat_bottom_visibility`            | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_chat_clear`                        | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_codex_auto_review`                 | `LastingOption`  | off (def off)                         | keep          |
| `coordinator_codex_routine_access`              | `KillSwitch`     | on 9d                                 | remove as on  |
| `coordinator_codex_steering`                    | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_codex_usage`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `coordinator_config_writes`                     | `KillSwitch`     | on 13d                                | remove as on  |
| `coordinator_handoff_cas`                       | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_incremental_history_import`        | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_launch_ahead_of_history_import`    | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_message_withdrawal`                | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_native_chat`                       | `LastingOption`  | off (def on)                          | keep          |
| `coordinator_persistent_history`                | `KillSwitch`     | on 13d                                | remove as on  |
| `coordinator_recreate_handoff`                  | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_replacement_recovery`              | `KillSwitch`     | on 13d                                | remove as on  |
| `coordinator_research_workspace_leases`         | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_send_idempotency`                  | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_shutdown_takeover_drain`           | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_size_rotation`                     | `ExperimentFlag` | off (def off)                         | keep          |
| `coordinator_structured_handoff`                | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_thread_completion`                 | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_thread_followup_classifier`        | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_thread_hide_until_named`           | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_thread_lifecycle_sweep`            | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_thread_per_request`                | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_thread_topic_grouping`             | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_threads`                           | `KillSwitch`     | on 13d                                | remove as on  |
| `coordinator_turn_cancellation`                 | `KillSwitch`     | on <7d                                | keep          |
| `coordinator_work_notice_provenance`            | `KillSwitch`     | on <7d                                | keep          |
| `cost_review_attribution`                       | `KillSwitch`     | on 12d                                | remove as on  |
| `cross_product_dependencies`                    | `KillSwitch`     | on 11d                                | remove as on  |
| `cube_fetch_coalescing`                         | `KillSwitch`     | on 10d                                | remove as on  |
| `current_conditions_feed`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `db_schema_floor_check`                         | `KillSwitch`     | on <7d                                | ask owner     |
| `declared_incomplete_decisions`                 | `KillSwitch`     | on 11d                                | remove as on  |
| `declared_wait_resume`                          | `KillSwitch`     | on 9d                                 | remove as on  |
| `defer_project_plan_review_probe_expiry`        | `KillSwitch`     | on <7d                                | keep          |
| `deferred_scope_classified_routing`             | `KillSwitch`     | on 14d                                | remove as on  |
| `description_edit_runtime_push`                 | `KillSwitch`     | on <7d                                | keep          |
| `design_doc_review_revision`                    | `KillSwitch`     | on <7d                                | keep          |
| `design_plan_answer_restart`                    | `KillSwitch`     | on <7d                                | keep          |
| `design_plan_completion_gate`                   | `KillSwitch`     | on 14d                                | remove as on  |
| `detect_pr_cold_fallback`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `doc_link_doc_only_prs`                         | `KillSwitch`     | on <7d                                | keep          |
| `draft_pr_adoption_branch_gate`                 | `KillSwitch`     | on <7d                                | keep          |
| `draft_pr_engine_rebase_carry_forward`          | `KillSwitch`     | on <7d                                | keep          |
| `driver_cli_admission`                          | `KillSwitch`     | on 14d                                | remove as on  |
| `driver_credential_availability`                | `KillSwitch`     | on 14d                                | remove as on  |
| `driver_quota_background_sample`                | `LastingOption`  | on 14d                                | keep          |
| `driver_short_window_pacing`                    | `KillSwitch`     | on 14d                                | remove as on  |
| `driver_traffic_levels`                         | `KillSwitch`     | on 7d                                 | remove as on  |
| `editorial_controls`                            | `LastingOption`  | off (def off)                         | keep          |
| `end_turn_while_waiting`                        | `KillSwitch`     | on 9d                                 | remove as on  |
| `ended_pr_review_recovery`                      | `KillSwitch`     | on <7d                                | keep          |
| `engine_coordinator_prompt_render`              | `KillSwitch`     | on <7d                                | keep          |
| `engine_upgrade_handoff_gate`                   | `KillSwitch`     | on 13d                                | remove as on  |
| `experiment_completed_run_verdict`              | `KillSwitch`     | on 14d                                | remove as on  |
| `experiment_readout_intervals`                  | `KillSwitch`     | on 11d                                | remove as on  |
| `experiment_verdict_tolerant_guards`            | `KillSwitch`     | on <7d                                | keep          |
| `expired_bookmark_cleanup`                      | `KillSwitch`     | on 9d                                 | remove as on  |
| `exploration_subagent`                          | `ExperimentFlag` | off (def off)                         | keep          |
| `exploration_subagent_ab_split`                 | `ExperimentFlag` | on (split default)                    | keep          |
| `family_first_ci_watch`                         | `KillSwitch`     | on <7d                                | keep          |
| `file_count_small_overage_allowance`            | `KillSwitch`     | on 14d                                | remove as on  |
| `finding_decision_propose_agent`                | `KillSwitch`     | on <7d                                | keep          |
| `fleet_episode_review`                          | `KillSwitch`     | off (def off)                         | keep          |
| `followup_keep_origin_project`                  | `KillSwitch`     | on <7d                                | keep          |
| `followup_proposals_seam`                       | `KillSwitch`     | off (def off)                         | remove as off |
| `forwarded_card_decision`                       | `KillSwitch`     | on <7d                                | keep          |
| `forwarded_question_rewrites`                   | `KillSwitch`     | on 7d                                 | remove as on  |
| `free_workers_during_ci_v1`                     | `ExperimentFlag` | on <1d (active experiment)            | keep          |
| `free_workers_during_ci_v1_ab_split`            | `ExperimentFlag` | on (active 50/50 split)               | keep          |
| `gatekeeper_card_effect_guard`                  | `KillSwitch`     | on 11d                                | remove as on  |
| `gatekeeper_closed_item_card_guard`             | `KillSwitch`     | on 14d                                | remove as on  |
| `gatekeeper_over_limit_split_guard`             | `KillSwitch`     | on 13d                                | remove as on  |
| `gatekeeper_pickup_deadlines`                   | `KillSwitch`     | off (def off)                         | turn on, soak |
| `github_api_traffic`                            | `KillSwitch`     | on 14d                                | remove as on  |
| `github_repo_admin_guard`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `hold_design_worker_while_plan_pending`         | `KillSwitch`     | on <7d                                | keep          |
| `honor_blocked_declarations`                    | `KillSwitch`     | on <7d                                | keep          |
| `human_answer_guards`                           | `KillSwitch`     | on <7d                                | keep          |
| `human_gate_question_guard`                     | `KillSwitch`     | on <7d                                | keep          |
| `human_prerequisite_answers`                    | `KillSwitch`     | on 12d                                | remove as on  |
| `hung_wait_probe_interrupt`                     | `KillSwitch`     | on 14d                                | remove as on  |
| `hung_wait_probe_retry_escalate`                | `KillSwitch`     | on 14d                                | remove as on  |
| `interleaved_app_frames`                        | `KillSwitch`     | on 11d                                | remove as on  |
| `interpreter_exit_action_classification`        | `KillSwitch`     | on <7d                                | keep          |
| `keyed_card_refresh`                            | `KillSwitch`     | on <7d                                | keep          |
| `kiro_early_compaction`                         | `KillSwitch`     | off (def off)                         | keep          |
| `kiro_experiment_enrolment`                     | `KillSwitch`     | on <7d                                | ask owner     |
| `kiro_home_retention`                           | `KillSwitch`     | on <7d                                | keep          |
| `kiro_native_turn_attribution`                  | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_probe_delivery`                           | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_throttle_turn_recovery`                   | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_verified_resume`                          | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_workspace_reclamation`                    | `KillSwitch`     | on 14d                                | remove as on  |
| `left_out_work_outcomes`                        | `KillSwitch`     | on (code default)                     | keep          |
| `light_review_agy_fallback`                     | `KillSwitch`     | on 14d                                | remove as on  |
| `local_only_driver_host_placement`              | `KillSwitch`     | on <7d                                | keep          |
| `mac_shared_merge_gates`                        | `KillSwitch`     | on (code default)                     | keep          |
| `macos_explicit_shadow_paths`                   | `KillSwitch`     | on <7d                                | keep          |
| `macos_static_progress`                         | `KillSwitch`     | on <7d                                | keep          |
| `macos_suspend_hidden_animations`               | `KillSwitch`     | on <7d                                | keep          |
| `major_deferred_scope_owner_gate`               | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_base_freshness_update`                   | `KillSwitch`     | on <7d                                | keep          |
| `merge_bounce_auto_review`                      | `KillSwitch`     | on 7d                                 | remove as on  |
| `merge_click_history`                           | `KillSwitch`     | on 7d                                 | remove as on  |
| `merge_conflict_engine_owned`                   | `KillSwitch`     | on 11d                                | remove as on  |
| `merge_flow_event_bus`                          | `KillSwitch`     | on 10d                                | remove as on  |
| `merge_flow_review_wakeup`                      | `KillSwitch`     | on 7d                                 | remove as on  |
| `merge_intent_background_review`                | `KillSwitch`     | on <7d                                | keep          |
| `merge_intent_board`                            | `KillSwitch`     | on 11d                                | remove as on  |
| `merge_intent_compare_renames`                  | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_intent_delta_ai_review`                  | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_intent_durable_repair_evidence`          | `KillSwitch`     | on 10d                                | remove as on  |
| `merge_intent_end_reconciliation`               | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_intent_keep_minor_review_fix`            | `KillSwitch`     | on 9d                                 | remove as on  |
| `merge_intent_lockfile_verification`            | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_intent_main_aware_review`                | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_intent_remediation_diff_review`          | `KillSwitch`     | on <7d                                | keep          |
| `merge_intent_review_fix_settlement`            | `KillSwitch`     | on <7d                                | keep          |
| `merge_intent_review_propose_agent`             | `KillSwitch`     | on <7d                                | keep          |
| `merge_intent_scope_hold_veto`                  | `KillSwitch`     | on <7d                                | keep          |
| `merge_main_snapshot_recovery`                  | `KillSwitch`     | on 11d                                | remove as on  |
| `merge_mutation_rate_limit_guard`               | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_poller_error_backoff`                    | `KillSwitch`     | on <7d                                | keep          |
| `merge_poller_sweep`                            | `LastingOption`  | on 14d                                | keep          |
| `merge_repair_return_to_ready`                  | `KillSwitch`     | on 13d                                | remove as on  |
| `merge_request_current_head_review`             | `KillSwitch`     | on 7d                                 | remove as on  |
| `merge_request_end_withdraws_submission`        | `KillSwitch`     | on <7d                                | keep          |
| `merge_request_state_reconciliation`            | `KillSwitch`     | on 12d                                | remove as on  |
| `merge_review_standing_request_readmission`     | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_running_repair_cards`                    | `KillSwitch`     | on <7d                                | keep          |
| `merge_transient_retry`                         | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_workspace_snapshots`                     | `KillSwitch`     | on 7d                                 | remove as on  |
| `native_background_worker_activity`             | `KillSwitch`     | on <7d                                | keep          |
| `native_command_waiting`                        | `KillSwitch`     | on 9d                                 | remove as on  |
| `native_diff_moves`                             | `KillSwitch`     | on 7d                                 | remove as on  |
| `native_diff_proto_highlighting`                | `KillSwitch`     | on <7d                                | keep          |
| `native_diff_viewer`                            | `KillSwitch`     | on 9d                                 | remove as on  |
| `non_blocking_review_finding_routing`           | `KillSwitch`     | on <7d                                | keep          |
| `opencode_text_progress_batching`               | `KillSwitch`     | on (code default)                     | keep          |
| `opencode_durable_progress_root`                | `KillSwitch`     | on <7d                                | keep          |
| `openrouter_model_scoped_holds`                 | `LastingOption`  | on (code default)                     | ask owner     |
| `openrouter_response_host_check`                | `LastingOption`  | on (code default)                     | ask owner     |
| `openrouter_week_scoped_spend_read`             | `LastingOption`  | on (code default)                     | ask owner     |
| `openrouter_opencode_acp`                       | `LastingOption`  | on <7d                                | keep          |
| `openrouter_traffic_allocation`                 | `LastingOption`  | on <7d                                | keep          |
| `openrouter_weekly_budget`                      | `LastingOption`  | on <7d                                | keep          |
| `operator_app_update`                           | `KillSwitch`     | on <7d                                | keep          |
| `operator_host_provisioning`                    | `KillSwitch`     | on <7d                                | keep          |
| `operator_retention_pass`                       | `KillSwitch`     | on <7d                                | keep          |
| `ordinary_revision_skip_mergeability_gate`      | `KillSwitch`     | on <7d                                | keep          |
| `owner_approved_ci_rerun`                       | `KillSwitch`     | on 7d                                 | remove as on  |
| `owner_question_placement`                      | `KillSwitch`     | on 12d                                | remove as on  |
| `paged_done_history`                            | `KillSwitch`     | on 11d                                | remove as on  |
| `park_until_wake`                               | `KillSwitch`     | on <7d                                | keep          |
| `planner_mechanical_refactor_file_count_bypass` | `KillSwitch`     | on 7d                                 | remove as on  |
| `post_merge_followup_bar_v2`                    | `ExperimentFlag` | off (def off)                         | keep          |
| `post_merge_followup_bar_v2_ab_split`           | `ExperimentFlag` | on (split default)                    | keep          |
| `post_merge_pr_metadata_followup_completion`    | `KillSwitch`     | on <7d                                | keep          |
| `post_merge_size_eligibility`                   | `ExperimentFlag` | on (active experiment)                | keep          |
| `post_merge_size_eligibility_ab_split`          | `ExperimentFlag` | on (active experiment)                | keep          |
| `post_start_streak_intentional_outcomes`        | `KillSwitch`     | on 12d                                | remove as on  |
| `pr_checks_workspace_head`                      | `KillSwitch`     | on <7d                                | keep          |
| `pr_created_proposals_seam`                     | `KillSwitch`     | on 13d                                | remove as on  |
| `pr_diff_rpc`                                   | `KillSwitch`     | on 14d                                | remove as on  |
| `pr_draft_state_observation`                    | `KillSwitch`     | on <7d                                | keep          |
| `pr_file_contents_rpc`                          | `KillSwitch`     | on 11d                                | remove as on  |
| `pr_inference_recovery_only`                    | `KillSwitch`     | on <7d                                | keep          |
| `progression_agents`                            | `LastingOption`  | on 14d                                | keep          |
| `progression_sweep_split_transaction`           | `KillSwitch`     | on 14d                                | remove as on  |
| `project_plan_convergence_review`               | `KillSwitch`     | on <7d                                | keep          |
| `project_plan_decision_summaries`               | `KillSwitch`     | on <7d                                | keep          |
| `project_plan_keep_approved_entries`            | `KillSwitch`     | on 12d                                | remove as on  |
| `project_plan_merge_approval`                   | `KillSwitch`     | on <7d                                | keep          |
| `project_plan_review_delivery`                  | `KillSwitch`     | on 13d                                | remove as on  |
| `project_plan_scope_review`                     | `KillSwitch`     | on 12d                                | remove as on  |
| `project_plan_submission_gate`                  | `KillSwitch`     | on 12d                                | remove as on  |
| `project_plan_target_repository`                | `KillSwitch`     | on <7d                                | keep          |
| `project_plan_unrequested_scope_review`         | `KillSwitch`     | on <7d                                | keep          |
| `project_plan_value_review`                     | `KillSwitch`     | on 12d                                | remove as on  |
| `project_plan_worker_recovery`                  | `KillSwitch`     | on <7d                                | keep          |
| `project_postmortem_sweep`                      | `KillSwitch`     | on 14d                                | remove as on  |
| `prompt_cache_ci_wait_cap`                      | `KillSwitch`     | on <7d                                | keep          |
| `proposal_only_pr_reports`                      | `KillSwitch`     | on <7d                                | keep          |
| `provider_limit_pane_and_nudge_requeue`         | `KillSwitch`     | on <7d                                | keep          |
| `queue_ci_unkeyed_job_resolution`               | `KillSwitch`     | on 11d                                | remove as on  |
| `reconcile_final_cost_capture`                  | `KillSwitch`     | on <7d                                | keep          |
| `reconcile_parent_on_active_revision`           | `KillSwitch`     | on 14d                                | remove as on  |
| `recovery_divergence_split`                     | `KillSwitch`     | on 11d                                | remove as on  |
| `refuse_delivered_without_pr_report`            | `KillSwitch`     | on <7d                                | keep          |
| `remote_coordinator_instances`                  | `KillSwitch`     | on <7d                                | keep          |
| `remote_screenshot_capture`                     | `LastingOption`  | on <7d                                | keep          |
| `resolve_comments_on_review_release`            | `KillSwitch`     | on 11d                                | remove as on  |
| `restricted_posture_driver_gate`                | `KillSwitch`     | on <7d                                | keep          |
| `reveal_board_showability`                      | `KillSwitch`     | on <7d                                | keep          |
| `review_batch_head_freshness`                   | `KillSwitch`     | on <7d                                | keep          |
| `review_current_pair_fallback`                  | `KillSwitch`     | on 9d                                 | remove as on  |
| `review_driver_recovery`                        | `KillSwitch`     | on 12d                                | remove as on  |
| `review_fix_evidence_v1`                        | `ExperimentFlag` | off (def off)                         | keep          |
| `review_fix_evidence_v1_ab_split`               | `ExperimentFlag` | on (split default)                    | keep          |
| `review_fix_hold_withdraws_trunk_submission`    | `KillSwitch`     | on <7d                                | keep          |
| `review_fix_severity_bar`                       | `ExperimentFlag` | off (def off)                         | keep          |
| `review_fix_severity_bar_ab_split`              | `ExperimentFlag` | on (split default)                    | keep          |
| `review_guide_concise_format`                   | `KillSwitch`     | on 12d                                | remove as on  |
| `review_guide_conflicting_ready`                | `KillSwitch`     | on 13d                                | remove as on  |
| `review_guide_doc_only_files`                   | `KillSwitch`     | on 13d                                | remove as on  |
| `review_guide_manual_skip_override`             | `KillSwitch`     | on 14d                                | remove as on  |
| `review_guide_single_call_correction`           | `KillSwitch`     | on <7d                                | keep          |
| `review_guide_single_call_v4`                   | `ExperimentFlag` | off (def off)                         | keep          |
| `review_guide_single_call_v4_ab_split`          | `ExperimentFlag` | on (split default)                    | keep          |
| `review_prompt_omit_repo_guidance`              | `KillSwitch`     | on 11d                                | remove as on  |
| `review_quota_hold`                             | `KillSwitch`     | off (def on)                          | turn on, soak |
| `review_required_change_accounting`             | `KillSwitch`     | on <7d                                | keep          |
| `review_skip_settlement`                        | `KillSwitch`     | on 14d                                | remove as on  |
| `review_waiting_on_person_in_ready`             | `KillSwitch`     | on <7d                                | keep          |
| `router_shadow`                                 | `KillSwitch`     | on <7d                                | ask owner     |
| `run_budget_alarm`                              | `KillSwitch`     | on 14d                                | remove as on  |
| `run_done_proposals_seam`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `run_done_stuck_run_backstop`                   | `KillSwitch`     | on 14d                                | remove as on  |
| `run_report_limit_resolution`                   | `KillSwitch`     | on <7d                                | keep          |
| `scoped_home_buildkite_cli`                     | `KillSwitch`     | on 11d                                | remove as on  |
| `secondary_idle_watch`                          | `KillSwitch`     | on <7d                                | keep          |
| `shell_noexec_and_literal_for`                  | `KillSwitch`     | on <7d                                | keep          |
| `single_review_pass`                            | `ExperimentFlag` | off (def off)                         | keep          |
| `single_review_pass_ab_split`                   | `ExperimentFlag` | on (split default)                    | keep          |
| `speculative_conflict_prediction`               | `KillSwitch`     | off (def off)                         | remove as off |
| `split_prerequisite_resume`                     | `KillSwitch`     | on <7d                                | keep          |
| `spoke_driver_owned_hook_refusal`               | `KillSwitch`     | on 11d                                | remove as on  |
| `stacked_pr_auto_structuring`                   | `KillSwitch`     | off (def off)                         | remove as off |
| `stale_worker_awake_idle`                       | `KillSwitch`     | on <7d                                | keep          |
| `stored_plan_merge_validation`                  | `KillSwitch`     | on 14d                                | remove as on  |
| `stranded_nudge_recovery`                       | `KillSwitch`     | on <7d                                | keep          |
| `terminal_run_closure`                          | `KillSwitch`     | on <7d                                | keep          |
| `token_experiments`                             | `LastingOption`  | on <7d                                | keep          |
| `token_usage_paging`                            | `KillSwitch`     | on 11d                                | remove as on  |
| `traffic_split_host_capability`                 | `KillSwitch`     | on 8d                                 | remove as on  |
| `transient_recovery_sweep_deadline`             | `KillSwitch`     | on 13d                                | remove as on  |
| `unpin_automation_triage`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `usage_credit_refusal_recovery`                 | `KillSwitch`     | on 9d                                 | remove as on  |
| `utility_call_usage_recording`                  | `KillSwitch`     | on 7d                                 | remove as on  |
| `utility_haiku_5_5`                             | `KillSwitch`     | on <7d                                | keep          |
| `utility_sonnet_5_6`                            | `KillSwitch`     | on <7d                                | keep          |
| `work_item_history_attempt_story`               | `KillSwitch`     | on <7d                                | keep          |
| `work_item_history_plain_timeline`              | `KillSwitch`     | on <7d                                | keep          |
| `work_item_history_rpc`                         | `KillSwitch`     | on 14d                                | remove as on  |
| `work_item_provenance`                          | `KillSwitch`     | on 14d                                | remove as on  |
| `worker_ci_continuation`                        | `KillSwitch`     | on <7d                                | keep          |
| `worker_ci_log`                                 | `KillSwitch`     | on 10d                                | remove as on  |
| `worker_conversation_feed`                      | `KillSwitch`     | on <7d                                | keep          |
| `worker_effort_escalation_caps_at_large`        | `KillSwitch`     | on <7d                                | keep          |
| `worker_pr_draft_publication`                   | `KillSwitch`     | on <7d                                | keep          |
| `worker_proposals`                              | `KillSwitch`     | on 14d                                | remove as on  |
| `worker_rpc_tier`                               | `ExperimentFlag` | off (def off)                         | keep          |
| `worker_run_lifetime`                           | `KillSwitch`     | on <7d                                | keep          |
| `worker_stop_provenance`                        | `KillSwitch`     | on <7d                                | keep          |
| `worker_terminal_protocol`                      | `KillSwitch`     | on 13d                                | remove as on  |
| `zero_share_capability_fallback`                | `KillSwitch`     | on 12d                                | remove as on  |
| `zero_share_failure_streak_reset`               | `KillSwitch`     | on 14d                                | remove as on  |
| `zero_share_spawn_failure_streak_reset`         | `KillSwitch`     | on <7d                                | keep          |
| `boss.engine.lockRecovery`                      | `LastingOption`  | on (def on, app-local UserDefaults)   | keep          |
| `boss.uiStalls.monitoring`                      | `LastingOption`  | off (def off, app-local UserDefaults) | keep          |

## Risks / open questions

- **Merge conflicts across parallel First Cleanup PRs (`Rows 3–19`):** Batches are packed by consumer-file overlap, and pairs sharing `>= 5` files, or editing the same functions, carry explicit `merge_order_hints`; Row 1 also unpins `BASELINE_ORDER_HEAD` in `feature-flags/src/tests.rs` so parallel flag deletions do not collide on a shared array.
- **Switches turned `off` during their `< 7d` soak:** Row 2's sweep only waits for `on` entries in `CLASSIFIED_LEGACY_KILL_SWITCHES` to drain; any switch flipped `off` during soak is relocated into `<owning-crate>/src/flags.rs` by Row 30 before deleting `generated_flags`.
- **Move PRs edit shared wiring (`Rows 21–29`):** each adds its own module to `boss-experiments` or its own crate's `flags.rs`, so conflicts are limited to the join lines and crate manifests. The line estimates are projections from source-file and importer-line counts on 2026-12-31; a PR that would exceed 1,500 changed lines splits by experiment.

## Proposed implementation task breakdown

Breakdown size: 30 entries (30 in-scope, 0 deferred) — 1 foundation/gate/rule PR and 1 automatic 7-day sweep/enforcement PR, followed by 17 parallelizable First Cleanup PRs removing 148 already-past-7-days kill switches, 5 off switches and the blocking_waits experiment (~16,451 changed lines across 154 deleted flag files under the 40-file and 1,500-line per-PR caps) and turning gatekeeper_pickup_deadlines on to soak, 1 PR reclassifying worker_rpc_tier and codex_sandbox_enforced as experiments, 9 mechanical Move PRs (1 joined-registry injection, 6 experiment groups, 2 groups of lasting and dark-off flags) with no hold or gate, leaving the 132 `< 7d` and 2 soaking switches in place for Row 2's sweep to delete, and 1 teardown PR deleting generated_flags and &str FlagQuery after the legacy sweep drains. Batches 16-17, the soak, and the new kinds for editorial_controls, worker_rpc_tier, and codex_sandbox_enforced follow the owner's 2026-12-30 decisions.

### Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

Introduce typed per-crate flag declarations (`LastingOption`, `KillSwitch`, `ExperimentFlag`, `RouteTrialFlag`), `declare_flags!`, `FeatureFlagsStore::is_enabled(impl FlagQuery)` supporting both `&SOME_FLAG` and legacy `&str`, `tools/boss/engine/experiments`, `flag_wiring_test`, the `tools/boss/CHECKS.yaml` freeze on adding files under `engine/feature-flags/src/flags/`, and the updated 7-day kill-switch rule in `BOSS_COORDINATOR.md` and `AGENTS.md`.

Task kind: project_task

Major deliverables:

1. Add compile-time `FlagKind` (`LastingOption` with required `>= 15`-char `keep_reason`, `KillSwitch` with required `added_on: FlagDate`, `ExperimentFlag`, `RouteTrialFlag`), `declare_flags!`, sealed `FlagQuery` implemented for `&'static T where T: TypedFlag` and temporarily `&str` so `FeatureFlagsStore::is_enabled(impl FlagQuery)` compiles both typed values and existing `is_enabled("...")` calls without touching legacy callers, and the `tools/boss/engine/experiments` crate stub
2. Wire `tools/boss/engine/app/src/flags.rs` (`ENGINE_FLAGS`, `ENGINE_EXPERIMENTS`, `ENGINE_ROUTE_TRIALS`), replace `BASELINE_ORDER_HEAD` production-flag pinning in `feature-flags/src/tests.rs` and `public_flags_test.rs` with local fixtures, and add `flag_wiring_test` verifying zero unjoined `declare_flags!` slices, zero duplicate flag names, zero new non-legacy string lookups, and saved `feature-flags.toml` / `feature-flags-state.toml` compatibility
3. Add `file/forbidden-path` (`when: [added, renamed]`) on `engine/feature-flags/src/flags/**` in `tools/boss/CHECKS.yaml` so every new flag uses `declare_flags!` at once without blocking edits or deletions of existing files, and replace `## Kill switches` in `BOSS_COORDINATOR.md` and `## Kill switches for engine changes` in `AGENTS.md` with the matching Section 4 wording (typed declaration, 7-day-on automatic retirement)

Likely changed files:

- `AGENTS.md`
- `BOSS_COORDINATOR.md`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/CHECKS.yaml`
- `tools/boss/engine/feature-flags/BUILD.bazel`
- `tools/boss/engine/feature-flags/README.md`
- `tools/boss/engine/feature-flags/public_flags_test.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/feature-flags/src/typed.rs`
- `tools/boss/engine/experiments/BUILD.bazel`
- `tools/boss/engine/experiments/Cargo.toml`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/lib.rs`
- `tools/boss/engine/app/tests/flag_wiring_test.rs`

Estimated size: ~20 files / ~940 changed lines

Reasoning: Delivers "Kinds of flag, as types", "Order: the new type first, with new flags required to use it at once", "A test must catch a flag missing from the joined list and a duplicate name. Saved settings must keep working", and "The kill-switch rule itself. Propose exact replacement wording that adds the exit condition" first so the pile stops growing immediately.

Scope: in-scope

Effort: medium

Dependencies: none

### Add 7-day kill-switch cleanup sweep, lasting-option protection, and overdue integrity check

Implement the 7-day-on `KillSwitch` expiry evaluator (`PROTECTED_NON_KILL_SWITCH_FLAGS`, `CLASSIFIED_LEGACY_KILL_SWITCHES`) in `boss-feature-flags`, extend `flag_cleanup.rs` and `WorkDb` to file deduplicated batched cleanup chores from a 6-hour engine sweep (`AUTO_FLAG_CLEANUP` default `true`, max 1 active auto-cleanup) that also drains the 132 `< 7d` and 2 soaking legacy switches in place before releasing `[teardown-after-legacy-drain]`, summarize `off` and `> 21d`-on switches in `bossctl flags list`, and run `overdue_kill_switches_integrity_test` in `mono-integrity`.

Task kind: project_task

Major deliverables:

1. Add `PROTECTED_NON_KILL_SWITCH_FLAGS` (every `LastingOption`, `ExperimentFlag`, and `RouteTrialFlag`, including `editorial_controls`, `worker_rpc_tier`, and `codex_sandbox_enforced` under their new kinds, and every flag awaiting an owner answer), `CLASSIFIED_LEGACY_KILL_SWITCHES` (132 `< 7d`, 4 dark-launched `off`, and `review_quota_hold` and `gatekeeper_pickup_deadlines`, which the owner wants soaked), `FIRST_CLEANUP_FLAGS`, a test that every `REGISTRY` name is in exactly one of the three (classifying anything added since this design by the Section 2 rule), and `FeatureFlagsStore::expired_kill_switches(now_epoch_s)` (`enabled && now - state_since_epoch_s >= 7 * 86_400`, typed `KillSwitch` or `CLASSIFIED_LEGACY_KILL_SWITCHES` only), with unit tests asserting no lasting option, experiment, route trial, `off` switch, or unclassified post-baseline legacy flag is ever queued
2. Extend `WorkDb::flag_cleanup_tasks_batch` (`created_via = "feature-flag-cleanup:<sorted_flags>"` in an `IMMEDIATE` transaction deduplicating against single-flag UI cleanups) and `engine/app/src/app/flag_cleanup.rs`, spawn a 6-hour sweep (`AUTO_FLAG_CLEANUP: LastingOption`, default `true`) filing batches of up to 10 expired switches (`<= 35` non-deleted files, `MAX_ACTIVE_AUTO_FLAG_CLEANUPS = 1`) with flag names and recorded days-on in the brief, and gate only `[teardown-after-legacy-drain]` (stamping `autostart = false` once on release and linking each legacy cleanup task until zero `on` `CLASSIFIED_LEGACY_KILL_SWITCHES` remain in `REGISTRY`)
3. Extend `bossctl flags list` with summaries of disabled (`off`) and overdue (`> 21d` continuously `on`, not in an open cleanup task) kill switches, and wire `//tools/boss/engine/app:overdue_kill_switches_integrity_test` (`tags = ["manual"]`, failing on any `default_enabled: true` typed `KillSwitch` `> 45d` past `added_on`; legacy switches have no `added_on` and are not covered) into `.buildkite/pipeline-integrity.yml` (`mono-integrity`, never blocking PRs), and file the decision chore (Section 3) only for a typed default-on switch continuously `off` for at least 7 days and 30 or more days past `added_on`, asking the owner to choose between keeping it as a `LastingOption`, removing it as `off`, or fixing it and turning it back on, with tests that a shorter switch-off or a younger switch files nothing, that the chore changes no saved setting, and that it is filed once per switch-off

Likely changed files:

- `.buildkite/pipeline-integrity.yml`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/flag_cleanup.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/tests/flag_wiring_test.rs`
- `tools/boss/engine/app/tests/overdue_kill_switches_integrity_test.rs`
- `tools/boss/engine/app/tests/policy_rpc/cases/feature_flags.rs`
- `tools/boss/engine/feature-flags/src/expiry.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/work-db/src/create_entities.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/tests/flag_cleanup_batch_tests.rs`

Estimated size: ~15 files / ~1010 changed lines

Reasoning: Delivers "One rule: a kill switch that has been on for 7 days straight is expired... The engine applies the rule, because it owns the recorded times. It files removal tasks in batches, with the flag names and their time on written into the brief", "Lasting options must be protected before anything is removed automatically", "Reuse the existing flag-removal flow", and "Enforcement. A check that stops the pile growing again... It must not block unrelated PRs".

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 1: remove speculative_conflict_prediction, merge_bounce_auto_review and 7 more settled flags (~1406 lines)

First-cleanup batch 1/17 (~1406 changed lines: ~758 production, ~648 test). Removes `merge_bounce_auto_review`, `merge_intent_compare_renames`, `merge_intent_lockfile_verification`, `merge_intent_main_aware_review`, `merge_main_snapshot_recovery`, `merge_repair_return_to_ready`, `merge_workspace_snapshots`, `review_guide_conflicting_ready`, `speculative_conflict_prediction` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 8 expired `>= 7d`-on kill switches permanently ON (`merge_bounce_auto_review`, `merge_intent_compare_renames`, `merge_intent_lockfile_verification`, `merge_intent_main_aware_review`, `merge_main_snapshot_recovery`, `merge_repair_return_to_ready`, `merge_workspace_snapshots`, `review_guide_conflicting_ready`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests; and remove 1 superseded `off` switch (`speculative_conflict_prediction`) as permanently OFF, deleting the unused feature code paths, registrations, and tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~9 files)
- `tools/boss/engine/completion/src/handler_build.rs`
- `tools/boss/engine/core/**/*.rs` (~7 files)
- `tools/boss/engine/merge-poller/**/*.rs` (~4 files)

Estimated size: ~21 files / ~1406 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 1 of 17; 1-15 ordered by lines removed descending: ~758 production and ~648 test lines across 9 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 2: remove stacked_pr_auto_structuring and github_api_traffic (~1321 lines)

First-cleanup batch 2/17 (~1321 changed lines: ~701 production, ~620 test). Removes `github_api_traffic`, `stacked_pr_auto_structuring` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 1 expired `>= 7d`-on kill switch permanently ON (`github_api_traffic`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests; and remove 1 superseded `off` switch (`stacked_pr_auto_structuring`) as permanently OFF, deleting the unused feature code paths, registrations, and tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~2 files)
- `tools/boss/engine/completion/src/handler_build.rs`
- `tools/boss/engine/core/**/*.rs` (~4 files)
- `tools/boss/engine/merge-poller/**/*.rs` (~4 files)

Estimated size: ~11 files / ~1321 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 2 of 17; 1-15 ordered by lines removed descending: ~701 production and ~620 test lines across 2 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 3: remove attentions_questions_backstop, bg_cross_product_creation and 9 more settled flags (~1224 lines)

First-cleanup batch 3/17 (~1224 changed lines: ~787 production, ~437 test). Removes `attentions_questions_backstop`, `bg_cross_product_creation`, `cross_product_dependencies`, `merge_request_current_head_review`, `merge_transient_retry`, `review_driver_recovery`, `review_skip_settlement`, `traffic_split_host_capability`, `unpin_automation_triage`, `usage_credit_refusal_recovery`, `zero_share_capability_fallback` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 10 expired `>= 7d`-on kill switches permanently ON (`bg_cross_product_creation`, `cross_product_dependencies`, `merge_request_current_head_review`, `merge_transient_retry`, `review_driver_recovery`, `review_skip_settlement`, `traffic_split_host_capability`, `unpin_automation_triage`, `usage_credit_refusal_recovery`, `zero_share_capability_fallback`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests; and remove 1 superseded `off` switch (`attentions_questions_backstop`) as permanently OFF, deleting the unused feature code paths, registrations, and tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~11 files)
- `tools/boss/cli/tests/cli_integration/cross_product_dependencies.rs`
- `tools/boss/engine/app/**/*.rs` (~8 files)
- `tools/boss/engine/completion/**/*.rs` (~5 files)
- `tools/boss/engine/work-db/**/*.rs` (~12 files)

Estimated size: ~37 files / ~1224 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 3 of 17; 1-15 ordered by lines removed descending: ~787 production and ~437 test lines across 11 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines)

First-cleanup batch 4/17 (~1205 changed lines: ~787 production, ~418 test). Removes `automation_outcome_proposals_seam`, `claude_noninteractive_workers`, `design_plan_completion_gate`, `end_turn_while_waiting`, `followup_proposals_seam`, `kiro_workspace_reclamation`, `native_command_waiting`, `project_plan_submission_gate`, `recovery_divergence_split`, `review_prompt_omit_repo_guidance`, `worker_terminal_protocol` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 10 expired `>= 7d`-on kill switches permanently ON (`automation_outcome_proposals_seam`, `claude_noninteractive_workers`, `design_plan_completion_gate`, `end_turn_while_waiting`, `kiro_workspace_reclamation`, `native_command_waiting`, `project_plan_submission_gate`, `recovery_divergence_split`, `review_prompt_omit_repo_guidance`, `worker_terminal_protocol`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Remove 1 superseded `off` switch (`followup_proposals_seam`) as permanently OFF, deleting the unused feature code paths, registrations, and tests
3. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~11 files)
- `tools/boss/engine/app/**/*.rs` (~7 files)
- `tools/boss/engine/app-test-support/src/proposal_fixtures.rs`
- `tools/boss/engine/completion/**/*.rs` (~14 files)
- `tools/boss/engine/core/**/*.rs` (~5 files)
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`

Estimated size: ~40 files / ~1205 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 4 of 17; 1-15 ordered by lines removed descending: ~787 production and ~418 test lines across 11 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 5: remove worker_proposals, run_done_proposals_seam and 1 more settled flags (~1175 lines)

First-cleanup batch 5/17 (~1175 changed lines: ~328 production, ~847 test). Removes `pr_created_proposals_seam`, `run_done_proposals_seam`, `worker_proposals` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 3 expired `>= 7d`-on kill switches permanently ON (`pr_created_proposals_seam`, `run_done_proposals_seam`, `worker_proposals`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~3 files)
- `tools/boss/engine/app/**/*.rs` (~8 files)
- `tools/boss/engine/app-test-support/src/proposal_fixtures.rs`
- `tools/boss/engine/completion/**/*.rs` (~21 files)
- `tools/boss/engine/core/**/*.rs` (~3 files)
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/work-db/**/*.rs` (~3 files)

Estimated size: ~40 files / ~1175 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 5 of 17; 1-15 ordered by lines removed descending: ~328 production and ~847 test lines across 3 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 6: remove bg_coordinator_infra_ci_rerun, bg_coordinator_pr_binding and 13 more settled flags (~1087 lines)

First-cleanup batch 6/17 (~1087 changed lines: ~922 production, ~165 test). Removes `bg_coordinator_infra_ci_rerun`, `bg_coordinator_pr_binding`, `bg_coordinator_resume_answers`, `bg_coordinator_workspace_retry`, `candidate_decisions`, `deferred_scope_classified_routing`, `gatekeeper_over_limit_split_guard`, `merge_review_standing_request_readmission`, `owner_approved_ci_rerun`, `project_plan_keep_approved_entries`, `project_plan_review_delivery`, `project_plan_scope_review`, `project_plan_value_review`, `queue_ci_unkeyed_job_resolution`, `work_item_provenance` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 15 expired `>= 7d`-on kill switches permanently ON (`bg_coordinator_infra_ci_rerun`, `bg_coordinator_pr_binding`, `bg_coordinator_resume_answers`, `bg_coordinator_workspace_retry`, `candidate_decisions`, `deferred_scope_classified_routing`, `gatekeeper_over_limit_split_guard`, `merge_review_standing_request_readmission`, `owner_approved_ci_rerun`, `project_plan_keep_approved_entries`, `project_plan_review_delivery`, `project_plan_scope_review`, `project_plan_value_review`, `queue_ci_unkeyed_job_resolution`, `work_item_provenance`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~15 files)
- `tools/boss/engine/app/**/*.rs` (~18 files)
- `tools/boss/engine/work-db/**/*.rs` (~7 files)

Estimated size: ~40 files / ~1087 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 6 of 17; 1-15 ordered by lines removed descending: ~922 production and ~165 test lines across 15 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 7: remove agy_helium_default, bedrock_usage_capture and 14 more settled flags (~1067 lines)

First-cleanup batch 7/17 (~1067 changed lines: ~803 production, ~264 test). Removes `agy_helium_default`, `bedrock_usage_capture`, `cost_review_attribution`, `driver_short_window_pacing`, `forwarded_question_rewrites`, `gatekeeper_card_effect_guard`, `gatekeeper_closed_item_card_guard`, `light_review_agy_fallback`, `merge_conflict_engine_owned`, `merge_intent_durable_repair_evidence`, `merge_mutation_rate_limit_guard`, `owner_question_placement`, `reconcile_parent_on_active_revision`, `resolve_comments_on_review_release`, `review_current_pair_fallback`, `review_guide_doc_only_files` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 16 expired `>= 7d`-on kill switches permanently ON (`agy_helium_default`, `bedrock_usage_capture`, `cost_review_attribution`, `driver_short_window_pacing`, `forwarded_question_rewrites`, `gatekeeper_card_effect_guard`, `gatekeeper_closed_item_card_guard`, `light_review_agy_fallback`, `merge_conflict_engine_owned`, `merge_intent_durable_repair_evidence`, `merge_mutation_rate_limit_guard`, `owner_question_placement`, `reconcile_parent_on_active_revision`, `resolve_comments_on_review_release`, `review_current_pair_fallback`, `review_guide_doc_only_files`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~16 files)
- `tools/boss/engine/app/**/*.rs` (~3 files)
- `tools/boss/engine/core/**/*.rs` (~3 files)
- `tools/boss/engine/work-db/**/*.rs` (~18 files)

Estimated size: ~40 files / ~1067 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 7 of 17; 1-15 ordered by lines removed descending: ~803 production and ~264 test lines across 16 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 8: remove bg_coordinator_conversation_read, bg_coordinator_dependency_removal and 9 more settled flags (~1003 lines)

First-cleanup batch 8/17 (~1003 changed lines: ~717 production, ~286 test). Removes `bg_coordinator_conversation_read`, `bg_coordinator_dependency_removal`, `bg_coordinator_followup_triage`, `bg_coordinator_pr_file_read`, `checkleft_no_progress_ui`, `ci_bg_coordinator_judgement`, `coordinator_config_writes`, `cube_fetch_coalescing`, `planner_mechanical_refactor_file_count_bypass`, `stored_plan_merge_validation`, `worker_ci_log` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 11 expired `>= 7d`-on kill switches permanently ON (`bg_coordinator_conversation_read`, `bg_coordinator_dependency_removal`, `bg_coordinator_followup_triage`, `bg_coordinator_pr_file_read`, `checkleft_no_progress_ui`, `ci_bg_coordinator_judgement`, `coordinator_config_writes`, `cube_fetch_coalescing`, `planner_mechanical_refactor_file_count_bypass`, `stored_plan_merge_validation`, `worker_ci_log`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~11 files)
- `tools/boss/engine/app/**/*.rs` (~12 files)
- `tools/boss/engine/core/**/*.rs` (~11 files)
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn/launch_options_tests.rs`
- `tools/boss/engine/feature-flags/src/experiments/tests.rs`
- `tools/boss/engine/merge-poller/**/*.rs` (~3 files)

Estimated size: ~40 files / ~1003 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 8 of 17; 1-15 ordered by lines removed descending: ~717 production and ~286 test lines across 11 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 9: remove codex_child_launch_mode, codex_coordinator_inline_handoff_write and 10 more settled flags (~927 lines)

First-cleanup batch 9/17 (~927 changed lines: ~740 production, ~187 test). Removes `codex_child_launch_mode`, `codex_coordinator_inline_handoff_write`, `coordinator_attach_during_history_import`, `coordinator_codex_routine_access`, `coordinator_persistent_history`, `coordinator_replacement_recovery`, `coordinator_threads`, `human_prerequisite_answers`, `interleaved_app_frames`, `merge_intent_board`, `merge_intent_end_reconciliation`, `post_start_streak_intentional_outcomes` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 12 expired `>= 7d`-on kill switches permanently ON (`codex_child_launch_mode`, `codex_coordinator_inline_handoff_write`, `coordinator_attach_during_history_import`, `coordinator_codex_routine_access`, `coordinator_persistent_history`, `coordinator_replacement_recovery`, `coordinator_threads`, `human_prerequisite_answers`, `interleaved_app_frames`, `merge_intent_board`, `merge_intent_end_reconciliation`, `post_start_streak_intentional_outcomes`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~12 files)
- `tools/boss/app-macos/scripts/coordinator-startup-capture.py`
- `tools/boss/engine/app/**/*.rs` (~18 files)
- `tools/boss/engine/core/src/thread_lifecycle_sweep.rs`
- `tools/boss/engine/engine-test-support/src/frontend.rs`
- `tools/boss/engine/work-db/**/*.rs` (~5 files)
- `tools/boss/protocol/src/types/coordinator_threads.rs`

Estimated size: ~39 files / ~927 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 9 of 17; 1-15 ordered by lines removed descending: ~740 production and ~187 test lines across 12 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 10: remove bedrock_adaptive_concurrency, bedrock_throttle_telemetry and 7 more settled flags (~872 lines)

First-cleanup batch 10/17 (~872 changed lines: ~619 production, ~253 test). Removes `bedrock_adaptive_concurrency`, `bedrock_throttle_telemetry`, `declared_incomplete_decisions`, `driver_cli_admission`, `kiro_native_turn_attribution`, `kiro_probe_delivery`, `kiro_verified_resume`, `scoped_home_buildkite_cli`, `zero_share_failure_streak_reset` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 9 expired `>= 7d`-on kill switches permanently ON (`bedrock_adaptive_concurrency`, `bedrock_throttle_telemetry`, `declared_incomplete_decisions`, `driver_cli_admission`, `kiro_native_turn_attribution`, `kiro_probe_delivery`, `kiro_verified_resume`, `scoped_home_buildkite_cli`, `zero_share_failure_streak_reset`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~9 files)
- `tools/boss/app-macos/Sources/WorkCardStatus.swift`
- `tools/boss/engine/app/**/*.rs` (~14 files)
- `tools/boss/engine/completion/src/tests/conflict_delivery.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs`
- `tools/boss/engine/core/tests/conflict_reconciliation/conflict_watch/tests/supersession.rs`
- `tools/boss/engine/driver/src/scoped_home.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/progression-brief/src/snapshots.rs`
- `tools/boss/engine/storage-values/src/dispatch_wait.rs`
- `tools/boss/engine/work-db/**/*.rs` (~8 files)

Estimated size: ~39 files / ~872 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 10 of 17; 1-15 ordered by lines removed descending: ~619 production and ~253 test lines across 9 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 11: remove agy_overflow_output_reads, ci_fix_main_red_wait and 8 more settled flags (~865 lines)

First-cleanup batch 11/17 (~865 changed lines: ~480 production, ~385 test). Removes `agy_overflow_output_reads`, `ci_fix_main_red_wait`, `completion_respects_declared_wait`, `detect_pr_cold_fallback`, `merge_flow_event_bus`, `merge_flow_review_wakeup`, `merge_intent_delta_ai_review`, `merge_intent_keep_minor_review_fix`, `project_postmortem_sweep`, `run_budget_alarm` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 10 expired `>= 7d`-on kill switches permanently ON (`agy_overflow_output_reads`, `ci_fix_main_red_wait`, `completion_respects_declared_wait`, `detect_pr_cold_fallback`, `merge_flow_event_bus`, `merge_flow_review_wakeup`, `merge_intent_delta_ai_review`, `merge_intent_keep_minor_review_fix`, `project_postmortem_sweep`, `run_budget_alarm`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~10 files)
- `tools/boss/app-macos/Sources/BossFeatureFlagsCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/FeatureFlagFilterTests.swift`
- `tools/boss/cli/tests/cli_integration/project_postmortem.rs`
- `tools/boss/engine/completion/**/*.rs` (~11 files)
- `tools/boss/engine/core/**/*.rs` (~8 files)
- `tools/boss/engine/driver/src/agy/permissions.rs`
- `tools/boss/engine/driver/src/agy/scratch_and_quoting_tests.rs`
- `tools/boss/engine/merge-poller/**/*.rs` (~4 files)
- `tools/boss/protocol/src/wire/feature_flags_wire_tests.rs`

Estimated size: ~39 files / ~865 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 11 of 17; 1-15 ordered by lines removed descending: ~480 production and ~385 test lines across 10 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 12: remove agent_bazel_config, bg_coordinator_ci_verbs and 11 more settled flags (~788 lines)

First-cleanup batch 12/17 (~788 changed lines: ~535 production, ~253 test). Removes `agent_bazel_config`, `bg_coordinator_ci_verbs`, `ci_classifier_early_failure_lines`, `ci_flaky_test_history`, `ci_infra_failure_retry`, `current_conditions_feed`, `driver_credential_availability`, `hung_wait_probe_interrupt`, `hung_wait_probe_retry_escalate`, `paged_done_history`, `run_done_stuck_run_backstop`, `transient_recovery_sweep_deadline`, `utility_call_usage_recording` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 13 expired `>= 7d`-on kill switches permanently ON (`agent_bazel_config`, `bg_coordinator_ci_verbs`, `ci_classifier_early_failure_lines`, `ci_flaky_test_history`, `ci_infra_failure_retry`, `current_conditions_feed`, `driver_credential_availability`, `hung_wait_probe_interrupt`, `hung_wait_probe_retry_escalate`, `paged_done_history`, `run_done_stuck_run_backstop`, `transient_recovery_sweep_deadline`, `utility_call_usage_recording`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~13 files)
- `tools/boss/engine/feature-flags/src/flags/review_guide_single_call_v4.rs` (imports `UTILITY_CALL_USAGE_RECORDING_FLAG`, which this batch removes)
- `tools/boss/app-macos/**/*.swift` (~5 files)
- `tools/boss/engine/app/**/*.rs` (~10 files)
- `tools/boss/engine/completion/src/run_done_stuck.rs`
- `tools/boss/engine/completion/src/tests/run_done_stuck.rs`
- `tools/boss/engine/core/**/*.rs` (~4 files)
- `tools/boss/engine/merge-poller/src/ci_infra_triage.rs`
- `tools/boss/engine/merge-poller/src/ci_infra_triage_tests.rs`
- `tools/boss/engine/utility-usage/src/lib.rs`
- `tools/boss/engine/utility-usage/src/tests.rs`
- `tools/boss/engine/work-db/src/driver/driver_credentials.rs`

Estimated size: ~40 files / ~788 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 12 of 17; 1-15 ordered by lines removed descending: ~535 production and ~253 test lines across 13 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: small

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 13: remove append_fix_commits, auto_apply_effort_escalation and 9 more settled flags (~690 lines)

First-cleanup batch 13/17 (~690 changed lines: ~459 production, ~231 test). Removes `append_fix_commits`, `auto_apply_effort_escalation`, `conflict_divergence_repair`, `coordinator_codex_usage`, `expired_bookmark_cleanup`, `file_count_small_overage_allowance`, `major_deferred_scope_owner_gate`, `review_guide_concise_format`, `review_guide_manual_skip_override`, `token_usage_paging`, `work_item_history_rpc` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 11 expired `>= 7d`-on kill switches permanently ON (`append_fix_commits`, `auto_apply_effort_escalation`, `conflict_divergence_repair`, `coordinator_codex_usage`, `expired_bookmark_cleanup`, `file_count_small_overage_allowance`, `major_deferred_scope_owner_gate`, `review_guide_concise_format`, `review_guide_manual_skip_override`, `token_usage_paging`, `work_item_history_rpc`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~11 files)
- `tools/boss/engine/app/**/*.rs` (~16 files)
- `tools/boss/engine/completion/**/*.rs` (~4 files)
- `tools/boss/engine/core/src/abandoned_branch_pr_sweep.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/tests.rs`
- `tools/boss/engine/merge-intent-review/src/fixtures/main-compare-5271.json`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/rpc-reporting/src/history.rs`
- `tools/boss/engine/work-db/src/deferred_scope_owner_gate.rs`

Estimated size: ~38 files / ~690 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 13 of 17; 1-15 ordered by lines removed descending: ~459 production and ~231 test lines across 11 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: small

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 14: remove claude_quota_phased_probe, driver_traffic_levels and 10 more settled flags (~670 lines)

First-cleanup batch 14/17 (~670 changed lines: ~527 production, ~143 test). Removes `claude_quota_phased_probe`, `driver_traffic_levels`, `experiment_completed_run_verdict`, `experiment_readout_intervals`, `merge_click_history`, `merge_request_state_reconciliation`, `native_diff_moves`, `native_diff_viewer`, `pr_diff_rpc`, `pr_file_contents_rpc`, `progression_sweep_split_transaction`, `spoke_driver_owned_hook_refusal` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 12 expired `>= 7d`-on kill switches permanently ON (`claude_quota_phased_probe`, `driver_traffic_levels`, `experiment_completed_run_verdict`, `experiment_readout_intervals`, `merge_click_history`, `merge_request_state_reconciliation`, `native_diff_moves`, `native_diff_viewer`, `pr_diff_rpc`, `pr_file_contents_rpc`, `progression_sweep_split_transaction`, `spoke_driver_owned_hook_refusal`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~12 files)
- `tools/boss/app-macos/**/*.swift` (~12 files)
- `tools/boss/engine/app/**/*.rs` (~8 files)
- `tools/boss/engine/core/src/grok_quota_refresh.rs`
- `tools/boss/engine/core/src/progression_sweep.rs`
- `tools/boss/engine/host-execution/src/worker/driver_hooks.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`

Estimated size: ~37 files / ~670 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 14 of 17; 1-15 ordered by lines removed descending: ~527 production and ~143 test lines across 12 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: small

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 15: remove ci_fix_failing_test_lines, conflict_ladder_mechanical_rebase and 4 more settled flags (~561 lines)

First-cleanup batch 15/17 (~561 changed lines: ~418 production, ~143 test). Removes `ci_fix_failing_test_lines`, `conflict_ladder_mechanical_rebase`, `declared_wait_resume`, `engine_upgrade_handoff_gate`, `github_repo_admin_guard`, `kiro_throttle_turn_recovery` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 6 expired `>= 7d`-on kill switches permanently ON (`ci_fix_failing_test_lines`, `conflict_ladder_mechanical_rebase`, `declared_wait_resume`, `engine_upgrade_handoff_gate`, `github_repo_admin_guard`, `kiro_throttle_turn_recovery`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~6 files)
- `tools/boss/app-macos/Sources/EngineHandoffMarker.swift`
- `tools/boss/client/src/lib.rs`
- `tools/boss/engine-handoff/src/lib.rs`
- `tools/boss/engine/app/**/*.rs` (~8 files)
- `tools/boss/engine/completion/**/*.rs` (~3 files)
- `tools/boss/engine/core/**/*.rs` (~7 files)
- `tools/boss/engine/driver/**/*.rs` (~4 files)
- `tools/boss/engine/merge-poller/**/*.rs` (~3 files)

Estimated size: ~34 files / ~561 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 15 of 17; 1-15 ordered by lines removed descending: ~418 production and ~143 test lines across 6 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: small

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 16: drop the paused blocking_waits experiment and its A/B split (~650 lines)

First-cleanup batch 16/17 (~650 changed lines: ~250 production, ~400 test). Retires the `blocking_waits` worker-prompt experiment and its `blocking_waits_ab_split` companion as `Dropped`. The trial was paused on 2026-12-03 without an outcome, and its last readout showed higher token use, slower merges and a lower merge rate. The flag is `off` on the owner's installation, so worker behaviour does not change.

Task kind: project_task

Major deliverables:

1. Delete `blocking_waits` and its `blocking_waits_ab_split` companion: the flag file, the blocking-waits prompt rule and evidence text, the treatment launch options for Claude and Codex workers, and the treatment-arm tests, so every worker keeps the prompt and launch options it gets today with the experiment `off`
2. Add a `RetiredExperiment` record with outcome `Dropped` in `feature-flags/src/retired/blocking_waits.rs` (same shape as `ranged_reads`) so past runs stay readable in cost reports, and keep the reader for stored launch records (`codex_background_terminal_timeout_ms` in `protocol/src/execution_experiments.rs`)
3. Record the outcome in `tools/boss/docs/token-experiments-outcomes.md`, repoint tests and command help text that use this experiment as their example, and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/blocking_waits.rs`
- `tools/boss/engine/feature-flags/src/flags/ci_as_checkleft.rs`
- `tools/boss/engine/feature-flags/src/flags/containing_project_slim_v2.rs`
- `tools/boss/engine/feature-flags/src/flags/exploration_subagent.rs`
- `tools/boss/engine/feature-flags/src/flags/review_fix_evidence_v1.rs`
- `tools/boss/engine/feature-flags/src/retired/blocking_waits.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn/launch_options_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests/blocking_waits.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/tool_use.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/driver/src/codex.rs`
- `tools/boss/engine/driver/src/codex/config_compatibility_tests.rs`
- `tools/boss/engine/driver/src/codex_tests.rs`
- `tools/boss/engine/driver/src/launch_options.rs`
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/app/tests/coordinator_conversation/background_confinement.rs`
- `tools/boss/engine/app/tests/worker_pane_lifecycle/worker_tier.rs`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/docs/token-experiments-outcomes.md`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~27 files / ~650 changed lines

Reasoning: Delivers "Every flag is either a lasting option or a kill switch that expires and is removed automatically, for new and existing flags, and the current backlog of settled flags is gone" for the experiment the owner decided on 2026-12-30 to remove (_"remove the flag."_) (batch 16 of 17; numbered last because the decision came after batches 1-15 were packed to their caps: ~250 production and ~400 test lines, 1 file in `feature-flags/src/flags/`).

Scope: in-scope

Effort: small

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 17: remove conflict_resolution_deferral and candidate_tasks, and start the gatekeeper_pickup_deadlines soak (~940 lines)

First-cleanup batch 17/17 (~940 changed lines: ~360 production, ~580 test). Removes `conflict_resolution_deferral` as permanently `on` and `candidate_tasks` as permanently `off`, neither of which changes live behaviour on the owner's installation, and turns `gatekeeper_pickup_deadlines` on by default, which does change it: gatekeeper deadlines then count from pickup instead of creation, as the owner asked. Turning that switch `off` restores creation-time deadlines at runtime.

Task kind: project_task

Major deliverables:

1. Make `conflict_resolution_deferral` permanently ON (`on` for 14 days on the owner's installation although its code default is `false`): delete the flag, `ConflictDeferralArm`, and the OFF branch and tests; callers and tests that pass `ConflictDeferralArm::Off` to mean "resolve this conflict now" call the resolve step directly
2. Remove `candidate_tasks` as permanently OFF: delete the flag, ordinary and post-mortem follow-up intake as candidates, and the ordinary candidate-review sweep, keeping the `candidate_tasks` table, module and migrations that deferred-scope items, owner candidate decisions and finding confirmation use, and repoint tests that create candidates through follow-up proposals to the deferred-scope intake
3. Change `gatekeeper_pickup_deadlines` to `default_enabled: true` so its 7-day soak starts when this ships (leaving the `KillSwitch` in place for the automatic sweep to remove), update its default-value tests, and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/feature-flags/src/flags/candidate_tasks.rs`
- `tools/boss/engine/feature-flags/src/flags/conflict_resolution_deferral.rs`
- `tools/boss/engine/feature-flags/src/flags/deferred_scope_classified_routing.rs`
- `tools/boss/engine/feature-flags/src/flags/gatekeeper_pickup_deadlines.rs`
- `tools/boss/engine/feature-flags/src/flags/review_guide_conflicting_ready.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/core/src/conflict_deferral.rs`
- `tools/boss/engine/core/src/conflict_watch.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep/backlog_tests.rs`
- `tools/boss/engine/core/src/merge_poller_adapters.rs`
- `tools/boss/engine/core/tests/conflict_reconciliation/conflict_watch/tests/ci_restart_during_conflict.rs`
- `tools/boss/engine/core/tests/conflict_reconciliation/conflict_watch/tests/deferral.rs`
- `tools/boss/engine/core/tests/conflict_reconciliation/conflict_watch/tests/helpers.rs`
- `tools/boss/engine/app/src/app/proposals.rs`
- `tools/boss/engine/app/src/app/review_ci_rebase_tests.rs`
- `tools/boss/engine/completion/src/postmortem_followups.rs`
- `tools/boss/engine/completion/src/tests/postmortem_followups.rs`
- `tools/boss/engine/merge-poller/src/review_guide_ready.rs`
- `tools/boss/engine/work-db/src/candidate_review.rs`
- `tools/boss/engine/work-db/src/candidate_review_tests.rs`
- `tools/boss/engine/work-db/src/candidate_tasks.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/proposals.rs`
- `tools/boss/engine/work-db/src/proposals/flags.rs`
- `tools/boss/engine/work-db/src/tests/candidate_tasks_tests.rs`
- `tools/boss/engine/work-db/src/tests/upkeep_producer_tests.rs`
- `tools/boss/docs/conflict-resolution-deferral.md`

Estimated size: ~30 files / ~940 changed lines

Reasoning: Delivers "Every flag is either a lasting option or a kill switch that expires and is removed automatically, for new and existing flags, and the current backlog of settled flags is gone" for three flags the owner decided on 2026-12-30: _"Remove as permanently on."_, _"Remove as permanently off."_, and _"we should soak."_ (batch 17 of 17; numbered last because the decisions came after batches 1-15 were packed to their caps: ~360 production and ~580 test lines, 2 files in `feature-flags/src/flags/`). The gatekeeper default change is here because it edits the same `work-db/src/gatekeeper.rs` code as `candidate_tasks`.

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### Reclassify worker_rpc_tier and codex_sandbox_enforced as experiments

The owner asked for both to be classified as experiments. This changes behaviour (turning `token_experiments` off now also stops them), so it lands on its own, before any relocation. Both stay `off`.

Task kind: project_task

Major deliverables:

1. Give `worker_rpc_tier` (today a plain kill switch) and `codex_sandbox_enforced` an `ExperimentSpec` in their existing `src/flags/` files with no lane, no A/B split, no companion flag and nothing required, still `off`
2. Read both through experiment state instead of a string flag lookup, so `token_experiments` stops them like any other experiment
3. Test that each is inactive when `off`, active when `on`, and inactive when `token_experiments` is `off`; verify affected `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/worker_rpc_tier.rs`
- `tools/boss/engine/feature-flags/src/flags/codex_sandbox_enforced.rs`
- `tools/boss/engine/feature-flags/src/experiments/tests.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/app/src/app/session_writer.rs`
- `tools/boss/engine/app/src/app/sessions.rs`
- `tools/boss/engine/app/src/app/trust.rs`
- `tools/boss/engine/app/src/app/candidates.rs`
- `tools/boss/engine/app/src/app/proposals.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/engine/app/src/app/ci_log_scope.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/app/tests/**/*.rs` (~8 `worker_rpc_tier` files)
- `tools/boss/engine/core/src/{tmux_adoption.rs,conformance/guard_conformance.rs}`

Estimated size: ~22 files / ~350 changed lines

Reasoning: Delivers the owner's 2026-12-30 decisions (_"Could we classify this as an experiment?"_) as a reviewable behaviour change, separate from the mechanical moves.

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### Move 1: inject joined registries and open the experiment declaration API

Make `boss-feature-flags` read injected lists and let another crate declare experiments, without relocating any declaration yet.

Task kind: project_task

Major deliverables:

1. Pass the joined `ENGINE_FLAGS`, `ENGINE_EXPERIMENTS`, `ENGINE_RETIRED_EXPERIMENTS` and `ENGINE_ROUTE_TRIALS` slices from `engine/app` into `FeatureFlagsStore`, `core`, `execution-runner`, `rpc-reporting` and `work-db`, so nothing outside `boss-feature-flags` reads the static registry globals; until the relocations finish, the joined lists include the still-generated central entries
2. Add the public declaration path `boss-experiments` needs (typed `ExperimentKey` / `RetiredExperimentKey` constants, today built only by the crate's own generator), `is_enabled_by_name` for run-time names, and injection of the experiment interaction table; keep the master-switch name constants (`TOKEN_EXPERIMENTS_FLAG`, `KIRO_EXPERIMENT_ENROLMENT_FLAG`) in the machinery
3. Repoint `boss-feature-flags` tests that read production experiments at local fixtures (it cannot depend on `boss-experiments`), make the generator tolerate an emptying `src/retired/`, and verify identical `bossctl flags list` and arm-assignment snapshots

Likely changed files:

- `tools/boss/engine/feature-flags/src/**/*.rs` (~10 files)
- `tools/boss/engine/feature-flags/{BUILD.bazel,build.rs}`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/driver_availability.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/app/src/app/flag_cleanup.rs`
- `tools/boss/engine/app/tests/policy_rpc/cases/feature_flags.rs`
- `tools/boss/engine/app/tests/proposal_lifecycle/proposals/major_deferred_scope.rs`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver/driver_cli_admission.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/traffic_split_tests.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/rpc-reporting/src/tests.rs`
- `tools/boss/engine/completion/src/review_guide_capture.rs`
- `tools/boss/engine/completion/src/tests/pr_metadata_followup.rs`
- `tools/boss/engine/completion-fixture-recipes/src/harness.rs`
- `tools/boss/engine/merge-poller/src/ci_infra_triage_tests.rs`
- `tools/boss/engine/core/tests/storage_lifecycle/storage_orchestration_tests/experiment_outcomes.rs`
- `tools/boss/engine/usage-report/src/dimension_tests.rs`
- `tools/boss/engine/experiments/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/app/{BUILD.bazel,Cargo.toml}`

Estimated size: ~38 files / ~1400 changed lines

Reasoning: Delivers "The app, runtime, execution-runner, rpc-reporting and work-db crates appear to read the full registry directly and would need the joined list passed in" before anything moves, so each later PR is a relocation.

Scope: in-scope

Effort: large

Dependencies: Add 7-day kill-switch cleanup sweep, lasting-option protection, and overdue integrity check, Reclassify worker_rpc_tier and codex_sandbox_enforced as experiments, First cleanup 1: remove speculative_conflict_prediction, merge_bounce_auto_review and 7 more settled flags (~1406 lines), First cleanup 2: remove stacked_pr_auto_structuring and github_api_traffic (~1321 lines), First cleanup 3: remove attentions_questions_backstop, bg_cross_product_creation and 9 more settled flags (~1224 lines), First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines), First cleanup 5: remove worker_proposals, run_done_proposals_seam and 1 more settled flags (~1175 lines), First cleanup 6: remove bg_coordinator_infra_ci_rerun, bg_coordinator_pr_binding and 13 more settled flags (~1087 lines), First cleanup 7: remove agy_helium_default, bedrock_usage_capture and 14 more settled flags (~1067 lines), First cleanup 8: remove bg_coordinator_conversation_read, bg_coordinator_dependency_removal and 9 more settled flags (~1003 lines), First cleanup 9: remove codex_child_launch_mode, codex_coordinator_inline_handoff_write and 10 more settled flags (~927 lines), First cleanup 10: remove bedrock_adaptive_concurrency, bedrock_throttle_telemetry and 7 more settled flags (~872 lines), First cleanup 11: remove agy_overflow_output_reads, ci_fix_main_red_wait and 8 more settled flags (~865 lines), First cleanup 12: remove agent_bazel_config, bg_coordinator_ci_verbs and 11 more settled flags (~788 lines), First cleanup 13: remove append_fix_commits, auto_apply_effort_escalation and 9 more settled flags (~690 lines), First cleanup 14: remove claude_quota_phased_probe, driver_traffic_levels and 10 more settled flags (~670 lines), First cleanup 15: remove ci_fix_failing_test_lines, conflict_ladder_mechanical_rebase and 4 more settled flags (~561 lines), First cleanup 16: drop the paused blocking_waits experiment and its A/B split (~650 lines), First cleanup 17: remove conflict_resolution_deferral and candidate_tasks, and start the gatekeeper_pickup_deadlines soak (~940 lines)

### Move 2: relocate review experiments into engine/experiments

Mechanical relocation of the review experiment group out of `boss-feature-flags`.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: relocate review experiment declarations from boss-feature-flags into boss-experiments`

Task kind: project_task

Major deliverables:

1. Move `review_guide_single_call_v4`, `single_review_pass`, `review_fix_evidence_v1`, `review_fix_severity_bar` (declarations and their tests) and the retired records `review_guide_single_call`, `review_guide_single_call_v2`, `review_guide_single_call_v3`, `review_guide_when_ready`, `revision_gate_bar` into `boss-experiments` as `ExperimentFlag` / `RouteTrialFlag` / retired values, keeping names, `ORDER` and saved settings; the files among them that declare no flag (`review_guide_when_ready`, `revision_gate_bar`) move too, and are not deleted as dead code
2. Edit every importer of a moved constant, add the `boss-experiments` dependency to the importing crates, and convert every lookup of these experiments to typed values
3. Verify `flag_wiring_test`, arm-assignment tests and affected crate `bazel test` targets pass with no behaviour change

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/{review_fix_evidence_v1,review_fix_severity_bar,review_guide_single_call_v4,review_guide_when_ready,revision_gate_bar,single_review_pass}.rs`
- `tools/boss/engine/feature-flags/src/retired/{review_guide_single_call,review_guide_single_call_v2,review_guide_single_call_v3,review_guide_when_ready,revision_gate_bar}.rs`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/completion/src/lib.rs`
- `tools/boss/engine/completion/src/review_guide_single_call.rs`
- `tools/boss/engine/completion/src/review_guide_single_call_tests.rs`
- `tools/boss/engine/completion/src/single_review_pass.rs`
- `tools/boss/engine/completion/src/tests/observed_head_review.rs`
- `tools/boss/engine/completion/src/tests/revision_gate_bar.rs`
- `tools/boss/engine/core/src/unpark_reconcile/tests.rs`
- `tools/boss/engine/core/tests/storage_review/storage_orchestration_tests/review_verdict_apply_tests/review_fix_severity_bar_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/completion/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/core/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/execution-runner/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/rpc-reporting/{BUILD.bazel,Cargo.toml}`

Estimated size: ~33 files / ~1300 changed lines

Reasoning: Delivers "Move flags out of the central crate" for one experiment group, split so the PR stays within 1,500 changed lines.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API

### Move 3: relocate post-merge and routing experiments into engine/experiments

Mechanical relocation of the post-merge and routing experiment group out of `boss-feature-flags`.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: relocate post-merge and routing experiment declarations from boss-feature-flags into boss-experiments`

Task kind: project_task

Major deliverables:

1. Move `post_merge_followup_bar_v2`, `post_merge_size_eligibility` (declarations and their tests) and the retired records `post_merge_followup_bar`, `post_merge_review_slim`, `post_merge_review_sonnet`, `min_review_changed_lines`, `min_review_changed_lines_v2`, `delta_rereview`, `supervisor_standard_tier`, `investigation_routing`, `ci_fix_detailed_brief`, `ci_watch_guard` into `boss-experiments` as `ExperimentFlag` / `RouteTrialFlag` / retired values, keeping names, `ORDER` and saved settings; the files among them that declare no flag (`post_merge_review_slim`, `post_merge_review_sonnet`, `delta_rereview`, `supervisor_standard_tier`, `investigation_routing`) move too, and are not deleted as dead code
2. Edit every importer of a moved constant, add the `boss-experiments` dependency to the importing crates, and convert every lookup of these experiments to typed values
3. Verify `flag_wiring_test`, arm-assignment tests and affected crate `bazel test` targets pass with no behaviour change

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/{delta_rereview,investigation_routing,post_merge_followup_bar_v2,post_merge_review_slim,post_merge_review_sonnet,post_merge_size_eligibility,supervisor_standard_tier}.rs`
- `tools/boss/engine/feature-flags/src/retired/{post_merge_followup_bar,post_merge_review_slim,post_merge_review_sonnet,min_review_changed_lines,min_review_changed_lines_v2,delta_rereview,supervisor_standard_tier,investigation_routing,ci_fix_detailed_brief,ci_watch_guard}.rs`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/completion/src/tests/delta_rereview.rs`
- `tools/boss/engine/core/src/merge_poller_adapters.rs`
- `tools/boss/engine/core/src/review_verdict_apply_sweep.rs`
- `tools/boss/engine/core/src/unpark_reconcile/tests/steps.rs`
- `tools/boss/engine/core/tests/storage_review/storage_orchestration_tests/review_verdict_apply_tests/post_merge_followup_bar_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/delta_rereview_spawn_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/completion/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/core/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/execution-runner/{BUILD.bazel,Cargo.toml}`

Estimated size: ~35 files / ~1150 changed lines

Reasoning: Delivers "Move flags out of the central crate" for one experiment group, split so the PR stays within 1,500 changed lines.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API

### Move 4: relocate worker output and cost experiments into engine/experiments

Mechanical relocation of the worker output and cost experiment group out of `boss-feature-flags`.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: relocate worker output and cost experiment declarations from boss-feature-flags into boss-experiments`

Task kind: project_task

Major deliverables:

1. Move `ci_as_checkleft`, `exploration_subagent`, `compact_build_output_v1` (declarations and their tests) and the retired records `ci_as_build`, `terse_worker_output`, `terse_worker_output_instructions`, `batched_search` into `boss-experiments` as `ExperimentFlag` / `RouteTrialFlag` / retired values, keeping names, `ORDER` and saved settings; the files among them that declare no flag (`ci_as_build`, `terse_worker_output`, `batched_search`) move too, and are not deleted as dead code; also move `BATCHED_SEARCH_EXPERIMENT`, declared today in `experiments.rs`, with the matching interaction entries
2. Edit every importer of a moved constant, add the `boss-experiments` dependency to the importing crates, and convert every lookup of these experiments to typed values
3. Verify `flag_wiring_test`, arm-assignment tests and affected crate `bazel test` targets pass with no behaviour change

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/{batched_search,ci_as_build,ci_as_checkleft,compact_build_output_v1,exploration_subagent,terse_worker_output}.rs`
- `tools/boss/engine/feature-flags/src/retired/{ci_as_build,terse_worker_output,terse_worker_output_instructions,batched_search}.rs`
- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/tests/policy_rpc/cases/experiment_eligibility.rs`
- `tools/boss/engine/core/src/hub_spawn.rs`
- `tools/boss/engine/core/src/runner/pane_spawn/pane_spawn_tests.rs`
- `tools/boss/engine/cost-report/src/outcomes.rs`
- `tools/boss/engine/cost-report/src/outcomes/health.rs`
- `tools/boss/engine/cost-report/src/outcomes/tests.rs`
- `tools/boss/engine/cost-report/src/outcomes/tests/compact_build.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn/launch_options_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/ci_as_checkleft.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/tool_use.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/compact_build.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/app/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/core/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/cost-report/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/execution-runner/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/rpc-reporting/{BUILD.bazel,Cargo.toml}`

Estimated size: ~37 files / ~1400 changed lines

Reasoning: Delivers "Move flags out of the central crate" for one experiment group, split so the PR stays within 1,500 changed lines.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API

### Move 5: relocate brief and launch context experiments into engine/experiments

Mechanical relocation of the brief and launch context experiment group out of `boss-feature-flags`.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: relocate brief and launch context experiment declarations from boss-feature-flags into boss-experiments`

Task kind: project_task

Major deliverables:

1. Move `containing_project_slim_v2`, `claude_lean_environment_v2`, `free_workers_during_ci_v1` (declarations and their tests) and the retired records `containing_project_slim`, `slim_worker_brief`, `ranged_reads`, `worker_autocompact`, `claude_lean_environment`, `claude_lean_environment_v2` into `boss-experiments` as `ExperimentFlag` / `RouteTrialFlag` / retired values, keeping names, `ORDER` and saved settings; the files among them that declare no flag (`ranged_reads`, `worker_autocompact`, `claude_lean_environment_v2`) move too, and are not deleted as dead code; also move `SLIM_WORKER_BRIEF_EXPERIMENT` and `WORKER_AUTOCOMPACT_EXPERIMENT`, declared today in `experiments.rs`, with the matching interaction entries
2. Edit every importer of a moved constant, add the `boss-experiments` dependency to the importing crates, and convert every lookup of these experiments to typed values
3. Verify `flag_wiring_test`, arm-assignment tests and affected crate `bazel test` targets pass with no behaviour change

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/{claude_lean_environment_v2,containing_project_slim_v2,free_workers_during_ci_v1,ranged_reads,worker_autocompact}.rs`
- `tools/boss/engine/feature-flags/src/retired/{containing_project_slim,slim_worker_brief,ranged_reads,worker_autocompact,claude_lean_environment,claude_lean_environment_v2}.rs`
- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/completion/src/tests/ci_continuation.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn/launch_options_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/project_context.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt.rs`
- `tools/boss/engine/execution-runner/src/runner/review_guide_prompt.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/ci_release_tests.rs`
- `tools/boss/engine/completion/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/execution-runner/{BUILD.bazel,Cargo.toml}`

Estimated size: ~26 files / ~1100 changed lines

Reasoning: Delivers "Move flags out of the central crate" for one experiment group, split so the PR stays within 1,500 changed lines.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API

### Move 6: relocate driver and budget experiments into engine/experiments

Mechanical relocation of the driver and budget experiment group out of `boss-feature-flags`.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: relocate driver and budget experiment declarations from boss-feature-flags into boss-experiments`

Task kind: project_task

Major deliverables:

1. Move `token_experiments`, `bedrock_opencode_trial_5pct`, `ci_fix_standard_tier_v2` (declarations and their tests) and the retired records `ci_fix_standard_tier`, `codex_review_sol` into `boss-experiments` as `ExperimentFlag` / `RouteTrialFlag` / retired values, keeping names, `ORDER` and saved settings; the files among them that declare no flag (`codex_review_sol`) move too, and are not deleted as dead code
2. Edit every importer of a moved constant, add the `boss-experiments` dependency to the importing crates, and convert every lookup of these experiments to typed values
3. Verify `flag_wiring_test`, arm-assignment tests and affected crate `bazel test` targets pass with no behaviour change

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/{bedrock_opencode_trial_5pct,ci_fix_standard_tier_v2,codex_review_sol,token_experiments}.rs`
- `tools/boss/engine/feature-flags/src/retired/{ci_fix_standard_tier,codex_review_sol}.rs`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/app/src/app/tests/zero_share_spawn_streak.rs`
- `tools/boss/engine/app/src/app/tests/zero_share_spawn_streak_lifecycle.rs`
- `tools/boss/engine/app/tests/coordinator_conversation/coordinator_reset/size_rotation.rs`
- `tools/boss/engine/app/tests/policy_rpc/cases/feature_flags.rs`
- `tools/boss/engine/completion/src/tests/delta_rereview.rs`
- `tools/boss/engine/core/src/merge_poller_adapters.rs`
- `tools/boss/engine/core/src/runner/pane_spawn/pane_spawn_tests.rs`
- `tools/boss/engine/core/src/unpark_reconcile/tests.rs`
- `tools/boss/engine/core/tests/bedrock_opencode_acp_e2e.rs`
- `tools/boss/engine/core/tests/storage_review/storage_orchestration_tests/review_verdict_apply_tests/post_merge_followup_bar_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/post_merge_slim_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/traffic_split_tests.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/work-db/src/bedrock_budget.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/trial_tests.rs`
- `tools/boss/engine/work-db/src/kiro_concurrency_tests.rs`
- `tools/boss/engine/work-db/{BUILD.bazel,Cargo.toml}`

Estimated size: ~33 files / ~950 changed lines

Reasoning: Delivers "Move flags out of the central crate" for one experiment group, split so the PR stays within 1,500 changed lines.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API

### Move 7: relocate coordinator and worker-tier experiments into engine/experiments

Mechanical relocation of the coordinator and worker-tier experiment group out of `boss-feature-flags`.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: relocate coordinator and worker-tier experiment declarations from boss-feature-flags into boss-experiments`

Task kind: project_task

Major deliverables:

1. Move `codex_reasoning_effort`, `coordinator_autocompact`, `coordinator_size_rotation`, `worker_rpc_tier`, `codex_sandbox_enforced` (declarations and their tests) and the retired records `blocking_waits` into `boss-experiments` as `ExperimentFlag` / `RouteTrialFlag` / retired values, keeping names, `ORDER` and saved settings
2. Edit every importer of a moved constant, add the `boss-experiments` dependency to the importing crates, and convert every lookup of these experiments to typed values
3. Verify `flag_wiring_test`, arm-assignment tests and affected crate `bazel test` targets pass with no behaviour change

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/{codex_reasoning_effort,codex_sandbox_enforced,coordinator_autocompact,coordinator_size_rotation,worker_rpc_tier}.rs`
- `tools/boss/engine/feature-flags/src/retired/blocking_waits.rs`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/app/session_writer.rs`
- `tools/boss/engine/app/src/app/sessions.rs`
- `tools/boss/engine/app/src/app/trust.rs`
- `tools/boss/engine/app/src/app/candidates.rs`
- `tools/boss/engine/app/tests/coordinator_conversation/coordinator_reset/size_rotation.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/app/{BUILD.bazel,Cargo.toml}`
- `tools/boss/engine/execution-runner/{BUILD.bazel,Cargo.toml}`

Estimated size: ~26 files / ~900 changed lines

Reasoning: Delivers "Move flags out of the central crate" for one experiment group, split so the PR stays within 1,500 changed lines.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API, First cleanup 16: drop the paused blocking_waits experiment and its A/B split (~650 lines)

### Move 8: relocate the work-db and driver lasting and dark-off flags

Mechanical relocation of the 10 non-expiring flags owned by `engine/work-db` (7) and `engine/driver` (3).

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move lasting-option and dark-launched feature flag declarations from boss-feature-flags into their owning engine crates`

Task kind: project_task

Major deliverables:

1. Declare the `work-db` and `driver` flags listed in Section 6, "Owning crates of the 22 non-expiring flags", in each crate's `src/flags.rs` with the Section 6 `keep_reason` texts, and delete their central files
2. Convert every string lookup (`is_enabled("...")`) for these flags to typed values (`flags.is_enabled(&SOME_FLAG)`) and join each crate's `FLAGS` slice into `ENGINE_FLAGS`
3. Verify `flag_wiring_test`, saved-settings loading and affected crate `bazel test` targets pass with no behaviour change, leaving the 132 `< 7d` and 2 soaking switches where they are

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~10 files)
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/core/src/{agy_quota_probe.rs,grok_quota_refresh.rs}`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/work-db/src/flags.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/driver/src/flags.rs`
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/router-fleet/tests/snapshot.rs`
- `tools/boss/engine/work-db/**/*.rs` (~10 files)
- `tools/boss/engine/driver/**/*.rs` (~4 files)
- `tools/boss/engine/app/**/*.rs` (~14 files)
- `tools/boss/app-macos/**/*.swift` (~4 files)

Estimated size: ~60 files / ~900 changed lines

Reasoning: Delivers "move whatever flags are left after the cleanup, with no waiting period or gate" (flag group 1 of 2), split so each PR stays within 1,500 changed lines. One PR for all 22 would come to about 1,500 changed lines or more: their source files are 481 lines (about 960 changed, as delete plus add) and 287 lines in 107 other files refer to them.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API

### Move 9: relocate the remaining lasting and dark-off flags

Mechanical relocation of the other 12 non-expiring flags: `engine/app` 5, `execution-runner` 2, `storage-values` 2, `client-grpc` 1, `core` 1, `merge-poller` 1.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move lasting-option and dark-launched feature flag declarations from boss-feature-flags into their owning engine crates`

Task kind: project_task

Major deliverables:

1. Declare the Move 9 flags listed in Section 6, "Owning crates of the 22 non-expiring flags", in their owning crates' `src/flags.rs` with the Section 6 `keep_reason` texts, and delete their central files; add the `boss-feature-flags` dependency to `storage-values` (`Cargo.toml`, `BUILD.bazel`, `Cargo.lock`) and `//tools/boss/engine/storage-values` to that target's visibility list in `feature-flags/BUILD.bazel`
2. Remove the references to these flags inside `boss-feature-flags`: delete `DRIVER_QUOTA_BACKGROUND_SAMPLE_FLAG` from `src/lib.rs` (it moves to `app`), point the subscription test in `src/watch.rs` at a local fixture instead of `CLIENT_NETWORK_API_FLAG`, and drop `editorial_controls`, `progression_agents` and `coordinator_native_chat` from the order pins in `src/tests.rs`
3. Convert every string lookup (`is_enabled("...")`) for these flags to typed values (`flags.is_enabled(&SOME_FLAG)`) and join each crate's `FLAGS` slice into `ENGINE_FLAGS`
4. Verify `flag_wiring_test`, saved-settings loading and affected crate `bazel test` targets pass with no behaviour change, leaving the 132 `< 7d` and 2 soaking switches where they are

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~12 files)
- `tools/boss/engine/feature-flags/src/{lib.rs,watch.rs,tests.rs}`
- `tools/boss/engine/feature-flags/BUILD.bazel`
- `tools/boss/engine/storage-values/{BUILD.bazel,Cargo.toml}`
- `Cargo.lock`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/lib.rs`
- `tools/boss/engine/client-grpc/src/flags.rs`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/core/src/flags.rs`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/execution-runner/src/flags.rs`
- `tools/boss/engine/execution-runner/src/lib.rs`
- `tools/boss/engine/merge-poller/src/flags.rs`
- `tools/boss/engine/merge-poller/src/lib.rs`
- `tools/boss/engine/storage-values/src/flags.rs`
- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/app-ios/ClientKit/Tests/BossClientIntegrationTests/LiveEngineGrpcIntegrationTests.swift`
- `tools/boss/app-macos/**/*.swift` (~3 files)
- `tools/boss/cli/tests/cli_integration/task_show_runs.rs`
- `tools/boss/engine/app/**/*.rs` (~20 files)
- `tools/boss/engine/client-grpc/**/*.rs` (~7 files)
- `tools/boss/engine/core/**/*.rs` (~14 files)
- `tools/boss/engine/completion/**/*.rs` (~7 files)
- `tools/boss/engine/merge-poller/**/*.rs` (~3 files)
- `tools/boss/engine/engine-test-support/src/frontend.rs`
- `tools/boss/engine/storage-values/src/progression.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/protocol/src/{request_contract_tests.rs,wire/frontend_event_wire_tests.rs}`

Estimated size: ~100 files / ~850 changed lines

Reasoning: Delivers "move whatever flags are left after the cleanup, with no waiting period or gate" (flag group 2 of 2), split so each PR stays within 1,500 changed lines.

Scope: in-scope

Effort: medium

Dependencies: Move 1: inject joined registries and open the experiment declaration API

### Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds

Final teardown (`[teardown-after-legacy-drain]`): held at `autostart = false` by Row 2's sweep (and linked to each auto-filed legacy cleanup task) until zero `on` switches from `CLASSIFIED_LEGACY_KILL_SWITCHES` remain in `REGISTRY` and all legacy cleanup tasks are `done`. Relocates the few leftovers into `<owning-crate>/src/flags.rs`, deletes `generated_flags`, `build.rs`, `REGISTRY`, and `impl FlagQuery for &str` so string lookups no longer compile, and records `mono#5652` and `mono#5214` Bazel compile timings.

Task kind: project_task

Major deliverables:

1. Relocate any remaining `off` switch (turned `off` during its 7-day soak) and the flags that waited on an owner answer (`db_schema_floor_check`, `router_shadow`, `kiro_experiment_enrolment`) from `tools/boss/engine/feature-flags/src/flags/` into `<owning-crate>/src/flags.rs` as typed flags (`added_on` = this PR's date). The three owner-pending flags go to `engine/work-db/src/flags.rs`; switch their production and test consumers in `app`, `rpc-reporting`, `work-db` and the `core` tests to the typed values and new imports (`.name` where a name string is needed). `KIRO_EXPERIMENT_ENROLMENT_FLAG` stays a name constant in `boss-feature-flags` (Move 1), because the experiment machinery there reads it by name; the `work-db` declaration uses that constant as its `name`, so the machinery and its tests do not change. No new crate dependency or visibility entry is needed. Then confirm `src/flags/` and `src/retired/` are empty, and delete `generated_flags`, `build.rs`, `route_trial_fixture.rs`, `public_flags_test.rs`, `REGISTRY`, `EXPERIMENT_REGISTRY`, `ROUTE_TRIAL_REGISTRY`, the three legacy classification lists and `impl FlagQuery for &str` from `boss-feature-flags`
2. Tighten `flag_wiring_test` and `tools/boss/CHECKS.yaml` (`text/forbidden-pattern` rejecting `.is_enabled("...")`) so `boss-feature-flags` permanently contains only typed flag definitions, `FeatureFlagsStore`, and `CapabilityRegistry`
3. Record like-for-like before/after Bazel incremental compile timings reproducing `mono#5652` (best-case leaf flag edit) and `mono#5214` (typical multi-crate change) on the same host and cache state in the PR evidence

Likely changed files:

- `tools/boss/CHECKS.yaml`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/doing_sections.rs`
- `tools/boss/engine/app/src/app/executions.rs`
- `tools/boss/engine/app/tests/flag_wiring_test.rs`
- `tools/boss/engine/app/tests/policy_rpc/cases/feature_flags.rs`
- `tools/boss/engine/core/tests/coordinator_launch/route_shadow.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/feature-flags/BUILD.bazel`
- `tools/boss/engine/feature-flags/Cargo.toml`
- `tools/boss/engine/feature-flags/README.md`
- `tools/boss/engine/feature-flags/build.rs`
- `tools/boss/engine/feature-flags/public_flags_test.rs`
- `tools/boss/engine/feature-flags/src/expiry.rs`
- `tools/boss/engine/feature-flags/src/flags/route_trial_fixture.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/feature-flags/src/tests.rs`
- `tools/boss/engine/feature-flags/src/typed.rs`
- `tools/boss/engine/feature-flags/src/flags/{db_schema_floor_check,router_shadow,kiro_experiment_enrolment}.rs`
- `tools/boss/engine/work-db/src/{flags.rs,route_shadow.rs,route_shadow_tests.rs,schema_init.rs}`

Estimated size: ~27 files / ~1200 changed lines

Reasoning: Delivers "Target: a small, stable crate holds only the flag types and the lookup... then delete the old mechanism" and "For a real before and after, time https://github.com/spinyfin/mono/pull/5652 (best case) and https://github.com/spinyfin/mono/pull/5214 (typical)" once Row 2's automatic sweep finishes deleting the 132 `< 7d` and 2 soaking legacy switches in place.

Scope: in-scope

Effort: small

Dependencies: Move 2: relocate review experiments into engine/experiments, Move 3: relocate post-merge and routing experiments into engine/experiments, Move 4: relocate worker output and cost experiments into engine/experiments, Move 5: relocate brief and launch context experiments into engine/experiments, Move 6: relocate driver and budget experiments into engine/experiments, Move 7: relocate coordinator and worker-tier experiments into engine/experiments, Move 8: relocate the work-db and driver lasting and dark-off flags, Move 9: relocate the remaining lasting and dark-off flags

Non-blocking merge-order hints:

- First cleanup 1: remove speculative_conflict_prediction, merge_bounce_auto_review and 7 more settled flags (~1406 lines) / First cleanup 2: remove stacked_pr_auto_structuring and github_api_traffic (~1321 lines): Both touch 7 shared consumer/test files (tools/boss/engine/completion/src/handler_build.rs, tools/boss/engine/core/src/lib.rs, tools/boss/engine/core/src/merge_poller_adapters.rs, ...); later merger forward-ports both deletions cleanly.
- First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines) / First cleanup 5: remove worker_proposals, run_done_proposals_seam and 1 more settled flags (~1175 lines): Both touch 19 shared consumer/test files (tools/boss/engine/app-test-support/src/proposal_fixtures.rs, tools/boss/engine/app/src/app/spoke_installation.rs, tools/boss/engine/app/tests/proposal_lifecycle/proposals.rs, ...); later merger forward-ports both deletions cleanly.
- First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines) / First cleanup 8: remove bg_coordinator_conversation_read, bg_coordinator_dependency_removal and 9 more settled flags (~1003 lines): Both touch 5 shared consumer/test files (tools/boss/engine/app/src/app/proposals.rs, tools/boss/engine/app/tests/proposal_questions/proposals/project_plans/design_doc_read.rs, tools/boss/engine/core/src/host_adapter.rs, ...); later merger forward-ports both deletions cleanly.
- First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines) / First cleanup 16: drop the paused blocking_waits experiment and its A/B split (~650 lines): Both edit worker launch code in tools/boss/engine/execution-runner/src/runner/pane_spawn.rs and worker_spawn.rs; later merger keeps both deletions.
- First cleanup 10: remove bedrock_adaptive_concurrency, bedrock_throttle_telemetry and 7 more settled flags (~872 lines) / First cleanup 17: remove conflict_resolution_deferral and candidate_tasks, and start the gatekeeper_pickup_deadlines soak (~940 lines): Both edit tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs; later merger keeps both deletions.
- Move 2: relocate review experiments into engine/experiments / Move 4: relocate worker output and cost experiments into engine/experiments: Both edit 4 shared call-site files (tools/boss/engine/execution-runner/src/runner/worker_spawn.rs, tools/boss/engine/execution-runner/src/runner/worker_spawn/application.rs, ...); later merger keeps both relocations.
- Move 2: relocate review experiments into engine/experiments / Move 6: relocate driver and budget experiments into engine/experiments: Both edit 5 shared call-site files (tools/boss/engine/core/src/unpark_reconcile/tests.rs, tools/boss/engine/execution-runner/src/runner/worker_spawn.rs, ...); later merger keeps both relocations.
- Move 3: relocate post-merge and routing experiments into engine/experiments / Move 6: relocate driver and budget experiments into engine/experiments: Both edit 6 shared call-site files (tools/boss/engine/completion/src/tests/delta_rereview.rs, tools/boss/engine/core/src/merge_poller_adapters.rs, ...); later merger keeps both relocations.
- Move 4: relocate worker output and cost experiments into engine/experiments / Move 5: relocate brief and launch context experiments into engine/experiments: Both edit 4 shared call-site files (tools/boss/engine/execution-runner/src/runner/experiment_arms.rs, tools/boss/engine/execution-runner/src/runner/pane_spawn/launch_options_tests.rs, ...); later merger keeps both relocations.
- Move 4: relocate worker output and cost experiments into engine/experiments / Move 6: relocate driver and budget experiments into engine/experiments: Both edit 6 shared call-site files (tools/boss/engine/core/src/runner/pane_spawn/pane_spawn_tests.rs, tools/boss/engine/execution-runner/src/runner/experiment_arms.rs, ...); later merger keeps both relocations.
- Move 4: relocate worker output and cost experiments into engine/experiments / Move 7: relocate coordinator and worker-tier experiments into engine/experiments: Both edit 5 shared call-site files (tools/boss/engine/execution-runner/src/runner/experiment_arms.rs, tools/boss/engine/execution-runner/src/runner/pane_spawn.rs, ...); later merger keeps both relocations.
- Move 6: relocate driver and budget experiments into engine/experiments / Move 7: relocate coordinator and worker-tier experiments into engine/experiments: Both edit 5 shared call-site files (tools/boss/engine/app/tests/coordinator_conversation/coordinator_reset/size_rotation.rs, tools/boss/engine/execution-runner/src/runner/experiment_arms.rs, ...); later merger keeps both relocations.
- Move 8: relocate the work-db and driver lasting and dark-off flags / Move 9: relocate the remaining lasting and dark-off flags: Both edit the joined registry and shared consumers (tools/boss/engine/app/src/flags.rs, tools/boss/engine/app/src/app.rs, tools/boss/engine/app/src/app/engine_meta.rs, ...); later merger keeps both relocations.
