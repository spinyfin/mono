# Feature flags: classify, expire and clean up

- **Date:** 2026-12-29 (owner decisions on the open flags added 2026-12-30)
- **Status:** Proposed design
- **Related PRs:** `mono#5148`, `mono#5214`, `mono#5278`, `mono#5280`, `mono#5652`

Runtime kill switches currently accumulate in Boss with no exit rule, keeping dead fallback branches and duplicate tests alive across 1.90M lines of Rust. This design gives every flag a compile-time kind in its owning crate, expires kill switches after 7 continuous days on using Boss's existing `feature-flags-state.toml` timestamps, removes the 154 settled switches and one dropped experiment now, and relocates the non-expiring survivors out of `boss-feature-flags`. When complete, lasting options and experiments stay protected while temporary kill switches retire automatically in small batched pull requests.

**TL;DR:** Every flag is typed as `LastingOption`, `KillSwitch`, `ExperimentFlag`, or `RouteTrialFlag` in its owning crate (`flags.is_enabled(&SOME_FLAG)`). A `KillSwitch` expires once `feature-flags-state.toml` shows it continuously `on` for **7 days** (never expiring `LastingOption`s or experiments), and a 6-hour engine sweep (`AUTO_FLAG_CLEANUP`, on by default) files batched removal PRs — including deleting the 104 `< 7d` legacy switches in place without moving them first.

## Scope vs. the ask

1. **What was asked** — Goal: _"Every flag is either a lasting option or a kill switch that expires and is removed automatically, for new and existing flags, and the current backlog of settled flags is gone."_ Direction update (2026-12-29): _"One rule: a kill switch that has been on for 7 days straight is expired (threshold set by the owner). This applies to kill switches only; lasting options and experiments are never expired by it. The engine applies the rule, because it owns the recorded times. It files removal tasks in batches, with the flag names and their time on written into the brief, so no worker or CI job has to read the owner's installation. The first cleanup removes the kill switches already past 7 days, in a few batches... Moves: move whatever flags are left after the cleanup, with no waiting period or gate. Do not move a switch that is already due for removal. Lasting options must be protected before anything is removed automatically."_ Binding constraints: _"Keep the plan to the fewest PRs that deliver this"_, and Forbidden: _"Removing a flag by keeping both paths, or leaving the losing path unused"_, _"Removing a lasting option because its value has not changed"_, and _"Changing current behaviour on the owner's installation as a side effect of cleanup. Where the live value differs from the default, the live value wins unless the owner says otherwise."_ Owner decisions on the eight flags this design had left open (review comments on `mono#5700`, 2026-12-30): `conflict_resolution_deferral`: _"Remove as permanently on."_ `review_quota_hold`: _"turn it back on"_ `editorial_controls`: _"Keep as a LastingOption - I haven't had the chance to evaluate this, and don't currently need it, but would need it in e.g. a work environment."_ `worker_rpc_tier`: _"Could we classify this as an experiment? I feel like it's the right thing to do, but didn't have the bandwidth yet to deal with what problems might be caused by it."_ `codex_sandbox_enforced`: _"Same as prior item - this is probably an experiment."_ `gatekeeper_pickup_deadlines`: _"we should soak."_ `candidate_tasks`: _"Remove as permanently off."_ `blocking_waits`: _"remove the flag."_

2. **What this design solves** — Gives every new and existing flag a compile-time kind in its owning crate, removes all 149 already-expired `>= 7d` kill switches, 5 `off` switches, the `blocking_waits` experiment and 14 orphan files in First Cleanup, leaves the 104 `< 7d` switches and the 2 switches the owner wants soaked in `feature-flags/src/flags/` for the 7-day automatic sweep to delete in place, moves only the remaining experiments and 20 non-expiring subsystem flags, and then deletes the legacy central mechanism.

3. **Scope changes** —
   - **Decision S1 (Approve 22 project-plan PRs + ~11–13 automatic cleanup PRs = ~33–35 PRs total):** The ask calls for removing the switches already past 7 days _"in a few batches"_, whereas First Cleanup here is **17 batches**. Why 17 instead of 3–4: the 154 switches, the `blocking_waits` experiment and 14 orphan files delete 169 files in `tools/boss/engine/feature-flags/src/flags/` and edit ~285 distinct production and test files in batches 1–15 plus up to ~55 in batches 16–17 (~600 per-batch file touches once shared files such as `app.rs`, `pane_spawn.rs`, and `work-db` modules appear in more than one batch, and ~16,859 changed lines). Under `planner-validation`'s enforced `<= 40` listed-file (`PR_FILE_TARGET`, counting deleted flag files) and `<= 1,500` changed-line limits (`tools/boss/engine/planner-validation/src/footprint.rs:8-10`), 3–4 batches would exceed both caps (~150 files and ~4,200 lines per PR); overlap-packing produces 15 batches for the flags that were settled before the owner's 2026-12-30 decisions (batches 1–2 line-capped at ~1,448–1,450 lines; batches 3–15 file-capped at 34–40 files). Those 15 have no room left, and the three removals the owner then decided (`blocking_waits`, `conflict_resolution_deferral`, `candidate_tasks`) touch ~57 files together, so they take batches 16 and 17. Because the 104 `< 7d` switches are left in place for Row 2's sweep rather than moved, and the decisions leave 20 lasting and dark-`off` flags to relocate instead of 26, the Move stage shrinks to **2 PRs** (`1` for experiments + `1` for those 20 flags, with no hold or gate). Together with **2** foundation/sweep PRs and **1** final teardown PR, the project plan is **22 PRs** (one more than before the decisions), plus **~11–13 automatic cleanup PRs** (8–10 switches/PR over ~6–12 days) as the 104 `< 7d` switches and the 2 soaking switches expire (**~33–35 PRs total**, retiring 262 of 316 engine flags [83%]).

4. **Not delivered** — Unattended auto-merging of flag-removal PRs: the engine files batched removal tasks automatically, and the repo owner still reviews and merges each PR. Turning on `worker_rpc_tier` or `codex_sandbox_enforced`: both stay `off` as experiments, and fixing whatever stands in their way is separate work. Turning `review_quota_hold` back on: it is `off` because of a saved setting on the owner's installation, so no PR can do it (see "Owner decisions on the open flags" in Section 6).

## Goals

- Require a compile-time kind on every flag declaration so lasting options, experiments, route trials, and temporary kill switches cannot be confused.
- Retire kill switches automatically once continuously `on` for 7 days on the owner's installation, reusing Boss's existing `feature-flags-state.toml` timestamps and `flag_cleanup` task flow, while guaranteeing lasting options and experiments are never queued for removal.
- Remove the 154 settled switches, the `blocking_waits` experiment and 14 orphan files in First Cleanup, let the automatic sweep drain the 104 `< 7d` switches and 2 soaking switches in place without moving them, move only the experiments and 20 non-expiring subsystem flags into owning crates, and delete the central `src/flags/` codegen mechanism.

### Goal metrics

- **Legacy central flag files:** `0` files in `tools/boss/engine/feature-flags/src/flags/` and `src/retired/` (today: `316` + `26` files).
- **Runtime string flag lookups:** `0` production `is_enabled("...")` string lookups (today: `~880` across `tools/boss`).
- **Initial backlog removed:** `156` settled flags (`149` `on >= 7d` + `5` `off` + `2` `blocking_waits` experiment entries) and `14` orphan files deleted in First Cleanup (~16,859 changed lines; today: `0` removed).
- **Ongoing automatic retirement:** 6-hour sweep (`AUTO_FLAG_CLEANUP`, **on by default**) batching expired `>= 7d`-on kill switches (`<= 10` switches/PR, max `1` open auto-cleanup task) with `0` lasting options or experiments eligible (today: manual single-flag cleanup only).

## Non-goals

- Branch-execution use counting, separate routine vs. rare switch thresholds, or holds on the Move PRs (superseded by the 7-day-on rule).
- Changing experiment arm assignment, lane priority, or historical readout retention (`RetiredExperiment` records remain intact).
- Moving the two macOS app-local `UserDefaults` lasting options (`boss.uiStalls.monitoring` and `boss.engine.lockRecovery`) into Rust.

## Alternatives considered

1. **Branch-execution use counting with separate routine (14d) and rare (21d) thresholds.** Rejected: proving that each guarded branch executed requires invasive instrumentation across `WorkDb`, background sweeps, worker hooks, and a new Mac-app RPC, plus a multi-week hold before moving surviving flags. Boss already persists `enabled` and `state_since_epoch_s` in `feature-flags-state.toml`, and 7 continuous days `on` gives sufficient soak time without cross-cutting telemetry.
2. **Keep all flag declarations centralized in `boss-feature-flags` and only add a `kind` field.** Rejected: `boss-feature-flags` sits below nearly half of all workspace compile units, encourages string-key lookups far from the code a flag controls, and was explicitly rejected by the owner's 2026-12-28 decision to colocate typed flags with their owning crates.
3. **Move the 104 `< 7d` kill switches (or all 316 flags) into owning crates before they expire.** Rejected: all 104 `< 7d` switches reach 7 days within a week and would be moved across 2 extra PRs (~4,100 wasted lines) only to be deleted days later, violating _"Do not move a switch that is already due for removal"_. Leaving those 104 switches in `feature-flags/src/flags/` lets Row 2's sweep delete them in place while Moves 1–2 relocate only the experiments and 20 non-expiring flags immediately.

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

