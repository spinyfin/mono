# Worker declarations, not PR state, authorize normal run completion

- Date: 2026-12-14
- Status: proposed; no implementation in this change
- Source baseline: `spinyfin/mono` fetched `main`, `ac697e9739ec38e60f3cde7d46d6837ddc2cb16b`
- Related design: [Worker proposal API](worker-proposal-api-replace-fragile-worker-to-engine-seams.md)
- Operational contract: [Worker liveness](../worker-liveness-contract.md)

Workers should report a published PR through `boss propose pr-created` and authorize normal run completion through `boss propose done`. PR existence, PR health and a stopped turn are evidence about a deliverable or activity; none is equivalent to a worker declaring its work finished.

## Verdict

Use the existing proposal API for every driver, with shared instructions and a separately verified declaration. Keep engine inference only as an explicitly attributed recovery path. Ship three reversible rollout changes, followed by two deferred physical cleanups: deleting code immediately cannot also preserve the required runtime rollback.

## Goals

- Teach exactly one normal reporting protocol across all registered drivers, local and remote launch paths, and full and slim briefs.
- Make PR reporting durable and verified without ending the run; make an accepted `done` declaration the normal terminal act.
- Remove artifact and final-prose PR reports from the active protocol, without touching other structured results.
- Preserve crash, outage and unanswered-declaration recovery without preempting a live worker or claiming it declared success.
- Keep each implementation PR below 25 changed files and 1,500 changed lines, including tests and documentation.

## Non-goals

This does not add drivers, replace the proposal storage/RPC architecture, change review verdict or triage result channels, redesign liveness detection, alter CI acceptance, or implement the separate missing-nudge fix. It does not make PR creation and run completion one transaction: GitHub publication can succeed while the engine connection is unavailable.

Physical removal of rollback code is explicitly deferred until its retirement is approved. That cleanup is part of the requested end state, not a prerequisite for having one active worker protocol.

## Current evidence and changes to the premise

This inspection validates the proposed direction; it is not a comparative experiment. Source was read after fetching `main`; the checked-out parent matched that fetched revision. References below are relative to `tools/boss/` at that baseline, not the earlier snapshot. Production flags and the reported idle incidents were supplied observations, not independently queried production state.

| Surface                    | Verified source                                                                                                                                                                         | Consequence                                                                                                                                                                                     |
| -------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Publication prompt         | `engine/execution-runner/src/runner/prompt.rs:598`, `:1087`                                                                                                                             | Teaches the PR JSON artifact and selects terminal wording by seam state.                                                                                                                        |
| Generated rules            | `engine/worker-settings/src/worker_rules_sections.rs:28`                                                                                                                                | Still requires printing the URL last.                                                                                                                                                           |
| Proposal CLI               | `cli/src/propose.rs:134`, `:674`, `:1320`                                                                                                                                               | `pr-created --url` already exists; no new command or RPC is needed.                                                                                                                             |
| Proposal consumption       | `engine/completion/src/stop.rs:905`, `recheck.rs:66`                                                                                                                                    | Reads the durable proposal only with both proposal flags enabled.                                                                                                                               |
| Terminal acceptance        | `engine/app/src/app/proposals.rs:1203`                                                                                                                                                  | An applied declaration is not terminal when either controlling flag is off.                                                                                                                     |
| Defaults                   | `engine/feature-flags/src/flags/worker_proposals.rs:12`, `run_done_proposals_seam.rs:26`, `pr_created_proposals_seam.rs:24`                                                             | All three default off. Changing defaults alone does not replace persisted overrides.                                                                                                            |
| Artifact and prose readers | `engine/completion/src/stop.rs:414`, `:447`; `recheck.rs:126`; `run_done_declaration.rs:309`                                                                                            | Stop, poller and declared-delivery resolution still consume legacy reports.                                                                                                                     |
| Prose asymmetry            | `engine/driver/src/claude/structured_output.rs:31`, `agy.rs:811`, `codex.rs:2889`, `grok.rs:933`, `kiro.rs:790`                                                                         | Claude and Agy parse PR prose; the other named implementations do not.                                                                                                                          |
| Hook inference             | `engine/app/src/app/worker_events.rs:956`, `:1004`, `:1062`; `engine/driver/src/agy/progress.rs:164`                                                                                    | Capture depends on tool output; Agy normalizes successful tool responses to an empty object.                                                                                                    |
| Cold and periodic recovery | `engine/completion/src/lib.rs:514`; `engine/merge-poller/src/sweep.rs:947`, `:1117`                                                                                                     | Branch reconstruction and rechecks remain separate callers of completion.                                                                                                                       |
| Repair sweeps              | `engine/core/src/abandoned_branch_pr_sweep.rs:530`, `pr_binding_repair_sweep.rs:199`                                                                                                    | Repair is broader than normal completion; preserve association repair without giving it terminal authority.                                                                                     |
| Undeclared close           | `engine/completion/src/run_done_close.rs:39`                                                                                                                                            | Only task/chore primary producers qualify; it requires this run's verified proposal, an idle recheck, no hold/wait, and an attention/stamp. Revisions do not qualify merely by inheriting a PR. |
| Remote scope               | `engine/core/src/hub_spawn.rs:388`, `ssh_spawn.rs:213`; `engine/host-execution/src/worker_paths.rs:56`; `engine/spoke-worker-api/src/lib.rs:237`; `engine/spoke-custody/src/lib.rs:981` | Removing `PrUrl` is a cross-transport cleanup, not just deleting two reader methods.                                                                                                            |

