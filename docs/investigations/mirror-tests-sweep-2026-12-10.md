# Mirror tests in spinyfin/mono: a repo-wide sweep

- **Date:** 2026-12-10.
- **Kind:** investigation. This is an inventory; no test or production code is changed here.
- **Revision:** swept at `main` `459b28049915`. Citations are for `main` `25a14353a9ec`, three commits later, after re-checking the four cited files that changed in between.
- **Scope:** Rust, Swift, Python, TypeScript and shell tests in `tools/boss/`, `tools/checkleft/`, `tools/remote-execution/`, `tools/cube/`, `tools/release/`, `tools/repobin/`, `tools/test-sandbox/`, the smaller tool directories and `.buildkite/steps/tests/`.
- **Related:** mono#3723 (introduced the reference test), mono#4582 (merged; its repair), mono#4588 and mono#4589 (open; its replacement and a second repair), mono#4583 and mono#4593 (open; a rule against new mirror tests), `tools/boss/docs/attention-lifecycle.md`.

A mirror test keeps a second, hand-maintained copy of production data and asserts that the two copies agree. This document lists the mirror tests found in the repository, sorted by harm, so that the repo owner can pick which to fix. Borderline cases are listed separately, with the reasoning for each group.

## Verdict

- **82 mirror findings covering 187 test sites, and 96 borderline findings covering 158.** A finding groups the tests that copy the same thing for the same reason, so one change fixes it. A site is one test function, or one asserting block of a shell test.
- **The reference test was still red on `main` (at `25a14353a9ec`) after its repair merged.** Three pull requests each added the missing names to the hand list. Together they left it with duplicates, and the count assertion failed with 106 against 102. The pull request that carries this document removes the surplus lines so the count agrees again. See M01.
- **20 findings are wrong today.** Each one is failing, cannot fail for the reason it exists, or claims to cover every member of a set that has outgrown its list. They are Tier 1 (M01 to M20).
- **One root cause explains the largest group in Rust.** `ExecutionKind`, the two `WorkerKind` enums and `WorkerActivity` have no generated list of their variants, so 25 tests type the variants out, and nine of those lists are already short. The fix is a small macro that emits `ALL` from the enum's own variant list, a pattern already used for `TaskKind`, `TaskStatus`, `ExecutionStatus` and `WorkerFailureBasis`.
- **Only the reference test was seen to break `main`.** The others cost edits instead. Fifteen feature changes have edited the metric-name list (M21) in five weeks, 47 commits have edited the migration list (M22), and several count assertions have been bumped three to five times.
- **Most fixes are small.** By size: 33 trivial, 44 small, 5 medium.

## What counts as a mirror test

A mirror test restates production data or structure in a second copy that a person maintains, and asserts that the copies agree. It fails when a correct change forgets the copy. It passes when the same mistake is made in both places, or in neither.

These shapes were found:

- A hand-typed list of constants, enum variants, names or registry rows, compared with the real list.
- A count of such a collection typed as a number, sometimes with an offset.
- A constant typed again as a literal and compared with itself.
- A table of expected values that repeats the production table row for row.
- A test named "every" or "all" that loops over a hand-typed subset.
- A test that re-implements a private production function and tests the re-implementation.
- A shell or Python test that searches a source file for its own lines.

These were not counted:

- Tests that check behaviour.
- Tests that derive the expected set from the same source as production.
- Deliberate second copies that pin an external contract: a wire format, a stored string, a public command line.