- **Lookup and coexistence during migration:** Each crate declares its flags in `<crate>/src/flags.rs` via `declare_flags!`, which emits typed `pub const` values and `pub const FLAGS: &[FlagEntry]`. `FeatureFlagsStore::is_enabled(&self, flag: impl FlagQuery) -> bool` takes a sealed `FlagQuery` trait implemented in Row 1 for `&'static T where T: TypedFlag` **and** temporarily for `&str`, so new and migrated callers write `flags.is_enabled(&SOME_FLAG)` while all ~880 existing `flags.is_enabled("legacy_name")` call sites keep compiling untouched until Row 22 deletes `impl FlagQuery for &str` (making string lookups a hard compile error). Changing a flag's kind (for example promoting a `KillSwitch` to a `LastingOption`) is a reviewed one-file edit in `<crate>/src/flags.rs` replacing `added_on` with a `keep_reason` (or retiring an `ExperimentFlag` into `RETIRED_EXPERIMENTS`).
- **Crate destinations and joined registry:** Only the 20 non-expiring subsystem flags (`16` engine `LastingOption`s excluding `token_experiments`, and `4` dark-launched `off` switches) move into `<owning-crate>/src/flags.rs` in Move 2 (`engine/work-db` 6, `engine/app` 5, `engine/driver` 3, `engine/execution-runner` 2, `engine/client-grpc` 1, `engine/core` 1, `engine/merge-poller` 1, `engine/storage-values` 1 — verified acyclic against workspace `Cargo.toml` dependencies), while the 104 `< 7d` switches and the 2 soaking switches (`review_quota_hold`, `gatekeeper_pickup_deadlines`) remain in `feature-flags/src/flags/` until deleted in place by Row 2's sweep. Cross-crate experiments (now including `worker_rpc_tier` and `codex_sandbox_enforced`), `token_experiments`, `bedrock_opencode_trial_5pct`, and the 27 `RetiredExperiment` records (today's 26 plus `blocking_waits`) move in Move 1 into `tools/boss/engine/experiments` (stubbed in Row 1 so new or newly retired experiments have an immediate home once `feature-flags/src/flags/` is frozen). `tools/boss/engine/app/src/flags.rs` joins every crate's `FLAGS` slice into `ENGINE_FLAGS` (plus `ENGINE_EXPERIMENTS` and `ENGINE_ROUTE_TRIALS`) and injects them into `FeatureFlagsStore::with_registries`, `core`, `execution-runner`, `rpc-reporting`, and `work-db` (`Arc<FeatureFlagsStore>`).
- **Saved settings and wiring tests:** `feature-flags.toml` (`name = bool`) and `feature-flags-state.toml` (`enabled`, `since_epoch_secs`, `exact`) keep their exact TOML schemas. `flag_wiring_test` (Row 1) fails on any `declare_flags!` block missing from `ENGINE_FLAGS`, any duplicate flag name, any placeholder `keep_reason`, or any saved-settings round-trip regression.
- **Four-stage rollout and build benchmark:** (1) Land typed flags (`FlagQuery`), `flag_wiring_test`, the `CHECKS.yaml` freeze on new files in `feature-flags/src/flags/`, the 7-day `BOSS_COORDINATOR.md` rule, and the 7-day automatic sweep (`Rows 1–2`); (2) remove all 154 settled switches, the `blocking_waits` experiment and 14 orphan files, and turn `gatekeeper_pickup_deadlines` on to soak (`Rows 3–19`); (3) immediately move the experiments and 20 non-expiring subsystem flags in 2 mechanical PRs with no waiting gate while Row 2's sweep deletes the 104 `< 7d` switches in place (`Rows 20–21`); (4) once Row 2's sweep has drained the legacy `< 7d` and soaking switches, relocate any few `off` or pre-freeze leftovers, delete `generated_flags`, `build.rs`, `REGISTRY`, and `impl FlagQuery for &str`, and record like-for-like incremental Bazel build timings reproducing `mono#5652` and `mono#5214` (`Row 22`).

### 2. Expiry rule for kill switches: 7 days continuously on

A flag is expired if and only if:

1. It is either a typed `FlagKindTag::KillSwitch` (from `declare_flags!`) or a legacy `src/flags/*.rs` entry listed in `CLASSIFIED_LEGACY_KILL_SWITCHES` (the exact 110 surviving legacy `KillSwitch`es from this design's table: 104 `< 7d`, 4 dark-launched `off`, and the 2 the owner wants soaked), and its name is **not** in `PROTECTED_NON_KILL_SWITCH_FLAGS` (which enumerates every `LastingOption`, `ExperimentFlag`, and `RouteTrialFlag`). Requiring legacy membership in `CLASSIFIED_LEGACY_KILL_SWITCHES` guarantees that no lasting option, experiment, or unclassified legacy flag merged just before Row 1's freeze can ever be auto-removed before Row 22 deletes both legacy lists.
2. `FeatureFlagsStore` reports `enabled == true` and `state_since_epoch_s.is_some_and(|since| now_epoch_s - since >= 7 * 86_400)` from `feature-flags-state.toml` (the same fields exposed by `bossctl flags list --json`).

A record with `state_since_exact == false` means the engine first observed the flag already `on` at `since_epoch_secs` ("on for at least this long"), which is a safe lower bound for a `>= 7d` threshold. Flipping a switch `off` writes a new `enabled: false` timestamp, so flipping it back `on` starts a fresh 7-day clock from zero. Switches that are `off` are never auto-removed; instead, `bossctl flags list` appends a short `disabled kill switches:` summary naming every `KillSwitch` currently `off` and how long it has been `off`, matching the debug pane's off-state filter so the owner can decide whether to fix or delete them.

### 3. Automatic batched cleanup and enforcement

- **6-hour engine sweep and final-teardown drain gating:** Controlled by `AUTO_FLAG_CLEANUP: LastingOption` (**default `true`**). Every 6 hours (and 60s after engine boot), the engine queries `store.expired_kill_switches(now)` and checks `WorkDb` for any active (`todo`, `in_progress`, `in_review`, `blocked`) automatic flag-cleanup task. While one is active (`MAX_ACTIVE_AUTO_FLAG_CLEANUPS = 1`), the sweep waits so slow merges never pile up competing cleanup PRs. When none is active, it groups up to **10** expired switches (preferring switches sharing the same crate and capping each batch at `<= 35` estimated non-deleted files) into one chore via `WorkDb::flag_cleanup_tasks_batch` (`created_via = "feature-flag-cleanup:<sorted_comma_names>"` in an `IMMEDIATE` transaction that also skips any flag already claimed by a manual single-flag UI cleanup). Only the final teardown task (`Row 22`, tagged `[teardown-after-legacy-drain]`) waits for the 104 `< 7d` legacy switches and the 2 soaking switches to drain: Row 2 stamps `autostart = false` on `[teardown-after-legacy-drain]` once at task creation/release (never re-stamping once released or started by a human), links each auto-filed legacy cleanup task as a `work_dependencies` prerequisite of it, and flips `autostart = true` once zero `on` switches from `CLASSIFIED_LEGACY_KILL_SWITCHES` remain in `REGISTRY` and all legacy cleanup tasks are `done`. Any 1–3 switches turned `off` during soak (or merged just before Row 1's freeze) are relocated into `<owning-crate>/src/flags.rs` by Row 22 before deleting `generated_flags`.
- **Self-contained worker briefs:** Reusing `engine/app/src/app/flag_cleanup.rs`, the engine writes each expired flag's name, registration path, description, live state (`ON`), and recorded days-on (`on for Nd` / `on since at least YYYY-MM-DD`) directly into the chore brief. Neither workers nor CI ever read `~/Library/Application Support/Boss/`. Where a switch's live state (`ON` for `>= 7d`) differs from a `default_enabled: false` code default, the live `ON` state wins and the `OFF` fallback is deleted.
- **Enforcement without blocking unrelated PRs:**
  1. `tools/boss/CHECKS.yaml` adds `file/forbidden-path` (`when: [added, renamed]`) on `engine/feature-flags/src/flags/**`, rejecting new legacy flag files at push time while allowing edits and deletions of existing files.
  2. `flag_wiring_test` rejects `.is_enabled("<name>")` string literals for any flag name not in the remaining legacy `src/flags/*.rs` set (until Row 22 deletes `impl FlagQuery for &str` outright), so unrelated PRs editing lines near legacy lookups never fail.
  3. Overdue backstop: `bossctl flags list` highlights any `KillSwitch` continuously `on` for `> 21 days` that is not already claimed by an open `flag_cleanup` task, and `.buildkite/pipeline-integrity.yml` (`mono-integrity`, scheduled on `main` and never run on PRs) runs `bazel test //tools/boss/engine/app:overdue_kill_switches_integrity_test` (`tags = ["manual"]`), which fails if any `default_enabled: true` `KillSwitch` remains in git more than **45 days** after `added_on`, with no exemptions (`review_quota_hold` and `gatekeeper_pickup_deadlines` count from 2026-12-30, when the owner asked for them to be on, and the 11–13 sequential automatic PRs for the 104 `< 7d` switches have ~38+ days of margin).

### 4. Replacement kill-switch rule in `BOSS_COORDINATOR.md`

Row 1 replaces `## Kill switches` in `BOSS_COORDINATOR.md` verbatim with:

> ## Kill switches
>
> - **Potentially breaking runtime behaviour changes ship behind a typed `KillSwitch` (`declare_flags!` in `<owning-crate>/src/flags.rs`), and retire automatically after 7 days continuously on.** Require a `KillSwitch` (default `true`, read via `flags.is_enabled(&SOME_FLAG)`) on any change that could break or degrade Boss at runtime and needs an immediate no-rebuild off switch: blocking, gating, rerouting or refusing work; quota, budget or admission enforcement; routing changes; new or changed external service calls (GitHub, providers, polling, sweeps, watchers and their rates); new periodic background activity; and changes to merge, review, CI or dispatch control flow. Default `false` only when the brief explicitly asks for a dark launch; use `ExperimentFlag` / `RouteTrialFlag` for A/B evaluations, and `LastingOption` (with an owner-facing `keep_reason`) only for permanent optional capabilities or emergency traffic stops meant to stay indefinitely.
> - **Exit condition (7 days on):** Once a `KillSwitch` has been continuously `on` for 7 days in `feature-flags-state.toml`, the engine's automatic cleanup sweep files a batched removal chore that deletes the flag, the `off` fallback branch, and `off`-branch tests (where the live value differs from the code default, the live value wins). Never remove a flag by leaving dead branches behind. A `KillSwitch` turned `off` resets its clock and appears under `disabled kill switches` in `bossctl flags list` so it is fixed or removed as `off`, not left dormant.
> - **Changes that do NOT need a kill switch:** Documentation, comments, and test-only changes; purely mechanical refactors, file moves, and crate extractions with no behaviour change; narrow bug fixes restoring an already-documented contract without adding new gating, external traffic, or background loops; and additive read-only UI/CLI display fields that do not alter dispatch, merge, review, or CI decisions.

### 5. First cleanup estimate and batch ordering

Measured historical single-flag removals on `main` (`mono#5278`: `6` files, `+13/-62` = `75` changed lines [`38` prod, `29` test, `4` doc]; `mono#5148`: `5` files, `+8/-74` = `82` changed lines [`78` prod, `4` test]; `mono#5280`: `12` files, `+185/-324` = `509` changed lines [`275` prod, `188` test, `46` doc]) match a per-call-site audit across all **149** `>= 7d`-on kill switches (`remove as on`), **5** `off` switches (`remove as off`), the `blocking_waits` experiment (`drop`), and **14** zero-`SPEC` orphan retired-experiment files in `src/flags/`: **~16,859 changed lines (~10,559 production, ~6,300 test)** across **17** parallelizable batches. Batches 1–15 are ordered strictly by lines removed per PR; batches 16–17 carry the removals the owner decided on 2026-12-30 and are numbered last so the earlier batches keep their numbers:

|     Batch | Removed files (`src/flags/*.rs`)                                                                                              | Est. files | Est. prod lines | Est. test lines | Est. total lines |
| --------: | :---------------------------------------------------------------------------------------------------------------------------- | ---------: | --------------: | --------------: | ---------------: |
|         1 | 9 (`stacked_pr_auto_structuring`, `github_api_traffic`, `ci_as_build` +6 more)                                                |        ~18 |            ~830 |            ~620 |            ~1450 |
|         2 | 11 (`speculative_conflict_prediction`, `merge_bounce_auto_review`, `merge_intent_compare_renames` +8 more)                    |        ~23 |            ~800 |            ~648 |            ~1448 |
|         3 | 13 (`attentions_questions_backstop`, `bedrock_opencode_acp`, `bg_cross_product_creation` +10 more)                            |        ~40 |            ~906 |            ~477 |            ~1383 |
|         4 | 11 (`automation_outcome_proposals_seam`, `claude_noninteractive_workers`, `design_plan_completion_gate` +8 more)              |        ~40 |            ~787 |            ~418 |            ~1205 |
|         5 | 3 (`worker_proposals`, `run_done_proposals_seam`, `pr_created_proposals_seam`)                                                |        ~40 |            ~328 |            ~847 |            ~1175 |
|         6 | 15 (`bg_coordinator_infra_ci_rerun`, `bg_coordinator_pr_binding`, `bg_coordinator_resume_answers` +12 more)                   |        ~40 |            ~922 |            ~165 |            ~1087 |
|         7 | 16 (`agy_helium_default`, `bedrock_usage_capture`, `cost_review_attribution` +13 more)                                        |        ~40 |            ~803 |            ~264 |            ~1067 |
|         8 | 11 (`bg_coordinator_conversation_read`, `bg_coordinator_dependency_removal`, `bg_coordinator_followup_triage` +8 more)        |        ~40 |            ~717 |            ~286 |            ~1003 |
|         9 | 13 (`codex_child_launch_mode`, `codex_coordinator_inline_handoff_write`, `coordinator_attach_during_history_import` +10 more) |        ~40 |            ~809 |            ~187 |             ~996 |
|        10 | 10 (`bedrock_adaptive_concurrency`, `bedrock_throttle_telemetry`, `declared_incomplete_decisions` +7 more)                    |        ~40 |            ~622 |            ~253 |             ~875 |
|        11 | 10 (`agy_overflow_output_reads`, `ci_fix_main_red_wait`, `completion_respects_declared_wait` +7 more)                         |        ~39 |            ~480 |            ~385 |             ~865 |
|        12 | 13 (`agent_bazel_config`, `bg_coordinator_ci_verbs`, `ci_classifier_early_failure_lines` +10 more)                            |        ~39 |            ~535 |            ~253 |             ~788 |
|        13 | 11 (`append_fix_commits`, `auto_apply_effort_escalation`, `conflict_divergence_repair` +8 more)                               |        ~38 |            ~459 |            ~231 |             ~690 |
|        14 | 14 (`claude_quota_phased_probe`, `driver_traffic_levels`, `experiment_completed_run_verdict` +11 more)                        |        ~39 |            ~533 |            ~143 |             ~676 |
|        15 | 6 (`ci_fix_failing_test_lines`, `conflict_ladder_mechanical_rebase`, `declared_wait_resume` +3 more)                          |        ~34 |            ~418 |            ~143 |             ~561 |
|        16 | 1 (`blocking_waits` with its `blocking_waits_ab_split` companion)                                                             |        ~29 |            ~250 |            ~400 |             ~650 |
|        17 | 2 (`conflict_resolution_deferral`, `candidate_tasks`; also turns `gatekeeper_pickup_deadlines` on)                            |        ~30 |            ~360 |            ~580 |             ~940 |
| **Total** | **169 files** (`149` on + `5` off + `1` experiment + `14` orphan)                                                             |          — |     **~10,559** |      **~6,300** |      **~16,859** |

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

Move 1 (for `token_experiments`), Move 2 (for the 16 remaining engine options), and Row 2 (for `auto_flag_cleanup`) copy these exact `keep_reason` strings into `LastingOption`:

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
- `openrouter_opencode_acp`: _"Sole provider toggle permitting or refusing hand-pinned OpenRouter coding workers via opencode ACP."_ (Unlike `bedrock_opencode_acp` — which was only the 13-day-on harness cutover from Codex to OpenCode ACP for Bedrock, whose ongoing provider controls are `bedrock_traffic_allocation`, `bedrock_monthly_budget`, and `bedrock_concurrency_cap` — OpenRouter has no separate provider flag, so turning `openrouter_opencode_acp` off is how OpenRouter launches are disabled.)
- `progression_agents`: _"Subsystem toggle enabling autonomous progression agents on stuck non-parked work items."_
- `remote_screenshot_capture`: _"Operational toggle admitting remote fleet screenshot capture jobs and host health probes."_
- `token_experiments`: _"Master emergency stop for all A/B token experiments without altering individual experiment flags."_
- `boss.engine.lockRecovery` (macOS app-local `UserDefaults`): _"Pre-connection app-local emergency toggle in UserDefaults so lock-holder adoption and launch retries can be disabled when the engine binary itself cannot start or serve RPCs."_
- `boss.uiStalls.monitoring` (macOS app-local `UserDefaults`): _"App-local diagnostic toggle enabling main-thread heartbeat sampling and backtrace capture on demand with zero background timers while off."_

#### Owner decisions on the open flags

The owner answered all eight open flags (`9` registry entries including `blocking_waits_ab_split`) on 2026-12-30; the comments are quoted in "Scope vs. the ask". No flag is left undecided, so the sweep and the 45-day check need no "waiting for an answer" exemption list.

| Flag                                         | Decision                    | What happens                                                                   | Where             |
| :------------------------------------------- | :-------------------------- | :----------------------------------------------------------------------------- | :---------------- |
| `conflict_resolution_deferral`               | Remove as permanently `on`  | Deferral becomes the only path; live behaviour is unchanged (`on` for 14 days) | Batch 17          |
| `candidate_tasks`                            | Remove as permanently `off` | Follow-up proposals always go to attention groups, as they do today            | Batch 17          |
| `blocking_waits` + `blocking_waits_ab_split` | Remove                      | The experiment is retired as `Dropped`; workers keep today's prompt            | Batch 16          |
| `gatekeeper_pickup_deadlines`                | Turn on and soak            | Code default becomes `true`; the sweep removes the switch after 7 days `on`    | Batch 17          |
| `review_quota_hold`                          | Turn back on                | The saved `off` setting is flipped; the sweep removes the switch after 7 days  | Setting, not a PR |
| `editorial_controls`                         | Keep as `LastingOption`     | Stays `off`; never expires                                                     | Move 2            |
| `worker_rpc_tier`                            | Reclassify as an experiment | Stays `off`; never expires; kept for a later trial                             | Move 1            |
| `codex_sandbox_enforced`                     | Reclassify as an experiment | Stays `off`; never expires; kept for a later trial                             | Move 1            |

- **`conflict_resolution_deferral`:** Batch 17 deletes the `ConflictDeferralArm` choice and the resolve-on-detection branch it guards. Some callers and tests pass the `Off` arm to mean "resolve this conflict now"; those become direct calls to the resolve step, not a renamed flag.
- **`candidate_tasks`:** Only the flag and the two paths it gates go: ordinary and post-mortem follow-up intake as candidates, and the sweep that reviews those candidates. The `candidate_tasks` table, its module and its migrations stay, because deferred-scope items, the owner's candidate decisions and finding confirmation use them without this flag. Tests that reach the candidate code through follow-up proposals switch to the deferred-scope intake.
- **`blocking_waits`:** The trial was paused on 2026-12-03 and no outcome was called. Its last readout (21 treatment and 20 control families) pointed the wrong way: about 5.2M more tokens per merged family, 2h 34m longer to merge, and a merge rate 9.5 points lower (`tools/boss/docs/token-experiments-outcomes.md`). A `Dropped` record keeps past runs readable in cost reports, as it did for `ranged_reads`.
- **Soaking switches:** Both 7-day clocks start when the switch is actually turned on, not on the decision date. If one misbehaves, turning it `off` restores today's behaviour and resets its clock. `gatekeeper_pickup_deadlines` has no saved setting on the owner's installation, so the new default turns it on when Batch 17 ships. `review_quota_hold` already defaults to `true` but has a saved `off` setting that a code change cannot override, so it needs one manual step at any time: switch it on in the app's feature-flag debug pane or run `bossctl flags set review_quota_hold on`. Until then it stays `off` and the sweep leaves it alone.
- **The two new experiments:** Neither is a token-cost trial. Each is registered with no lane, no A/B split and no companion flag, so it applies to everything while on, and it is read through the same experiment state as the others, so turning `token_experiments` off also stops it. Each ends the way any experiment does, as `Adopted` or `Dropped`:
  - `worker_rpc_tier` must show that confining worker connections to the worker verb policy does not break legitimate use. Turning it on newly refuses any script or debugging session that runs a mutating command from inside a worker pane.
  - `codex_sandbox_enforced` must show that Codex workers can build this repo inside the `workspace-write` sandbox. Today they cannot: the sandbox blocks LaunchServices, so `xcode-locator` fails and so do the Bazel builds that depend on it. The trial waits for that gap to be fixed upstream.

#### Full classification table (316 engine flags on `main` + 2 macOS app-local flags)

In addition to the 318 flags below, `tools/boss/engine/feature-flags/src/flags/` contains 14 zero-`SPEC` orphan files for already-retired experiments (`batched_search`, `ci_as_build`, `claude_lean_environment_v2`, `codex_review_sol`, `delta_rereview`, `investigation_routing`, `post_merge_review_slim`, `post_merge_review_sonnet`, `ranged_reads`, `review_guide_when_ready`, `revision_gate_bar`, `supervisor_standard_tier`, `terse_worker_output`, `worker_autocompact`, deleted in First Cleanup) and 1 `#[cfg(test)]` genrule fixture (`route_trial_fixture`, deleted with the genrule in Row 22). Two flags (`ci_fix_detailed_brief` and `ci_fix_detailed_brief_ab_split`) were ended on 2026-12-28 and are marked `keep` here only so this project neither removes nor conflicts with their separate retirement tasks.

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
| `bedrock_opencode_acp`                          | `KillSwitch`     | on 13d                                | remove as on  |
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
| `ci_fix_detailed_brief`                         | `ExperimentFlag` | off (retiring separately)             | keep          |
| `ci_fix_detailed_brief_ab_split`                | `ExperimentFlag` | off (retiring separately)             | keep          |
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
| `client_api_limits`                             | `KillSwitch`     | on <7d                                | keep          |
| `client_merge_when_ready`                       | `KillSwitch`     | on <7d                                | keep          |
| `client_network_api`                            | `LastingOption`  | on <7d                                | keep          |
| `client_operator_api`                           | `KillSwitch`     | on <7d                                | keep          |
| `client_review_guide`                           | `KillSwitch`     | on <7d                                | keep          |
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
| `engine_coordinator_prompt_render`              | `KillSwitch`     | on <7d                                | keep          |
| `engine_upgrade_handoff_gate`                   | `KillSwitch`     | on 13d                                | remove as on  |
| `experiment_completed_run_verdict`              | `KillSwitch`     | on 14d                                | remove as on  |
| `experiment_readout_intervals`                  | `KillSwitch`     | on 11d                                | remove as on  |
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
| `human_answer_guards`                           | `KillSwitch`     | on <7d                                | keep          |
| `human_gate_question_guard`                     | `KillSwitch`     | on <7d                                | keep          |
| `human_prerequisite_answers`                    | `KillSwitch`     | on 12d                                | remove as on  |
| `hung_wait_probe_interrupt`                     | `KillSwitch`     | on 14d                                | remove as on  |
| `hung_wait_probe_retry_escalate`                | `KillSwitch`     | on 14d                                | remove as on  |
| `interleaved_app_frames`                        | `KillSwitch`     | on 11d                                | remove as on  |
| `interpreter_exit_action_classification`        | `KillSwitch`     | on <7d                                | keep          |
| `kiro_early_compaction`                         | `KillSwitch`     | off (def off)                         | keep          |
| `kiro_native_turn_attribution`                  | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_probe_delivery`                           | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_throttle_turn_recovery`                   | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_verified_resume`                          | `KillSwitch`     | on 14d                                | remove as on  |
| `kiro_workspace_reclamation`                    | `KillSwitch`     | on 14d                                | remove as on  |
| `light_review_agy_fallback`                     | `KillSwitch`     | on 14d                                | remove as on  |
| `local_only_driver_host_placement`              | `KillSwitch`     | on <7d                                | keep          |
| `major_deferred_scope_owner_gate`               | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_base_freshness_update`                   | `KillSwitch`     | on <7d                                | keep          |
| `merge_bounce_auto_review`                      | `KillSwitch`     | on 7d                                 | remove as on  |
| `merge_click_history`                           | `KillSwitch`     | on 7d                                 | remove as on  |
| `merge_conflict_engine_owned`                   | `KillSwitch`     | on 11d                                | remove as on  |
| `merge_flow_event_bus`                          | `KillSwitch`     | on 10d                                | remove as on  |
| `merge_flow_review_wakeup`                      | `KillSwitch`     | on 7d                                 | remove as on  |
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
| `merge_intent_scope_hold_veto`                  | `KillSwitch`     | on <7d                                | keep          |
| `merge_main_snapshot_recovery`                  | `KillSwitch`     | on 11d                                | remove as on  |
| `merge_mutation_rate_limit_guard`               | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_poller_sweep`                            | `LastingOption`  | on 14d                                | keep          |
| `merge_repair_return_to_ready`                  | `KillSwitch`     | on 13d                                | remove as on  |
| `merge_request_current_head_review`             | `KillSwitch`     | on 7d                                 | remove as on  |
| `merge_request_end_withdraws_submission`        | `KillSwitch`     | on <7d                                | keep          |
| `merge_request_state_reconciliation`            | `KillSwitch`     | on 12d                                | remove as on  |
| `merge_review_standing_request_readmission`     | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_running_repair_cards`                    | `KillSwitch`     | on <7d                                | keep          |
| `merge_transient_retry`                         | `KillSwitch`     | on 14d                                | remove as on  |
| `merge_workspace_snapshots`                     | `KillSwitch`     | on 7d                                 | remove as on  |
| `native_command_waiting`                        | `KillSwitch`     | on 9d                                 | remove as on  |
| `native_diff_moves`                             | `KillSwitch`     | on 7d                                 | remove as on  |
| `native_diff_proto_highlighting`                | `KillSwitch`     | on <7d                                | keep          |
| `native_diff_viewer`                            | `KillSwitch`     | on 9d                                 | remove as on  |
| `non_blocking_review_finding_routing`           | `KillSwitch`     | on <7d                                | keep          |
| `opencode_durable_progress_root`                | `KillSwitch`     | on <7d                                | keep          |
| `openrouter_opencode_acp`                       | `LastingOption`  | on <7d                                | keep          |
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
| `project_plan_keep_approved_entries`            | `KillSwitch`     | on 12d                                | remove as on  |
| `project_plan_merge_approval`                   | `KillSwitch`     | on <7d                                | keep          |
| `project_plan_review_delivery`                  | `KillSwitch`     | on 13d                                | remove as on  |
| `project_plan_scope_review`                     | `KillSwitch`     | on 12d                                | remove as on  |
| `project_plan_submission_gate`                  | `KillSwitch`     | on 12d                                | remove as on  |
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
| `run_budget_alarm`                              | `KillSwitch`     | on 14d                                | remove as on  |
| `run_done_proposals_seam`                       | `KillSwitch`     | on 14d                                | remove as on  |
| `run_done_stuck_run_backstop`                   | `KillSwitch`     | on 14d                                | remove as on  |
| `scoped_home_buildkite_cli`                     | `KillSwitch`     | on 11d                                | remove as on  |
| `secondary_idle_watch`                          | `KillSwitch`     | on <7d                                | keep          |
| `shell_noexec_and_literal_for`                  | `KillSwitch`     | on <7d                                | keep          |
| `single_review_pass`                            | `ExperimentFlag` | off (def off)                         | keep          |
| `single_review_pass_ab_split`                   | `ExperimentFlag` | on (split default)                    | keep          |
| `speculative_conflict_prediction`               | `KillSwitch`     | off (def off)                         | remove as off |
| `split_prerequisite_resume`                     | `KillSwitch`     | on <7d                                | keep          |
| `spoke_driver_owned_hook_refusal`               | `KillSwitch`     | on 11d                                | remove as on  |
| `stacked_pr_auto_structuring`                   | `KillSwitch`     | off (def off)                         | remove as off |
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
| `worker_pr_draft_publication`                   | `KillSwitch`     | on <7d                                | keep          |
| `worker_proposals`                              | `KillSwitch`     | on 14d                                | remove as on  |
| `worker_rpc_tier`                               | `ExperimentFlag` | off (def off)                         | keep          |
| `worker_run_lifetime`                           | `KillSwitch`     | on <7d                                | keep          |
| `worker_terminal_protocol`                      | `KillSwitch`     | on 13d                                | remove as on  |
| `zero_share_capability_fallback`                | `KillSwitch`     | on 12d                                | remove as on  |
| `zero_share_failure_streak_reset`               | `KillSwitch`     | on 14d                                | remove as on  |
| `zero_share_spawn_failure_streak_reset`         | `KillSwitch`     | on <7d                                | keep          |
| `boss.engine.lockRecovery`                      | `LastingOption`  | on (def on, app-local UserDefaults)   | keep          |
| `boss.uiStalls.monitoring`                      | `LastingOption`  | off (def off, app-local UserDefaults) | keep          |

## Risks / open questions

- **Merge conflicts across parallel First Cleanup PRs (`Rows 3–19`):** Batches are packed by consumer-file overlap, and pairs sharing `>= 5` files, or editing the same functions, carry explicit `merge_order_hints`; Row 1 also unpins `BASELINE_ORDER_HEAD` in `feature-flags/src/tests.rs` so parallel flag deletions do not collide on a shared array.
- **Switches turned `off` during their `< 7d` soak or merged just before Row 1's freeze:** Row 2's sweep only waits for `on` entries in `CLASSIFIED_LEGACY_KILL_SWITCHES` to drain; any switch flipped `off` during soak (or any unclassified file merged right before Row 1) is relocated into `<owning-crate>/src/flags.rs` by Row 22 before deleting `generated_flags`.

## Proposed implementation task breakdown

Breakdown size: 22 entries (22 in-scope, 0 deferred) — 1 foundation/gate/rule PR and 1 automatic 7-day sweep/enforcement PR, followed by 17 parallelizable First Cleanup PRs removing 149 already-past-7-days kill switches, 5 off switches, the blocking_waits experiment, and 14 orphan files (~16,859 changed lines across 169 deleted flag files under the 40-file and 1,500-line per-PR caps) and turning gatekeeper_pickup_deadlines on to soak, 2 mechanical Move PRs relocating only the 20 experiment/trial files and 20 lasting/dark-off subsystem flags with no hold or gate (leaving the 104 `< 7d` and 2 soaking switches in place for Row 2's sweep to delete), and 1 teardown PR deleting generated_flags and &str FlagQuery after the legacy sweep drains. Batches 16-17, the soak, and the new kinds for editorial_controls, worker_rpc_tier, and codex_sandbox_enforced follow the owner's 2026-12-30 decisions.

### Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

Introduce typed per-crate flag declarations (`LastingOption`, `KillSwitch`, `ExperimentFlag`, `RouteTrialFlag`), `declare_flags!`, `FeatureFlagsStore::is_enabled(impl FlagQuery)` supporting both `&SOME_FLAG` and legacy `&str`, `tools/boss/engine/experiments`, `flag_wiring_test`, the `tools/boss/CHECKS.yaml` freeze on adding files under `engine/feature-flags/src/flags/`, and the updated 7-day `BOSS_COORDINATOR.md` kill-switch rule.

Task kind: project_task

Major deliverables:

1. Add compile-time `FlagKind` (`LastingOption` with required `>= 15`-char `keep_reason`, `KillSwitch` with required `added_on: FlagDate`, `ExperimentFlag`, `RouteTrialFlag`), `declare_flags!`, sealed `FlagQuery` implemented for `&'static T where T: TypedFlag` and temporarily `&str` so `FeatureFlagsStore::is_enabled(impl FlagQuery)` compiles both typed values and existing `is_enabled("...")` calls without touching legacy callers, and the `tools/boss/engine/experiments` crate stub
2. Wire `tools/boss/engine/app/src/flags.rs` (`ENGINE_FLAGS`, `ENGINE_EXPERIMENTS`, `ENGINE_ROUTE_TRIALS`), replace `BASELINE_ORDER_HEAD` production-flag pinning in `feature-flags/src/tests.rs` and `public_flags_test.rs` with local fixtures, and add `flag_wiring_test` verifying zero unjoined `declare_flags!` slices, zero duplicate flag names, zero new non-legacy string lookups, and saved `feature-flags.toml` / `feature-flags-state.toml` compatibility
3. Add `file/forbidden-path` (`when: [added, renamed]`) on `engine/feature-flags/src/flags/**` in `tools/boss/CHECKS.yaml` so every new flag uses `declare_flags!` at once without blocking edits or deletions of existing files, and update `BOSS_COORDINATOR.md` `## Kill switches` with the 7-day-on automatic retirement rule

Likely changed files:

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

Estimated size: ~19 files / ~920 changed lines

Reasoning: Delivers "Kinds of flag, as types", "Order: the new type first, with new flags required to use it at once", "A test must catch a flag missing from the joined list and a duplicate name. Saved settings must keep working", and "The kill-switch rule itself. Propose exact replacement wording that adds the exit condition" first so the pile stops growing immediately.

Scope: in-scope

Effort: medium

Dependencies: none

### Add 7-day kill-switch cleanup sweep, lasting-option protection, and overdue integrity check

Implement the 7-day-on `KillSwitch` expiry evaluator (`PROTECTED_NON_KILL_SWITCH_FLAGS`, `CLASSIFIED_LEGACY_KILL_SWITCHES`) in `boss-feature-flags`, extend `flag_cleanup.rs` and `WorkDb` to file deduplicated batched cleanup chores from a 6-hour engine sweep (`AUTO_FLAG_CLEANUP` default `true`, max 1 active auto-cleanup) that also drains the 104 `< 7d` and 2 soaking legacy switches in place before releasing `[teardown-after-legacy-drain]`, summarize `off` and `> 21d`-on switches in `bossctl flags list`, and run `overdue_kill_switches_integrity_test` in `mono-integrity`.

Task kind: project_task

Major deliverables:

1. Add `PROTECTED_NON_KILL_SWITCH_FLAGS` (every `LastingOption`, `ExperimentFlag`, and `RouteTrialFlag`, including `editorial_controls`, `worker_rpc_tier`, and `codex_sandbox_enforced` under their new kinds), `CLASSIFIED_LEGACY_KILL_SWITCHES` (the 110 surviving legacy `KillSwitch`es: 104 `< 7d`, 4 dark-launched `off`, and `review_quota_hold` and `gatekeeper_pickup_deadlines`, which the owner wants soaked), and `FeatureFlagsStore::expired_kill_switches(now_epoch_s)` (`enabled && now - state_since_epoch_s >= 7 * 86_400`, typed `KillSwitch` or `CLASSIFIED_LEGACY_KILL_SWITCHES` only), with unit tests asserting no lasting option, experiment, route trial, `off` switch, or unclassified post-baseline legacy flag is ever queued
2. Extend `WorkDb::flag_cleanup_tasks_batch` (`created_via = "feature-flag-cleanup:<sorted_flags>"` in an `IMMEDIATE` transaction deduplicating against single-flag UI cleanups) and `engine/app/src/app/flag_cleanup.rs`, spawn a 6-hour sweep (`AUTO_FLAG_CLEANUP: LastingOption`, default `true`) filing batches of up to 10 expired switches (`<= 35` non-deleted files, `MAX_ACTIVE_AUTO_FLAG_CLEANUPS = 1`) with flag names and recorded days-on in the brief, and gate only `[teardown-after-legacy-drain]` (stamping `autostart = false` once on release and linking each legacy cleanup task until zero `on` `CLASSIFIED_LEGACY_KILL_SWITCHES` remain in `REGISTRY`)
3. Extend `bossctl flags list` with summaries of disabled (`off`) and overdue (`> 21d` continuously `on`, not in an open cleanup task) kill switches, and wire `//tools/boss/engine/app:overdue_kill_switches_integrity_test` (`tags = ["manual"]`, failing on any `default_enabled: true` `KillSwitch` `> 45d` past `added_on` with no exemptions, counting `review_quota_hold` and `gatekeeper_pickup_deadlines` from 2026-12-30, when the owner asked for them to be on) into `.buildkite/pipeline-integrity.yml` (`mono-integrity`, never blocking PRs)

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

Estimated size: ~15 files / ~860 changed lines

Reasoning: Delivers "One rule: a kill switch that has been on for 7 days straight is expired... The engine applies the rule, because it owns the recorded times. It files removal tasks in batches, with the flag names and their time on written into the brief", "Lasting options must be protected before anything is removed automatically", "Reuse the existing flag-removal flow", and "Enforcement. A check that stops the pile growing again... It must not block unrelated PRs".

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 1: remove stacked_pr_auto_structuring, github_api_traffic and 7 more settled flags (~1450 lines)

First-cleanup batch 1/17 (~1450 changed lines: ~830 production, ~620 test). Removes `ci_as_build`, `claude_lean_environment_v2`, `github_api_traffic`, `investigation_routing`, `post_merge_review_slim`, `post_merge_review_sonnet`, `ranged_reads`, `revision_gate_bar`, `stacked_pr_auto_structuring` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 1 expired `>= 7d`-on kill switch permanently ON (`github_api_traffic`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests; and remove 1 superseded `off` switch (`stacked_pr_auto_structuring`) as permanently OFF, deleting the unused feature code paths, registrations, and tests
2. Delete 7 zero-`SPEC` orphan retired-experiment stub files from `tools/boss/engine/feature-flags/src/flags/` (`ci_as_build`, `claude_lean_environment_v2`, `investigation_routing`, `post_merge_review_slim`, `post_merge_review_sonnet`, `ranged_reads`, `revision_gate_bar`) after verifying `RETIRED_EXPERIMENTS` in `src/retired/` remains intact
3. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~9 files)
- `tools/boss/engine/completion/src/handler_build.rs`
- `tools/boss/engine/core/**/*.rs` (~4 files)
- `tools/boss/engine/merge-poller/**/*.rs` (~4 files)

Estimated size: ~18 files / ~1450 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 1 of 17; 1-15 ordered by lines removed descending: ~830 production and ~620 test lines across 9 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 2: remove speculative_conflict_prediction, merge_bounce_auto_review and 9 more settled flags (~1448 lines)

First-cleanup batch 2/17 (~1448 changed lines: ~800 production, ~648 test). Removes `merge_bounce_auto_review`, `merge_intent_compare_renames`, `merge_intent_lockfile_verification`, `merge_intent_main_aware_review`, `merge_main_snapshot_recovery`, `merge_repair_return_to_ready`, `merge_workspace_snapshots`, `review_guide_conflicting_ready`, `review_guide_when_ready`, `speculative_conflict_prediction`, `worker_autocompact` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 8 expired `>= 7d`-on kill switches permanently ON (`merge_bounce_auto_review`, `merge_intent_compare_renames`, `merge_intent_lockfile_verification`, `merge_intent_main_aware_review`, `merge_main_snapshot_recovery`, `merge_repair_return_to_ready`, `merge_workspace_snapshots`, `review_guide_conflicting_ready`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests; and remove 1 superseded `off` switch (`speculative_conflict_prediction`) as permanently OFF, deleting the unused feature code paths, registrations, and tests
2. Delete 2 zero-`SPEC` orphan retired-experiment stub files from `tools/boss/engine/feature-flags/src/flags/` (`review_guide_when_ready`, `worker_autocompact`) after verifying `RETIRED_EXPERIMENTS` in `src/retired/` remains intact
3. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~11 files)
- `tools/boss/engine/completion/src/handler_build.rs`
- `tools/boss/engine/core/**/*.rs` (~7 files)
- `tools/boss/engine/merge-poller/**/*.rs` (~4 files)

Estimated size: ~23 files / ~1448 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 2 of 17; 1-15 ordered by lines removed descending: ~800 production and ~648 test lines across 11 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 3: remove attentions_questions_backstop, bedrock_opencode_acp and 11 more settled flags (~1383 lines)

First-cleanup batch 3/17 (~1383 changed lines: ~906 production, ~477 test). Removes `attentions_questions_backstop`, `bedrock_opencode_acp`, `bg_cross_product_creation`, `cross_product_dependencies`, `merge_request_current_head_review`, `merge_transient_retry`, `review_driver_recovery`, `review_skip_settlement`, `terse_worker_output`, `traffic_split_host_capability`, `unpin_automation_triage`, `usage_credit_refusal_recovery`, `zero_share_capability_fallback` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 11 expired `>= 7d`-on kill switches permanently ON (`bedrock_opencode_acp`, `bg_cross_product_creation`, `cross_product_dependencies`, `merge_request_current_head_review`, `merge_transient_retry`, `review_driver_recovery`, `review_skip_settlement`, `traffic_split_host_capability`, `unpin_automation_triage`, `usage_credit_refusal_recovery`, `zero_share_capability_fallback`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests; and remove 1 superseded `off` switch (`attentions_questions_backstop`) as permanently OFF, deleting the unused feature code paths, registrations, and tests
2. Delete 1 zero-`SPEC` orphan retired-experiment stub file from `tools/boss/engine/feature-flags/src/flags/` (`terse_worker_output`) after verifying `RETIRED_EXPERIMENTS` in `src/retired/` remains intact
3. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~13 files)
- `tools/boss/cli/tests/cli_integration/cross_product_dependencies.rs`
- `tools/boss/engine/app/**/*.rs` (~8 files)
- `tools/boss/engine/completion/**/*.rs` (~5 files)
- `tools/boss/engine/core/tests/bedrock_opencode_acp_e2e.rs`
- `tools/boss/engine/work-db/**/*.rs` (~12 files)

Estimated size: ~40 files / ~1383 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 3 of 17; 1-15 ordered by lines removed descending: ~906 production and ~477 test lines across 13 files in `feature-flags/src/flags/`).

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

### First cleanup 9: remove codex_child_launch_mode, codex_coordinator_inline_handoff_write and 11 more settled flags (~996 lines)

First-cleanup batch 9/17 (~996 changed lines: ~809 production, ~187 test). Removes `batched_search`, `codex_child_launch_mode`, `codex_coordinator_inline_handoff_write`, `coordinator_attach_during_history_import`, `coordinator_codex_routine_access`, `coordinator_persistent_history`, `coordinator_replacement_recovery`, `coordinator_threads`, `human_prerequisite_answers`, `interleaved_app_frames`, `merge_intent_board`, `merge_intent_end_reconciliation`, `post_start_streak_intentional_outcomes` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 12 expired `>= 7d`-on kill switches permanently ON (`codex_child_launch_mode`, `codex_coordinator_inline_handoff_write`, `coordinator_attach_during_history_import`, `coordinator_codex_routine_access`, `coordinator_persistent_history`, `coordinator_replacement_recovery`, `coordinator_threads`, `human_prerequisite_answers`, `interleaved_app_frames`, `merge_intent_board`, `merge_intent_end_reconciliation`, `post_start_streak_intentional_outcomes`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Delete 1 zero-`SPEC` orphan retired-experiment stub file from `tools/boss/engine/feature-flags/src/flags/` (`batched_search`) after verifying `RETIRED_EXPERIMENTS` in `src/retired/` remains intact
3. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~13 files)
- `tools/boss/app-macos/scripts/coordinator-startup-capture.py`
- `tools/boss/engine/app/**/*.rs` (~18 files)
- `tools/boss/engine/core/src/thread_lifecycle_sweep.rs`
- `tools/boss/engine/engine-test-support/src/frontend.rs`
- `tools/boss/engine/work-db/**/*.rs` (~5 files)
- `tools/boss/protocol/src/types/coordinator_threads.rs`

Estimated size: ~40 files / ~996 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 9 of 17; 1-15 ordered by lines removed descending: ~809 production and ~187 test lines across 13 files in `feature-flags/src/flags/`).

Scope: in-scope

Effort: medium

Dependencies: Add typed flag kinds, joined-list wiring test, new-flag gate, and 7-day coordinator rule

### First cleanup 10: remove bedrock_adaptive_concurrency, bedrock_throttle_telemetry and 8 more settled flags (~875 lines)

First-cleanup batch 10/17 (~875 changed lines: ~622 production, ~253 test). Removes `bedrock_adaptive_concurrency`, `bedrock_throttle_telemetry`, `codex_review_sol`, `declared_incomplete_decisions`, `driver_cli_admission`, `kiro_native_turn_attribution`, `kiro_probe_delivery`, `kiro_verified_resume`, `scoped_home_buildkite_cli`, `zero_share_failure_streak_reset` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 9 expired `>= 7d`-on kill switches permanently ON (`bedrock_adaptive_concurrency`, `bedrock_throttle_telemetry`, `declared_incomplete_decisions`, `driver_cli_admission`, `kiro_native_turn_attribution`, `kiro_probe_delivery`, `kiro_verified_resume`, `scoped_home_buildkite_cli`, `zero_share_failure_streak_reset`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Delete 1 zero-`SPEC` orphan retired-experiment stub file from `tools/boss/engine/feature-flags/src/flags/` (`codex_review_sol`) after verifying `RETIRED_EXPERIMENTS` in `src/retired/` remains intact
3. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~10 files)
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

Estimated size: ~40 files / ~875 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 10 of 17; 1-15 ordered by lines removed descending: ~622 production and ~253 test lines across 10 files in `feature-flags/src/flags/`).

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