The earlier proposal design already records a verified PR proposal as a deliverable rather than completion. There is no recorded justification in the inspected sources for leaving the new PR verb untaught after implementing it; this is an incomplete migration, not a policy to preserve.

### Actual driver coverage

`engine/driver/src/registry.rs:50` currently registers Claude, Codex, Bedrock, Grok, Agy, Agy third-party and Kiro. Goose and OpenCode appear in the goal's enumeration but have no implementation or registration in the inspected driver/runner trees. The invariant applies to every registered driver, automatically including future additions; this project must not claim live coverage for absent drivers or create them as incidental work.

The existing composition path already combines a driver's preamble with the common rules: `engine/execution-runner/src/runner/worker_spawn/tests.rs:55`–`:72` exercises `driver.agent_rules_preamble` and `render_claude_md`; `worker_setup.rs:171` renders the common body. Extend that real path to enumerate the registry, rather than duplicating a driver list or writing a test-only template.

Driver-specific text was searched for PR reporting and terminal instructions. Codex's `engine/driver/src/codex.rs:599`–`:607` says to poll **every** proposal command until completion, including `pr-created`, `wait` and `done`; it does not prescribe a different reporting sequence. Keep this complementary tool-observation rule. Its assertion at `codex_tests.rs:237` remains valid. The Codex guard at `codex/tool_surface_guard.rs:93` defers to the enabled completion instructions; Claude's prerequisite guards at `claude.rs:681` and `:756` use blocked declarations. Neither introduces a competing normal success channel. No driver-specific text edit is currently required for the first PR; conformance must include these actual preambles/guards, not only the shared fragment. Re-estimate before implementation if upstream adds another instruction site.

## Alternatives considered

1. **Standardize the PR JSON artifact.** The structured-output contract already uses files successfully for review and triage. A file can carry a PR URL across drivers, so the objection is not that files are inherently unreliable. Here it would retain a second reporting mechanism alongside the existing verified proposal and still need a separate terminal declaration, acknowledgement, retry and remote collection. The current remote/spoke callers make that duplicated contract checkable. Keep files for the unrelated results they already serve.

2. **Let Cube automatically submit both proposals.** Cube knows publication succeeded, but cannot know that every worker gate, artifact, plan and verification is complete. The existing revision flow demonstrates why an open PR cannot authorize finishing a new run. Automatic PR reporting alone is possible, but would make worker reporting depend on the publishing tool; the requested protocol also needs explicit errors and retries. Reuse Cube to publish and Boss to declare.

