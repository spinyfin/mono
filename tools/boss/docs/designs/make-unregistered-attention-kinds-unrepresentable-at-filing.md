# Registered tokens must be required at every internal attention mutation boundary

- Date: 2026-12-10
- Status: proposed design; implementation remains held until the repo owner releases it after the merge-conflict backlog clears.
- Related work: [single-source attention declarations, PR #4601](https://github.com/spinyfin/mono/pull/4601)
- Inspection baseline: `569bde62`; counts below are a planning snapshot, not a permanent inventory.

A private `AttentionKind` token must be required wherever engine code files, re-raises, or resolves attention by kind. Changing only the originally named string arguments would leave execution-input and transport-adapter paths able to bypass that guarantee.

## Verdict

Generate opaque tokens from the existing declaration rows, retain the existing string constants, and migrate through parallel typed entry points before closing every internal API to strings. This is a larger migration than the original 86-file estimate: the inspected input/finish paths bring the conservative reference inventory to 168 Rust files, including tests and read-only references; the task estimates below distinguish that inventory from planned edits.

The guarantee becomes effective only when the final closure PR lands. Earlier PRs deliberately preserve the current string acceptance and must prominently disclose that they do not yet enforce registration.

## Goals

- A new standalone string constant cannot be passed to an internal attention filing, re-raise, or kind-based resolution API; it produces a type error.
- Every constructible token identifies a declaration row that also produces a lifecycle entry. The invariant concerns membership, not whether a constant happens to live in a particular file.
- Preserve the exact storage strings, SQL matching, deduplication, refresh timestamps, transaction boundaries, resolution scope, titles, bodies, and lifecycle policies for registered kinds.
- Make each intermediate PR build and each implementation PR fit within 25 changed files and 1,500 changed lines, with margin below the enforced 30-file limit.

## Non-goals

No schema migration, attention UI change, lifecycle-policy redesign, renaming of storage strings, public dependency from protocol into engine storage, or repository-wide conversion of read-only string comparisons. Do not register fake production kinds to support test fixtures. Do not add source-scanning or manually enumerated registry tests. Implementation is not authorized by publication of this design alone.

## Findings and method

This inspection validates the completeness and migration feasibility of the proposed token approach; it is not an experimental comparison of competing implementations. Alternatives below are assessed from their API and dependency consequences. No prototype or build experiment was performed.

The macro in `storage-values/src/attention_kinds.rs` already generates string constants, `ALL_ATTENTION_KINDS`, and `ATTENTION_LIFECYCLES` from the same rows. The runtime warning in `work-db/src/attention_filing.rs` still describes an obsolete hand-maintained-list test; update that explanation when changing the boundary. No recorded rationale was found for allowing arbitrary kinds beyond the explicit warning-only policy: that policy intentionally prefers a visible unknown signal to dropping one.

Important paths outside the initial list:

- `insert_attention_item_row` currently takes `CreateAttentionItemInput`, whose `kind` is a `String`; changing a neighboring function's parameter does not secure this path.
- `create_attention_item` and `finish_execution_run` feed that insert. The latter embeds `Option<CreateAttentionItemInput>` in `FinishExecutionRunInput`; both types live in protocol, which storage-values already imports.
- `upsert_execution_attention`, its transaction helper, refreshing transaction helpers, and re-raise helpers mutate attention state with string arguments too.
- Fixed-kind raw SQL writers in `dispatch_helpers.rs`, `chain_helpers.rs`, `review_batches.rs`, and `workitems.rs` must use generated tokens before extracting storage strings. Reconciliation reads historical rows; reading an unknown string must remain possible.
- `OrgStateSink` in `github_tracker/src/github_oauth.rs` accepts arbitrary strings and is implemented in core. It must stop transporting arbitrary attention names without introducing an engine dependency into the tracker.
- The app's `app/attentions.rs` receives a serialized `FrontendRequest::CreateAttentionItem`; the wire cannot provide a compile-time Rust proof.

Counts were obtained by searching Rust files under `tools/boss`, then grouping each match under its nearest `Cargo.toml`. The narrow search matches calls/definitions of the ten originally named functions; the broader search also includes `CreateAttentionItemInput`, `FinishExecutionRunInput`, execution upserts, transaction refreshing, and re-raises. Comments and imports can match: these are conservative review footprints, not a claim that every match must change. No source search becomes a test.

| Crate             | Original ten functions | Expanded reference files |
| ----------------- | ---------------------: | -----------------------: |
| work-db           |                     22 |                       55 |
| core              |                     22 |                       47 |
| completion        |                      8 |                       20 |
| app               |                      6 |                       12 |
| dispatch          |                      5 |                       10 |
| merge-poller      |                      4 |                       11 |
| execution-runner  |                      1 |                        2 |
| github_tracker    |                      2 |                        2 |
| storage-values    |                      0 |                        2 |
| protocol          |                      0 |                        4 |
| bossctl           |                      0 |                        1 |
| progression-brief |                      0 |                        1 |
| spoke-adapter     |                      0 |                        1 |
| Total             |                     70 |                      168 |

The original 86 / 57 non-test estimate is not reproducible with this narrower function search at this baseline. It must not be treated as the full cost of sealing execution inputs. Read-only protocol wire imports and storage lifecycle references need inspection but need not change.

## Alternatives considered

### Keep strings and rely on the warning or registry tests

This preserves today's deliberate warning-only behavior and is useful for diagnosing old data. It cannot reject a new undeclared producer at compile time. A source scan would add tooling and still need to model aliases and wrappers; a hand-written inventory would repeat the failure addressed by PR #4601. Retain the warning as diagnosis, not as proof of membership.

### Replace every existing constant with an enum variant or typed value at once

A closed enum can enforce membership just as well as an opaque token; it is not rejected for safety. Replacing the existing string constants also changes read-only pattern matches, wire construction, and SQL consumers that do not need the stronger type. An atomic migration exceeds the PR file limit. Separate typed constants generated from the same rows preserve the current string API without a second hand-maintained list. A macro-generated enum remains viable if future behavior needs exhaustive matching over kinds; this project does not require it.

### Permanently accept `AsRef<str>` or perform a string lookup inside every filing method

Both are established and useful at text boundaries, including the serialized app request. Neither prevents an undeclared local constant from compiling at an internal producer call site. Keep checked lookup at the explicit external ingress; do not use generic method arguments as the migration bridge. Do not make string conversion the permanent internal API.

## Chosen approach

### Token construction and public surface

Extend `declare_attention_kinds!` to emit a nested module containing the type declaration, private tuple field, generated typed constants, and generated checked lookup. Re-export the type and typed constants as `attention_kinds::typed::{AttentionKind, EXISTING_CONSTANT_NAME}`; retain `attention_kinds::EXISTING_CONSTANT_NAME: &str`. Using the same identifier in a separate namespace avoids identifier concatenation and per-row duplicate names.

Rust has module privacy, not macro-only privacy. Define the type and its construction expressions inside the macro-generated child module, with no constructor exposed to its parent or other consumers. Merely adding a private tuple field beside the current macro would let other code in that same parent module construct arbitrary values and would not meet the intended boundary. The macro remains private and is invoked once.

Derive `Copy`, `Clone`, `Debug`, `Eq`, `PartialEq`, and `Hash`; provide `const fn as_str(self) -> &'static str` and `AsRef<str>`. Do not implement `Default`, `From<String>`, `From<&str>`, arbitrary deserialization, or an unchecked public constructor. A public `from_registered_str(&str) -> Option<AttentionKind>` may return only generated constants. It does not create a token for an unknown name and is reserved for genuine dynamic boundaries. Safe-Rust membership is the guarantee; deliberate unsafe fabrication is outside it.

Add a macro-generated token slice for positive tests and any lifecycle-driven iteration. The existing registry may continue storing strings. Equality between a token and its old constant is specifically equality of persisted spelling, not interchangeability as Rust API arguments.

### Carrying tokens through execution inputs

Parameterize the existing protocol structures as `CreateAttentionItemInput<K = String>` and `FinishExecutionRunInput<K = String>`, with the latter containing `Option<CreateAttentionItemInput<K>>`. Protocol must not import storage-values. Keep the wire requests on the default `String` specialization, preserving serialization names and shapes.

Work-db exports aliases `RegisteredAttentionItemInput` and `RegisteredFinishExecutionRunInput` specialized with `AttentionKind`. Producers can import those aliases under their existing local names to limit mechanical churn. Generated builders must accept `K` directly for `kind` (no unconstrained string conversion), keep existing defaults for other fields, and not require `AttentionKind: Default`; derive `Default` only conditionally for a defaultable `K`. Typed construction must always name a kind. For finish calls without attention, the typed alias supplies the otherwise ambiguous type parameter.

Introduce kind-mapping helpers on these generic structures to replace the kind while preserving every other field, including the optional nested attention. Exercise them with real serialized inputs and completion transactions. Do not create a duplicate hand-maintained internal input structure.

### Buildable transition

1. Add tokens and tests without changing callers.
2. Keep each existing string method signature intact and add a sibling named `<original_name>_registered` accepting concrete tokens or specialized input aliases. Both temporarily delegate to the same implementation, converting a token to its storage spelling only at that shared boundary. Add the input aliases and migrate real work-db callers and behavior tests in this same PR. Do not duplicate SQL or transactions. Existing callers retain concrete `String` inference, including `.into()` and builder calls; changing methods to generic `AsRef<str>` immediately would make some of those expressions ambiguous.
3. Migrate consumers to typed constants, specialized inputs, and the `_registered` methods, crate by crate. Propagate tokens through wrapper parameters, arrays, return values, and finish helpers; do not convert a producer's string back into a token with lookup. String-only display and query uses keep the old constants or call `as_str()` explicitly.
4. After all consumer PRs merge into `main`, change the original method names to accept concrete tokens/specialized inputs too, delegating to their registered counterparts. Convert shared internal implementation helpers to tokens and remove the raw-string implementations. Keep the typed `_registered` names as supported aliases: this avoids a second full consumer rename. Compile the full engine and dependents. This is the enforcement commit, not a cleanup that may be omitted.

Generic input structures in protocol remain useful for the actual wire/internal distinction; no mutation method is permanently generic over arbitrary string-like types. During migration both public forms exist under distinct names, and the original forms remain explicitly unenforced. The final original and registered forms have identical typed contracts. No intermediate PR claims the final guarantee. All PRs target the default branch and wait for prerequisites to merge; no stacked branches.

### Complete mutation surface

The final concrete signatures cover all ten initially named functions, plus `create_attention_item`, `finish_execution_run`'s nested attention, `upsert_refreshing_work_item_attention_in_tx`, execution upserts, and both work-item/execution re-raise variants (methods and transaction helpers). Fixed-kind SQL paths use a typed local constant and convert at binding. Resolver wrappers and producer helper parameters carry tokens too; an internal string wrapper around a typed function would reopen the hole.

Keep SQL read filters, stored `WorkAttentionItem.kind`, lifecycle lookup, and human resolution by attention ID string-compatible. Resolving an existing historical row by ID is not authorization to select an arbitrary kind for a new filing. Do not reclassify or delete historical unknown rows.

### Tracker and external input boundaries

Change `OrgStateSink` to carry a small tracker-owned semantic enum for the two org-auth conditions (`OrgApproval` and `SsoRequired`). Core exhaustively maps those variants to existing generated tokens. This preserves the established one-way dependency and prevents arbitrary attention strings in the port. Existing tracker constants can stay for display/tests that genuinely compare wire spellings. Migrate the real sink, the auth probe, and mock sinks together.

At `app/attentions.rs`, map the wire input's kind through `from_registered_str` before calling work-db. An unknown kind returns an explicit invalid-input error without inserting a row. Keep this conversion visible at the ingress; engine producers use tokens directly. No hidden runtime conversion in `create_attention_item` or `finish_execution_run` is allowed after closure.

This reveals a conflict in a literal reading of “behavior unchanged”: today's external unknown kind is warned about and inserted. It is impossible both to keep that behavior and to require registered membership on every insert. The chosen interpretation preserves all registered-kind behavior and the wire schema, but rejects unknown external kinds. Review must explicitly accept that compatibility consequence before implementation is released; if accepting arbitrary new external kinds is a requirement, the project goal needs revision, not a concealed exception. Existing persisted unknown kinds remain readable and dismissible.

### Verification

Use Bazel for all implementation tests. Add Bazel `rust_doc_test` targets using the repository's pinned Rust rules for compile-fail API examples, with positive examples in the same targets so a broken dependency/import cannot masquerade as successful rejection. Cover private construction, a standalone unregistered `&str`, owned strings, generic/trait conversion attempts, nested create/finish inputs, and kind-based filing/resolution families. Negative fixtures call real exported APIs; no hand-built substitute filing function and no source-scanning test.

Generate positive token/lifecycle/string checks from the declaration rows rather than hand-maintaining expected kind lists. Run existing work-db dedup, re-raise, resolution-scope, and completion-transaction tests with real registered tokens. Replace arbitrary test-only names with semantically appropriate declared tokens when identity is all the test needs. Preserve historical-unknown-data tests by inserting fixture rows through test SQL, then testing the real read/dismiss path; do not expose a test-only unchecked production constructor.

Every migration PR runs its affected Bazel tests and `bin/checkleft run`. The closure PR runs `bazel test //tools/boss/engine/...` plus affected protocol/tracker/CLI tests and the new doctest targets, and the repository-prescribed full Rust Clippy build. Use the genuine app request handler for known/unknown ingress tests and real work-db transactions for completion behavior; an isolated replica cannot validate these integration boundaries. Trust Bazel caches. No app launch or production state is needed.

## Risks / open questions

- The unknown-wire-kind rejection above is a real compatibility decision for design review. It is not disguised as unchanged behavior. The existing warning-only policy remains useful for historical data and during migration; keep `warn_if_lifecycle_undeclared` as requested even after normal typed calls cannot trigger it.
- No recorded release of the implementation hold was found in the supplied project context. This design can be reviewed now; implementing or scheduling its tasks still requires that release.
- Generic input defaults and `bon` inference can cause additional annotations, especially no-attention finish calls. Existing methods retain their concrete input types until closure to avoid imposing those annotations on unmigrated callers. The inventory includes finish references for this reason. The boundary PR must build existing consumers before publishing; if actual edits exceed its estimate, revise the split before widening it beyond 25 files.
- The inspected registry is already large. Keep row data single-source and put extended compile-fail examples in a small adjacent module if file-size checks require it; do not raise limits.
- Parallel upstream producers may add new string callers during migration. The closure compile is the authoritative check; refresh counts after prerequisite merges and integrate added callers preserving their behavior. Do not silently omit a newly discovered entry point.
- Intermediate commits intentionally permit strings. A gate in the closure PR cannot retroactively protect earlier deployed revisions. Until closure lands, the existing warning remains the only runtime protection.

## Proposed implementation task breakdown

Breakdown size: 12 entries (12 in-scope, 0 deferred) — the token and input boundary precede two work-db migrations, seven consumer groups sized around actual crate and recovery seams, and one final removal of string acceptance.

Tasks at the same dependency depth may run in parallel when their listed files do not overlap. Work-db producer and fixture migrations share no planned files; the consumer groups likewise separate core recovery, core orchestration, and tracker adapters. All consumer groups wait for both work-db migrations. Closure waits for every consumer group. Each prerequisite must land on `main` before dependent work starts. If an unforeseen shared helper needs edits, order the affected pair and have the later PR preserve and forward-port the earlier change; do not serialize unrelated groups. Implementation as a whole remains subject to the release hold above.

### Generate opaque registered tokens

Extend the existing declaration macro and exercise its privacy and membership guarantees without changing filing APIs.

**Major deliverables:**

1. Generate typed constants, checked lookup, and string access from the same rows as lifecycle metadata.
2. Add positive generated membership tests and Bazel compile-fail examples for private construction.

**Likely changed files:**

- `tools/boss/engine/storage-values/BUILD.bazel`
- `tools/boss/engine/storage-values/src/attention_kind_contract.rs`
- `tools/boss/engine/storage-values/src/attention_kinds.rs`
- `tools/boss/engine/storage-values/src/lib.rs`

Estimated size: ~4 files / ~240 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Introduce compatible typed filing inputs

Generalize protocol inputs and introduce concrete typed sibling methods beside the unchanged string APIs in work-db. Migrate the boundary behavior fixtures and at least one real internal producer so the contract is exercised immediately.

**Major deliverables:**

1. Add generic protocol input mapping and specialized work-db aliases without changing wire serialization.
2. Add typed siblings sharing the existing implementation and migrate boundary callers/fixtures, preserving transactions and warning behavior.
3. Add Bazel doctest plumbing and positive API/input examples; reserve rejection of string arguments for closure.

**Likely changed files:**

- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/work-db/src/attention_filing.rs`
- `tools/boss/engine/work-db/src/attention_kind_contract.rs`
- `tools/boss/engine/work-db/src/dispatch_helpers.rs`
- `tools/boss/engine/work-db/src/dispatch_helpers_tests.rs`
- `tools/boss/engine/work-db/src/executions_runs.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/test_support.rs`
- `tools/boss/engine/work-db/src/tests/t03.rs`
- `tools/boss/engine/work-db/src/tests/t29.rs`
- `tools/boss/engine/work-db/src/workitems.rs`
- `tools/boss/protocol/src/types/attention.rs`
- `tools/boss/protocol/src/types/execution.rs`

- `tools/boss/engine/work-db/src/driver_credentials.rs`

- `tools/boss/engine/work-db/src/pre_start_failure.rs`

Estimated size: ~15 files / ~900 changed lines

Effort hint: large

Dependencies: Generate opaque registered tokens

Scope: in-scope

### Migrate database attention producers

Carry tokens through the remaining database-owned producers, lifecycle helpers, proposal paths, and fixed-kind SQL writers. Keep their storage and resolution behavior identical.

**Major deliverables:**

1. Replace producer strings and nested completion inputs with typed forms, including helper parameters.
2. Run affected work-db behavior tests and preserve unknown historical-row handling.

**Likely changed files:**

- `tools/boss/engine/work-db/src/attention_reconcile.rs`
- `tools/boss/engine/work-db/src/blocking.rs`
- `tools/boss/engine/work-db/src/chain_helpers.rs`
- `tools/boss/engine/work-db/src/conflict_res.rs`
- `tools/boss/engine/work-db/src/conflict_resume.rs`
- `tools/boss/engine/work-db/src/conflict_stop.rs`
- `tools/boss/engine/work-db/src/deferred_scope.rs`
- `tools/boss/engine/work-db/src/dispatch_admission.rs`
- `tools/boss/engine/work-db/src/dispatch_review_recovery.rs`
- `tools/boss/engine/work-db/src/execution_bookmarks.rs`
- `tools/boss/engine/work-db/src/guide_feedback.rs`
- `tools/boss/engine/work-db/src/held_revision_release.rs`
- `tools/boss/engine/work-db/src/legacy_store_cleanup.rs`
- `tools/boss/engine/work-db/src/merge_conflict_merging.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/work-db/src/pr_terminal_watch.rs`
- `tools/boss/engine/work-db/src/preserved_cleanup.rs`
- `tools/boss/engine/work-db/src/products_design.rs`
- `tools/boss/engine/work-db/src/progression_verb_effects.rs`
- `tools/boss/engine/work-db/src/proposal_apply.rs`
- `tools/boss/engine/work-db/src/review_batches.rs`
- `tools/boss/engine/work-db/src/review_verdict_apply.rs`
- `tools/boss/engine/work-db/src/teardown_preservation_attention.rs`

Estimated size: ~23 files / ~650 changed lines

Effort hint: large

Dependencies: Introduce compatible typed filing inputs

Scope: in-scope

### Migrate database attention fixtures

Move the remaining database test builders to registered inputs. Keep historical-data scenarios using direct fixture SQL rather than weakening the production type.

**Major deliverables:**

1. Use real registered kinds for filing and finish tests without changing the behavior asserted.
2. Preserve unknown historical-row read/dismiss coverage and complete the database test suite.

**Likely changed files:**

- `tools/boss/engine/work-db/src/launch_evidence_tests.rs`
- `tools/boss/engine/work-db/src/progression_ladder_tests.rs`
- `tools/boss/engine/work-db/src/progression_verbs_tests.rs`
- `tools/boss/engine/work-db/src/tests.rs`
- `tools/boss/engine/work-db/src/tests/ai_review_state_tests.rs`
- `tools/boss/engine/work-db/src/tests/auto_stop_notice_tests.rs`
- `tools/boss/engine/work-db/src/tests/current_head_review_badge_tests.rs`
- `tools/boss/engine/work-db/src/tests/followup_gating_tests.rs`
- `tools/boss/engine/work-db/src/tests/latest_local_execution_tests.rs`
- `tools/boss/engine/work-db/src/tests/navigator_projection_tests.rs`
- `tools/boss/engine/work-db/src/tests/preserved_cleanup_tests.rs`
- `tools/boss/engine/work-db/src/tests/progression_candidates_tests.rs`
- `tools/boss/engine/work-db/src/tests/review_batch_focus_admission_tests.rs`
- `tools/boss/engine/work-db/src/tests/review_skip_settlement_tests.rs`
- `tools/boss/engine/work-db/src/tests/t01.rs`
- `tools/boss/engine/work-db/src/tests/t10.rs`
- `tools/boss/engine/work-db/src/tests/t14.rs`
- `tools/boss/engine/work-db/src/tests/t21.rs`
- `tools/boss/engine/work-db/src/tests/t24.rs`
- `tools/boss/engine/work-db/src/tests/task_status_audit_tests.rs`
- `tools/boss/engine/work-db/src/tests/upkeep_producer_tests.rs`

Estimated size: ~21 files / ~650 changed lines

Effort hint: medium

Dependencies: Introduce compatible typed filing inputs

Scope: in-scope

### Migrate completion attention flows

Migrate completion, nudge, declaration, and finalize producers with their fixture helpers as one completion-crate change.

**Major deliverables:**

1. Carry typed kinds through completion helpers and nested finish inputs.
2. Run completion tests for deduplication, finalization, and failure handling.

**Likely changed files:**

- `tools/boss/engine/completion/src/attention.rs`
- `tools/boss/engine/completion/src/finalize_passes.rs`
- `tools/boss/engine/completion/src/lib.rs`
- `tools/boss/engine/completion/src/no_op.rs`
- `tools/boss/engine/completion/src/nudge.rs`
- `tools/boss/engine/completion/src/pending_finalize.rs`
- `tools/boss/engine/completion/src/pr_binding_guard.rs`
- `tools/boss/engine/completion/src/pr_transition.rs`
- `tools/boss/engine/completion/src/queue_ci_audit.rs`
- `tools/boss/engine/completion/src/recheck.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/tests.rs`
- `tools/boss/engine/completion/src/tests/ci_repair_outcomes_tests.rs`
- `tools/boss/engine/completion/src/tests/run_done_backstop.rs`
- `tools/boss/engine/completion/src/tests/t04.rs`
- `tools/boss/engine/completion/src/tests/t11.rs`
- `tools/boss/engine/completion/src/tests/t12.rs`
- `tools/boss/engine/completion/src/tests/t16.rs`
- `tools/boss/engine/completion/src/tests/t17.rs`
- `tools/boss/engine/completion/src/workspace_lease_release.rs`

Estimated size: ~20 files / ~650 changed lines

Effort hint: large

Dependencies: Migrate database attention producers; Migrate database attention fixtures

Scope: in-scope

### Migrate core recovery attention flows

Migrate core worker/workspace/bookmark recovery paths and their closest integration fixtures, retaining token types through wrappers.

**Major deliverables:**

1. Convert recovery filing/resolution and finish inputs, preserving lease and worker state semantics.
2. Run core recovery and preservation tests using the real work-db boundary.

**Likely changed files:**

- `tools/boss/engine/core/src/abandoned_execution_bookmarks.rs`
- `tools/boss/engine/core/src/coordinator_tests/execution_bookmarks.rs`
- `tools/boss/engine/core/src/coordinator_tests/execution_bookmarks/preserved_cleanup_sweep/legacy_archive_race_tests.rs`
- `tools/boss/engine/core/src/coordinator_tests/preserved_work/release_tests.rs`
- `tools/boss/engine/core/src/cube_lease_heartbeat_tests.rs`
- `tools/boss/engine/core/src/dead_pane_sweep.rs`
- `tools/boss/engine/core/src/dead_pid_sweep.rs`
- `tools/boss/engine/core/src/execution_bookmark_recovery.rs`
- `tools/boss/engine/core/src/husk_pane_sweep.rs`
- `tools/boss/engine/core/src/lost_workspace_sweep.rs`
- `tools/boss/engine/core/src/orphan_sweep/tests.rs`
- `tools/boss/engine/core/src/pool_claim_sweep.rs`
- `tools/boss/engine/core/src/remote_lease_reconcile.rs`
- `tools/boss/engine/core/src/remote_lease_reconcile/tests.rs`
- `tools/boss/engine/core/src/tmux_adoption.rs`
- `tools/boss/engine/core/src/workspace_lease_release/tests.rs`
- `tools/boss/engine/core/src/workspace_lease_release/tests/preservation_retry.rs`

- `tools/boss/engine/core/src/spawn_ack_sweep.rs`

- `tools/boss/engine/core/src/spawn_health.rs`

- `tools/boss/engine/core/src/stale_worker_sweep.rs`

- `tools/boss/engine/core/src/stale_worker_sweep_tests.rs`

- `tools/boss/engine/core/src/coordinator_tests/spawn_failures/review_recovery.rs`

Estimated size: ~22 files / ~700 changed lines

Effort hint: large

Dependencies: Migrate database attention producers; Migrate database attention fixtures

Scope: in-scope

### Migrate core orchestration attention flows

Migrate the remaining core attention orchestration and lifecycle fixtures, excluding the tracker port handled separately.

**Major deliverables:**

1. Convert sweep and orchestration kind arguments and completion inputs to typed forms.
2. Run core orchestration tests and preserve all existing attention policy assertions.

**Likely changed files:**

- `tools/boss/engine/core/src/abandoned_branch_pr_sweep.rs`
- `tools/boss/engine/core/src/answer_agent_completion_sweep.rs`
- `tools/boss/engine/core/src/attention_reconcile_sweep/tests.rs`
- `tools/boss/engine/core/src/conflict_ladder.rs`
- `tools/boss/engine/core/src/conflict_watch.rs`
- `tools/boss/engine/core/src/conflict_watch_tests/resolution.rs`
- `tools/boss/engine/core/src/conflict_watch_tests/restart.rs`
- `tools/boss/engine/core/src/coordinator_tests/helpers.rs`
- `tools/boss/engine/core/src/coordinator_tests/revision_gating.rs`
- `tools/boss/engine/core/src/dispatch_failure_recovery_sweep.rs`
- `tools/boss/engine/core/src/envelope_watch.rs`
- `tools/boss/engine/core/src/lifecycle_adapter.rs`
- `tools/boss/engine/core/src/merge_poller_integration_tests/merge_intent.rs`
- `tools/boss/engine/core/src/pr_binding_repair_sweep.rs`
- `tools/boss/engine/core/src/pr_review_recovery.rs`
- `tools/boss/engine/core/src/progression_timeout_sweep_tests.rs`
- `tools/boss/engine/core/src/run_budget_watch.rs`
- `tools/boss/engine/core/src/storage_orchestration_tests/cost_report.rs`
- `tools/boss/engine/core/src/storage_orchestration_tests/review_stage_metadata.rs`
- `tools/boss/engine/core/src/storage_orchestration_tests/work_item_lifecycle.rs`
- `tools/boss/engine/core/src/transient_recovery.rs`
- `tools/boss/engine/core/src/unpark_reconcile/tests.rs`

Estimated size: ~22 files / ~700 changed lines

Effort hint: large

Dependencies: Migrate database attention producers; Migrate database attention fixtures

Scope: in-scope

### Close the tracker attention port

Replace arbitrary kind strings in the org-auth port with tracker-owned semantic conditions and map those conditions exhaustively to registered tokens in core.

**Major deliverables:**

1. Change the probe, trait, real adapter, and mocks together without adding a tracker-to-engine dependency.
2. Migrate the external-tracker reconcile caller and run tracker/core auth tests.

**Likely changed files:**

- `tools/boss/engine/core/src/external_tracker/github_oauth_org_probe_tests.rs`
- `tools/boss/engine/core/src/external_tracker/org_state_sink.rs`
- `tools/boss/engine/core/src/external_tracker/reconcile/logic.rs`
- `tools/boss/github_tracker/src/auth_forwarder_tests.rs`
- `tools/boss/github_tracker/src/github_oauth.rs`

Estimated size: ~5 files / ~350 changed lines

Effort hint: medium

Dependencies: Migrate database attention producers; Migrate database attention fixtures

Scope: in-scope

### Migrate dispatch and runner attention flows

Migrate admission, scheduler, launch, and runner completion paths with the spoke integration fixture.

**Major deliverables:**

1. Carry typed kinds and finish inputs through dispatch and runner helper boundaries.
2. Run dispatch/runner tests and the spoke adapter integration test.

**Likely changed files:**

- `tools/boss/engine/dispatch/src/coordinator.rs`
- `tools/boss/engine/dispatch/src/coordinator/dispatch_admission.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/dispatch/src/coordinator/permanent_start_failure.rs`
- `tools/boss/engine/dispatch/src/coordinator/preserved_work.rs`
- `tools/boss/engine/dispatch/src/coordinator/progression_spawn.rs`
- `tools/boss/engine/dispatch/src/coordinator/run.rs`
- `tools/boss/engine/dispatch/src/coordinator/scheduler.rs`
- `tools/boss/engine/dispatch/src/coordinator/spoke_in_doubt.rs`
- `tools/boss/engine/dispatch/src/coordinator/unexplained_wait.rs`
- `tools/boss/engine/execution-runner/src/runner/review_brief.rs`
- `tools/boss/engine/execution-runner/src/runner/spawn_confirmation.rs`
- `tools/boss/engine/spoke-adapter/tests/coordinator.rs`

Estimated size: ~13 files / ~450 changed lines

Effort hint: medium

Dependencies: Migrate database attention producers; Migrate database attention fixtures

Scope: in-scope

### Migrate app attention ingress and fixtures

Migrate app producers and its actual wire ingress, plus the small CLI/progression fixture consumers. Known wire strings map to tokens; unknown strings return invalid input.

**Major deliverables:**

1. Map serialized input explicitly at the request handler and migrate app producers/finish fixtures.
2. Exercise known/unknown requests through the handler and preserve CLI/progression fixture behavior.

**Likely changed files:**

- `tools/boss/bossctl/src/doctor_tests.rs`
- `tools/boss/engine/app/src/app/attentions.rs`
- `tools/boss/engine/app/src/app/broadcasts.rs`
- `tools/boss/engine/app/src/app/cost_guide_tests.rs`
- `tools/boss/engine/app/src/app/probes.rs`
- `tools/boss/engine/app/src/app/readoption.rs`
- `tools/boss/engine/app/src/app/review.rs`
- `tools/boss/engine/app/src/app/review_ci_rebase.rs`
- `tools/boss/engine/app/src/app/server/startup_attentions.rs`
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/tests/attention_kind_ingress.rs`
- `tools/boss/engine/app/src/app/tests/semantic_progress_ingress.rs`
- `tools/boss/engine/app/src/app/tests/t02.rs`
- `tools/boss/engine/app/src/app/tests/work_tree_delta.rs`
- `tools/boss/engine/app/src/app/tests/worker_pane_lifecycle.rs`
- `tools/boss/engine/app/src/app/tests/worker_probe_dispatch.rs`
- `tools/boss/engine/progression-brief/src/snapshots.rs`

Estimated size: ~17 files / ~600 changed lines

Effort hint: large

Dependencies: Migrate database attention producers; Migrate database attention fixtures

Scope: in-scope

### Migrate merge poller attention flows

Migrate queue, CI, and deferred-review attention producers with their poller fixtures.

**Major deliverables:**

1. Use typed kinds and specialized finish inputs throughout the poller.
2. Run queue/poller behavior tests with unchanged string storage and resolution scope.

**Likely changed files:**

- `tools/boss/engine/merge-poller/src/ci_watch.rs`
- `tools/boss/engine/merge-poller/src/deferred_review_admission.rs`
- `tools/boss/engine/merge-poller/src/lib.rs`
- `tools/boss/engine/merge-poller/src/queue_ci_contract.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/merge-poller/src/tests.rs`
- `tools/boss/engine/merge-poller/src/tests/pass_fairness_tests.rs`
- `tools/boss/engine/merge-poller/src/tests/sweep_tests.rs`
- `tools/boss/engine/merge-poller/src/tests/unlisted_pr_terminal_tests.rs`
- `tools/boss/engine/merge-poller/src/trunk_queue_poller.rs`
- `tools/boss/engine/merge-poller/src/trunk_queue_poller/tests.rs`

Estimated size: ~11 files / ~400 changed lines

Effort hint: medium

Dependencies: Migrate database attention producers; Migrate database attention fixtures

Scope: in-scope

### Require registered tokens at every mutation boundary

Change the original method names to typed signatures and remove shared raw-string implementations after every caller migration has landed; retain the already-adopted typed sibling names as aliases. This PR activates the compile-time guarantee and supplies its final integration evidence.

**Major deliverables:**

1. Require concrete tokens and specialized inputs on every filing, re-raise, and kind-based resolver, removing internal string escape hatches.
2. Add real-API compile-fail cases and positive examples covering nested inputs and all mutation families.
3. Run full engine tests, affected external-crate tests, doctests, full Rust Clippy, and checkleft; update the lifecycle documentation with the enforced boundary.

**Likely changed files:**

- `tools/boss/docs/attention-lifecycle.md`
- `tools/boss/engine/work-db/src/attention_filing.rs`
- `tools/boss/engine/work-db/src/attention_kind_contract.rs`
- `tools/boss/engine/work-db/src/dispatch_helpers.rs`
- `tools/boss/engine/work-db/src/executions_runs.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/workitems.rs`

Estimated size: ~7 files / ~500 changed lines

Effort hint: large

Dependencies: Migrate completion attention flows; Migrate core recovery attention flows; Migrate core orchestration attention flows; Close the tracker attention port; Migrate dispatch and runner attention flows; Migrate app attention ingress and fixtures; Migrate merge poller attention flows

Scope: in-scope