Estimated size: ~39 files / ~788 changed lines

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

### First cleanup 14: remove claude_quota_phased_probe, driver_traffic_levels and 12 more settled flags (~676 lines)

First-cleanup batch 14/17 (~676 changed lines: ~533 production, ~143 test). Removes `claude_quota_phased_probe`, `delta_rereview`, `driver_traffic_levels`, `experiment_completed_run_verdict`, `experiment_readout_intervals`, `merge_click_history`, `merge_request_state_reconciliation`, `native_diff_moves`, `native_diff_viewer`, `pr_diff_rpc`, `pr_file_contents_rpc`, `progression_sweep_split_transaction`, `spoke_driver_owned_hook_refusal`, `supervisor_standard_tier` without leaving dead branches or changing live behaviour on the owner's installation.

Task kind: project_task

Major deliverables:

1. Make 12 expired `>= 7d`-on kill switches permanently ON (`claude_quota_phased_probe`, `driver_traffic_levels`, `experiment_completed_run_verdict`, `experiment_readout_intervals`, `merge_click_history`, `merge_request_state_reconciliation`, `native_diff_moves`, `native_diff_viewer`, `pr_diff_rpc`, `pr_file_contents_rpc`, `progression_sweep_split_transaction`, `spoke_driver_owned_hook_refusal`), deleting each flag file, all flag checks, the dead OFF fallback branches, and OFF-branch tests
2. Delete 2 zero-`SPEC` orphan retired-experiment stub files from `tools/boss/engine/feature-flags/src/flags/` (`delta_rereview`, `supervisor_standard_tier`) after verifying `RETIRED_EXPERIMENTS` in `src/retired/` remains intact
3. Update affected unit and integration tests for the permanent behaviour and verify relevant `bazel test` targets and `bin/checkleft run` pass

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~14 files)
- `tools/boss/app-macos/**/*.swift` (~12 files)
- `tools/boss/engine/app/**/*.rs` (~8 files)
- `tools/boss/engine/core/src/grok_quota_refresh.rs`
- `tools/boss/engine/core/src/progression_sweep.rs`
- `tools/boss/engine/host-execution/src/worker/driver_hooks.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`