3. **Promote hook or branch inference to the universal channel.** These are useful recovery mechanisms today, especially after engine restart. They are not equivalent to declarations on the dimension of worker intent: a mid-turn push and an inherited healthy PR both satisfy discovery. Agy's empty tool response also makes hook observation nonuniform. Retain discovery for recovery, without inventing transcript scanning to compensate.

4. **Delete every legacy path immediately.** This would satisfy source cleanup sooner but cannot satisfy runtime restoration of those readers. It also strands workers launched with old instructions. Gate the legacy path first, drain the compatibility window, then approve retirement and delete transport and local consumers in separate PRs.

## Chosen approach

### One sequence, two distinct facts

The shared normal-mode directive in both prompt and rules is:

1. Finish required work and validation; create or update the existing PR with Cube and verify its published head.
2. Run `"$BOSS_BIN" propose pr-created --url <url>` after publication, including updates to an existing PR. Observe acceptance; a rejected or unobserved submission is not success.
3. Finish any required nonterminal reporting, then run `"$BOSS_BIN" propose done --outcome delivered --summary "<result>"` as the last tool call. An accepted declaration may tear down the worker before it observes the response.

For a genuinely no-change or blocked result, submit `done --outcome no-changes-needed|blocked` with the existing evidence/question requirements. Do not fabricate a PR or submit `pr-created` merely because a revision inherited one. If blocked after publishing, report the published PR and declare blocked; PR association does not override the declared outcome.

Poll commands that return a running handle, inspect their actual result, and retry correctable failures. A missing response to a terminal submission is ambiguous: an already-applied declaration remains authoritative after restart. Reuse proposal idempotency and canonical application; retries must not enqueue duplicate review work. Do not re-create or push a PR just to retry its report.

Normal-mode instructions stop teaching `$BOSS_PR_URL_OUTPUT`, `pr-url.json`, URL-last prose and “PR creation is your terminal act.” Use one shared directive in both slim/full variants; driver preambles may add tool-specific polling requirements without changing the sequence.

### Authority and validation

An applied `pr-created` proposal establishes a verified association, not completion. Validate repository, expected head branch, default base and chain-root association through existing proposal/binding machinery. A revision must still prove its own contribution when the outcome requires one; the inherited PR's health is insufficient.

With legacy reports disabled, declared PR delivery requires this run's applied verified PR proposal. Engine-side GitHub verification of that proposal is validation, not an alternate worker channel. A malformed URL, wrong repository/base/branch or unverifiable head fails closed with actionable detail; a temporary network failure is retryable and cannot become a synthetic declaration.

A `done` outcome is terminal only after its existing deliverable/evidence checks pass. Preserve the distinction between proposal receipt and application. Before accepting an irreversible transition, recheck the current execution and association so delayed events cannot complete a newer attempt.

### Runtime switches and compatibility

Reuse the feature-flag store and existing proposal state; do not add a new protocol, schema migration or cache. Add a small shared effective-policy helper in the existing feature-flags crate rather than duplicating flag combinations across consumers.

| Switch                                                                     | Default      | On                                                                                                                     | Off                                                                                                                                          |
| -------------------------------------------------------------------------- | ------------ | ---------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------- |
| `worker_terminal_protocol` (new)                                           | ON           | Shared proposal instructions; effective PR and done seams enabled together, even with stale explicit legacy overrides. | Restore the pre-migration prompt/consumer policy determined by the legacy flags; no new worker may be taught a channel its consumer ignores. |
| `worker_proposals`, `run_done_proposals_seam`, `pr_created_proposals_seam` | Change to ON | Existing seam semantics; the new protocol explicitly enables the two terminal seams.                                   | Retained for legacy rollback policy; must not silently disable part of the new protocol.                                                     |
| `proposal_only_pr_reports` (new)                                           | ON           | Under the new protocol, ignore legacy artifact/prose PR reports and require the verified proposal.                     | Restore the existing readers/collection and declared-delivery fallback.                                                                      |
| `pr_inference_recovery_only` (new)                                         | ON           | Under the new protocol, discovery cannot authorize normal terminal transitions.                                        | Restore previous inference decisions while preserving validation and recording the rollback mode.                                            |