The third exclusion is where judgement comes in. A test that pins a contract and also claims a completeness it does not have is listed under [Borderline cases](#borderline-cases).

The repository already has examples of each replacement this document suggests:

- **A generated list of variants.** The macro at `tools/boss/protocol/src/types/task.rs:592` emits `TaskKind::ALL` from the enum definition.
- **A loop over the registry.** `tools/boss/engine/driver/src/tests.rs:952` iterates `DriverRegistry::slugs()`, and its comment says why.
- **A compile-time exhaustive match.** `tools/boss/engine/worker-settings/src/workspace_files/tests/driver_mirrors.rs:12` does not compile until a new variant is handled.
- **A cross-language parity test that reads both sides.** `tools/boss/engine/work-db/src/lib.rs:295` reads the Swift source with `include_str!`. `tools/boss/protocol/tests/worker_roster_parity_test.py` parses the Rust roster and the Swift grid.

## Method and limits

The sweep ran as ten read-only passes, one per area: four over the Boss engine crates, and one each for the other Boss Rust code, the Swift app, checkleft, the remaining tool crates, and all Python, shell, TypeScript and Starlark tests. Each pass searched for the signals of a mirror (long literal lists in tests, `len()` compared with a number, tests named "every", "all", "matches", "mirrors" or "pinned", source files read by tests) and then read the candidates and the production code they copy.

Each reported finding was then checked again for this document. A script confirmed that every cited file and line exists and that each test name appears at its cited line. That script ran over the ten sets of notes and again over this document. Tier 1 findings and most Rust findings were read a second time against the source. Every statement here that a list is already incomplete was recounted from the source. The reference test was run.

Limits that matter when reading the counts:

- **The largest crates were searched, not read.** The engine's `app` crate (about 152,000 lines), `core`, `merge-poller`, `metrics`, `usage-report`, `pr-review` and `recovery` were covered by searching for the signals and reading what matched. A mirror with none of the signals would be missed.
- **Count assertions were sampled.** The `core` crate alone has 738 assertions that compare a length with a number. Most count rows the test itself created. They were judged from the matching line, and only the suspicious ones were opened.
- **Swift.** About 60 of the 263 test files were opened, chosen by search. `tools/boss/app-macos/Tests/EngineIntegration/BoardResponsivenessTests.swift` was not opened.
- **checkleft, the CLI and bossctl.** Integration tests, most unit tests of built-in checks, and the 841 CLI and bossctl tests were covered by search.
- **Non-Rust tests.** Several large shell, Python and TypeScript files were read in part. The five TypeScript files hold no mirror test.
- **Only one test was run.** Everything else is from reading. Claims that a test passes for the wrong reason come from reading the test and its target, not from deleting code and running it.
- **History is a floor.** Churn was counted with `jj log` on the current path of each file, where that was cheap. Many files were moved by recent crate extractions, so older edits are not counted. "Not checked" means that no history was looked at, not that there was none.

The search also found production copies that no test compares. They are not mirror tests, but they have the same root cause: `RESERVED_ATTENTION_KINDS` at `tools/boss/engine/proposal-validation/src/lib.rs:612`; the driver list typed in `tools/boss/app-macos/Sources/Settings/DriverQuotaSection.swift:462`; one exit code defined in both `tools/cube/src/app/checkleft_gate.rs:379` and `tools/repobin/src/app.rs:28`; and 29 hand-written `pub const ALL` lists in the protocol types that the compiler does not tie to their enums.

## How to read an entry

Findings are numbered M01 upward in harm order. Borderline findings are numbered B01 upward within their groups. The three tiers are:

- **Tier 1, wrong today.** The test fails on `main`, or passes without exercising the code it names, or loops over a list that is already missing members of the set it claims to cover.
- **Tier 2, correct today.** The copy agrees with production now. It will fail on the next correct change, or miss the next omission, or both. Ordered by how often the copied data changes.
- **Tier 3, low harm.** Small restatements of values that rarely change. Listed in compact form.

Each entry gives:

- **Test** or **Tests:** the location and name. A shell test is named by its Bazel target or by the block that asserts.
- **Mirrors:** what is copied, and where the source of truth is.
- **Fails how:** false failure (a correct change breaks it), missed bug (a wrong change passes), or both.
- **History:** breakage or churn seen in the log. Tier 3 entries omit it when it was not checked.
- **Replace with:** the suggested replacement.
- **Size:** trivial (one test, a few lines), small (one file or crate, no new mechanism) or medium (needs a generated list, a parity mechanism or changes in several crates).
- **Verification:** how far the entry was checked. "Ran on `main`" means the test was run. "Read twice" means the sweep pass and a second reading of the test and its source of truth. "Read once, citations checked" means one reading, plus the script check of every location and name.

A location written as `:123` is a line in the file named just before it.

## Tier 1: wrong today

### M01: Attention-kind registration list (the reference case; still red on `main`)

- **Test:** `tools/boss/engine/storage-values/src/attention_kinds.rs:624` `every_attention_kind_constant_in_the_crate_is_registered`
- **Mirrors:** A hand-typed list of kind constants (`:626-730`) and a count with an offset, `declared.len() + 1 == ATTENTION_LIFECYCLES.len()` (`:736`), against the lifecycle registry `ATTENTION_LIFECYCLES` (`tools/boss/engine/storage-values/src/attention_lifecycle.rs:160`). The `+ 1` stands for the one row the registry keys by a string literal.
- **Fails how:** Both, and it has done each. False failure, twice. At `459b28049915` two kinds were registered correctly but missing from the list, so the count was 99 against 101. At `25a14353a9ec` the list names those two kinds three times each: it has 105 entries for 101 distinct kinds, and the count is 106 against 102 although every kind is registered. Missed bug: `EFFORT_ESCALATION_MAX_NOTICE_ATTENTION_KIND` (`:323`) was defined and unregistered while the test existed. The test never discovers constants, so it could not see the one case it exists to catch; a person found it.
- **History:** Red on `main` since it arrived. mono#3723 merged at 05:55 UTC on 2026-12-10 with a list written against an older `main`; the three kinds had landed earlier in mono#3702, mono#3791 and mono#4357. Observed at `459b28049915`: `bazel test //tools/boss/engine/storage-values/...` fails with `left: 99, right: 101` (35 passed, 1 failed). Three pull requests then repaired the list separately. mono#4555 (merged 07:24 UTC) and mono#4561 (07:28 UTC), both unrelated changes, each added the two missing names. mono#4582 (07:56 UTC) added them a third time with the third name, and registered the missing kind. Each makes the count agree on the base it was written against; merged together they do not. Observed at `25a14353a9ec`: the same command fails with `left: 106, right: 102` at `attention_kinds.rs:736` (35 passed, 1 failed). Open at the time of writing: mono#4589 removes two duplicate lines (four are surplus at this revision); mono#4588 declares each kind once and replaces the test with a set comparison; mono#4570 and mono#4107 also edit the list.
- **Replace with:** Make the registry the only list. Either declare each kind and its lifecycle in one macro invocation that emits the constant and the registry row together, or keep the constants and discover them: scan `attention_kinds.rs` for `pub const *_ATTENTION_KIND` and compare the result with the registry keys as a set. The count and its offset go either way. mono#4588 takes the first route; if it merges, this entry is closed. `tools/boss/docs/attention-lifecycle.md:100` names the test and needs the same edit. `RESERVED_ATTENTION_KINDS` (`tools/boss/engine/proposal-validation/src/lib.rs:612`) is an untested production copy of three kind strings with a keep-in-sync comment.
- **Size:** small. **Verification:** ran on `main`.

### M02: Credential redaction over "every" chat item kind

- **Test:** `tools/boss/engine/coordinator-chat/src/redact_tests.rs:15` `redacts_every_chat_item_kind_and_text_field`
- **Mirrors:** The variants of `CoordinatorChatItemKind` (`tools/boss/protocol/src/types/coordinator_chat.rs:140`), as a hand-built vector with one secret-bearing item per kind. It has eight of the nine variants: `Agent` is absent, although the redactor handles agent items (`tools/boss/engine/coordinator-chat/src/redact.rs:116`).
- **Fails how:** Missed bug. This is the test that proves a handoff credential never leaves in a chat item. A regression in how agent items are redacted fails nothing, and the next variant added will be skipped the same way.
- **History:** Not checked.
- **Replace with:** Build the fixture through a helper with an exhaustive `match` on the kind that returns a secret-bearing sample for each variant, so a new variant does not compile until it has a sample. Then assert that no serialized item contains the secret.
- **Size:** small. **Verification:** read twice.

### M03: `EffortChipTests`: 17 tests that never run production code

- **Test:** `tools/boss/app-macos/Tests/BossTests/EffortChipTests.swift:14` `testTrivialEffortMapsToBadgeXS` (the first of 17 tests; the finding is the whole `EffortChipTests` class)
- **Mirrors:** Three functions defined in the test file (`shouldRenderEffortChip` `:116`, `effortLetter` `:126`, `effortLabel` `:140`) that re-implement the private `EffortChip.letter` and `label` (`tools/boss/app-macos/Sources/WorkCardBadges.swift:1280`). The file imports only `XCTest`, so every assertion runs against the copy.
- **Fails how:** Missed bug, always. Any change to the real chip passes. The tests can fail only when someone edits the test file.
- **History:** Not checked.
- **Replace with:** Make the mapping reachable from tests (an internal static function, or an extension on the effort type), add `@testable import`, delete the three helpers and assert on the real mapping.
- **Size:** small. **Verification:** read twice.

### M04: `ci-env.sh` wiring checked by searching for its source lines

- **Test:** `.buildkite/steps/tests/bazel_step_flags_test.sh:72` the `ci-env.sh` wiring block of `//.buildkite/steps/tests:bazel_step_flags_test`
- **Mirrors:** Five source lines of `.buildkite/steps/ci-env.sh` searched for verbatim (`:72-84`, against `ci-env.sh:121-127`), a line-order check (`:89-93`) and a token search inside `bazel_verify_only` (`:96-98`, against `.buildkite/steps/ci-env.sh:456`).
- **Fails how:** Both. False failure on any rewording of those lines. Missed bug, in two places today: the search for `bazel-step-flags.sh` at `:72` is satisfied by the shellcheck comment at `ci-env.sh:122`, so it passes with the `source` line deleted; and the search for `CI_BAZEL_VERIFY_ONLY` is satisfied by `$CI_BAZEL_VERIFY_ONLY_FLAGS` at `ci-env.sh:464`, so it passes with the opt-in guard at `ci-env.sh:457-461` deleted.
- **History:** The block dates from mono#3872. No breakage found.
- **Replace with:** A behavioural check: source `ci-env.sh` in a subshell with `bazel` and `repobin` stubbed, then assert on the exported `CI_BAZEL_FLAGS`, `REPOBIN_BAZEL_FLAGS` and `REPOBIN_BAZEL_BUILD_FLAGS`, and on `bazel_verify_only` returning non-zero without the opt-in. The same file already calls `ci_resolve_bazel_step_flags` directly (`:33`); the wiring deserves the same treatment.
- **Size:** small. **Verification:** read twice.

### M05: Verify-only flags checked by searching for a literal that also appears in a comment

- **Test:** `.buildkite/steps/tests/ci_strip_config_test.sh:128` the literal search in `//.buildkite/steps/tests:ci_strip_config_test`
- **Mirrors:** The text `--config=ci-strip --compilation_mode=fastbuild`, searched for in `.buildkite/steps/bazel-step-flags.sh`. The code that emits it is at `bazel-step-flags.sh:44`.
- **Fails how:** Both. The header comment at `.buildkite/steps/bazel-step-flags.sh:25` contains the same text, so the search passes with the emitting branch removed. It fails if the two flags are reordered.
- **History:** Not checked.
- **Replace with:** Delete the search. The same test already calls `ci_resolve_bazel_step_flags` (`.buildkite/steps/tests/ci_strip_config_test.sh:65`); assert on its output with `CI_BAZEL_VERIFY_ONLY=1` set.
- **Size:** trivial. **Verification:** read twice.

### M06: Stamping guard over a hand list of bundled binaries

- **Test:** `tools/boss/engine/core/BUILD.bazel:1160` `//tools/boss/engine/core:stamped_provenance_isolation_test`, which reads the `genquery` `bundled_binaries_default_stamp` (`:1137`)
- **Mirrors:** The executables the app bundles, typed twice in the `genquery` (expression `:1139`, scope `:1140-1147`): six targets. The real set is `additional_contents` in `tools/boss/app-macos/BUILD.bazel:662`.
- **Fails how:** Missed bug. `//tools/boss/agent-host:boss-agent-host` is bundled (`tools/boss/app-macos/BUILD.bazel:669`) and is in neither copy, so the guard would not notice it being stamped. It is safe today only because `tools/boss/agent-host/BUILD.bazel:68` sets `stamp = 0`. A third copy of the list, the filegroup at `tools/boss/installer/BUILD.bazel:25`, is not referenced by anything.
- **History:** Not checked.
- **Replace with:** One Starlark list of bundled executables in a `.bzl` file, loaded by the app bundle rule and by the `genquery` (expression and scope both built from it).
- **Size:** small. **Verification:** read twice.

### M07: Hand-typed `ExecutionKind` lists in "every kind" tests

- **Tests:**
  - `tools/boss/protocol/src/types/tests.rs:1513` `execution_kind_display_and_parse_are_inverses` (11 of 13; `PrReviewGuide` and `Progression` missing)
  - `tools/boss/protocol/src/live_worker_state.rs:918` `agent_type_maps_all_twelve_execution_kinds` (table `KIND_TYPES` at `:902` has 12 of 13 and is shared with the tests at `:926` and `:939`)
  - `tools/boss/engine/app/src/app/doing_sections_tests.rs:26` `every_execution_kind_and_activity_has_a_section` (12 of 13 kinds, and 6 of 8 `WorkerActivity`)
  - `tools/boss/engine/core/src/live_worker_metadata_tests.rs:393` `every_execution_kind_resolves_a_badge_type` (12 of 13, plus `expected.len() == 12`, a count of its own list)
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/answer_agent.rs:16` `worker_kind_for_execution_maps_every_kind` (12 of 13)
  - `tools/boss/engine/core/src/live_worker_metadata_tests.rs:199` `every_pane_kind_carries_product_project_short_id_and_pr` (4 of 13)
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/pre_tool_use_composition.rs:235` `every_worker_blocks_launching_boss_in_pre_tool_use` (2 of 13 kind strings)
  - `tools/boss/engine/core/src/runner/pane_spawn/pane_spawn_tests.rs:1708` `every_execution_kind_yields_worker_pane_alive` (2 of 13)
  - `tools/boss/engine/live-worker-state/src/tests.rs:170` `agent_type_agrees_with_attributed_pool_label_for_every_kind` (13 of 13; its guard `match` iterates the same list, so it cannot force membership)
  - `tools/boss/engine/execution-runner/src/runner/prompt/conflict_prompt_tests.rs:157` `every_worker_kind_and_driver_teaches_effort_proposals_without_retired_markers` (13 of 13)
  - `tools/boss/engine/work-db/src/pr_terminal_watch.rs:350` `read_only_kind_list_matches_the_protocol_predicate` (13 of 13; ties the SQL list at `:70` to `never_writes_pr_branch` (`tools/boss/protocol/src/types/execution.rs:91`))
  - `tools/boss/engine/core/src/execution_label_tests.rs:197` `every_execution_kind_has_a_purpose_decision` (13 of 13)
- **Mirrors:** The variants of `ExecutionKind` (`tools/boss/protocol/src/types/execution.rs:44`, 13 variants). The enum has no generated `ALL`, so each test that means "for every kind" types its own list.
- **Fails how:** Missed bug, mostly. Eight of the twelve lists are already short, so the guarantee in the test name is false today; the usual gap is `Progression`, the newest kind. A new kind is skipped by every one of them without a failure. The two sites that also count their list fail falsely when someone extends the list and forgets the count.
- **History:** `KIND_TYPES` dates from mono#3116 and was not extended when the thirteenth kind was added. No breakage on `main` found; the cost so far is coverage that quietly stopped.
- **Replace with:** Generate `ExecutionKind::ALL` with the macro that already produces `ExecutionStatus::ALL` (`tools/boss/protocol/src/types/execution.rs:164`) and `TaskKind::ALL` (`tools/boss/protocol/src/types/task.rs:592`), and iterate it at every site. Where the expected value differs per kind, compute it with an exhaustive `match` in the test, so a new variant is a compile error and not a skipped row. One enum change, then a trivial edit per site. B56 lists two more partial lists that are borderline.
- **Size:** small. **Verification:** read twice.

### M08: Hand-typed engine `WorkerKind` lists in worker-setup tests

- **Tests:**
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/claude_md.rs:446` `every_worker_kind_claude_md_carries_the_absolute_paths_instruction` (4 of 6; `ReviewGuide` and `Progression` missing, under a comment at `:443` saying a new kind that forgets the fragment fails here)
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/claude_md.rs:734` `compact_instructions_apply_to_every_worker_kind` (6 of 6)
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/claude_md.rs:759` `worker_rules_teach_effort_escalation_command_for_every_kind_and_driver` (nine hand rows for the kind axis; the driver axis is derived from the registry at `:773`)
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/settings_hooks.rs:282` `git_store_guard_is_armed_for_every_local_worker_kind` (seven hand pairs of kind and kind string)
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/driver_mirrors.rs:33` `drivers_mirror_forced_permission_mode_for_every_kind` (`ALL_KINDS` at `:23` sits beside an exhaustive `match` at `:12` that could keep it honest)
- **Mirrors:** The variants of the engine's `WorkerKind` (`tools/boss/engine/execution-contracts/src/worker_kind.rs:10`, six variants, no `ALL`).
- **Fails how:** Missed bug. One list is already short, and it is the one whose comment promises to catch a new kind. A seventh kind is skipped by all five.
- **History:** Not checked.
- **Replace with:** Generate `WorkerKind::ALL` next to the enum and iterate it. For the per-kind expectations, use an exhaustive `match`.
- **Size:** small. **Verification:** read twice.

### M09: Hand-typed driver slug lists

- **Tests:**
  - `tools/boss/engine/driver/src/registry.rs:939` `built_in_drivers_declare_expected_harnesses_and_predicates` (5 of 6; `kiro` missing)
  - `tools/boss/engine/driver/src/tests.rs:1171` `agent_rules_preamble_with_options_respects_skip_prepush_checkleft_gate_for_every_driver` (4 of 6; `kiro` and `agy-3p` missing. The sibling test at `:952` iterates `DriverRegistry::slugs()`)
  - `tools/boss/engine/core/src/host_capability_probe.rs:448` `registered_driver_binaries_covers_built_ins_in_sorted_order` (five `contains` lines; `kiro` missing)
  - `tools/boss/engine/driver/src/registry.rs:798` `slugs_enumerates_every_registered_driver` (6 of 6, a restatement of the registry)
  - `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs:1042` `terse_worker_output_instructions_reach_every_registered_driver_through_its_channel` (asserts a literal list of six at `:1050`, then iterates the registry anyway)
  - `tools/boss/engine/driver-quota/src/lib.rs:703` `production_probe_set_covers_every_physical_cli` (literal list of five at `:711` against `default_probes` (`:660`))
  - `tools/boss/protocol/src/types/driver_quota.rs:478` `order_covers_every_implemented_driver_exactly_once` (literal list of six at `:481` against `DRIVER_QUOTA_ORDER` (`:306`))
- **Mirrors:** The built-in drivers registered in `DriverRegistry::default()` (`tools/boss/engine/driver/src/registry.rs:52`, six today), or the protocol-side orders `DRIVER_QUOTA_ORDER` and `DRIVERS_IN_BUCKET_ORDER` (`tools/boss/protocol/src/types/driver_split.rs:144`).
- **Fails how:** Both. Three lists are short, each missing the newest driver, so that driver's harness, preamble and binary probe are untested. The four complete lists fail on every driver addition without saying anything a registry iteration would not.
- **History:** The Swift twin of this list (M48) was edited by each of the last four driver additions.
- **Replace with:** Iterate `DriverRegistry::slugs()`, as `tools/boss/engine/driver/src/tests.rs:952` does. For the protocol-side orders, keep one canonical list and compare the others with it as sets. M25, M47 and B58 carry further copies of the same list.
- **Size:** small. **Verification:** read twice.

### M10: Hand-typed `WorkerFailureBasis` lists where `ALL` already exists

- **Tests:**
  - `tools/boss/engine/work-db/src/tests/unpark_reconcile_tests.rs:217` `unpark_keeps_every_other_worker_failure_as_evidence_for_progression` (5 of 7; one of the two gaps has its own test)
  - `tools/boss/engine/work-db/src/tests/progression_candidates_tests.rs:242` `clause_1_human_holds_are_never_candidates` (6 of 7 in the loop at `:282-289`)
  - `tools/boss/engine/core/src/unpark_reconcile/tests/steps.rs:581` `every_worker_failure_reaches_step_7_without_a_step_5_redispatch` (6 of 7)
- **Mirrors:** The variants of `WorkerFailureBasis` (`tools/boss/protocol/src/types/execution.rs:409`), which already has a generated `ALL` (`:427`).
- **Fails how:** Missed bug. `BlockingDialogOnScreen` is skipped by all three.
- **History:** Not checked.
- **Replace with:** Iterate `WorkerFailureBasis::ALL` and exclude the documented exceptions by name.
- **Size:** trivial. **Verification:** read twice.

### M11: Proposal apply policy restated as a partial table

- **Test:** `tools/boss/engine/work-db/src/proposal_apply.rs:2202` `auto_apply_kinds_match_the_design_table`
- **Mirrors:** The `match` in `apply_policy` (`tools/boss/engine/work-db/src/proposal_apply.rs:100`), which is exhaustive over 23 proposal kinds. The test re-types eight auto-apply kinds, the asynchronous kind and the progression verbs.
- **Fails how:** Both. Five kinds are not checked at all (`ReviewGuide`, `ReviewReport`, `FindingDisposition`, `ReviewOutcomes`, `FollowupTask`), and the rows that are checked can only disagree with the `match` when someone changes a policy on purpose.
- **History:** Not checked.
- **Replace with:** Delete it. The exhaustive `match` is the table; the behaviour tests for what each policy does are the coverage.
- **Size:** trivial. **Verification:** read twice.

### M12: Workspace-kind range typed as `1..=28`

- **Test:** `tools/boss/engine/host-execution/src/tests.rs:207` `every_workspace_kind_has_required_and_forbidden_fields`
- **Mirrors:** The numeric range of the enum in the spoke protocol (`tools/boss/protocol-spoke/proto/boss/spoke/v1/spoke.proto:257`), typed as `1..=28` at `:215`. The enum now ends at 29 (`spoke.proto:307`).
- **Fails how:** Missed bug. The newest value is not checked, and neither will the next one be.
- **History:** Not checked.
- **Replace with:** Do not type the upper bound: walk values upward through the generated `TryFrom<i32>` until the first gap, or iterate a generated variant list.
- **Size:** trivial. **Verification:** read twice.

### M13: Partial `TaskKind` and `StatusActor` lists where `ALL` already exists

- **Tests:**
  - `tools/boss/protocol/src/types/tests.rs:1469` `task_kind_display_and_parse_are_inverses` (7 of 8; `DesignPostmortem` missing; `TaskKind::ALL` is generated at `tools/boss/protocol/src/types/task.rs:592`)
  - `tools/boss/protocol/src/types/tests.rs:640` `status_actor_parses_all_values` (5 of 6; `bg_coordinator` missing; `StatusActor::ALL` is at `tools/boss/protocol/src/types/common.rs:328`)
  - `tools/boss/protocol/src/types/tests.rs:650` `status_actor_rejects_unknown_values_with_documented_message` (the same five)
- **Mirrors:** The variant lists named in each row.
- **Fails how:** Missed bug. The round-trip is not tested for the missing variants.
- **History:** Not checked.
- **Replace with:** Iterate `ALL`.
- **Size:** trivial. **Verification:** read twice.

### M14: Experiment arm round-trip over three of four arms

- **Test:** `tools/boss/engine/feature-flags/src/experiments/tests.rs:459` `every_arm_round_trips_through_its_stored_value`
- **Mirrors:** The variants of the arm enum (`tools/boss/engine/feature-flags/src/experiments.rs:430`). `NotApplicable` is missing. A sibling test, `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs:415`, lists all four by hand.
- **Fails how:** Missed bug. The stored value of the fourth arm is not round-tripped here.
- **History:** Not checked.
- **Replace with:** Add `ALL` to the arm enum and iterate it in both tests.
- **Size:** trivial. **Verification:** read twice.

### M15: Bundled Wasm checks: four of nine names

- **Test:** `tools/checkleft/src/external/bundled.rs:343` `preinstalled_wasm_checks_share_one_consolidated_component`
- **Mirrors:** The bundled check names in `check_names` (`tools/checkleft/src/external/bundled.rs:179`, nine names). The test types four of them, twice (`:360-363`, `:388-391`).
- **Fails how:** Missed bug. Five bundled checks are never examined by the test that says they all share one component.
- **History:** Not checked.
- **Replace with:** Iterate the bundled name list.
- **Size:** small. **Verification:** read twice.

### M16: Merge failure messages: 22 of 23 variants

- **Test:** `tools/boss/engine/core/src/merge_when_ready_error.rs:172` `every_merge_failure_has_plain_language_display`
- **Mirrors:** The variants of the failure enum at `tools/boss/engine/core/src/merge_when_ready_error.rs:4`. `NotAnswered(String)` (`:32`) is missing.
- **Fails how:** Missed bug. A variant added without a readable message passes.
- **History:** Not checked.
- **Replace with:** Build the samples through an exhaustive `match`, then run the same assertions over all of them.
- **Size:** small. **Verification:** read twice.

### M17: Sweep ticker metric names: three of five tickers, and no distinctness check

- **Test:** `tools/boss/engine/core/src/sweep_metrics.rs:97` `every_sweep_ticker_registers_distinct_names`
- **Mirrors:** The metric names registered by `register_metrics` (`tools/boss/engine/core/src/sweep_metrics.rs:30`) for five tickers. The test types names for three of them and, despite its name, never asserts that names are distinct.
- **Fails how:** Both. A new ticker is not covered, a rename fails, and two tickers sharing a name would pass.
- **History:** Not checked.
- **Replace with:** Drive registration and the test from one table of tickers; assert that the set of registered names has as many members as the table has rows.
- **Size:** small. **Verification:** read twice.

### M18: Utility-model defaults restated for seven of eight tasks

- **Test:** `tools/boss/engine/utility-model/src/task.rs:162` `default_models_match_the_pre_seam_pins`
- **Mirrors:** `default_model` (`tools/boss/engine/utility-model/src/task.rs:115`), a `match` from task to model, re-typed row by row. `FindingDecision` is missing although `ALL_TASKS` exists at `:47`.
- **Fails how:** Both. Every deliberate model change fails; the missing task is unchecked. The name says the test was a one-off guard for a refactor that has landed.
- **History:** Not checked.
- **Replace with:** Delete it, or replace it with one loop over `ALL_TASKS` asserting each default is a model the pricing table knows.
- **Size:** small. **Verification:** read twice.

### M19: Quota failure labels: five of six kinds

- **Test:** `tools/boss/app-macos/Tests/BossTests/DriverQuotaSectionTests.swift:358` `testEveryFailureKindHasADistinguishableLabel`
- **Mirrors:** The cases of `DriverQuotaFailureKind` (`tools/boss/app-macos/Sources/Settings/DriverQuotaSection.swift:45`), which is not `CaseIterable`. `.notReported` is missing.
- **Fails how:** Missed bug. A sixth label that collides with another passes.
- **History:** Not checked.
- **Replace with:** Make the enum `CaseIterable` and iterate `allCases`.
- **Size:** trivial. **Verification:** read twice.

### M20: Disk-cache cap wiring tested through a hand model

- **Test:** `.buildkite/steps/tests/disk_cache_gc_cap_test.sh:487` the cap-wiring blocks of `//.buildkite/steps/tests:disk_cache_gc_cap_test`
- **Mirrors:** Three things: a flag string the test builds itself and compares with a literal (`:487-490`); source lines of `ci-env.sh` searched for verbatim (`:517-522`); and `end_to_end()` (`:538-545`), a hand composition of three helpers standing in for `ci_disk_cache_gc_configure` (`.buildkite/steps/disk-cache-gc-cap.sh:442`), the function production calls at `.buildkite/steps/ci-env.sh:39`.
- **Fails how:** Both. The model has drifted from the function it stands for, which now also creates the directory and computes a budget total and a percentage, so the "end to end" label is no longer true.
- **History:** Not checked.
- **Replace with:** The test already calls `ci_disk_cache_gc_configure` for the Darwin case (`:470`). Do the same for this case with the stubbed `df`, assert on the `CI_DISK_CACHE_*` variables, and delete the model and the searches.
- **Size:** small. **Verification:** read twice.

## Tier 2: correct today, and a tax or a blind spot on the next change

### M21: Every engine metric name, typed a second time

- **Test:** `tools/boss/engine/app/src/metrics_init.rs:94` `init_all_registers_all_declared_counters`
- **Mirrors:** Every metric name the engine registers: 145 counter names (`:107-256`) and 74 gauge names (`:259-339`), one per line, compared with what `init_all` (`tools/boss/engine/app/src/metrics_init.rs:25`) registers by calling the registration functions of about 22 crates. The comment at `:99` says the list is exhaustive on purpose and must be kept sorted.
- **Fails how:** Both. Every new metric in any crate fails this test until its name is typed here as well. A registration function that `init_all` never calls adds nothing to either side, so the omission the test is named for is the one it cannot see.
- **History:** The file was split out on 2026-11-03 (mono#3448) and 15 feature changes have touched it since, for example mono#3973, mono#3979, mono#4085, mono#3791 and mono#3943. No breakage on `main` found; this is the largest recurring edit tax in the sweep.
- **Replace with:** Have each crate expose its metric names beside its registration function (a constant, or the function returns them). The test then asserts that the registered set equals the union of the declared lists, that there are no duplicates, and that every crate's registration function is reached. What is worth pinning is that initialisation registers what the crates declare, not the spelling of 219 names.
- **Size:** medium. **Verification:** read twice.

### M22: Every schema migration, listed a second time in the upgrade test

- **Test:** `tools/boss/engine/work-db/src/schema_init.rs:903` `supported_databases_apply_post_floor_migrations_without_losing_data`
- **Mirrors:** The migration registry (`tools/boss/engine/work-db/src/schema_migration_registry.rs:6`, 181 entries), as a hand vector of migration id and apply step (`:913-1677`, about 159 entries). The comment at `:904` asks authors to keep the vector in registry order so that concurrent additions land on different lines.
- **Fails how:** Both. Every schema migration is written twice. Each step calls the same migrate function the registry calls, so a wrong migration is applied identically on both sides and the final schema comparison at `:1793` still passes.
- **History:** 47 commits have changed a `steps.push` line in this file. mono#4529 (open) collects migrations from per-file modules at build time and overlaps this test.
- **Replace with:** Drive the upgrade test from the registry: start from the floor schema, apply every registered migration in order, and compare with a freshly created database. Keep data-preservation fixtures only for the migrations that move data, next to those migrations.
- **Size:** medium. **Verification:** read twice.

### M23: Feature-flag registry order pinned name by name

- **Test:** `tools/boss/engine/feature-flags/src/tests.rs:39` `registry_baseline_order_is_pinned`
- **Mirrors:** The order of the flag registry (`tools/boss/engine/feature-flags/src/lib.rs:108`), which is built from a rank constant in each flag's own file. The test types 37 flag names in order (`BASELINE_ORDER_HEAD` at `:5-21`, and `:44-65`).
- **Fails how:** False failure on every flag added, retired or re-ranked. The pin is also stricter than anything that consumes the order: `snapshot_registry` (`tools/boss/engine/feature-flags/src/lib.rs:479`) sorts by name inside a category, so registry order decides only the order in which categories first appear.
- **History:** `tests.rs` exists at this path since one commit; earlier history was not followed.
- **Replace with:** Assert what consumers rely on: ranks are unique, and the order of categories (derived from the registry) is the intended one.
- **Size:** small. **Verification:** read twice.

### M24: Per-experiment tests that restate the experiment's own definition

- **Tests:**
  - `tools/boss/engine/feature-flags/src/flags/blocking_waits.rs:69` `blocking_waits_is_a_prompt_lane_split`
  - `tools/boss/engine/feature-flags/src/flags/review_guide_single_call.rs:55` `review_guide_single_call_has_no_lane_and_splits`
  - `tools/boss/engine/feature-flags/src/flags/claude_lean_environment.rs:83` `claude_lean_environment_is_a_laneless_split`
  - `tools/boss/engine/feature-flags/src/experiments/tests.rs:706` `the_routing_experiments_hold_no_lane_and_split`
  - `tools/boss/engine/feature-flags/src/flags/ci_as_build.rs:9` `ci_as_build_is_retired_as_adopted`
  - `tools/boss/engine/feature-flags/src/flags/worker_autocompact.rs:19` `worker_autocompact_is_retired_as_adopted`
  - `tools/boss/engine/feature-flags/src/flags/terse_worker_output.rs:84` `prompt_placed_terse_worker_output_is_retired_beside_its_instruction_channel_successor`
  - `tools/boss/engine/feature-flags/src/flags/claude_lean_environment.rs:181` `lean_environment_restart_uses_a_fresh_claude_only_key`
  - `tools/boss/engine/feature-flags/src/experiments/tests.rs:789` `adopted_review_experiments_retire_flags_and_free_the_pre_merge_lane`
  - `tools/boss/engine/feature-flags/src/flags/post_merge_review_sonnet.rs:56` `post_merge_review_sonnet_ships_inert_splits_and_stops_cleanly`
  - `tools/boss/engine/feature-flags/src/flags/ci_fix_detailed_brief.rs:54` `ci_fix_detailed_brief_holds_worker_prompt_lane_and_splits`
  - `tools/boss/engine/feature-flags/src/flags/ci_fix_standard_tier.rs:63` `ci_fix_standard_tier_v2_declares_standard_reasoning_run_predicate_and_retires_v1`
  - `tools/boss/engine/feature-flags/src/flags/terse_worker_output.rs:127` `terse_worker_output_instructions_shares_the_worker_prompt_lane_behind_blocking_waits`
  - `tools/boss/engine/feature-flags/src/flags/slim_worker_brief.rs:65` `slim_worker_brief_is_registered_in_the_prompt_lane_and_ships_inert`
  - `tools/boss/engine/feature-flags/src/flags/ci_as_checkleft.rs:79` `ci_as_checkleft_ships_off_and_queues_behind_every_earlier_worker_prompt_experiment`
  - `tools/boss/engine/feature-flags/src/experiments/tests.rs:832` `review_gate_experiments_are_registered_in_pre_merge_lane`
- **Mirrors:** Each experiment's definition a few lines above the test (for example the spec at `tools/boss/engine/feature-flags/src/flags/blocking_waits.rs:49`), or its row in `RETIRED_EXPERIMENTS` (`tools/boss/engine/feature-flags/src/experiments.rs:313`). Key, lane, priority, dates and driver applicability are re-typed as assertions. The last seven sites mix this with real behaviour checks.
- **Fails how:** False failure on any deliberate edit to an experiment, in the same file as the edit.
- **History:** Not checked.
- **Replace with:** Keep the behavioural half of each test (what the arm changes). Replace the restated fields with a few registry-wide invariants in one place: keys are unique, a lane has one holder, a retired row has an end date.
- **Size:** medium. **Verification:** four sites read twice; the rest read once, citations checked.

### M25: Retired-experiment rows and the known-driver list

- **Test:** `tools/boss/engine/feature-flags/src/experiments/tests.rs:902` `every_registered_experiment_uses_its_declared_applicable_drivers`
- **Mirrors:** `RETIRED_EXPERIMENTS` (`tools/boss/engine/feature-flags/src/experiments.rs:313`, 11 rows), as 11 hand pairs of key and applicability (`:903-918`) with a count (`:919`); and the set of known drivers, as a literal of five slugs (`:934`) that lacks `kiro`.
- **Fails how:** Both. Retiring an experiment needs the same row in two places. An experiment correctly scoped to the sixth driver would be reported as naming an unknown driver.
- **History:** Not checked for churn. mono#4569 (open) moves each retired experiment into its own file and edits this test.
- **Replace with:** Carry applicability on the retired row so there is nothing to compare. Check driver names against one shared slug list (see M09).
- **Size:** small. **Verification:** read twice.

### M26: Worker-prompt lane roster typed out to assert one absence

- **Tests:**
  - `tools/boss/engine/feature-flags/src/flags/batched_search.rs:9` `batched_search_is_retired_and_does_not_hold_worker_prompt` (six-key roster at `:16-25`, plus retired-row fields at `:35-37`)
  - `tools/boss/engine/feature-flags/src/experiments/tests.rs:682` `review_guide_when_ready_and_post_merge_review_slim_are_retired_as_adopted` (the same roster at `:693-702`, and a date literal at `:686`)
- **Mirrors:** The holders of the worker-prompt lane, which follow from each flag's own lane and priority through `EXPERIMENT_REGISTRY` (`tools/boss/engine/feature-flags/src/lib.rs:125`).
- **Fails how:** False failure whenever any experiment joins or leaves the lane, in tests about one specific experiment.
- **History:** Not checked.
- **Replace with:** Assert the one fact each test is about: this experiment is not among the lane's holders, computed from the registry.
- **Size:** small. **Verification:** read twice.

### M27: Request contract snapshot (265 rows)

- **Test:** `tools/boss/protocol/src/request_contract_tests.rs:490` `per_variant_contract_matches_snapshot`
- **Mirrors:** `request_contract()` (`tools/boss/protocol/src/request_contract.rs:267`), as the table `CONTRACT_SNAPSHOT` (`:528-871`, 265 rows). The comment at `:487` says that adding a request or changing its contract requires updating the snapshot.
- **Fails how:** False failure on every new request, by design. This sits on the line between a mirror and a deliberate review gate. It is listed here because the second copy lives in the same crate and pins nothing outside it; if a forced second entry is wanted for review, it should stay, and say so.
- **History:** Four commits have changed snapshot rows since the file was created; 13 have touched the file.
- **Replace with:** Invariant tests over the contract table (every variant has a lane; no mutating request is in a read-only lane), and keep the audited allowlist test B06 as the review gate for the sensitive subset.
- **Size:** medium. **Verification:** read twice.

### M28: Hand-typed driver `WorkerKind` lists in permission tests

- **Tests:**
  - `tools/boss/engine/driver/src/agy/permissions_tests.rs:58` `every_kind_renders_the_pinned_posture_and_nothing_else` (uses the test-only `ALL_KINDS` at `:9`, as do eleven more loops in the file)
  - `tools/boss/engine/driver/src/agy/authorization_edge_tests.rs:165` a second copy of the six-kind list
  - `tools/boss/engine/driver/src/agy/command_grant_tests.rs:186` an inline copy
  - `tools/boss/engine/driver/src/agy/scratch_and_quoting_tests.rs:131` an inline copy
  - `tools/boss/engine/driver/src/agy/protected_operand_tests.rs:15` an inline copy
  - `tools/boss/engine/driver/src/grok/tests.rs:1194` an inline copy
  - `tools/boss/engine/driver/src/grok/permissions.rs:461` a hand partition of the six kinds, repeated at `:674`
- **Mirrors:** The variants of the driver crate's `WorkerKind` (`tools/boss/engine/driver/src/lib.rs:77`, six variants, no `ALL`), which `forced_permission_mode` (`tools/boss/engine/driver/src/capability_rules.rs:16`) switches on.
- **Fails how:** Missed bug. These are the permission-posture tests. All lists are complete today; a seventh kind would be skipped by every one of them.
- **History:** Not checked.
- **Replace with:** One `WorkerKind::ALL` in the driver crate, generated or guarded by an exhaustive `match`, used by every test.
- **Size:** small. **Verification:** read twice.

### M29: Kiro profile constants re-typed in three tests

- **Tests:**
  - `tools/boss/engine/driver/src/kiro/permissions_tests.rs:97` `profile_validation_enforces_fifteen_leaf_rules_nine_tools_and_refuses_early_allow` (lines `:98-104`: 30, 45, three names and three lengths)
  - `tools/boss/engine/driver/src/kiro/tests.rs:963` `all_eighteen_capabilities_are_denied_and_restricted_worker_kinds_preserve_posture` (length 18 at `:964`, seven names, six worker kinds)
  - `tools/boss/engine/core/src/conformance/kiro_goldens.rs:234` `mediated_profile_asks_three_leaf_capabilities_and_denies_the_rest` (lines `:242-244` and `:285-286`)
- **Mirrors:** Constants and tables in `tools/boss/engine/driver/src/kiro/profile.rs:45` (also `:50`, `:58`, `:83`, `:86`, `:116`, `:148`).
- **Fails how:** False failure on any change to the profile's sizes; the count of 18 is also blind to which capabilities are present.
- **History:** The count of 18 has changed once since it was written (mono#4240).
- **Replace with:** Assert the properties by iterating the profile's own tables (every capability is denied; validation refuses an early allow). Drop the re-typed lengths and names.
- **Size:** small. **Verification:** read twice.

### M30: Driver capability lists

- **Tests:**
  - `tools/boss/engine/driver/src/tests.rs:369` `all_capabilities_covers_every_variant` (literal 14 at `:372`)
  - `tools/boss/engine/driver/src/claude.rs:1735` `claude_driver_provides_all_capabilities` (14 variants typed at `:1739-1754`)
- **Mirrors:** `Capability::all()` (`tools/boss/engine/driver/src/lib.rs:327`), itself a hand-written list of the enum's variants.
- **Fails how:** Both. The count fails on every new capability and cannot tell whether `all()` gained it. The Claude list skips a new capability.
- **History:** The count line is unchanged since mono#2565.
- **Replace with:** Generate `all()` from the enum so that no count is needed; the Claude test iterates it.
- **Size:** trivial. **Verification:** read twice.

### M31: Pre-tool-use hook counts

- **Tests:**
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/pre_tool_use_composition.rs:5` `revision_implementation_adds_gh_pr_create_guard_to_pre_tool_use`
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/pre_tool_use_composition.rs:151` `chore_implementation_has_pr_redirect_guard_but_no_revision_guard`
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/pre_tool_use_composition.rs:282` `revision_task_kind_adds_gh_pr_create_guard_even_with_wrong_execution_kind`
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/pre_tool_use_composition.rs:338` `experiment_guards_append_after_every_existing_hook_and_leave_them_untouched`
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/pre_tool_use_composition.rs:372` `each_experiment_guard_is_added_alone_by_its_own_option`
  - `tools/boss/engine/worker-settings/src/workspace_files/tests/pre_tool_use_composition.rs:393` `experiment_guards_compose_with_the_revision_guards`
- **Mirrors:** The number of hooks `tool_use_interception_wiring` (`tools/boss/engine/driver/src/claude.rs:1196`) produces for each worker shape, typed as 7, 6, 7, 6, 7 and 9.
- **Fails how:** Both. Adding any guard fails all six tests. A count does not say which guard is present, so swapping one guard for another passes.
- **History:** The count lines last changed in mono#4018, which added two guards.
- **Replace with:** In each test, assert the presence, absence and relative order of the specific guard the test is about.
- **Size:** small. **Verification:** read once, citations checked.

### M32: `WorkerActivity` verdict table restated

- **Test:** `tools/boss/engine/core/src/transient_recovery.rs:2612` `should_inspect_covers_every_worker_activity_variant`
- **Mirrors:** `should_inspect` (`tools/boss/engine/core/src/transient_recovery.rs:1001`) and the variants of `WorkerActivity` (`tools/boss/protocol/src/live_worker_state.rs:39`, eight variants, no `ALL`). The test types the eight variants (`:2615-2633`) and then the same verdict per variant.
- **Fails how:** Both. A ninth activity is skipped; a deliberate verdict change is made twice.
- **History:** Not checked.
- **Replace with:** Generate `WorkerActivity::ALL`. Test the behaviour each verdict produces, on one representative of each class, instead of the mapping itself.
- **Size:** small. **Verification:** read twice.

### M33: Known blocked reasons listed beside the `match` that defines them

- **Test:** `tools/boss/engine/work-db/src/status_reason.rs:972` `every_engine_known_blocked_reason_maps_to_a_known_summary`
- **Mirrors:** The arms of `known_blocked_reason` (`tools/boss/engine/work-db/src/status_reason.rs:275`, 18 arms and a wildcard), as the test-only constant `ENGINE_KNOWN_BLOCKED_REASONS` (`:950-969`, 18 strings).
- **Fails how:** Missed bug. A reason the engine starts writing is covered only if someone adds it to both; the wildcard arm hides the gap.
- **History:** Not checked.
- **Replace with:** One table of reason and summary that the function looks up, or an enum of reasons with an exhaustive `match`.
- **Size:** small. **Verification:** read twice.

### M34: Gatekeeper constants re-derived in a test

- **Test:** `tools/boss/engine/work-db/src/tests/gatekeeper_routing_tests.rs:930` `historical_calibration_queries_match_cap_semantics_and_policy_margins`
- **Mirrors:** Five policy constants (`tools/boss/protocol/src/types/gatekeeper.rs:228`, `:240`, `:251`, `:265`, `:277`), each asserted equal to a fixture peak multiplied by a margin (`:1095-1102`).
- **Fails how:** Both. Retuning a cap fails here; the arithmetic that justifies a value is the same arithmetic that set it.
- **History:** Not checked.
- **Replace with:** Assert the behaviour the caps produce (a request at the cap is admitted, one above it is held). Keep the calibration derivation as a comment or a script.
- **Size:** small. **Verification:** read twice.

### M35: Pipeline stage names typed in a fixture test

- **Test:** `tools/boss/engine/work-db/src/cost_report_db_tests.rs:875` `the_seed_fixture_applies_and_covers_every_driver_and_coverage_state`
- **Mirrors:** `PIPELINE_STAGES` (`tools/boss/engine/usage-report/src/dimensions.rs:31`, 16 stages), as 16 strings at `:914-931`.
- **Fails how:** Both. A new stage fails here or is not covered by the seed fixture, depending on which side is edited.
- **History:** Not checked.
- **Replace with:** Iterate `PIPELINE_STAGES`.
- **Size:** trivial. **Verification:** read twice.

### M36: Model pricing table restated

- **Test:** `tools/boss/engine/cost-pricing/src/tests.rs:15` `every_model_has_verified_base_and_cache_rates`
- **Mirrors:** `MODEL_PRICING` (`tools/boss/engine/cost-pricing/src/table.rs:26`, 12 rows), as a 12-row table of the same rates (`:16-29`) and a count (`:30`).
- **Fails how:** Both. A price update is typed twice; a wrong rate copied to both passes.
- **History:** The crate was extracted on 2026-12-10 (mono#4547); earlier history was not followed.
- **Replace with:** Assert relationships the table must satisfy (a cache read costs less than base input; every model the router can pick has a row). If a second entry of prices is intended as a check against the provider's price list, cite that source in the table itself.
- **Size:** small. **Verification:** read twice.

### M37: Audit line prefixes listed beside their own list

- **Test:** `tools/boss/engine/completion/src/reconcile_audit.rs:261` `engine_audit_line_prefixes_cover_every_known_writer`
- **Mirrors:** `ENGINE_AUDIT_LINE_PREFIXES` (`tools/boss/engine/storage-values/src/audit_text.rs:40`), as the same six constants (`:262-269`) and a length check (`:276`). The test's own comment says it does not discover writers.
- **Fails how:** Both. A writer with a new prefix that is added to neither list passes.
- **History:** Not checked.
- **Replace with:** Delete it, or discover the writers (the prefix constants share a naming convention a source scan can find).
- **Size:** small. **Verification:** read twice.

### M38: Outcome variants listed by hand for tag and label checks

- **Tests:**
  - `tools/boss/engine/app/src/app/planner_ops.rs:614` `describe_tag_matches_outcome_tag_for_every_variant` (12 variants at `:615-633`, against the enum at `tools/boss/engine/core/src/populator.rs:180`)
  - `tools/boss/engine/app/src/app/tests/probe_delivery.rs:1300` `dispatch_outcome_labels_are_distinct` (nine variants, against the enum at `tools/boss/engine/app/src/app/probes.rs:389`)
- **Mirrors:** The variants of the two outcome enums named in each row.
- **Fails how:** Missed bug. A new outcome with a colliding label is not examined.
- **History:** Not checked.
- **Replace with:** Build the samples with an exhaustive `match`, or add `ALL`.
- **Size:** small. **Verification:** read twice.

### M39: Review gate predicate restated

- **Test:** `tools/boss/engine/pr-review/src/parsing.rs:1670` `the_gate_is_critical_or_high_or_one_of_four_always_on_categories`
- **Mirrors:** `is_always_on_category` (`tools/boss/engine/pr-review/src/parsing.rs:489`), as a re-typed `matches!` (`:1673-1680`), a count of four (`:1690`) and the test-only lists `ALL_SEVERITIES` (`:1650`), `ALL_CATEGORIES` (`:1657`) and `ALWAYS_ON` (`:1307`). The category enum (`tools/boss/engine/pr-review/src/types.rs:119`) has nine variants and no `ALL`.
- **Fails how:** Both. A deliberate change to the gate is made twice; a tenth category is not in the test-only list.
- **History:** Not checked.
- **Replace with:** Add `ALL` to the two enums. Test the gate on review fixtures (a finding of each class is or is not blocking).
- **Size:** small. **Verification:** read twice.

### M40: Hand-written JSON schema enums compared with hand lists

- **Tests:**
  - `tools/boss/protocol/src/dedup.rs:434` `schema_is_valid_json_with_all_verdict_branches` (four tags at `:441` and a branch count at `:446`, against the enum at `:110` and the hand schema at `:219`)
  - `tools/boss/protocol/src/planner.rs:605` `schema_confidence_enum_matches_confidence_variants` (three variants at `:608`, against the enum at `:87`)
  - `tools/boss/protocol/src/planner.rs:645` `schema_effort_enum_matches_effort_level_minus_max` (four strings at `:650-655`, although `EffortLevel::ALL` exists at `tools/boss/protocol/src/types/common.rs:57`)
- **Mirrors:** The Rust enum behind each schema. The schema is one hand copy and the test's list is another.
- **Fails how:** Both. A new variant needs three edits, and a variant missing from schema and list alike passes.
- **History:** Not checked.
- **Replace with:** Build the schema's enum array from the Rust enum (`ALL` and its string form). Then test the round trip: every variant serializes to something the schema accepts.
- **Size:** small. **Verification:** read twice.

### M41: `ALL` checked against a literal count

- **Test:** `tools/boss/protocol/src/types/cancel_provenance.rs:270` `all_lists_every_variant`
- **Mirrors:** The hand-written `ALL` (`tools/boss/protocol/src/types/cancel_provenance.rs:85`), as a literal 24 (`:301`) and an assertion that `ALL.len()` equals it (`:302`).
- **Fails how:** Both. The count changes with every variant; a variant left out of `ALL` and out of the count passes.
- **History:** Changed once since it was written (mono#3789, then mono#4357).
- **Replace with:** Generate `ALL` with the macro pattern used for `TaskKind` and delete the count. Of the 33 `pub const ALL` lists under `tools/boss/protocol/src/types/`, 29 are written by hand, so the compiler does not tie them to their enums; four are generated.
- **Size:** small. **Verification:** read twice.

### M42: Best-effort probe expectations listed by hand

- **Test:** `tools/boss/protocol/src/types/probe.rs:661` `every_best_effort_expectation_carries_a_caveat_and_no_other_does`
- **Mirrors:** The variants of the expectation enum at `tools/boss/protocol/src/types/probe.rs:29`; the test lists three.
- **Fails how:** Missed bug. A new best-effort expectation without a caveat passes.
- **History:** Not checked.
- **Replace with:** Iterate a generated `ALL` and decide "best effort" with an exhaustive `match`.
- **Size:** trivial. **Verification:** read twice.

### M43: Report table widths typed as numbers

- **Tests:**
  - `tools/boss/cli/src/cost_review_yield.rs:441` `review_yield_tables_have_one_cell_per_header` (literals 11 at `:464` and 10 at `:489`)
  - `tools/boss/cli/src/cost_review_yield.rs:358` `review_yield_role_rows_show_counts_unreadable_reports_and_a_bounded_category_list` (literal 12 at `:407`)
- **Mirrors:** The header arrays in the same file (`tools/boss/cli/src/cost_review_yield.rs:85`, `:128`, `:152`).
- **Fails how:** Both. Adding a column fails; a row that is short by the same amount as the literal passes.
- **History:** Not checked.
- **Replace with:** Compare each row's length with the header array's length.
- **Size:** small. **Verification:** read twice.

### M44: Clippy manifest re-typed field by field

- **Test:** `tools/checkleft/src/external/declarative/tests_bazel_aspect.rs:31` `clippy_manifest_parses_as_bazel_aspect`
- **Mirrors:** The shipped manifest `tools/checkleft/checks/lint/rust.yaml:49`: four build flags, six owner kinds and the other aspect settings, re-typed as expected values.
- **Fails how:** Both. Any deliberate edit to the manifest fails; a wrong flag copied to both passes.
- **History:** Not checked.
- **Replace with:** Assert that the shipped manifest parses and has the structural properties the executor needs. The behaviour of the flags belongs to the executor tests.
- **Size:** small. **Verification:** read twice.

### M45: Pinned npm tool versions re-typed in thirteen tests

- **Tests:**
  - `tools/checkleft/src/external/declarative/tests_lint_js.rs:43` `lint_js_needs_npm_default_pinned_to_10_5_0_without_host_fallback`
  - `tools/checkleft/src/external/declarative/tests_lint_js.rs:109` `lint_js_npm_default_resolves_to_npx_with_pinned_version`
  - `tools/checkleft/src/external/declarative/tests_prettier.rs:108` `prettier_needs_npm_default_pinned_to_3_8_4_without_host_fallback`
  - `tools/checkleft/src/external/declarative/tests_prettier.rs:127` `npm_default_resolves_to_npx_with_pinned_version_spec`
  - `tools/checkleft/src/external/declarative/tests_prettier.rs:460` `npm_default_resolved_binary_has_correct_display_invocation`
  - `tools/checkleft/src/external/declarative/tests_format_biome.rs:89` `format_biome_needs_npm_default_pinned_to_2_5_0_without_host_fallback`
  - `tools/checkleft/src/external/declarative/tests_format_biome.rs:148` `format_biome_npm_default_resolves_to_npx_with_pinned_version`
  - `tools/checkleft/src/external/declarative/tests_lint_biome.rs:88` `lint_biome_needs_npm_default_pinned_to_2_5_0_without_host_fallback`
  - `tools/checkleft/src/external/declarative/tests_lint_biome.rs:151` `lint_biome_npm_default_resolves_to_npx_with_pinned_version`
  - `tools/checkleft/src/external/declarative/tests_format_oxc.rs:78` `format_oxc_needs_npm_default_pinned_to_0_55_0_without_host_fallback`
  - `tools/checkleft/src/external/declarative/tests_format_oxc.rs:150` `format_oxc_npm_default_resolves_to_npx_with_pinned_version`
  - `tools/checkleft/src/external/declarative/tests_lint_oxc.rs:104` `lint_oxc_needs_npm_default_pinned_to_1_70_0_without_host_fallback`
  - `tools/checkleft/src/external/declarative/tests_lint_oxc.rs:151` `lint_oxc_npm_default_resolves_to_npx_with_pinned_version`
- **Mirrors:** The `version:` line of each shipped manifest (`tools/checkleft/checks/lint/js.yaml:46`, `tools/checkleft/checks/format/prettier.yaml:38`, `tools/checkleft/checks/format/biome.yaml:47`, `tools/checkleft/checks/lint/biome.yaml:45`, `tools/checkleft/checks/format/oxc.yaml:63`, `tools/checkleft/checks/lint/oxc.yaml:53`). Six `*_manifest_with_path_default` helpers also replace a re-typed `needs:` block by text.
- **Fails how:** False failure on every tool version bump, in two or three tests per tool.
- **History:** Not checked.
- **Replace with:** Read the version from the parsed manifest inside the test, and build the path-default variant by editing the parsed structure instead of replacing text.
- **Size:** small. **Verification:** read twice.

### M46: Lease TTL pinned three times, never compared across crates

- **Tests:**
  - `tools/cube/src/app/tests/lease_tests.rs:26` `default_lease_ttl_is_24_hours` (`24 * 60 * 60` against `DEFAULT_LEASE_TTL_SECS` (`tools/cube/src/app/workspace.rs:80`))
  - `tools/boss/engine/core/src/cube_lease_heartbeat_tests.rs:520` `lease_ttl_secs_is_24_hours_matching_cube_default` (against `LEASE_TTL_SECS` (`tools/boss/engine/host-execution/src/cube.rs:35`))
  - `tools/boss/engine/host-execution/src/worker/tests.rs:598` `heartbeat_sends_the_engine_owned_lease_ttl` (86400 at `:599` and the string at `:608`)
- **Mirrors:** Two constants that must agree, one in cube and one in the engine. Each test compares one constant with its own literal.
- **Fails how:** Both. A deliberate change is typed three times. The second test's name says the engine matches cube's default, but no test reads both, so the engine and cube can diverge with all three green.
- **History:** Not checked.
- **Replace with:** If the two must agree, define the value once in a crate both depend on, or keep sending it explicitly (the heartbeat already does) and test that the heartbeat carries the constant, not that the constant is 86400.
- **Size:** small. **Verification:** read twice.

### M47: Quota roster covers "every driver" through typed slug lists

- **Tests:**
  - `tools/boss/app-macos/Tests/BossTests/DriverQuotaSectionTests.swift:202` `testRosterAlwaysCoversEveryDriverEvenWhenTheEngineOmitsOne` (six-slug literal at `:212` and a five-slug loop at `:213`)
  - `tools/boss/app-macos/Tests/BossTests/DriverQuotaSectionTests.swift:37` `testHealthyWeekDoesNotHideExhaustedFiveHourWindow` (slug literal at `:48`)
  - `tools/boss/app-macos/Tests/BossTests/DriverQuotaSectionTests.swift:221` `testRosterOnAnEmptySnapshotSaysNotCheckedRatherThanFailed` (count 6 at `:223`)
- **Mirrors:** The cases of `DriverSlug` (`tools/boss/app-macos/Sources/DriverTrafficSplit.swift:9`, which is `CaseIterable`). The production roster at `tools/boss/app-macos/Sources/Settings/DriverQuotaSection.swift:462` is itself a hand list of the six slugs.
- **Fails how:** Both. A seventh driver left out of the production roster and out of the test passes; adding it correctly fails the count.
- **History:** Not checked.
- **Replace with:** Build the production roster from `DriverSlug.allCases`, and have the tests compare with `allCases`.
- **Size:** small. **Verification:** read twice.

### M48: Driver order "matches the engine" without reading the engine

- **Test:** `tools/boss/app-macos/Tests/BossTests/DriverTrafficSplitTests.swift:286` `testDriverOrderMatchesTheEngineBucketLine`
- **Mirrors:** `DriverSlug.allCases` compared with six literals (`:287`). The engine order the name refers to is `DRIVERS_IN_BUCKET_ORDER` (`tools/boss/protocol/src/types/driver_split.rs:144`), which the test never reads.
- **Fails how:** Both. Every driver addition fails it; an engine reorder that the app does not follow passes.
- **History:** Edited by each of the last four driver changes (mono#2616, mono#3565, mono#4323, mono#4416).
- **Replace with:** A parity test that reads the Rust source, in the style of `tools/boss/protocol/tests/worker_roster_parity_test.py` or the `include_str!` comparison at `tools/boss/engine/work-db/src/lib.rs:295`.
- **Size:** trivial. **Verification:** read twice.

### M49: Outcome metric catalog: count, first element and per-case directions

- **Test:** `tools/boss/app-macos/Tests/BossTests/TokenUsageExperimentTests.swift:811` `testOutcomeMetricCatalogDeclaresADirectionForEveryRow`
- **Mirrors:** `FamilyOutcomeMetric` (`tools/boss/app-macos/Sources/TokenUsageOutcomeMetrics.swift:45`), which is `CaseIterable` and whose direction is an exhaustive `switch`. The test types the count 19 (`:812`), the first case (`:813`) and a direction per case (`:818-839`).
- **Fails how:** Both. Every new metric fails the count; a wrong direction copied to both passes.
- **History:** The count line has been edited four times (mono#4075, mono#4105, mono#4093, mono#4341).
- **Replace with:** Drop the count and the per-case table. The exhaustive `switch` already forces a direction for each case; test that a direction drives the verdict the right way on one fixture of each direction.
- **Size:** small. **Verification:** read twice.

### M50: Portrait grid dimensions typed three times

- **Tests:**
  - `tools/boss/app-macos/Tests/BossTests/TrekPortraitGridTests.swift:21` `testGridIsSevenRowsByEightColumnsOfFiftySixUniqueNames` (7, 8 and 56 at `:22-26`)
  - `tools/boss/app-macos/Tests/BossTests/TrekPortraitGridTests.swift:29` `testEveryNameMapsToItsOwnCell` (56 again)
  - `tools/boss/app-macos/Tests/BossTests/TrekPortraitGridTests.swift:68` `testCropRectsAreInBoundsAndNeverShareAPixel` (7 and the two ranges again)
- **Mirrors:** The grid literal at `tools/boss/app-macos/Sources/TrekPortraitGrid.swift:31`.
- **Fails how:** False failure when the grid grows a row.
- **History:** Unchanged since mono#3176.
- **Replace with:** Assert properties of the grid itself (rectangular, names unique, one crop rectangle per name). `tools/boss/protocol/tests/worker_roster_parity_test.py` already compares the grid with the Rust roster and the image.
- **Size:** small. **Verification:** read twice.

### M51: Tool kinds listed by hand for the icon check

- **Test:** `tools/boss/app-macos/Tests/BossTests/CoordinatorChatToolRowTests.swift:168` `testEveryToolKindHasAnIcon`
- **Mirrors:** The cases of the tool kind enum (`tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift:149`), which is not `CaseIterable`. Ten cases are typed at `:169-171`.
- **Fails how:** Missed bug. An eleventh kind without an icon passes.
- **History:** Not checked.
- **Replace with:** Make the enum `CaseIterable` and iterate `allCases`.
- **Size:** trivial. **Verification:** read twice.

### M52: Fleet inventory restated in release tests

- **Tests:**
  - `tools/remote-execution/tests/release_test.py:170` `test_all_thirteen_hosts_preserve_capacity_and_paths` (13 hosts, a slot total of 187 and per-host literals)
  - `tools/remote-execution/tests/release_test.py:182` `test_macos_plist_render_preserves_env_keys_and_worker_name` (eight Mac names, in order)
  - `tools/remote-execution/tests/release_test.py:220` `test_linux_hosts_render_declared_slots_independently_of_template` (five Linux names and a slot table)
  - `tools/remote-execution/tests/release_test.py:613` `test_unrecorded_release_accepts_declared_previous_slots_and_rejects_drift` (slots 16 and previous slots 12)
- **Mirrors:** The fleet inventory, `tools/remote-execution/nativelink/release/hosts.json:5`.
- **Fails how:** Both, mostly false failure. Every host added, removed or resized is typed again here; a wrong slot count copied to both passes.
- **History:** The slot-total line changed four times in four days (mono#4401, mono#4413, mono#4511, mono#4560), and the first test, whose name contains the host count, was renamed in mono#4511.
- **Replace with:** Test rendering and release logic against a small inventory fixture the test owns. Validate the real `hosts.json` with invariants: names are unique, slots are positive, the platform is known, every host renders.
- **Size:** small. **Verification:** read once, citations checked.

### M53: Seventeen NativeLink timeouts typed a third time

- **Test:** `tools/remote-execution/tests/config_test.sh:64` the `expect_setting` block of `//tools/remote-execution:config_test` (`:64-93`)
- **Mirrors:** Seventeen timeout settings in `tools/remote-execution/nativelink/hub.json5` and `tools/remote-execution/nativelink/worker-macos.json5:82`, which are also tabulated in `tools/remote-execution/README.md:216`. The failure message (`:68`) tells the author to change the reason, the README table and this test together.
- **Fails how:** Both. A retune is made in three places. A wrong value copied to all three passes.
- **History:** The block has been edited once since it was written.
- **Replace with:** Keep the documentation half and derive it: check each README row against the value actually in the config. Drop the test's own copy of the numbers.
- **Size:** small. **Verification:** read twice.

### M54: Service units and drop-ins checked line by line

- **Tests:**
  - `tools/remote-execution/tests/config_test.sh:200` the hub unit loop: 13 whole-line literals, against `tools/remote-execution/nativelink/nativelink-macos-hub.service:14`
  - `tools/remote-execution/tests/config_test.sh:222` the hub worker section (`:223-261`, README half `:269-278`), against the drop-in files under `tools/remote-execution/nativelink/headcrash-worker/`
  - `tools/remote-execution/tests/config_test.sh:316` the exporter section: about 20 literals of unit, source and comment text (`:316-371`)
- **Mirrors:** The text of the unit files, drop-ins and exporter scripts named in each row.
- **Fails how:** Both. Any edit to those files fails; nothing checks that a line has the effect its literal implies.
- **History:** Not checked.
- **Replace with:** Keep the few lines that carry a safety reason, each with the reason in its failure message, and assert on the parsed setting instead of the whole line. Drop the rest.
- **Size:** small. **Verification:** read once, citations checked.

### M55: Dashboard panel counts and panel-id tables

- **Tests:**
  - `tools/remote-execution/grafana/test_grafana.py:184` `test_live_exports_and_queue_time` (panel counts 44, 31, 51 and 57, fifteen expressions and titles)
  - `tools/remote-execution/grafana/test_grafana.py:109` `test_nativelink_duration_panels_use_compact_seconds` (reads the panel-id tables at `:30-42`)
  - `tools/remote-execution/grafana/test_grafana.py:122` `test_buildkite_duration_panels_use_compact_seconds`
  - `tools/remote-execution/grafana/test_grafana.py:138` `test_fseventsd_duration_fields_use_compact_seconds`
  - `tools/remote-execution/grafana/test_grafana.py:152` `test_sub_millisecond_histogram_durations_use_compact_seconds`
  - `tools/remote-execution/tests/config_test.sh:483` the embedded dashboard check: `len(panels) >= 50` and 37 panel ids (`:509-510`)
- **Mirrors:** The dashboards under `tools/remote-execution/grafana/dashboards/`, for example `tools/remote-execution/grafana/dashboards/nativelink-overview.json` (51 panels).
- **Fails how:** Both. Adding a panel fails a count; a new duration panel with the wrong unit is not in the id table and passes.
- **History:** The panel counts were edited in mono#3864 and mono#4363; the `len(panels)` floor in mono#3956.
- **Replace with:** Decide which panels are durations from the panel itself (its expression or unit family) and assert the unit rule for all of them. Drop the counts.
- **Size:** small. **Verification:** read once, citations checked.

### M56: Volume alert rules and panels counted and searched

- **Test:** `tools/remote-execution/tests/volume_probe_test.py:125` `test_alerts_and_dashboard_cover_stalls_and_missing_monitor`
- **Mirrors:** `tools/remote-execution/grafana/alerting/nativelink-volumes.yaml:19`: two counts of five, six substrings and the panel ids 60 and 61.
- **Fails how:** Both. A sixth rule fails; a rule that names a metric the probe does not emit passes.
- **History:** Not checked.
- **Replace with:** Derive the metric names from the probe and assert that every rule refers to one of them and has a no-data policy.
- **Size:** small. **Verification:** read once, citations checked.

### M57: Alert preview cases typed pair by pair

- **Test:** `tools/remote-execution/tests/fseventsd_monitor_test.py:1646` `test_the_preview_replaces_every_source_series`
- **Mirrors:** `tools/remote-execution/grafana/preview-fseventsd-alerts.py:22`: 16 pairs of case and expected series (`:1663-1678`), a count of five (`:1649`) and three rule ids (`:1651-1653`).
- **Fails how:** Both. A new alert rule is not previewed and the test does not notice, while a rename fails it.
- **History:** Not checked.
- **Replace with:** Read the series from the alert rules file and assert the preview replaces each one.
- **Size:** small. **Verification:** read once, citations checked.

### M58: Setup scripts checked by searching their text

- **Tests:**
  - `tools/remote-execution/prometheus/test_prometheus.py:316` `test_ubuntu_setup_supports_hub_and_worker_modes` (ten substring checks; the first is satisfied by the header comment at `tools/remote-execution/node_exporter/setup-ubuntu.sh:3`)
  - `tools/remote-execution/prometheus/test_prometheus.py:308` `test_macos_setup_migrates_homebrew_service` (four substring checks)
- **Mirrors:** The text of the two setup scripts under `tools/remote-execution/node_exporter/`. Neither script is run.
- **Fails how:** Both. A reworded line fails; a script that no longer does what the line says passes.
- **History:** Not checked.
- **Replace with:** Run each script in a temporary root with `systemctl`, `apt-get` and `brew` stubbed, and assert on the files and commands it produces.
- **Size:** medium. **Verification:** read once, citations checked.

### M59: `release.toml` values restated

- **Test:** `.buildkite/steps/tests/boss_head_release_tag_test.sh:38` the `release.toml` block of `//.buildkite/steps/tests:boss_head_release_tag_test`: three literals (`:41-43`) and ten required paths (`:44-54`)
- **Mirrors:** `tools/boss/release.toml:8` and the path list that follows it.
- **Fails how:** Both. A new watched path fails here; a path missing from both is not noticed.
- **History:** Not checked.
- **Replace with:** Test the tagging script against a fixture `release.toml`. For the real file, assert only that it parses and has the keys the script reads.
- **Size:** small. **Verification:** read once, citations checked.

### M60: Release script order checked by searching for six fragments

- **Test:** `.buildkite/steps/tests/boss_head_release_tag_test.sh:504` the source-order block: six literal fragments (`:508-527`)
- **Mirrors:** Lines of `.buildkite/steps/boss-release-skip.sh:30` and `.buildkite/steps/boss-release.sh:36` (also `:53`, `:92`, `:102`).
- **Fails how:** False failure on any rewording. The order of text in a file is also not the order of execution.
- **History:** Not checked.
- **Replace with:** Run the script with stubbed commands that record their invocation, and assert on the recorded order.
- **Size:** small. **Verification:** read once, citations checked.

### M61: Pipeline steps counted and listed

- **Test:** `.buildkite/steps/tests/mac_app_build_decision_test.py:643` `test_release_upload_and_verification_gates`
- **Mirrors:** The steps of `.buildkite/pipeline.yml:30`: a count of ten, a list of keys and the `if` strings.
- **Fails how:** Both, mostly false failure: any new pipeline step fails a test about release gating.
- **History:** Not checked.
- **Replace with:** Select the steps by property and assert the gating relationships (upload waits for verification; each release step carries the release condition).
- **Size:** small. **Verification:** read once, citations checked.

### M62: Adapter version literal

- **Test:** `tools/boss/claude-agent-acp/adapter_test.sh:5` the version literal in `//tools/boss/claude-agent-acp:adapter_test`, typed at `:5` and `:12`
- **Mirrors:** The version string at `tools/boss/claude-agent-acp/native-launch.patch:386`.
- **Fails how:** False failure on every revision of the patch.
- **History:** Edited three times in five days (mono#4200, mono#4228, mono#4439).
- **Replace with:** Read the version from the patch in the test, or from one version file both use.
- **Size:** trivial. **Verification:** read once, citations checked.

## Tier 3: low-harm restatements

- **M63** `tools/boss/engine/effort/src/lib.rs:65` `routing_table_covers_every_effort_reasoning_and_kind`; `:1479` `no_effort_level_ever_defaults_to_haiku`; `:2564` `standard_reasoning_stays_on_sonnet_at_every_effort_level`; `:2528` `investigation_reasoning_uses_effort_aware_model_with_mapped_effort`; `tools/boss/engine/effort/src/investigation_routing_tests.rs:313` `investigation_defaults_and_pins_apply_to_every_row_execution`; `:28` `qualification_is_arm_independent_and_excludes_unaffected_launches`. **Mirrors:** Hand lists of effort levels and reasoning modes, although `EffortLevel::ALL` (`tools/boss/protocol/src/types/common.rs:57`) and `ReasoningMode::ALL` (`tools/boss/protocol/src/types/common.rs:134`) exist. Complete today. **Fails how:** Missed bug: a new level is skipped. **Replace with:** Iterate `ALL`. **Size:** trivial. **Verification:** first four read twice; the rest read once, citations checked.

- **M64** `tools/cube/src/config.rs:461` `pool_defaults_are_the_documented_ones`. **Mirrors:** The default artifact directories (`tools/cube/src/config.rs:213`), re-typed at `:465`. **Fails how:** False failure on a deliberate change of default. **Replace with:** Delete the line, or test that a build artifact directory is in fact skipped. **Size:** trivial. **Verification:** read twice.

- **M65** `tools/boss/engine/driver-quota/src/probes.rs:200` `unset_list_matches_the_driver_contract`. **Mirrors:** Its own constant (`tools/boss/engine/driver-quota/src/probes.rs:55`). The driver contract in the name is `tools/boss/engine/driver/src/claude.rs:806`, which the test does not read. **Fails how:** Both: a change is typed twice, and divergence from the driver is not seen. **Replace with:** Share one constant with the driver crate, or delete the test. **Size:** trivial. **Verification:** read twice.

- **M66** `tools/boss/engine/host-execution/src/worker/tests.rs:974` `brief_budget_covers_every_launcher_stage_with_a_margin`. **Mirrors:** The definition of the budget (`tools/boss/engine/host-execution/src/worker.rs:37`), re-computed with the same terms. **Fails how:** False failure on a deliberate retune. **Replace with:** Delete, or assert the property (the budget exceeds the sum of the stage bounds) from the stage constants. **Size:** trivial. **Verification:** read twice.

- **M67** `tools/boss/engine/deterministic-resolvers/src/registry.rs:692` `empty_rules_give_the_same_resolvers_as_the_builtins`. **Mirrors:** The built-in resolver classes, as four literals (`:699-702`). **Fails how:** False failure when a resolver class is added. **Replace with:** Compare the two registries with each other, which is what the name says. **Size:** trivial. **Verification:** read twice.

- **M68** `tools/boss/engine/codex-hook-trust/src/lib.rs:1816` `listen_args_put_the_server_on_stdio`. **Mirrors:** `APP_SERVER_ARGS` (`tools/boss/engine/codex-hook-trust/src/lib.rs:1304`). **Fails how:** False failure on a deliberate change. **Replace with:** Delete; the behaviour tests that launch the server cover it. **Size:** trivial. **Verification:** read twice.

- **M69** `tools/boss/engine/storage-values/src/progression.rs:206` `defaults_are_the_design_placeholders`. **Mirrors:** Eight default constants (`tools/boss/engine/storage-values/src/progression.rs:166`), re-typed at `:208-215`. A ninth default (`:179`) is not covered. **Fails how:** False failure on a retune. **Replace with:** Delete. **Size:** trivial. **Verification:** read twice.

- **M70** `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs:504` `proposal_kinds_split_into_worker_only_shared_and_progression_verbs`. **Mirrors:** The length of `PROGRESSION_VERBS` (`tools/boss/protocol/src/types/proposal.rs:104`), as a literal 9 (`:523`). **Fails how:** Both: a new verb fails the count; the count says nothing about membership. **Replace with:** Drop the count; the partition assertions around it already use the predicate. **Size:** trivial. **Verification:** read twice.

- **M71** `tools/boss/engine/merge-poller/src/tests/pass_fairness_tests.rs:854` `every_upkeep_subphase_leads_within_one_rotation`. **Mirrors:** The number and order of upkeep phases (`tools/boss/engine/merge-poller/src/pass.rs:101`), as a literal 6 three times and one positional check. **Fails how:** False failure when a phase is added. **Replace with:** Use the length of the phase order the test already has. **Size:** trivial. **Verification:** read twice.

- **M72** `tools/boss/engine/structured-output/src/lib.rs:346` `every_kind_has_a_distinct_slug`. **Mirrors:** The hand-written `all()` (`tools/boss/engine/structured-output/src/lib.rs:122`), as a literal 5. **Fails how:** Both: the count changes with each kind and cannot tell whether `all()` gained it. **Replace with:** Generate `all()` from the enum; keep the distinctness check, drop the count. **Size:** trivial. **Verification:** read twice.

- **M73** `tools/boss/engine/pr-review/src/review_yield.rs:929` `an_empty_window_still_reports_every_phase_in_order` (length 5 at `:946`); `:1393` `rows_split_by_the_recorded_arm_and_each_arm_gets_every_phase` (length 4 at `:1433`). **Mirrors:** The lengths of `ReviewYieldPhase::ALL` (`tools/boss/protocol/src/types/review_yield.rs:49`) and `DeepCriterion::ALL` (`tools/boss/protocol/src/types/review_yield.rs:98`). **Fails how:** False failure when a phase or criterion is added. **Replace with:** Compare with `ALL.len()`. **Size:** trivial. **Verification:** read twice.

- **M74** `tools/boss/engine/network-verification/src/probe.rs:1105` `the_worst_case_is_the_sum_of_every_stage_bound`. **Mirrors:** The default probe limits (`tools/boss/engine/network-verification/src/probe.rs:51`), as the arithmetic `3 + 5 * 3 + 10`. **Fails how:** False failure on a retune. **Replace with:** Compute the sum from the default limits' fields. **Size:** trivial. **Verification:** read twice.

- **M75** `tools/boss/engine/merge-poller/src/tests/probe_chunk_tests.rs:343` `shallow_probes_ask_for_lifecycle_only_in_larger_chunks` (the chunk size equals 100 (`:361`), against `tools/boss/engine/merge-poller/src/probe.rs:251`); `tools/boss/engine/merge-poller/src/tests/probe_tier_tests.rs:892` `memory_forgets_untracked_prs_and_never_remembers_an_unmerged_verdict` (the dormancy period equals fourteen days (`:910`), against `tools/boss/engine/merge-poller/src/probe_tier.rs:38`). **Mirrors:** One constant each, inside tests that otherwise check behaviour. **Fails how:** False failure on a retune. **Replace with:** Delete the two lines. **Size:** trivial. **Verification:** read twice.

- **M76** `tools/boss/engine/app/src/app/tests/t02.rs:2582` `segment_to_wire_all_roles`. **Mirrors:** Five role pairs, against the exhaustive `match` at `tools/boss/engine/app/src/app/handler_helpers.rs:1851`. **Fails how:** False failure on a deliberate rename; a sixth role is not covered. **Replace with:** Delete, or round-trip through the wire type. **Size:** trivial. **Verification:** read twice.

- **M77** `tools/boss/engine/app/src/app/coordinator_auto_upgrade.rs:345` `idle_threshold_is_fifteen_minutes`. **Mirrors:** The constant at `tools/boss/engine/app/src/app/coordinator_auto_upgrade.rs:18`. **Fails how:** False failure on a retune. **Replace with:** Delete. **Size:** trivial. **Verification:** read twice.

- **M78** `tools/checkleft/src/checks/code_patterns/mod.rs:131` `java_definition_globs_are_exactly_star_star_slash_star_dot_java`. **Mirrors:** The glob constant at `tools/checkleft/src/checks/code_patterns/mod.rs:78`. **Fails how:** False failure on a deliberate change. **Replace with:** Delete. **Size:** trivial. **Verification:** read twice.

- **M79** `tools/boss/engine/core/src/coordinator_tests/stacked_restore_retry.rs:253` `every_integrity_verdict_retains_saved_work_and_allows_fresh_dispatch`. **Mirrors:** The two variants of the integrity verdict (`tools/boss/engine/recovery/src/execution_bookmark.rs:51`). Complete today. **Fails how:** Missed bug: a third verdict is skipped. **Replace with:** Exhaustive `match` or `ALL`. **Size:** trivial. **Verification:** read once, citations checked.

- **M80** `tools/boss/app-macos/Tests/UpdateCore/UpdateModelTests.swift:47` `testUpdateModeAllCasesCount` (`allCases.count == 3`, against `tools/boss/app-macos/Sources/UpdateCore/UpdateModel.swift:21`); `tools/boss/app-macos/Tests/BossTests/NavigatorSelectionTests.swift:95` `testReadyIsTheFirstNavigatorSectionAndCountsLikeTheOthers` (five section titles in its first assertion, against `tools/boss/app-macos/Sources/Models+Navigator.swift:9`); `tools/boss/app-macos/Tests/BossTests/KanbanBoardStyleTests.swift:32` `testClassicDisplayNameIsLegacy` (four display names, against `tools/boss/app-macos/Sources/KanbanBoardStyle.swift:38`); `tools/boss/app-macos/Tests/BossTests/ProductCreateFormCopyTests.swift:17` `testPlaceholderLabelsFieldAsOptional` (one placeholder string, against `tools/boss/app-macos/Sources/Models+WorkBoard.swift:169`); `tools/boss/app-macos/Tests/CrashWatchdog/CrashWatchdogTests.swift:84` `testTimeoutExitCodeMirrorsSigalrmTermination` (`128 + SIGALRM`, the same expression as `tools/boss/app-macos/Sources/CrashWatchdog/CrashWatchdog.swift:98`). **Mirrors:** A count, display strings or an expression copied from the source named in each case. **Fails how:** False failure on a deliberate wording or enum change. **Replace with:** Delete each, or keep one behavioural assertion where there is one to make (the watchdog's exit code can be observed by running it). **Size:** trivial. **Verification:** read twice.

- **M81** `.buildkite/steps/tests/disk_cache_gc_cap_test.sh:180` two disk-cache paths (`:182-183`, again at `:298-299`), against `.ci.bazelrc`; `.buildkite/steps/tests/bazel_startup_flags_test.sh:62` the idle timeout of 300 seconds, repeated in about nine expected strings, against `.buildkite/steps/bazel-startup-flags.sh:27`; `.buildkite/steps/tests/mac_app_build_decision_test.py:805` `test_script_names_the_fragments_and_the_step_key` (three shell assignments, against `.buildkite/steps/mac-app-build-decide.sh:35`). **Mirrors:** Literals of the CI scripts and config named in each case. **Fails how:** False failure on a deliberate change; the first also passes when both copies are wrong. **Replace with:** Read the value from the script or config under test, or assert on behaviour with the value passed in. **Size:** trivial. **Verification:** read once, citations checked.

- **M82** `tools/remote-execution/prometheus/test_prometheus.py:50` `test_versioned_config_is_valid` (eight job names and six values, against `tools/remote-execution/prometheus/prometheus.yml`; `tools/remote-execution/prometheus/validate.py:13` holds a third copy of the job list); `:300` `test_scripts_never_bind_wildcard` (three script names instead of the contents of `tools/remote-execution/node_exporter/`; a fourth script would not be checked); `tools/remote-execution/runbooks/serve_test.py:365` `test_linux_page_a0_k9_k12_and_no_macos_heading` (step ids and hosts of `tools/remote-execution/runbooks/ci-worker-runbook.md`); `:358` `test_section_n_is_reference_text_not_tickable_steps` (seven step labels (`:361-363`)); `tools/boss/docs/evaluations/automatic-pr-review-guides/corpus_recipe_test.py:19` `test_saved_comparisons_and_current_prompt_budgets` (`len(cases) == 6` (`:20`), against `tools/boss/docs/evaluations/automatic-pr-review-guides/corpus-manifest.json`). **Mirrors:** Names, labels and counts of the files named in each case. **Fails how:** False failure on a correct edit of those files; the script-name list also misses a new script. **Replace with:** Use the validator's job list in the test, list the directory, and parse the runbook in a small fixture instead of pinning the real one's step ids. **Size:** trivial. **Verification:** read once, citations checked.

## Borderline cases

These have a mirror's shape, and a reason to exist that a plain mirror lacks. They are grouped by that reason. None is counted in the mirror totals. Unless an entry says otherwise, each was read once by the sweep and its citations were checked by the script; the statements that a list is already short were recounted.

### Deliberate tripwires: permissions, security and forced decisions

A reviewed second copy is the point of these tests: widening an allow list or adding a request should take a deliberate edit in two places that a reviewer can see. They have a mirror's failure modes all the same. None is recommended for removal. Where a change is suggested, it is to discover the population and keep only the decision typed by hand.

- **B01** `tools/boss/engine/worker-settings/src/workspace_files/tests/answer_agent.rs:75` `answer_agent_allow_list_is_exactly_the_reduced_table`; `tools/boss/engine/worker-settings/src/workspace_files/tests/progression.rs:48` `progression_allow_list_is_exactly_the_reduced_table`; `:74` `progression_deny_belt_is_exactly_this_set`. Allow and deny tables for restricted workers (7, 13 and 55 entries), re-typed against `tools/boss/engine/driver/src/capability_rules.rs:42`, `:81` and `:100`. Keep: an exact second copy makes any widening of a permission visible in review. **Size if changed:** small.

- **B02** `tools/boss/engine/core/src/conformance/claude_goldens.rs:335` `golden_deny_rules_standard_worker`. 17 deny rules for a standard worker, against `tools/boss/engine/worker-settings/src/workspace_files.rs:532`. Same reasoning. **Size if changed:** small.

- **B03** `tools/boss/engine/driver/src/agy/permissions_tests.rs:354` `progression_grants_are_the_shared_table_with_no_vcs_or_cube`. Asserts that the progression grants are the shared table (`tools/boss/engine/driver/src/capability_rules.rs:81`) and contain no version-control or cube command. The exclusion half is policy; the equality half is a copy. **Size if changed:** small.

- **B04** `tools/boss/engine/driver/src/codex_tests.rs:338` `codex_declares_design_capability_set`; `tools/boss/engine/driver/src/grok/tests.rs:464` `grok_declares_design_capability_set`; `tools/boss/engine/driver/src/agy.rs:1180` `declares_v1_capability_set_with_measured_omissions`. Each driver's capability set re-typed (against `tools/boss/engine/driver/src/codex.rs:1932`, `tools/boss/engine/driver/src/grok.rs:324` and `tools/boss/engine/driver/src/agy.rs:188`). The omissions are measured limits of the vendor tool and worth pinning; the list of what is provided restates the declaration. **Size if changed:** small.

- **B05** `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs:389` `every_frontend_request_variant_has_an_explicit_decision_for_both_tiers`. Fixture lists of 41, 13 and 34 request variants (`:16-386`) with a floor of 200 decisions, against `request_contract()` (`tools/boss/protocol/src/request_contract.rs:267`). A deliberate security tripwire: a new request has to be classified for both tiers. It would be stronger if the variants were discovered and only the decisions typed. **Size if changed:** medium.

- **B06** `tools/boss/protocol/src/request_contract_tests.rs:141` `live_lane_is_exactly_the_audited_local_only_set`. An audited allow list of 11 requests permitted on the live lane (`:123`), against `live_variants()` (`tools/boss/protocol/src/request_contract.rs:257`). Keep. This is the review gate that M27 should lean on. **Size if changed:** small.

- **B07** `tools/boss/engine/worker-bin/src/lib.rs:1227` `writes_boss_without_bossctl`. Launcher names must equal `boss`, `cube`, `checkleft` (`:1241`, against `:165`). The point is that `bossctl` is absent; the equality is stricter than the claim and fails when a launcher is added. **Size if changed:** small.

- **B08** `tools/boss/engine/core/tests/tmux_only_surface_test.py:33` `VIEWER_REQUESTS` in `//tools/boss/engine/core:tmux_only_surface_test`. Seven request names the app may receive, against the enum at `tools/boss/protocol/src/engine_app.rs:250`. A deliberate allow list with a stated reason (the app stays a viewer); it is also a full second copy of the enum. **Size if changed:** small.

- **B09** `.buildkite/steps/tests/boss_release_signing_flow_test.sh:41` `SETTING_NAMES` in `//.buildkite/steps/tests:boss_release_signing_flow_test`. Names of signing secrets that must not reach the build, against `.buildkite/steps/boss-signing-env.sh:62` and `:78`. The names are an external contract, but the claim is that no signing secret leaks, which is an "every" claim over a hand copy. The list could be read from the env script. **Size if changed:** small.

- **B10** `tools/repobin/shim/repobin_shim_test.sh:306` sections 14 and 15 of `//tools/repobin/shim:repobin_shim_test`. The four engine-owned names the shim must skip, against `tools/repobin/shim/workspace-shim-policy:9`. A deliberate denylist with a safety reason. **Size if changed:** small.

- **B11** `tools/test-sandbox/linux_policy_source_test.sh:49` the scrubbed-secret list in `//tools/test-sandbox:linux_policy_source_test`. Three secret names and literal config lines, against `.bazelrc:355` and the wrapper's own list of seven (`tools/test-sandbox/hermetic_test_wrapper.sh:16`). Sandbox policy that cannot be exercised on a Mac, so pinning text is reasonable; the three names do not cover the set they stand for. **Size if changed:** small.

- **B12** `tools/checkleft/src/external/runtime/tests.rs:1250` `bundled_check_triggers_match_what_the_checks_report_on`. A list of one check name, against the `match` at `tools/checkleft/src/external/bundled.rs:219`. A deliberate tripwire for a trigger that must be revisited when a bundled check is added. **Size if changed:** trivial.

- **B13** `tools/boss/app-macos/Tests/BossTests/WorkCardSnapshotTests.swift:150` `testWorkTaskStoredPropertyClassificationIsExhaustive`; `tools/boss/app-macos/Tests/BossTests/WorkerSlotSnapshotTests.swift:218` `testWorkerLiveStateStoredPropertyClassificationIsExhaustive`. Every stored property of a model must appear in a hand classification, checked against `Mirror(reflecting:)` of the type (`tools/boss/app-macos/Sources/Models.swift:17`, `tools/boss/app-macos/Sources/Models+WorkerActivity.swift:14`). The population is discovered and only the decision is typed, which is the right shape. Listed because the lists are long. **Size if changed:** medium.

### Pins of stored, wire, exit-code and command-line strings

The string is written to disk, sent to another process, returned as an exit status or typed by a user, so a rename is a compatibility break and a hand-typed second copy is the contract. These stay. Some claim to pin every value and do not; that is noted where it applies.

- **B14** `tools/boss/engine/dispatch-events/src/lib.rs:1887` `stage_as_str_pins_exact_snake_case_identifiers`. Pins the stored name of 60 stages, one assertion each, under a comment that says to pin every variant; `Stage::ALL` (`:874`) has 68. Keep the pins, and add a loop over `ALL` that fails for a stage without one. **Size if changed:** medium.

- **B15** `tools/boss/engine/core/src/unpark_reconcile/tests/trace.rs:23` `step_names_are_stable`. Nine step names that appear in stored traces, against `tools/boss/engine/core/src/unpark_reconcile/sequence.rs:33`. **Size if changed:** trivial.

- **B16** `tools/boss/engine/core/src/ipc_log.rs:157` `request_kind_covers_every_variant`; `:225` `response_kind_covers_every_variant`. Seven pairs each of message and log label, against the functions at `:118` and `:130` and the enums at `tools/boss/protocol/src/engine_app.rs:250` and `:269`. The hand list does not force a new variant to be covered. **Size if changed:** small.

- **B17** `tools/boss/engine/driver/src/codex_tests.rs:210` `codex_descriptor_matches_design`; `tools/boss/engine/driver/src/grok/tests.rs:409` `grok_descriptor_matches_design`; `tools/boss/engine/driver/src/agy.rs:842` `descriptor_matches_the_seed_contract`; `tools/boss/engine/driver/src/claude.rs:1760` `claude_descriptor_slug_is_claude`. Each driver's descriptor re-typed (against `tools/boss/engine/driver/src/codex.rs:343`, `tools/boss/engine/driver/src/grok.rs:102`, `tools/boss/engine/driver/src/agy.rs:104` and `tools/boss/engine/driver/src/claude.rs:175`). The slug is stored and is a real pin; the other fields restate the descriptor. **Size if changed:** small.

- **B18** `tools/boss/protocol/src/worker_names.rs:87` `existing_roster_names_are_stable_and_picard_is_reserved`; `tools/boss/app-macos/Tests/BossTests/TrekPortraitGridTests.swift:53` `testWorkerCrewIsGridOrderWithoutTheCoordinator`. The first forty worker names, pinned because the roster (`tools/boss/protocol/src/worker_names.rs:24`) is append-only and names are stored. Deliberate. The count of 55 beside each is the mirror half; in the Rust test it has been edited five times (mono#229, mono#2544, mono#2896, mono#3176, mono#3191). **Size if changed:** small.

- **B19** `tools/boss/protocol/src/types/tests.rs:1456` `automatic_revision_prefixes_exclude_owner_recovery_stamps`. Stored description prefixes, against `tools/boss/protocol/src/types/common.rs:481`. **Size if changed:** trivial.

- **B20** `tools/boss/app-macos/Tests/BossTests/ReviewSectionsTests.swift:265` `testReviewSectionWireValuesParse`; `tools/boss/app-macos/Tests/BossTests/WorkCardStatusTests.swift:335` `testEveryAIReviewWireState`. Wire values typed in the app's tests (against `tools/boss/app-macos/Sources/Models+WorkBoard.swift:82` and `tools/boss/app-macos/Sources/WorkCardStatus.swift:347`). A real contract, pinned on the Swift side only; the Rust side is `tools/boss/protocol/src/types/review_section.rs:13`. **Size if changed:** trivial.

- **B21** `tools/boss/engine/review-guide/src/lib.rs:89` `update_template_is_versioned_and_pinned`. A prompt template pinned together with its version, so that an edit forces a version bump. The version literal is typed again at `:1070` and `:1091`. **Size if changed:** small.

- **B22** `tools/boss/spoke-package/tests/runbook.rs:28` `it_documents_every_failure_code_with_its_exit_status`; `tools/boss/spoke-package/src/bootstrap.rs:647` `every_failure_has_its_own_exit_status`. The same nine-sample failure array appears in both tests, against the enum at `tools/boss/spoke-package/src/bootstrap.rs:60`. Exit statuses are a public surface of the installer; the duplicated sample list is the mirror part. **Size if changed:** small.

- **B23** `tools/boss/engine/merge-poller/src/ci_infra_triage_tests.rs:1688` `infra_retry_flag_name_matches_the_registered_constant`. A stored flag name, against `tools/boss/engine/feature-flags/src/flags/ci_infra_failure_retry.rs:7`. **Size if changed:** trivial.

- **B24** `tools/boss/cli/src/tests.rs:504` `status_vocab_maps_stored_to_board_names`; `:516` `status_vocab_maps_board_names_to_stored`; `:59` `move_target_maps_board_names_to_stored`; `:69` `task_status_arg_maps_board_names_to_stored`. Tables of the status words the command line accepts, against `tools/boss/cli/src/status_args.rs:129` and the labels at `tools/boss/protocol/src/types/task.rs:203`. A public command-line vocabulary, so a pin is defensible; the tables are full second copies. **Size if changed:** small.

- **B25** `tools/remote-execution/tests/config_test.sh:546` the alert half of the embedded dashboard check. Nine alert rule ids and some expression text, against `tools/remote-execution/grafana/alerting/nativelink-hub.yaml:47`. Rule ids are identities in Grafana's database, so pinning them is legitimate; the expression fragments restate the file. **Size if changed:** small.

- **B26** `tools/remote-execution/tests/fseventsd_monitor_test.py:1617` `test_alert_rules_follow_the_provisioning_conventions`. Five rule ids in order, with positional no-data states, against `tools/remote-execution/grafana/alerting/mac-fseventsd.yaml:68`. The ids are a legitimate pin; the exact ordered list and the multiplication by five are a mirror. **Size if changed:** small.

### Pins of another program's strings and versions

The production constant is itself a measurement of a tool the repository does not control: a vendor CLI's screen text, its hook names, a version floor, a log line. Typing it again in a test adds little, but a change to it should be deliberate and backed by new evidence. The durable pin is a captured fixture, and most of these have one beside them.

- **B27** `tools/boss/engine/driver/src/codex/pane_monitor.rs:117` `codex_pane_monitor_spec_matches_measured_literals`; `tools/boss/engine/driver/src/grok/tests.rs:518` `grok_pane_monitor_spec_matches_ghosttykit_investigation`; `tools/boss/engine/driver/src/claude.rs:1769` `claude_pane_monitor_spec_reproduces_historical_literals`; `tools/boss/engine/driver/src/agy.rs:2005` `pane_monitor_spec_carries_the_measured_markers`. Screen markers of each vendor CLI re-typed (against `tools/boss/engine/driver/src/codex/pane_monitor.rs:67`, `tools/boss/engine/driver/src/grok.rs:410`, `tools/boss/engine/driver/src/claude.rs:961` and `tools/boss/engine/driver/src/agy.rs:236`). The real pin is the captured screen fixtures. **Size if changed:** small.

- **B28** `tools/boss/engine/driver/src/claude.rs:1821` `observation_wiring_covers_all_seven_lifecycle_events`; `tools/boss/engine/driver/src/agy/forwarder_tests.rs:67` `every_event_is_wired_to_one_forwarder_entry_with_a_timeout`. Hook event names of the vendor tool, against `tools/boss/engine/driver/src/claude.rs:215` and `tools/boss/engine/driver/src/agy/hooks.rs:52`. **Size if changed:** small.

- **B29** `tools/boss/engine/driver/src/kiro/model_menu_tests.rs:57` `claude_maps_all_five_boss_levels_and_ergo_records_effort_as_unsupported`. The model menu and effort values of the vendor tool, against `tools/boss/engine/driver/src/kiro/model_menu.rs:87`. **Size if changed:** small.

- **B30** `tools/boss/engine/core/src/conformance/kiro_goldens.rs:105` `admitted_kiro_cli_and_kas_versions_enforce_major_floor`. Admitted version floors, against `tools/boss/engine/driver/src/kiro/environment.rs:25`. **Size if changed:** trivial.

- **B31** `tools/boss/engine/core/src/conformance/guard_conformance.rs:187` `codex_dispatched_models_have_covered_tool_mode`. A hand list of the models dispatched to one driver, checked for tool-mode coverage. **Size if changed:** small.

- **B32** `tools/boss/docs/investigations/kiro-driver-artifacts/evidence_test.py:170` `test_capability_mediation_allow_deny_across_all_nine_tools`. Frozen evidence from a recorded qualification run (three more tests in the file have the same shape). Counts that describe the recording are fine. Values that also exist in `tools/boss/engine/driver/src/kiro/profile.rs:103` are typed by hand, although that file is among the test's inputs. **Size if changed:** small.

- **B33** `tools/remote-execution/tests/config_test.sh:383` the journal message loop. Three NativeLink log lines that two scripts must both recognise (`tools/remote-execution/nativelink/hub-health.sh:224`, `tools/remote-execution/nativelink/worker-slots-exporter.py:416`). The agreement between the scripts is a real need; the hand list of three decides which messages it covers. **Size if changed:** small.

### Twins and hand models that are never compared with the original

Each of these says, in its name or a comment, that a value matches something in another language, crate or script. The test compares the local copy with a literal and never reads the other side, so the two can drift with every test green. The local pin is harmless; the claim is what is wrong. The fix is a parity test that reads both sides. The repository has two working examples: `tools/boss/protocol/tests/worker_roster_parity_test.py`, and the `include_str!` comparison with Swift source at `tools/boss/engine/work-db/src/lib.rs:295`.

- **B34** `tools/release/src/decision.rs:245` `skip_reasons_render_as_operator_facing_sentences`; `.buildkite/steps/tests/boss_head_release_tag_test.sh:125` the skip-message blocks. The same skip sentences pinned once in Rust and once in shell (the shell copy is at `.buildkite/steps/boss-head-release-tag.sh:310`), with a stated aim of keeping the two in step. Nothing compares them. **Size if changed:** small.

- **B35** `tools/boss/engine/dispatch-reader/src/lib.rs:1839` `run_stage_stalled_pass_never_flags_a_run_that_completed_after_adoption`. A test-local copy of stage thresholds (`:1925-1930`), commented as mirroring production (`tools/boss/engine/app/src/app/server.rs:2631`). Identical today, never compared. **Size if changed:** small.

- **B36** `tools/boss/app-macos/Tests/BossTests/KanbanInRevisionWarningTests.swift:100` `testCanStillChangePRMatchesEnginePredicate`. A Swift predicate (`tools/boss/app-macos/Sources/Models.swift:573`) said to match the engine's (`tools/boss/protocol/src/types/task.rs:188`). **Size if changed:** small.

- **B37** `tools/boss/app-macos/Tests/BossTests/WorkDependencyKanbanTests.swift:134` `testPrerequisiteStatusSatisfiesMirrorsEngineRule`. A Swift rule (`tools/boss/app-macos/Sources/ChatViewModel+Dependencies.swift:350`) said to mirror the engine's (`tools/boss/engine/work-db/src/work_dependencies.rs:329`). **Size if changed:** small.

- **B38** `tools/boss/app-macos/Tests/BossTests/MarkdownDocumentChromeTests.swift:324` `testRevisionBriefHardRuleHeadingTextIsPinned`. A heading the app looks for (`tools/boss/app-macos/Sources/MarkdownDocumentChrome.swift:850`) and the engine writes (`tools/boss/engine/pr-review/src/render.rs:28`). **Size if changed:** small.

- **B39** `tools/boss/app-macos/Tests/BossTests/WorkersWorkspaceModelTests.swift:582` `testInteractivePoolCapacityAndAutomationBaseStayPinned`; `tools/boss/engine/core/src/coordinator_tests/pool_contract.rs:5` `backend_pool_geometry_is_fixed`. Pool sizes pinned separately in Swift (`tools/boss/app-macos/Sources/Ghostty/WorkersWorkspaceModel.swift:11`) and in Rust (`tools/boss/engine/execution-contracts/src/lib.rs:390`). **Size if changed:** small.

- **B40** `tools/boss/engine/core/src/ssh_spawn.rs:674` `classify_wrapper_exit_maps_every_sentinel`. Exit sentinels, against the function at `:109`. The other side is the shell wrapper `tools/boss/engine/core/remote/boss-remote-run.sh`, which the test does not read. **Size if changed:** small.

- **B41** `tools/boss/protocol/tests/worker_roster_parity_test.py:71` `main`. The good example: it derives the Rust roster, the Swift grid, the crop rectangles and the image size from their files. Two scoping constants are still typed by hand, the coordinator's name and the grid shape (`tools/boss/app-macos/Sources/TrekPortraitGrid.swift:25`). **Size if changed:** trivial.

- **B42** `.buildkite/steps/tests/ci_strip_config_test.sh:62` the shared-flags block. A hand model of how `ci-env.sh` and repobin compose flags (`.buildkite/steps/ci-env.sh:115`, `tools/repobin/src/bazel.rs:482`). Half is behavioural; the glue the test says it protects is restated. **Size if changed:** small.

- **B43** `tools/boss/engine/core/src/board_invalidation_replay.rs:171` `the_split_removes_full_assemblies_only_through_runtime_only_bursts`. A 16-row hand model of a happy-path event sequence (`:37-54`). No assertion ties the model to the events production emits. **Size if changed:** small.

### Documentation and user-facing text checked against a hand list

A test that keeps a document true is worth having. These compare the document or message with a list typed in the test, not with the code the text describes, so they hold the text to the test's copy. Three are already behind the code.

- **B44** `tools/remote-execution/runbooks/serve_test.py:353` `test_interactive_use_section_documents_the_api`. Four needles (`:355`) for the routes the runbook must document. They omit the hosts route that `tools/remote-execution/runbooks/serve.py:1556` serves. Derive the needles from the route table. **Size if changed:** small.

- **B45** `tools/remote-execution/tests/fseventsd_monitor_test.py:1690` `test_the_runbook_covers_install_root_setup_and_grafana`. Pins the README's host loop of six Macs (`:1716`, `tools/remote-execution/README.md:455`). The inventory `tools/remote-execution/nativelink/release/hosts.json` lists eight. Derive the loop's hosts from the inventory. **Size if changed:** small.

- **B46** `tools/boss/spoke-package/tests/runbook.rs:98` `every_installer_subcommand_it_runs_exists`. Nine subcommand names typed in the test (`:100-111`); the installer's command enum (`tools/boss/spoke-package/src/main.rs:23`) has ten. The test checks its own list against the runbook, not the runbook against the enum. **Size if changed:** small.

- **B47** `tools/boss/spoke-package/tests/runbook.rs:140` `every_bossctl_subcommand_it_runs_is_one_the_hub_operator_has`. Three subcommand names (`:142`), against `tools/boss/bossctl/src/enrollment.rs:26`. **Size if changed:** small.

- **B48** `tools/boss/engine/core/src/planner.rs:1940` `real_engine_app_rpc_doc_parses_bold_bullet_entries`. Five entry titles of a design document (`tools/boss/docs/designs/engine-app-rpc.md:216`). The test is about the parser; the real document is a convenient but moving fixture. **Size if changed:** small.

- **B49** `tools/boss/bossctl/src/tests.rs:1305` `dispatch_concurrency_help_uses_current_pool_layout`. Three fragments of help text, against the doc comment at `tools/boss/bossctl/src/lib.rs:692`. The slot ranges they describe are the ones matched at `tools/boss/protocol/src/worker_identity.rs:61`. **Size if changed:** trivial.

- **B50** `tools/checkleft/src/tests.rs:1056` `github_auth_unavailable_warning_names_all_env_vars_and_gh_cli`. Five substrings of a warning (`tools/checkleft/src/main.rs:2293`). Two of them are contained in longer variable names that are also checked, so those two assertions cannot fail on their own. **Size if changed:** trivial.

- **B51** `tools/boss/engine/work-db/src/review_badge_tests.rs:60` `review_badge_labels_and_icons_cover_every_state`. A seven-row table of badge labels and icons, against `tools/boss/engine/work-db/src/review_badge.rs:481`. **Size if changed:** small.

- **B52** `tools/boss/app-macos/Tests/BossTests/CoordinatorChatToolRowTests.swift:32` `testEachStatusHasItsOwnLabelIconAndTone`. Label, icon and tone per tool status, against `tools/boss/app-macos/Sources/CoordinatorChat/CoordinatorChatModel.swift:193`. **Size if changed:** trivial.

- **B53** `tools/boss/engine/worker-settings/src/progression_agent.rs:163` `claude_md_teaches_every_verb_and_the_required_declaration`. Ten fragments the worker instructions must contain, although the verb list exists (`tools/boss/protocol/src/types/proposal.rs:104`, nine verbs). Iterate the verb list. **Size if changed:** small.

- **B54** `tools/remote-execution/tests/macho_uuid_test.py:192` `test_release_readme_documents_uuid_uniqueness`. A keyword list for one README section (`tools/remote-execution/nativelink/release/README.md:7`). It restates no production data; it has the same maintenance shape. **Size if changed:** trivial.

- **B55** `tools/remote-execution/tests/config_test.sh:214` README phrase and heading checks, in about ten places. Headings and facts of `tools/remote-execution/README.md:144` and later sections. The heading pins protect cross-references and are defensible. The fact phrases compare the README with the test's literal, not with the config the README describes. **Size if changed:** medium.

### Hand-typed domains and populations

These type a list of enum members, statuses, drivers or files and then check real behaviour for each. They do not restate a table: the list is often a deliberate partition (which statuses are terminal), or exists so that each member gets its own test. They are mirror-shaped in one respect: nothing forces a new member to be classified. Where the name says "every", the list should come from a generated `ALL` or from a directory listing. Several are already short.

- **B56** `tools/boss/engine/work-db/src/driver_allocation/launch_tests.rs:217` `every_dispatch_kind_respects_zero_share_or_its_explicit_pool_policy`. Four of the 13 execution kinds. Same root cause as M07. **Size if changed:** small.

- **B57** `tools/boss/engine/usage-report/src/dimension_tests.rs:412` `every_experiments_primary_stage_is_a_known_pipeline_stage`. A hand input grid (`:424-452`) with 11 of the 13 execution kinds. **Size if changed:** small.

- **B58** `tools/boss/engine/completion/src/tests/t15.rs:75` `revision_no_op_survives_unavailable_head_lookup_with_verified_mergeability_for_every_driver`. An "every driver" test over three of the six slugs. Same root cause as M09. **Size if changed:** trivial.

- **B59** `tools/boss/protocol/src/types/driver_split.rs:959` `share_for_covers_exactly_the_five_drivers`. The name says five drivers; `DRIVERS_IN_BUCKET_ORDER` (`:144`) has six, and the sixth is not checked. **Size if changed:** trivial.

- **B60** `.buildkite/steps/tests/bazel_step_flags_test.sh:133` three lists of step scripts (`:133`, `:140`, `:183`). Twelve step scripts classified by build mode. Fourteen scripts source `ci-env.sh`: `.buildkite/steps/boss-release-warm.sh` and `.buildkite/steps/nativelink-release.sh` are in no list. Which mode a step uses is policy, so typing the classification is legitimate; the population should be discovered so that an unclassified script fails. **Size if changed:** small.

- **B61** `tools/boss/installer/sign_boss_app_plan_test.sh:50` the required-executables list in `//tools/boss/installer:sign_boss_app_plan_test`. Requires four executables in the signing plan, under a comment that says everything the app launches; the bundle ships nine (`tools/boss/app-macos/BUILD.bazel:662`). The test is behavioural (it runs the real signer in plan mode). Derive the required list from the bundle definition. **Size if changed:** trivial.

- **B62** `tools/boss/engine/app/src/app/tests/proposals/chore_questions/invariant.rs:111` `matrix_covers_every_kind`. A hand list of task kinds exists so that each kind gets a generated test, and this test compares it with `TaskKind::ALL` (`tools/boss/protocol/src/types/task.rs:592`). That is the derived comparison this document recommends; listed only because the list is typed. **Size if changed:** trivial.

- **B63** `tools/boss/protocol/src/types/tests.rs:1609` `execution_status_is_terminal_marks_only_closed_states`; `:1629` `execution_status_is_live_marks_only_active_states`; `:1652` `execution_status_can_reconcile_marks_only_pre_dispatch_states`; `:1674` `execution_status_can_begin_run_marks_ready_and_claimed`; `:1737` `execution_status_is_pre_run_covers_queue_and_claim_window`; `:1771` `task_status_is_terminal_marks_only_closed_states`; `:1782` `task_status_can_still_change_pr_is_undispatched_or_running`; `:1793` `task_status_is_live_marks_only_in_progress_states`. Eight status-partition tests. Each asserts a predicate over a hand subset of statuses, which is a specification and not a copy. The helpers that enumerate every status (`:1582`, `:1759`) are not used by them, so a new status is not forced into a partition. **Size if changed:** small.

- **B64** `tools/boss/engine/work-db/src/tests/t14.rs:55` `stalled_reviewer_surfaces_task_with_terminal_pr_review`; `tools/boss/engine/work-db/src/tests/t01.rs:2670` `tmux_spawn_intent_is_refused_once_the_execution_is_terminal`; `tools/boss/engine/work-db/src/tests/t06.rs:1481` `in_progress_flag_matches_merge_gate_definition`. Hand status domains, complete today, although `ExecutionStatus::ALL` (`tools/boss/protocol/src/types/execution.rs:164`) and `TaskStatus::ALL` (`tools/boss/protocol/src/types/task.rs:159`) exist. **Size if changed:** trivial.

- **B65** `tools/boss/protocol/src/planner.rs:625` `schema_kind_enum_is_the_planner_subset_of_task_kind`; `tools/boss/protocol/src/types/tests.rs:540` `effort_level_parses_all_five_values`. A deliberate subset in the first; a full hand list in the second although `EffortLevel::ALL` exists. **Size if changed:** trivial.

- **B66** `tools/boss/engine/board-gesture/src/lib.rs:606` `every_position_and_target_pair_resolves`. Hand lists of four board columns and two groups; the enums have no `ALL`. **Size if changed:** trivial.

- **B67** `tools/boss/engine/work-navigator/src/tests.rs:142` `every_task_status_has_one_default_placement_except_archived`; `:165` `precedence_cross_product_covers_root_revision_and_runtime_states`; `:233` `execution_status_reasons_do_not_confuse_eligibility_with_activity`; `:261` `every_attention_state_and_kind_is_classified_without_historical_actions`; `:287` `every_passive_pr_combination_needs_explicit_human_action_or_activity`; `:348` `every_authoritative_wait_preserves_its_label_and_payload`; `:397` `revisions_of_every_origin_fold_and_followups_stay_independent`. Seven "every" tests over test-only arrays (`:3-54`), with the product sizes 6240 and 1680 typed as counts. The enums (`tools/boss/engine/work-navigator/src/lib.rs:27`) have no `ALL`. **Size if changed:** small.

- **B68** `tools/boss/engine/network-verification/src/detect.rs:1246` `endpoint_keys_round_trip_every_probe_scheme_and_address_family`. Six schemes by hand, against the enum at `:27`. **Size if changed:** trivial.

- **B69** `tools/checkleft/src/external/component_bindings.rs:40` `access_scope_variants_are_generated`; `:47` `check_error_variants_are_generated`; `:61` `fix_error_variants_are_generated`. Tests that generated bindings have the variants typed in the test. One lists three of the four access scopes (`tools/checkleft/wit/check.wit:215`). They could be deleted: code that uses a missing variant does not compile. **Size if changed:** trivial.

- **B70** `tools/boss/engine/feature-flags/src/flags/containing_project_slim.rs:45` `inert_split_stop_and_worker_prompt_conflicts`. A hand list of five earlier holders of the worker-prompt lane, each of which is switched on for real. The same roster as M26, but here every member drives behaviour. **Size if changed:** small.

- **B71** `tools/boss/app-macos/Tests/BossTests/AgentsGridModelTests.swift:340` `testTypeFilterOptionsMatchBadgeVerbs`. Filter options typed by hand, against `tools/boss/app-macos/Sources/PaneLayout/PaneMember.swift:11`. **Size if changed:** small.

- **B72** `tools/boss/app-macos/Tests/BossTests/CoordinatorChatPermissionTests.swift:404` `testActivityFixtureCoversEveryToolStatusAndPermissionOutcome`. Statuses and outcomes typed by hand to check that a fixture (`tools/boss/app-macos/Sources/BossCoordinatorChatActivityFixtures.swift:6`) covers them. **Size if changed:** small.

- **B73** `tools/boss/app-macos/Tests/BossTests/RevealClearsFiltersTests.swift:214` `testEveryLifecycleStateRequiresExactViewportConfirmation`. Types the engine's whole status vocabulary in a Swift test. **Size if changed:** trivial.

### Configuration, infrastructure and policy pins

Config that CI cannot load (Bazel rc files, NativeLink and Grafana config, shipped check manifests), and defaults with an incident behind them. Pinning text is a reasonable stand-in for a behaviour test that cannot be run, and a line that carries a safety policy deserves a pin with the reason attached. The mirror-shaped part is the tuning values and shapes pinned alongside, which fail on every retune.

- **B74** `tools/cube/src/config.rs:440` `unhealthy_gc_retention_defaults_to_twenty_four_hours`. A default (`:85`) pinned with the incident that motivated it. **Size if changed:** trivial.

- **B75** `tools/release/src/config.rs:283` `recovery_limits_default_when_the_table_is_absent`; `:296` `recovery_limits_can_be_set_independently`. The literals 3 and 60, against the default functions at `:64` and `:68`. **Size if changed:** trivial.

- **B76** `tools/boss/engine/feature-flags/src/tests.rs:130` `experiment_baseline_order_is_pinned`. The relative order of seven experiments. Unlike M23, it filters the registry to its own seven keys, so additions do not fail it. **Size if changed:** trivial.

- **B77** `tools/checkleft/src/external/declarative/tests_lint_js.rs:30` `lint_js_manifest_parses_correctly`; `:87` `lint_js_args_include_no_config_lookup_and_config_ref`; `tools/checkleft/src/external/declarative/tests_prettier.rs:29` `prettier_manifest_parses_correctly`; `:558` `prettier_manifest_has_skip_symlinks_true`; `tools/checkleft/src/external/declarative/tests_format_biome.rs:45` `format_biome_manifest_parses_correctly`; `:61` `format_biome_args_use_format_ignore_unknown_and_json_reporter`; `tools/checkleft/src/external/declarative/tests_lint_biome.rs:41` `lint_biome_manifest_parses_correctly`; `:55` `lint_biome_args_use_lint_ignore_unknown_and_json_reporter`; `tools/checkleft/src/external/declarative/tests_format_oxc.rs:39` `format_oxc_manifest_parses_correctly`; `:59` `format_oxc_args_use_list_different_and_never_write`; `tools/checkleft/src/external/declarative/tests_lint_oxc.rs:59` `lint_oxc_manifest_parses_correctly`; `:74` `lint_oxc_args_use_json_format_and_no_error_on_unmatched`; `tools/checkleft/src/external/declarative/tests_rustfmt.rs:38` `rustfmt_manifest_parses_correctly`; `:52` `rustfmt_config_path_arg_is_present`; `:62` `rustfmt_check_flag_is_present`; `:72` `rustfmt_list_flag_is_present`; `:84` `rustfmt_no_unstable_features_flag`; `:96` `rustfmt_exit_one_is_findings_not_error`; `:166` `rustfmt_requires_bazel_without_host_fallback`; `tools/checkleft/src/external/declarative/tests_manifest.rs:14` `format_bazel_manifest_parses_single_format_invocation`; `:27` `lint_bazel_manifest_parses_single_lint_invocation`. Twenty-one tests that pin fields of the check manifests checkleft ships. The manifests are what users install, so some pinning is deliberate; the field-by-field restatement has the same cost as M44. **Size if changed:** medium.

- **B78** `tools/checkleft/src/external/declarative/tests_bazel_environment.rs:207` `aspect_owner_query_retains_testonly_only_and_mixed_owners`. Compares a query in the executor with a fixture copy (`tools/checkleft/tests/fixtures/aspect_owners/query.bzl:3`). Keep. **Size if changed:** trivial.

- **B79** `tools/test-sandbox/dev_remote_source_test.sh:1` `//tools/test-sandbox:dev_remote_source_test`, the whole script. Literal `.bazelrc` lines for the remote developer config. A deliberate source test, since the config cannot be reached without an endpoint. About half checks derived structure; the exact tuning values are the mirror part. **Size if changed:** small.

- **B80** `.buildkite/steps/tests/remote_execution_test.sh:616` the `.ci.bazelrc` block (`:612-637`). Eleven lines of two CI configs (`.ci.bazelrc:139`, `.ci.bazelrc:165`). Three pin real safety policy (no local fallback, tests run remotely, Linux routing); the others restate tuning values. **Size if changed:** small.

- **B81** `.buildkite/steps/tests/bazel_startup_flags_test.sh:118` the output-root block. Host paths for Bazel's output root, typed three times, against the two startup rc files. A host-layout policy pin that needs one copy. **Size if changed:** trivial.

- **B82** `.buildkite/steps/tests/mac_app_build_decision_test.py:848` `assert_selection`. The six build exclusions of `.buildkite/steps/mac-app-build.sh:63` as a hand set. The test runs the real script; only the equality restates the list, and it adds a minimality guarantee on purpose. **Size if changed:** small.

- **B83** `tools/remote-execution/tests/release_test.py:1120` `test_hosts_declare_hub_host_and_compression_and_preflight_prints_config_diff`. Four inventory literals for hub host and compression (`tools/remote-execution/nativelink/release/hosts.json:152`). Possibly a deliberate topology rule; if so it is better stated as a rule derived from the fleet's hub than as per-host literals. **Size if changed:** trivial.

- **B84** `tools/remote-execution/tests/log_rotation_test.py:271` `test_log_policy_applies_to_all_macs_and_leaves_linux_service_unchanged`. Log size and backup count for every Mac, against the per-host values in `tools/remote-execution/nativelink/release/hosts.json:15`. It reads as a fleet policy, but no comment says so and the inventory stores the value per host. **Size if changed:** trivial.

- **B85** `tools/remote-execution/tests/config_test.sh:164` the routing block (`:162-185`). Three lines of NativeLink config (`tools/remote-execution/nativelink/hub.json5:76`). A deliberate safety pin with a stated failure story; nothing in CI can load the config. **Size if changed:** small.

- **B86** `tools/remote-execution/tests/config_test.sh:518` the metric loop of the embedded dashboard check. Fifteen metric names the overview dashboard must chart. A reviewable policy, checked in one direction only; it is a hand copy of names the exporter owns (`tools/remote-execution/nativelink/worker-slots-exporter.py:58`). **Size if changed:** medium.

- **B87** `tools/remote-execution/tests/fseventsd_monitor_test.py:1581` `test_the_dashboard_is_provisionable_and_complete`. A hand subset of metrics the dashboard must show, in a file that already derives the full set (`:1556`), under a name that claims completeness. **Size if changed:** small.

- **B88** `tools/remote-execution/prometheus/test_prometheus.py:137` `test_connected_workers_threshold_uses_reported_expected_count`. One dashboard expression (`tools/remote-execution/grafana/dashboards/nativelink-overview.json:2111`), pinned as a design regression guard. **Size if changed:** trivial.

- **B89** `tools/remote-execution/grafana/test_grafana.py:77` `test_duration_units_are_compact`. A unit and multiplier pair in dashboard JSON that cannot be exercised without Grafana; the comment gives the reason. The literals around it are restatement. **Size if changed:** small.

### Source scans with a hand allow list or file list

These read production source and compare one part of it with another, which is the right idea. A hand list scopes each one: the files to scan, the names to exempt or the fragments to look for. The scan is only as complete as that list.

- **B90** `tools/boss/engine/work-db/src/tests/upkeep_producer_tests.rs:804` `every_candidate_listing_is_registered_or_exempted`. A source scan for candidate listings with three hand lists (`:345`, `:668-733`, `:735-748`): registered producers, exemptions and the keywords that make a function a candidate. **Size if changed:** medium.

- **B91** `tools/boss/cli/src/work_item_id_surface_tests.rs:158` `every_id_shaped_arg_is_marked_or_allowlisted`; `tools/boss/bossctl/src/tests.rs:994` `every_id_shaped_arg_is_marked_or_allowlisted`. Allow lists of ten and seven argument names that look like ids and are not. The population comes from the command definitions. Keep. **Size if changed:** trivial.

- **B92** `tools/boss/cli/src/work_item_id_surface_tests.rs:196` `every_work_item_id_surface_routes_through_shared_resolver`; `tools/boss/bossctl/src/tests.rs:1035` `every_work_item_id_surface_routes_through_shared_resolver`. Hand lists of the handler files to scan (six and three). A new handler file is not scanned. List the directory. **Size if changed:** medium.

- **B93** `tools/boss/app-macos/Tests/BossTests/ReportOnlyAlertScanTests.swift:35` `testConfirmationDialogsStillPresent`. A subset check on a scan result: named dialogs must still be found. **Size if changed:** trivial.

- **B94** `.buildkite/steps/tests/mac_app_build_decision_test.py:757` `test_release_fragment_verification_matches_static_under_other_keys`. Compares two pipeline files with each other (`.buildkite/pipeline-verify.yml:112`, `.buildkite/pipeline.yml:36`). A hand list of keys scopes the comparison. **Size if changed:** small.

- **B95** `tools/remote-execution/tests/macho_uuid_test.py:147` `test_build_worker_stamps_signed_variant_and_checks_uuid`. Fragment lists against `tools/remote-execution/nativelink/build-worker.sh:56`. The four negative assertions are regression pins with a reason. The positive list is the mirror part; the script wraps a full build, so a behavioural replacement is real work. **Size if changed:** medium.

- **B96** `tools/remote-execution/tests/config_test.sh:464` the address scan (`:460-477`). The check that no address is written into the repository walks a hand list of files, not the directory. **Size if changed:** small.

## Summary

### Count by area

A finding is counted in the area of its first test site. Sites are counted in their own area.

| Area                                       | Mirror findings | Mirror test sites | Borderline findings | Borderline test sites |
| ------------------------------------------ | --------------: | ----------------: | ------------------: | --------------------: |
| Boss engine: `core`                        |               7 |                26 |                  10 |                    14 |
| Boss engine: `app` and `driver`            |               8 |                20 |                   7 |                    16 |
| Boss engine: `work-db`                     |               6 |                 8 |                   4 |                     6 |
| Boss engine: other crates                  |              24 |                52 |                  14 |                    20 |
| Boss macOS app (Swift)                     |               8 |                16 |                  11 |                    14 |
| Boss protocol, CLI, bossctl, spoke-package |               7 |                14 |                  14 |                    28 |
| Boss: adapter, installer, docs tooling     |               1 |                 2 |                   2 |                     2 |
| checkleft                                  |               4 |                16 |                   5 |                    27 |
| Remote execution                           |               8 |                22 |                  16 |                    16 |
| CI step scripts (`.buildkite`)             |               7 |                 9 |                   7 |                     8 |
| cube, release, repobin, test-sandbox       |               2 |                 2 |                   6 |                     7 |
| **Total**                                  |          **82** |           **187** |              **96** |               **158** |

By tier: 20 findings (45 sites) in Tier 1, 42 (105) in Tier 2 and 20 (37) in Tier 3.

### Top 5 to fix first

1. **The reference test, M01.** It is the only finding that has broken `main`, it was still failing at `25a14353a9ec`, and it missed the one bug it was written to catch. mono#4588 is the replacement; mono#4589 only repairs the copy again.
2. **Generate `ALL` for `ExecutionKind`, both `WorkerKind` enums and `WorkerActivity`, then loop over it.** One small macro per enum, the pattern four protocol enums already use, removes the cause of M07, M08, M28 and M32. The same loop fixes M10 and M13, where `ALL` exists and the tests do not use it. Nine of the 25 hand lists are already short, so tests named "every kind" are skipping kinds today.
3. **The tests that cannot fail for the right reason: M03 and M02.** The first is 17 Swift tests that exercise a copy of the code inside the test file. The second is a security test whose "every item kind" list is typed by hand. Both give assurance that is not there.
4. **The two largest edit taxes: M21 and M22.** Every new metric and every schema migration is written twice. These two lists change more often than anything else in this document, and the migration copy cannot catch a wrong migration.
5. **CI checks that pass with the code deleted: M04, M05 and M06.** The first two search a script for text that also appears in its comments. The third guards a hand list of binaries that has fallen behind the bundle. All three protect release and CI behaviour, where a silent pass is expensive.

The next candidate is M09, the driver slug lists: three of the seven lack the newest driver.

## Follow-up code changes

This document changes no code. These are the changes it suggests, for the repo owner to file as separate work. Each line names the entries it would close.

- Replace the reference test with a single declaration of each attention kind, or merge mono#4588: M01.
- Add generated `ALL` lists to `ExecutionKind`, the engine and driver `WorkerKind` enums and `WorkerActivity`, and switch the hand lists to loops: M07, M08, M28, M32, and the borderline B56.
- Use the existing `ALL` lists and the driver registry where tests type the members by hand: M10, M13, M09, M25, M14, and the borderline B58.
- Make `EffortChipTests` call production code, and derive the redaction test's item kinds from the enum: M03, M02.
- Derive the metric-name expectations and the migration upgrade steps from their registries: M21, M22.
- In the CI step tests, call the shell functions the way the neighbouring blocks already do, and derive the stamping guard's list from the bundle definition: M04, M05, M06, M20.
- In the Swift tests, make the enums `CaseIterable` and replace "matches the engine" tests with parity tests that read the Rust source: M47, M48, M51, and the twins in the borderline section.
- In the remote-execution tests, derive expectations from `hosts.json`, the dashboards and the unit files instead of typing them again: M52, M53, M54, M55, M56.
- For the borderline tripwires, keep the hand-typed decision and discover the population: B06 is the model.