Estimated size: ~39 files / ~676 changed lines

Reasoning: Delivers "The first cleanup removes the kill switches already past 7 days, in a few batches" and "First cleanup. Estimate production and test lines removed, measured on a sample, and order the work by lines removed per PR" (batch 14 of 17; 1-15 ordered by lines removed descending: ~533 production and ~143 test lines across 14 files in `feature-flags/src/flags/`).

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
- `tools/boss/engine/feature-flags/src/flags/ci_fix_detailed_brief.rs`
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

Estimated size: ~28 files / ~650 changed lines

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

### Move 1: relocate experiment, route-trial, and retired catalogs into engine/experiments and inject joined lists

Mechanical relocation of `token_experiments`, active experiments (including `worker_rpc_tier` and `codex_sandbox_enforced`, which the owner asked to classify as experiments and which stay `off`), `bedrock_opencode_trial_5pct`, and retired experiment records out of `boss-feature-flags` into `tools/boss/engine/experiments`, plus joined-registry injection into `app`, `core`, `execution-runner`, `rpc-reporting`, and `work-db`.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: relocate experiment and route-trial declarations from boss-feature-flags into boss-experiments and inject joined registries`

Task kind: project_task

Major deliverables:

1. Move `token_experiments` (`LastingOption` with documented `keep_reason`), all active experiment and route-trial declarations (`ExperimentFlag`, `RouteTrialFlag`), and the 27 `src/retired/*.rs` records out of `boss-feature-flags` into `tools/boss/engine/experiments`, skipping `ci_fix_detailed_brief` if already retired by its separate PR; declare `worker_rpc_tier` (currently a kill switch) and `codex_sandbox_enforced` as `ExperimentFlag`s with no lane, no A/B split and no companion flag, still `off`, and read both through experiment state so `token_experiments` stops them like any other experiment
2. Pass the joined `ENGINE_FLAGS`, `ENGINE_EXPERIMENTS`, and `ENGINE_ROUTE_TRIALS` slices from `engine/app` into `FeatureFlagsStore`, `core`, `execution-runner`, `rpc-reporting`, and `work-db` (`Arc<FeatureFlagsStore>`) so none reads static `REGISTRY` / `EXPERIMENT_REGISTRY` / `ROUTE_TRIAL_REGISTRY` globals directly
3. Verify `flag_wiring_test`, experiment arm assignment tests, and `bossctl flags list` pass with identical flag and experiment snapshots

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~20 files)
- `tools/boss/engine/feature-flags/src/retired/*.rs` (~27 files)
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/experiments/BUILD.bazel`
- `tools/boss/engine/experiments/Cargo.toml`
- `tools/boss/engine/experiments/src/lib.rs`
- `tools/boss/engine/experiments/src/active.rs`
- `tools/boss/engine/experiments/src/retired.rs`
- `tools/boss/bossctl/BUILD.bazel`
- `tools/boss/bossctl/Cargo.toml`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/engine/cost-report/BUILD.bazel`
- `tools/boss/engine/cost-report/Cargo.toml`
- `tools/boss/engine/usage-report/BUILD.bazel`
- `tools/boss/engine/usage-report/Cargo.toml`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/work-db/Cargo.toml`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/execution-runner/BUILD.bazel`
- `tools/boss/engine/execution-runner/Cargo.toml`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/rpc-reporting/BUILD.bazel`
- `tools/boss/engine/rpc-reporting/Cargo.toml`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/Cargo.toml`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/driver_availability.rs`
- `tools/boss/engine/app/**/*.rs` (~14 `worker_rpc_tier` files)
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`