The effective new reader/recovery policies are each their switch **and** `worker_terminal_protocol`. Turning the master switch off therefore restores legacy policy without leaving new restrictive gates attached to old instructions. The three legacy defaults are ON; restoring the exact former all-off behavior also requires turning those legacy seams off. Document this rollback recipe explicitly rather than claiming one switch erases every changed default.

Rollback is an emergency compatibility mode, an explicit exception to the normal one-channel invariant. Retain old wording only in that isolated mode while rollback remains supported; remove the misleading PR-terminal branch from normal instruction selection. Test every legacy-flag combination with the master on, plus master-off legacy-on and legacy-off behavior.

Already-running old workers keep access to old readers during the soak window. Do not disable readers until those runs drain or are explicitly recovered. A live switch changes future reads immediately; it cannot retroactively change a prompt already delivered. If rollback occurs mid-run, accepted proposals stay durable and must remain resolvable; do not erase their rows. Verify restart and switch transitions, not just default values.

### Recovery is a separate authority

All terminal callers must distinguish **worker declaration**, **recovery**, and **binding repair**. Hook capture can retain candidate evidence without making it authoritative. Cold lookups, live/late poller rechecks and both repair sweeps may discover or repair a binding; they cannot end an active undeclared run merely because a PR exists, merged, entered the queue or had conflicts cleared.

The previous design deliberately exempted merged/queued/conflict-cleared shortcuts. This design supersedes that premise for run completion: those states prove a deliverable changed hands, not that a live worker finished its run. Update tests pinning those exemptions in the same recovery PR. PR review/merge status may progress independently while the worker still owes its declaration.

Recovery eligibility must come from existing lifecycle evidence: confirmed dead worker, restart/outage reconciliation after checking for a surviving worker, or the existing unanswered-declaration backstop at a stable idle boundary. Unknown liveness is not proof of death. A GitHub timeout alone is not permission to reap a live worker. Holds, active waits, tools and live descendants continue to defer closure. Revalidate after network awaits and at the guarded final transition.

For an idle primary producer with a verified proposal, reuse `close_recorded_pr_after_unanswered_asks`, including its undeclared stamp and attention. This is visible exceptional recovery, not an inferred worker success. A revision or design run does not inherit that permission; preserve the existing park/recovery policy unless separately justified. A discovered PR with no proposal can be rebound after a confirmed crash, but missing contribution evidence must remain visible and cannot silently become delivered.

Count recovery attempts, deferrals and completed transitions by bounded source (hook, cold lookup, poller, late sweep, abandoned branch, binding repair, undeclared backstop) and reason. Reuse the existing completion metrics and structured event/log surfaces; include execution and PR identity in logs, not metric labels. Log repeated discoveries but count each terminal recovery transition once. Never manufacture `run_done` or `pr_created` rows to make inference look like worker intent.

### Validation and rollout gates

The first row depends on **Diagnose why the run-done nudge never fired for a worker that opened a PR but never declared done**. Its plan edge resolves that existing project task by title, without creating another nudge task. Implementation waits for its landed fix; this design does not depend on unmerged code.

Tests must exercise actual renderers, actual driver preambles and the written rules destinations using the registry as the source of drivers. Assert the same terminal fragment and absence of competing instructions in normal mode for both brief sizes, primary/revision/design worker kinds, and local/SSH/spoke preparation. Preserve role-specific review/triage outputs. Assertions over rendered behavior are useful; hand-maintained lists of driver names or expected flags are not.

Use Bazel tests for the affected runner, driver, completion, feature-flag and transport targets, plus repository-required Clippy and `bin/checkleft run`. Through the genuine isolated engine and real CLI, cover publication → PR proposal → done, proposal retry after restart, revision contribution, rejected report, no-change, blocked, active-work hold and unanswered ask. Mocked boundary tests cover outages and races, but are not substitutes for the real RPC/submission path. Use no production state.