Estimated size: ~89 files / ~1470 changed lines

Reasoning: Delivers "Move flags out of the central crate... Put the flag kind from point 1 in the new type from the start, so flags move once... The app, runtime, execution-runner, rpc-reporting and work-db crates appear to read the full registry directly and would need the joined list passed in" immediately after First Cleanup with no waiting period or gate.

Scope: in-scope

Effort: medium

Dependencies: Add 7-day kill-switch cleanup sweep, lasting-option protection, and overdue integrity check, First cleanup 10: remove bedrock_adaptive_concurrency, bedrock_throttle_telemetry and 8 more settled flags (~875 lines), First cleanup 11: remove agy_overflow_output_reads, ci_fix_main_red_wait and 8 more settled flags (~865 lines), First cleanup 12: remove agent_bazel_config, bg_coordinator_ci_verbs and 11 more settled flags (~788 lines), First cleanup 13: remove append_fix_commits, auto_apply_effort_escalation and 9 more settled flags (~690 lines), First cleanup 14: remove claude_quota_phased_probe, driver_traffic_levels and 12 more settled flags (~676 lines), First cleanup 15: remove ci_fix_failing_test_lines, conflict_ladder_mechanical_rebase and 4 more settled flags (~561 lines), First cleanup 16: drop the paused blocking_waits experiment and its A/B split (~650 lines), First cleanup 17: remove conflict_resolution_deferral and candidate_tasks, and start the gatekeeper_pickup_deadlines soak (~940 lines), First cleanup 1: remove stacked_pr_auto_structuring, github_api_traffic and 7 more settled flags (~1450 lines), First cleanup 2: remove speculative_conflict_prediction, merge_bounce_auto_review and 9 more settled flags (~1448 lines), First cleanup 3: remove attentions_questions_backstop, bedrock_opencode_acp and 11 more settled flags (~1383 lines), First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines), First cleanup 5: remove worker_proposals, run_done_proposals_seam and 1 more settled flags (~1175 lines), First cleanup 6: remove bg_coordinator_infra_ci_rerun, bg_coordinator_pr_binding and 13 more settled flags (~1087 lines), First cleanup 7: remove agy_helium_default, bedrock_usage_capture and 14 more settled flags (~1067 lines), First cleanup 8: remove bg_coordinator_conversation_read, bg_coordinator_dependency_removal and 9 more settled flags (~1003 lines), First cleanup 9: remove codex_child_launch_mode, codex_coordinator_inline_handoff_write and 11 more settled flags (~996 lines)

### Move 2: relocate the 20 remaining lasting and dark-off flags into their owning crates

Mechanical relocation of the 16 remaining lasting options (now including `editorial_controls`, which the owner decided to keep) and 4 dark-launched `off` switches (`agy_credit_aware`, `background_coordinator`, `bedrock_concurrency_cap`, `bedrock_monthly_budget`, `bedrock_opencode_skip_low_reasoning_effort`, `bedrock_traffic_allocation`, `ci_stall_detection`, `claude_credit_aware`, `client_network_api`, `codex_credit_aware`, `coordinator_codex_auto_review`, `coordinator_native_chat`, `driver_quota_background_sample`, `editorial_controls`, `fleet_episode_review`, `kiro_early_compaction`, `merge_poller_sweep`, `openrouter_opencode_acp`, `progression_agents`, `remote_screenshot_capture`) out of `boss-feature-flags` into `tools/boss/engine/app`, `tools/boss/engine/client-grpc`, `tools/boss/engine/core`, `tools/boss/engine/driver`, `tools/boss/engine/execution-runner`, `tools/boss/engine/merge-poller`, `tools/boss/engine/storage-values`, `tools/boss/engine/work-db`, converting all call sites to `flags.is_enabled(&SOME_FLAG)` with no waiting gate and without moving any of the 104 `< 7d` or 2 soaking kill switches.

- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move 20 lasting-option and dark-launched feature flag declarations from boss-feature-flags into their owning engine crates`

Task kind: project_task

Major deliverables:

1. Declare the 16 lasting options and 4 dark-launched `off` switches that remain (`agy_credit_aware`, `background_coordinator`, `bedrock_concurrency_cap`, `bedrock_monthly_budget`, `bedrock_opencode_skip_low_reasoning_effort`, `bedrock_traffic_allocation`, `ci_stall_detection`, `claude_credit_aware`, `client_network_api`, `codex_credit_aware`, `coordinator_codex_auto_review`, `coordinator_native_chat`, `driver_quota_background_sample`, `editorial_controls`, `fleet_episode_review`, `kiro_early_compaction`, `merge_poller_sweep`, `openrouter_opencode_acp`, `progression_agents`, `remote_screenshot_capture`) in `src/flags.rs` of `tools/boss/engine/app`, `tools/boss/engine/client-grpc`, `tools/boss/engine/core`, `tools/boss/engine/driver`, `tools/boss/engine/execution-runner`, `tools/boss/engine/merge-poller`, `tools/boss/engine/storage-values`, `tools/boss/engine/work-db` using the owner-facing `keep_reason` texts from Section 6 (leaving the 104 `< 7d` and 2 soaking kill switches in `feature-flags/src/flags/` for Row 2's sweep to delete in place) and delete these 20 files from `feature-flags/src/flags/`
2. Convert every string lookup (`is_enabled("...")`) for these flags to typed value lookups (`flags.is_enabled(&SOME_FLAG)`) and join each crate's `FLAGS` slice into `ENGINE_FLAGS` in `tools/boss/engine/app/src/flags.rs`
3. Verify `flag_wiring_test`, saved-settings loading, and affected crate `bazel test` suites pass with zero behaviour changes

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/*.rs` (~20 files)
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/src/lib.rs`
- `tools/boss/engine/client-grpc/src/flags.rs`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/core/src/flags.rs`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/driver/src/flags.rs`
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/execution-runner/src/flags.rs`
- `tools/boss/engine/execution-runner/src/lib.rs`
- `tools/boss/engine/merge-poller/src/flags.rs`
- `tools/boss/engine/merge-poller/src/lib.rs`
- `tools/boss/engine/storage-values/src/flags.rs`
- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/engine/work-db/src/flags.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/app-ios/ClientKit/Tests/BossClientIntegrationTests/LiveEngineGrpcIntegrationTests.swift`
- `tools/boss/app-macos/**/*.swift` (~6 files)
- `tools/boss/cli/tests/cli_integration/task_show_runs.rs`
- `tools/boss/engine/app/**/*.rs` (~32 files)
- `tools/boss/engine/client-grpc/**/*.rs` (~7 files)
- `tools/boss/engine/completion/**/*.rs` (~7 files)
- `tools/boss/engine/core/**/*.rs` (~14 files)
- `tools/boss/engine/driver/**/*.rs` (~4 files)
- `tools/boss/engine/engine-test-support/src/frontend.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/merge-poller/**/*.rs` (~3 files)
- `tools/boss/engine/router-fleet/tests/snapshot.rs`
- `tools/boss/engine/storage-values/src/progression.rs`
- `tools/boss/engine/work-db/**/*.rs` (~10 files)
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`

Estimated size: ~127 files / ~1200 changed lines

Reasoning: Delivers "Moves: move whatever flags are left after the cleanup, with no waiting period or gate. Do not move a switch that is already due for removal" and "Each flag is a typed value declared next to the code that uses it and passed to the lookup (`flags.is_enabled(&SOME_FLAG)`), never a string" (move batch 2 of 2, moving only non-expiring flags immediately without touching the 104 `< 7d` or 2 soaking switches).

Scope: in-scope

Effort: medium

Dependencies: Move 1: relocate experiment, route-trial, and retired catalogs into engine/experiments and inject joined lists

### Delete legacy generated_flags mechanism and &str FlagQuery after sweep drain, and time builds

Final teardown (`[teardown-after-legacy-drain]`): held at `autostart = false` by Row 2's sweep (and linked to each auto-filed legacy cleanup task) until zero `on` switches from `CLASSIFIED_LEGACY_KILL_SWITCHES` remain in `REGISTRY` and all legacy cleanup tasks are `done`. Relocates any few `off` or pre-freeze leftovers into `<owning-crate>/src/flags.rs`, deletes `generated_flags`, `build.rs`, `REGISTRY`, and `impl FlagQuery for &str` so string lookups no longer compile, and records `mono#5652` and `mono#5214` Bazel compile timings.

Task kind: project_task

Major deliverables:

1. Relocate any remaining `off` switch (turned `off` during its 7-day soak) or unclassified pre-Row-1 leftover in `tools/boss/engine/feature-flags/src/flags/` into `<owning-crate>/src/flags.rs` as a typed flag, confirm `src/flags/` and `src/retired/` are empty, and delete `generated_flags`, `build.rs`, `route_trial_fixture.rs`, `public_flags_test.rs`, `REGISTRY`, `EXPERIMENT_REGISTRY`, `ROUTE_TRIAL_REGISTRY`, `CLASSIFIED_LEGACY_KILL_SWITCHES`, the legacy string fallback in `PROTECTED_NON_KILL_SWITCH_FLAGS`, and `impl FlagQuery for &str` from `boss-feature-flags`
2. Tighten `flag_wiring_test` and `tools/boss/CHECKS.yaml` (`text/forbidden-pattern` rejecting `.is_enabled("...")`) so `boss-feature-flags` permanently contains only typed flag definitions, `FeatureFlagsStore`, and `CapabilityRegistry`
3. Record like-for-like before/after Bazel incremental compile timings reproducing `mono#5652` (best-case leaf flag edit) and `mono#5214` (typical multi-crate change) on the same host and cache state in the PR evidence

Likely changed files:

- `tools/boss/CHECKS.yaml`
- `tools/boss/bossctl/src/flags.rs`
- `tools/boss/engine/app/src/flags.rs`
- `tools/boss/engine/app/tests/flag_wiring_test.rs`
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

Estimated size: ~14 files / ~860 changed lines

Reasoning: Delivers "Target: a small, stable crate holds only the flag types and the lookup... then delete the old mechanism" and "For a real before and after, time https://github.com/spinyfin/mono/pull/5652 (best case) and https://github.com/spinyfin/mono/pull/5214 (typical)" once Row 2's automatic sweep finishes deleting the 104 `< 7d` and 2 soaking legacy switches in place.

Scope: in-scope

Effort: small

Dependencies: Move 2: relocate the 20 remaining lasting and dark-off flags into their owning crates

Non-blocking merge-order hints:

- First cleanup 1: remove stacked_pr_auto_structuring, github_api_traffic and 7 more settled flags (~1450 lines) / First cleanup 2: remove speculative_conflict_prediction, merge_bounce_auto_review and 9 more settled flags (~1448 lines): Both touch 7 shared consumer/test files (tools/boss/engine/completion/src/handler_build.rs, tools/boss/engine/core/src/lib.rs, tools/boss/engine/core/src/merge_poller_adapters.rs, ...); later merger forward-ports both deletions cleanly.
- First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines) / First cleanup 5: remove worker_proposals, run_done_proposals_seam and 1 more settled flags (~1175 lines): Both touch 19 shared consumer/test files (tools/boss/engine/app-test-support/src/proposal_fixtures.rs, tools/boss/engine/app/src/app/spoke_installation.rs, tools/boss/engine/app/tests/proposal_lifecycle/proposals.rs, ...); later merger forward-ports both deletions cleanly.
- First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines) / First cleanup 8: remove bg_coordinator_conversation_read, bg_coordinator_dependency_removal and 9 more settled flags (~1003 lines): Both touch 5 shared consumer/test files (tools/boss/engine/app/src/app/proposals.rs, tools/boss/engine/app/tests/proposal_questions/proposals/project_plans/design_doc_read.rs, tools/boss/engine/core/src/host_adapter.rs, ...); later merger forward-ports both deletions cleanly.
- First cleanup 4: remove automation_outcome_proposals_seam, claude_noninteractive_workers and 9 more settled flags (~1205 lines) / First cleanup 16: drop the paused blocking_waits experiment and its A/B split (~650 lines): Both edit worker launch code in tools/boss/engine/execution-runner/src/runner/pane_spawn.rs and worker_spawn.rs; later merger keeps both deletions.
- First cleanup 10: remove bedrock_adaptive_concurrency, bedrock_throttle_telemetry and 8 more settled flags (~875 lines) / First cleanup 17: remove conflict_resolution_deferral and candidate_tasks, and start the gatekeeper_pickup_deadlines soak (~940 lines): Both edit tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs; later merger keeps both deletions.