Before disabling readers, observe at least one successful primary and revision completion for each available registered driver through the actual isolated path, and one restart plus one unavailable-engine retry. Record unavailable-driver credentials as a coverage gap that blocks reader retirement for that population. Then observe a 24-hour production window containing proposal-driven completions, with zero unexplained legacy fallback completions among newly instructed runs and no pre-upgrade live runs remaining. Report both denominators and recovery events; zero traffic is not evidence of success. This gate controls reader retirement, not the first rollout PR's own safety validation.

Recovery enforcement depends on the protocol row, not on the reader soak. Reader retirement and recovery can proceed at the same dependency depth. They substantially overlap `stop.rs`, `recheck.rs`, `run_done_declaration.rs` and tests: prefer merging recovery while reader retirement waits for soak; whichever lands later must preserve the earlier changes. Remote deletion depends on reader retirement and rollback-retirement approval, not on recovery enforcement. The stored merge-order hint captures coordination without inventing a prerequisite.

## Risks / open questions

- **Rollback versus deletion:** the proposed resolution is reversible retirement first, approved irreversible cleanup later. Deferred tasks must not auto-start while rollback remains a requirement. Approval of this design does not itself retire the runtime safety contract.
- **Scope near the file ceiling:** the protocol row estimates 24 files, including tests/goldens. Recount against the landed nudge fix before editing; if another instruction surface is needed, split at a real capability boundary rather than use a bypass or omit tests.
- **Driver-list drift:** Goose/OpenCode are absent, while Bedrock and Agy third-party are present. Registry-driven conformance prevents the brief's historical list from becoming an incorrect test invariant.
- **Flag combinations and old prompts:** stale overrides cannot leave a newly taught command inert. Mixed versions, persisted overrides and live toggles need explicit tests. The design does not assert current production override values.
- **Recovery races:** binding repair and deliverable status must not be confused with terminal authority. Test declaration/recheck races and activity changes during verification, especially for revisions with already-healthy PRs.
- **Wire compatibility:** deferred transport removal must reserve obsolete wire values and tolerate retained records; it must not break review artifacts or an older spoke. The cleanup rows require a fresh caller inventory before starting.

## Proposed implementation task breakdown

Breakdown size: 5 entries (3 in-scope, 2 deferred) — Three rollout PRs cover shared instructions and proposal activation, legacy-reader retirement, and recovery authority; two deferred deletion PRs split remote transport from local enum consumers because physical removal cannot preserve runtime rollback.

### Teach and activate one worker terminal protocol

After the existing automatic run-done nudge fix lands, use one shared terminal directive in every driver and both brief sizes. Publish, verify, submit pr-created, then submit done last; no-PR outcomes submit only done. Preserve validated proposal application, revision contribution checks and the nudge backstop. Add a default-on worker_terminal_protocol switch with the rollback semantics described above; default the three existing seams on. Validate real renderer and submission paths, including mixed flag settings and restored engine state. Registry-driven tests must use actual driver preambles and written rules, including Codex polling guidance; current main registers bedrock and agy-3p but has no goose or opencode driver, so do not invent implementations or claim live coverage for them.

Task kind: project_task

Major deliverables:

1. Render identical terminal instructions for every registered driver and remove artifact/printed-URL instructions from normal mode, updating tests and goldens that pin the old premise.
2. Activate proposal consumption and terminal acceptance together; prove PR reporting alone cannot end a live run and failed proposals remain actionable.
3. Exercise primary, revision, no-change and blocked flows through the actual isolated engine; record per-driver acceptance evidence and rollback results.

Likely changed files:

- `tools/boss/engine/execution-runner/src/runner/prompt.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/run_done.rs`
- `tools/boss/engine/worker-settings/src/worker_rules_sections.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests/proposal_guidance.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests/invocation.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests.rs`
- `tools/boss/engine/worker-settings/src/workspace_files/tests/claude_md.rs`
- `tools/boss/engine/core/src/conformance/goldens/claude_md_standard.md.golden`
- `tools/boss/engine/core/src/conformance/goldens/claude_md_standard_slim.md.golden`
- `tools/boss/engine/feature-flags/src/flags/worker_proposals.rs`
- `tools/boss/engine/feature-flags/src/flags/run_done_proposals_seam.rs`
- `tools/boss/engine/feature-flags/src/flags/pr_created_proposals_seam.rs`
- `tools/boss/engine/feature-flags/src/flags/worker_terminal_protocol.rs`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/app/src/app/proposals.rs`
- `tools/boss/engine/completion/src/stop.rs`
- `tools/boss/engine/completion/src/recheck.rs`
- `tools/boss/engine/completion/src/run_done_gate.rs`
- `tools/boss/engine/completion/src/tests/pr_created_seam.rs`
- `tools/boss/engine/core/src/host_adapter.rs`
- `tools/boss/docs/worker-liveness-contract.md`
- `tools/boss/engine/completion/src/tests/run_done_close.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/tests.rs`

Estimated size: ~24 files / ~1250 changed lines

Reasoning: high

Scope: in-scope

Effort: large

Dependencies: Diagnose why the run-done nudge never fired for a worker that opened a PR but never declared done

### Disable legacy PR reports with a runtime rollback

After the protocol soak gate, make PR artifacts and driver prose unavailable to normal completion under a default-on proposal_only_pr_reports flag. Keep legacy implementations only for rollback and already-running old workers. Require an applied association-verified pr-created proposal for new delivered PR runs, including revisions; preserve no-change and blocked outcomes. Do not remove shared review, triage or follow-up output support.

Task kind: project_task

Major deliverables:

1. Gate artifact, driver-prose and remote collection at their completion entry points, and require verified proposal evidence in declared delivery.
2. Test artifact-only, prose-only, invalid-proposal, duplicate-report, restart and flag-off behavior using production completion handlers.
3. Document the soak evidence, compatibility window and precise rollback coverage.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/proposal_only_pr_reports.rs`
- `tools/boss/engine/completion/src/stop.rs`
- `tools/boss/engine/completion/src/recheck.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/lib.rs`
- `tools/boss/engine/completion/src/tests/t01.rs`
- `tools/boss/engine/completion/src/tests/t04.rs`
- `tools/boss/engine/completion/src/tests/pr_created_seam.rs`
- `tools/boss/docs/worker-liveness-contract.md`

Estimated size: ~9 files / ~650 changed lines

Reasoning: high

Scope: in-scope

Effort: large

Dependencies: Teach and activate one worker terminal protocol

### Restrict inferred PR completion to explicit recovery

Route hook capture, branch lookup, poller rechecks and repair sweeps through a shared recovery decision within the existing completion crate. A default-on pr_inference_recovery_only switch prevents active undeclared runs from completing from PR state, including merged, queued and conflict-cleared shortcuts. Reuse existing liveness, wait, hold and undeclared-close checks. Preserve binding repair without treating it as completion, and count recovery outcomes with source and reason.

Task kind: project_task

Major deliverables:

1. Enforce declaration versus recovery authority at the final transition, rechecking liveness after external IO and preserving revision contribution verification.
2. Attribute attempted, deferred and completed recovery to existing metric/log surfaces without inventing worker proposals or adding transcript scans.
3. Exercise every existing inference caller through production paths, including active workers, unanswered asks, crashes, restarts and GitHub outages; prove flag-off restoration.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/pr_inference_recovery_only.rs`
- `tools/boss/engine/completion/src/lib.rs`
- `tools/boss/engine/completion/src/stop.rs`
- `tools/boss/engine/completion/src/recheck.rs`
- `tools/boss/engine/completion/src/run_done_gate.rs`
- `tools/boss/engine/completion/src/run_done_close.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/pr_url_capture.rs`
- `tools/boss/engine/completion/src/tests/run_done_backstop.rs`
- `tools/boss/engine/completion/src/tests/run_done_close.rs`
- `tools/boss/engine/completion/src/tests/pr_created_seam.rs`
- `tools/boss/engine/app/src/app/worker_events.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/core/src/abandoned_branch_pr_sweep.rs`
- `tools/boss/engine/core/src/pr_binding_repair_sweep.rs`
- `tools/boss/docs/worker-liveness-contract.md`

Estimated size: ~16 files / ~1100 changed lines

Reasoning: high

Scope: in-scope

Effort: large

Dependencies: Teach and activate one worker terminal protocol

### Remove obsolete PR artifact transport after rollback retirement

Deferred until explicit approval retires legacy PR-artifact rollback and all old workers drain. Remove PR-specific SSH/spoke collection, path allocation and environment export while preserving other structured outputs. Keep the enum temporarily for remaining local compatibility callers; reserve the old wire value rather than reuse it. This is the first irreversible cleanup boundary, not a v1 rollout gate.

Task kind: project_task

Major deliverables:

1. Remove PR-specific remote transport and custody with compatible handling of old wire records.
2. Retain behavioral coverage for review and other structured outputs and verify local, SSH and spoke launch paths.

Likely changed files:

- `tools/boss/engine/core/remote/boss-remote-run.sh`
- `tools/boss/engine/core/src/remote_wrapper.rs`
- `tools/boss/engine/core/src/hub_spawn.rs`
- `tools/boss/engine/core/src/ssh_spawn.rs`
- `tools/boss/engine/core/src/spawn_flow.rs`
- `tools/boss/engine/host-execution/src/worker_paths.rs`
- `tools/boss/engine/host-execution/src/worker/tests.rs`
- `tools/boss/engine/spoke-worker-api/src/lib.rs`
- `tools/boss/engine/spoke-worker-api/src/tests.rs`
- `tools/boss/engine/spoke-custody/src/lib.rs`
- `tools/boss/engine/spoke-hub/tests/projection.rs`
- `tools/boss/engine/spoke-adapter/tests/routing.rs`

Estimated size: ~12 files / ~1000 changed lines

Reasoning: high

Scope: deferred (future / not a v1 blocker)

Effort: large

Dependencies: Disable legacy PR reports with a runtime rollback

### Delete retired local PR artifact and prose compatibility

Deferred until rollback retirement is approved and remote cleanup lands. Remove PrUrl from the local structured-output contract and its remaining producer, reader and test arms. Remove obsolete compatibility flags and restore a single unconditional terminal protocol. Retain URL validation and hook parsing used by recovery, plus all non-PR structured-output behavior.

Task kind: project_task

Major deliverables:

1. Delete PR-only artifacts, environment constants, prose fallback and completion compatibility callers; keep shared URL validation needed by recovery.
2. Update exhaustive driver matches, wiring tests and durable documentation; run engine Bazel tests and the full required Clippy gate.

Likely changed files:

- `tools/boss/engine/structured-output/src/lib.rs`
- `tools/boss/engine/structured-output/src/pr_url.rs`
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/claude/structured_output.rs`
- `tools/boss/engine/driver/src/agy.rs`
- `tools/boss/engine/driver/src/codex.rs`
- `tools/boss/engine/driver/src/grok.rs`
- `tools/boss/engine/driver/src/codex_tests.rs`
- `tools/boss/engine/driver/src/tests.rs`
- `tools/boss/engine/driver/src/grok/tests.rs`
- `tools/boss/engine/completion/src/stop.rs`
- `tools/boss/engine/completion/src/recheck.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/tests/t01.rs`
- `tools/boss/engine/completion/src/tests/t04.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests.rs`
- `tools/boss/engine/feature-flags/src/flags/proposal_only_pr_reports.rs`
- `tools/boss/engine/feature-flags/src/flags/worker_terminal_protocol.rs`
- `tools/boss/docs/worker-liveness-contract.md`

Estimated size: ~20 files / ~1300 changed lines

Reasoning: high

Scope: deferred (future / not a v1 blocker)

Effort: large

Dependencies: Remove obsolete PR artifact transport after rollback retirement

Non-blocking merge-order hints:

- Disable legacy PR reports with a runtime rollback / Restrict inferred PR completion to explicit recovery: Both edit stop.rs, recheck.rs, run_done_declaration.rs and their tests. Prefer recovery first while reader retirement waits for soak; the later PR must forward-port the earlier change preservingly. This is merge coordination, not a prerequisite.
