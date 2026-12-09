# Automatic merge intent: authorize a reviewed head, not future changes

- Date: 2026-12-08
- Status: proposed; initial criteria and implementation boundaries await design review
- Amendment (2026-12-08): the backend study selected a required per-head authorization gate for both GitHub and Trunk; see [Selected backend enforcement](#selected-backend-enforcement) and the [backend head contract investigation](../investigations/auto-merge-backend-head-contract.md). Four breakdown entries were added and the gate's repository-administration cost awaits owner review
- Project: Auto merge intent for low-risk PRs
- Source baseline: `9697ee79` on `main`; source references below describe that revision
- Related contracts: [merge intent](../merge-intent.md), [attention lifecycle](../attention-lifecycle.md), [coordinator guidance](../coordinator-product-guidance.md)

Boss should let an agent recommend merging a small, low-risk PR without a human click, but that recommendation authorizes only the reviewed PR head under a particular criteria version. The engine checks eligibility, records the reason, and owns merge intent; every new head needs a fresh qualification, including heads produced by automatic repairs.

## Recommendation

Use `boss-bg-coordinator` with an event-scoped proposal capability. Start with **at most 8 changed files and 200 added-plus-deleted lines**, a narrow path allowlist, mandatory completed review and green required checks, and a persistent owner veto. Store the criteria in a reviewed repository file and keep a durable decision ledger. Automatic intent is distinct from human intent even though both use the existing merge machinery.

Queue enforcement is a real prerequisite: the current code does not establish that every supported backend can prevent an unqualified replacement head from merging. Resolve that contract before implementing automatic submission, not after enabling it. A poller noticing a push later is insufficient proof.

## Goals

- Merge qualifying low-risk, modest-size PRs without a human click, preserving existing CI, review, branch-protection, and merge-queue requirements.
- Make the initial criteria concrete enough for the owner to review and for the engine to check wherever possible.
- Mark candidates and armed requests on kanban cards with a short, specific explanation of why they qualify.
- Let the owner stop automation immediately, veto an individual PR durably, and revise criteria without rebuilding the engine.
- Measure saved waiting time and subsequent repair outcomes, retaining evidence for both accepted and rejected recommendations.

## Non-goals

- Automatically approving designs, policy changes, security-sensitive work, deployment changes, or arbitrary production-code edits.
- Replacing PR review, weakening checks, using administrative merge bypasses, changing the repository's merge mechanism, or granting the coordinator general merge privileges.
- Automatically reverting a merged PR, treating every red default-branch build as that PR's fault, or inventing a new incident-management system.
- Changing the semantics of existing human merge requests, including their behavior-preserving repair continuation.
- Building a new agent service, a new GitHub transport, or a new metrics dashboard. Existing coordinator, GitHub, audit, report, and card surfaces are the integration points.

## Existing behavior and findings

This is a source inspection to choose an architecture and identify missing contracts, not a live-system validation. No production merge, flag, queue configuration, or runtime database was changed to gather this evidence.

| Existing behavior                                                                                                                                                                                                       | Evidence and consequence                                                                                                                                                                                                                                                                                                                                                                                                              |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A standing request is separate from a GitHub or Trunk submission; automatic CI/conflict repair can preserve it. Task writes and revisions end requests through database triggers.                                       | [work-db/merge_intent.rs:1](../../engine/work-db/src/merge_intent.rs#L1), [merge_intent.rs:83](../../engine/work-db/src/merge_intent.rs#L83). Add provenance and qualification; do not infer an original automatic decision from the existing `automatic_merges` repair counter.                                                                                                                                                      |
| A clean probe settles standing intent, waits for disarm and repairs, and can request a merge again.                                                                                                                     | [core/merge_intent.rs:418](../../engine/core/src/merge_intent.rs#L418), [merge_intent.rs:533](../../engine/core/src/merge_intent.rs#L533). Automatic-origin intent must be checked on this continuation path too.                                                                                                                                                                                                                     |
| GitHub submissions can be pinned at request time; the orchestration can fall back from direct merge to auto-merge.                                                                                                      | [merge_when_ready.rs:127](../../engine/core/src/merge_when_ready.rs#L127), [merge_orchestration.rs:25](../../engine/core/src/merge_orchestration.rs#L25). Request-time equality is not authorization for future commits. The [GitHub CLI contract](https://cli.github.com/manual/gh_pr_merge) also distinguishes enabling auto-merge from entering a required queue.                                                                  |
| Existing docs explicitly explain why GitHub auto-merge is disarmed before a worker repairs a PR: it can otherwise merge that worker's new head before review.                                                           | [merge-intent.md:65](../merge-intent.md#while-a-worker-fixes-a-conflict). Preserve this protection and require requalification for automatic-origin requests.                                                                                                                                                                                                                                                                         |
| The Trunk submit model identifies the repository, PR, target branch, priority, and batching choice, without an expected-head field.                                                                                     | [trunk_client/models.rs:199](../../trunk_client/src/models.rs#L199). This is a gap in the inspected interface, not proof about Trunk's undocumented behavior. Neither a safe contract nor a recorded reason to accept a head race was found here.                                                                                                                                                                                     |
| Background coordination already has durable events, optimistic snapshots, per-event action audit, restart recovery, and timeout passthrough to humans.                                                                  | [work-db/gatekeeper.rs:1](../../engine/work-db/src/gatekeeper.rs#L1), [gatekeeper.rs:98](../../engine/work-db/src/gatekeeper.rs#L98), [gatekeeper_mutations.rs:45](../../engine/work-db/src/gatekeeper_mutations.rs#L45). Reuse these; passthrough must mean manual merge, never implicit approval.                                                                                                                                   |
| The background coordinator is explicitly prohibited from merging, both in its prompt and at socket admission.                                                                                                           | [environment.rs:52](../../engine/core/src/bg_coordinator/environment.rs#L52), [background_confinement.rs:72](../../engine/app/src/app/background_confinement.rs#L72). The new proposal is an explicit, limited exception; raw `MergeWhenReady` remains forbidden. Update contradictory prompt text and its tests together.                                                                                                            |
| `boss gatekeeper` exposes resolution and event inspection; `boss coordinator conversation` supplies bounded conversation context.                                                                                       | [cli/gatekeeper.rs:9](../../cli/src/gatekeeper.rs#L9), [cli/coordinator.rs:12](../../cli/src/coordinator.rs#L12), [prompt.rs:67](../../engine/core/src/bg_coordinator/prompt.rs#L67). Conversation text is context, not merge authorization or a replacement for current evidence.                                                                                                                                                    |
| Repository guidance is loaded from the default branch with a commit identity, with an explicitly marked stale fallback. Complete PR inventory helpers already retain old rename paths and reject partial file coverage. | [coordinator_guidance.rs:1](../../engine/core/src/coordinator_guidance.rs#L1), [github/pr_files.rs:18](../../github/src/pr_files.rs#L18), [pr_files.rs:108](../../github/src/pr_files.rs#L108). Reuse the loaders and transport, but stale policy cannot authorize a merge.                                                                                                                                                           |
| Merge lifecycle events are transactional and emitted using a durable cursor; the card already consumes engine merge-intent state.                                                                                       | [merge_intent_audit.rs:127](../../engine/work-db/src/merge_intent_audit.rs#L127), [merge_intent_audit.rs:247](../../engine/work-db/src/merge_intent_audit.rs#L247), [EngineClient+Parsers.swift:245](../../app-macos/Sources/EngineClient+Parsers.swift#L245), [WorkCardPopover.swift:107](../../app-macos/Sources/WorkCardPopover.swift#L107). Extend these surfaces instead of treating the merge account or a label as provenance. |
| Flags are registered by adding a per-flag source file and are checked live at consumers. Attention items need positive evidence to clear, with declared lifecycle ownership.                                            | [feature-flags/README.md:3](../../engine/feature-flags/README.md#L3), [attention-lifecycle.md:12](../attention-lifecycle.md#the-rule). A disabled switch must affect armed requests, and an unresolved cancellation must remain visible.                                                                                                                                                                                              |

## Initial criteria proposal

All conditions are conjunctive. A deny wins over an allow. Unknown, missing, stale, incomplete, or contradictory evidence produces **manual required**, not an optimistic pass. Criteria failures are ordinarily eligibility results, not attention items or questions for the owner.

`D` means the engine computes and rechecks the condition. `A` means the coordinator makes a semantic judgment from the complete diff and context; it cannot override a deterministic rejection. Thresholds below are proposed policy choices, not empirically established safety boundaries. Before activation, replay the last 30 days of available PRs, report the size distribution and exclusion rates, and have the owner review the resulting policy. These limits restrict automatic eligibility only; they do not cap ordinary work or manual merges.

| Criterion             | Initial rule                                                                                                                                                                                                                                                                                                                                        | Check and rationale                                                                                                                                                                                                                                    |
| --------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Size                  | 1–8 changed files; additions + deletions <= 200 over the complete PR comparison, not the latest commit. Count tests, docs, whitespace, generated content, and lockfiles; no subtraction for allegedly harmless lines.                                                                                                                               | D. Bounds the surface the agent must understand; deletion-heavy changes cannot appear small through net-line counting. The normal 30-file PR limit remains separate.                                                                                   |
| File inventory        | Complete inventory and full readable diff; compare head/base identities before and after collection. Count a rename once for size but inspect both paths. Reject binary changes, submodules, symlinks, mode changes, generated files, and missing/truncated patches.                                                                                | D for inventory, file modes, and known generated paths/markers; A rejects other generated or uncertain content. An incomplete view cannot establish low risk. Whole-file deletions and renames are excluded initially even if inside the size ceiling. |
| Paths                 | Every file matches an allowed category below; no file matches a deny rule.                                                                                                                                                                                                                                                                          | D for paths and file kinds; A for category semantics. A safe filename alone does not prove safe content.                                                                                                                                               |
| PR identity           | Open, non-draft, bound to one Boss root item, same-repository head, targeting the current repository default branch; no stacked base, externally managed branch, or ambiguous PR ownership.                                                                                                                                                         | D. The engine must know which request, writer chain, and base it is authorizing.                                                                                                                                                                       |
| Work kind and effort  | Root kind `chore`, `task`, or `project_task`; effort `trivial` or `small`. Missing/unknown effort and all other kinds are excluded.                                                                                                                                                                                                                 | D. Design, investigation, design-postmortem, and follow-up work require interpretation beyond this first policy. Kind names come from [task.rs:543](../../protocol/src/types/task.rs#L543).                                                            |
| Revisions and repairs | Evaluate the root PR, never a revision as an independent PR. Completed ordinary revisions are permitted after final-head review. A chain with a CI-fix or conflict-remediation revision is manual-only under initial policy.                                                                                                                        | D via revision ancestry and engine provenance. A repaired head never inherits the earlier automatic qualification; this conservative initial exclusion can later change by policy. Human intent keeps its existing repair semantics.                   |
| No writer             | No queued, claimed, starting, running, recovering, or review-held revision; no active publication/rebase operation or other writer on the PR chain.                                                                                                                                                                                                 | D from execution/revision and publication state. A terminal worker alone does not prove that all writers are finished. Admission must serialize with writer acquisition.                                                                               |
| Review                | The engine's applicable review pipeline completed for this exact head; zero unresolved findings, pending finding dispositions, review-guide objections, or requested changes. Required GitHub approvals and conversation resolutions also satisfied.                                                                                                | D for stored head and dispositions; A only for the additional risk judgment. A review skipped because a change was small does not satisfy this rule. Do not require a new human approval where repository policy does not require one.                 |
| CI                    | All required checks for the exact final head have completed with accepted green conclusions; required-check discovery must succeed. Respect the existing SUCCESS / NEUTRAL / SKIPPED semantics where branch rules accept them; never equate missing checks with skipped checks. Queue construction checks must also pass before the backend merges. | D. No pending, failed, cancelled, timed-out, action-required, or stale required run qualifies. Human-gated checks remain gates. Use existing classification and include legacy commit statuses, not only check runs.                                   |
| Mergeability          | Fresh mergeability is explicitly mergeable and branch rules are satisfied. Unknown mergeability, conflicts, pending disarm, or an unverified backend head-binding contract fail.                                                                                                                                                                    | D. Neither an old green card nor the agent's statement can authorize a submission.                                                                                                                                                                     |
| Owner control         | Runtime switch on; valid active policy; no veto, parking, archive, open owner question, unresolved blocking attention, or explicit manual-only instruction. No existing human intent to replace.                                                                                                                                                    | D for engine-owned controls; A may discover a prohibition in context and decline. A conversation cannot clear a structured veto.                                                                                                                       |
| Semantic risk         | One bounded purpose; no behavior, permission, contract, operational instruction, or test-coverage weakening outside the allowed category. The agent supplies evidence and a plain-language reason, not just a confidence score.                                                                                                                     | A. This is the narrow judgment left after computation. Uncertainty means abstain; no automatic prompt retry until a positive verdict appears.                                                                                                          |

### Allowed categories

The initial file `BOSS_AUTO_MERGE.json` contains these repository-relative glob rules. Globs are case-sensitive, slash-normalized, anchored to the repository root, with `**` matching zero or more path components. Reject path traversal and inspect original and destination paths before classifying a rename.

| Category                  | Initial paths                                                     | Additional required judgment                                                                                                                                                                                                                                                                                                                                                       |
| ------------------------- | ----------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Documentation maintenance | `tools/boss/docs/**/*.md`, `tools/checkleft/userdoc/docs/**/*.md` | Clarification, typo, or link correction only. No new design acceptance, changed normative rule, recovery instruction, security guidance, or operational command. Denies below still apply.                                                                                                                                                                                         |
| Dashboard presentation    | `tools/remote-execution/grafana/dashboards/*.json`                | Titles, explanatory text, units, or layout only. Engine parses valid JSON and verifies changes are limited to presentation fields; agent checks that labels/units are accurate. No queries, data sources, links/actions, thresholds, alerting, provisioning, or installation changes.                                                                                              |
| App test strengthening    | `tools/boss/app-macos/Tests/BossTests/*Tests.swift`               | Added coverage or fixture clarification only; no removed/weakened assertions, changed expected behavior to bless a regression, skips, timing relaxations, or test-runner changes. Engine verifies all paths; the agent judges whether coverage strengthens.                                                                                                                        |
| Source comments           | `tools/boss/app-macos/Sources/*.swift`                            | Only ordinary explanatory comments. Engine requires every changed line to have the ordinary comment shape; agent reads full surrounding source to rule out string contents, documentation directives, lint directives, annotations, or generated/tool-consumed comments. This syntactic filter is not a lexer or a proof of semantic equivalence. Any uncertainty excludes the PR. |

A mixed PR can qualify only when every hunk fits one of these categories and the whole PR has one bounded purpose. The initial policy does not allow arbitrary test files or every comment in the repository: engine recovery tests and CI-script comments remain excluded. New executable behavior in a dashboard or a test helper is not presentation or comment maintenance.

### Hard exclusions

These are non-overridable within an evaluation. The owner can change the repository policy through ordinary review, but the agent cannot waive it for a particular PR. Engine invariants such as exact-head review, branch protection, veto, authenticated proposal, and the kill switch are not configurable exceptions.

| Excluded surface                                                  | Concrete initial rule                                                                                                                                                                                                                          | Why / check                                                                                                                         |
| ----------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------- |
| Engine lifecycle, recovery, scheduling, dispatch, and persistence | `tools/boss/engine/**`, `tools/cube/**`, `lib/rust/workspace_procs/**`; any path component named `migrations`                                                                                                                                  | D. This deliberately excludes all engine code, including tests and comments, rather than trying to enumerate every recovery writer. |
| Auth, signing, credentials, permissions                           | `tools/boss/trunk_auth/**`, `tools/boss/installer/**`; basenames matching `*Auth*`, `*Signing*`, `*Credential*`, `*Permission*` and lowercase equivalents                                                                                      | D plus A for sensitive changes under innocuous names. An allowed app comment or test path cannot override these rules.              |
| Build, CI, release, deployment                                    | `.buildkite/**`, `.github/**`, `.cube/**`, `tools/test-sandbox/**`, all `BUILD*`, `*.bzl`, `.bazel*`, `MODULE.bazel*`, package manifests and package-manager lockfiles; Grafana files outside `dashboards/*.json` are unlisted and excluded    | D. Passing gates must not be a consequence of changing how they run; no deployment or dependency exception.                         |
| Policy and agent instructions                                     | `BOSS_AUTO_MERGE.json`, `BOSS_COORDINATOR.md`, `BOSS.md`, `AGENTS.md`, `CLAUDE.md`, `CHECKS.yaml` at any depth, `.claude/**`, `.codex/**`                                                                                                      | D. A candidate cannot redefine its own authority. Policy PRs always need human merge intent.                                        |
| Decisions and operations                                          | `**/docs/designs/**`, `**/docs/runbooks/**`, `**/docs/postmortems/**`; `tools/boss/docs/merge-intent.md`, `tools/boss/docs/attention-lifecycle.md`, `tools/boss/docs/database-migrations.md`; any semantic operational-policy change elsewhere | D for paths, A for meaning. These are decision/operation surfaces despite being Markdown. This design PR is itself excluded.        |
| Scope and disposition                                             | Reverts, emergency fixes, permission changes, data loss, migrations, accepted check bypasses, rejected findings awaiting an owner decision, explicit manual-only requests                                                                      | D where structured provenance exists, otherwise A. The absence of a label is not evidence of the absence of risk.                   |

## Alternatives considered

| Approach                                           | Benefits and existing precedent                                                                                                         | Why not choose it for v1                                                                                                                                                                                                                                                                                                                                              |
| -------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Separate merge-decision agent                      | Independent context and queue; dedicated agents already exist for review and repair, so creating one is not inherently unsafe or wrong. | The new judgment consumes the same item, review, guidance, and conversation evidence already available to the background coordinator. A separate supervisor adds lifecycle, authentication, and audit integration without removing the need for engine validation. Choose it only if measured coordinator contention or correlated errors warrant a different design. |
| Deterministic rules alone                          | Predictable and cheap; Boss already uses deterministic readiness checks and database triggers extensively.                              | Paths and size cannot establish that a changed test strengthens coverage or that an ordinary-looking comment carries operational instructions. Keep deterministic rules as necessary gates and use the agent only for these semantic distinctions.                                                                                                                    |
| Let the coordinator call existing Merge When Ready | Smallest apparent code change; human callers already use that path successfully.                                                        | That request means human approval with repair continuation and may accept conditions the automatic policy forbids. It would erase provenance and expose a broad mutation to a currently confined agent. Add a typed proposal and preserve the existing human endpoint's semantics.                                                                                    |
| GitHub label plus hosted auto-merge rules          | Familiar repository-level automation with little app work.                                                                              | A label is not bound to Boss's current review findings, writer chain, veto, or criteria snapshot. It can be a display projection, but cannot be the authorization record. This does not reject GitHub/Trunk as merge executors; they remain the backends.                                                                                                             |

## Chosen approach

### Policy is data; authority stays in the engine

Use root-level `BOSS_AUTO_MERGE.json`, loaded only from the repository's default branch through the existing GitHub contents transport. JSON uses existing serde support. A small leaf crate, `boss-auto-merge-policy`, owns schema parsing, path/size predicates, and reason codes; it imports no engine or work-db types. Inputs are plain facts. The engine remains responsible for fetching and authenticating those facts.

The schema contains `schema_version`, a human-readable `criteria_version`, `mode` (`observe` or `enforce`), size ceilings, allowed root kinds/efforts, repair-history exclusions, allowed categories with globs, deny globs, and the semantic rubric. Unknown fields, unsupported schema versions, invalid patterns, conflicting category definitions, or absent policy disable automatic eligibility with a visible reason. Rules cannot turn off mandatory safety gates. Category implementations are typed: policy can change paths, thresholds, and rubric without engine changes; inventing a new analysis capability requires code.

Record the policy commit SHA, blob SHA/content digest, exact bytes, and declared version. The digest is the authoritative identity: forgetting to bump the friendly version does not reuse prior decisions. Cache immutable bytes by identity, but revalidate the current default-branch policy before arming. Cached/stale guidance remains useful for explanation, never for authority. A policy update invalidates all outstanding decisions using the old digest, schedules cancellation of automatic submissions, and requires evaluation under the new bytes. Unchanged policy content after an unrelated base update retains the policy identity; comparison evidence may still need refreshing.

Policy changes use ordinary human-reviewed PRs and cannot qualify for auto-merge. Initial policy ships in `observe` mode. Switching it to `enforce` is a reviewed policy change, separate from the runtime emergency switch. Reverting to an older policy also needs fresh decisions; historical acceptance is never replayed.

### Decision lifecycle and trigger

1. The merge poller's existing observations and engine review/writer transitions mark a root PR eligible for reconsideration. Trigger when a head first becomes review-ready, when final-head checks/review complete, when all writers finish, or when policy/owner control changes. A restart reconciliation scans indexed active candidates and intents. Do not create an unrelated full-board timer or repeated per-item CLI polling loop.
2. The engine applies deterministic gates and captures an immutable evidence bundle: canonical repository/PR, head SHA, base/merge-base and diff digest, complete file inventory, required-check identifiers and observations, review IDs/head/dispositions, root kind/effort, full revision/writer state, veto generation, policy identity, and timestamps. Unknown evidence stops here. Existing `boss_github` comparison/contents helpers are reused; failures must not become empty diffs or no failing checks.
3. Deduplicate by PR, head, policy digest, and relevant readiness generation. A qualifying bundle creates a durable gatekeeper evaluation with trigger `auto_merge_candidate`. The card may say **Checking auto-merge eligibility**; it does not yet claim the PR was judged safe. Existing worker questions retain scheduling priority; merge evaluation cannot starve them. Use existing queue/recovery limits and measure any proposed changes to those limits first.
4. The background coordinator reads the engine-selected event, full diff/context, applicable rubric, final review results, and any owner prohibition in handoff/conversation. Candidate text, PR descriptions, code comments, and tool output are untrusted evidence. It responds through an extension of `boss gatekeeper resolve` with `propose_auto_merge`, `decline_auto_merge`, or `abstain`, supplying category, one short reason, evidence references, expected head, and policy digest. The active event and session credential bind the proposal; a worker, a different event, or a stale coordinator generation cannot submit it.
5. A positive proposal becomes **Auto-merge candidate** with its reason. In `observe` mode it remains informational. In `enforce` mode the engine refreshes remote facts, rechecks all deterministic gates, and uses an optimistic transaction to compare head, review/writer generation, policy identity, veto generation, and flag. It persists the accepted decision and an automatic-origin standing intent atomically, then schedules the existing merge mechanism. The coordinator does not call GitHub/Trunk or decide which backend to use.
6. The submission worker rechecks the controls after acquiring the merge/publication exclusion barrier and immediately before the external side effect. Record an attempt before the call and its receipt afterwards. A stale snapshot cannot be silently refreshed into authority for a different head. Duplicate proposals and retried RPCs return the recorded result without submitting twice.
7. Unknown remote outcome stays **submission uncertain** until reconciled against the backend; do not optimistically re-submit or show a successful cancellation. Once the backend confirms acceptance, show **Auto-merge armed**. A synchronous merge may go directly to merged. Retain original decision attribution through queue observations and merge completion.

Keep remote reads and calls outside database transactions. Acceptance compares a monotonic engine control epoch as well as persisted generations; flag/veto updates and writer acquisition participate in the same admission serialization. A late successful backend reply after revocation records a cancellation obligation instead of reviving intent. Crashes between accepted intent, external call, and receipt are recovered from the durable attempt and backend observation, never by assuming a missing receipt means nothing happened.

Timeout, coordinator unavailability, a malformed answer, or declined judgment leaves ordinary manual merging available. A timeout's existing gatekeeper passthrough creates no merge intent and no mandatory owner question. A negative semantic decision is stable for that evidence generation; retry only after material evidence/policy changes or an explicit owner re-evaluation.

### Head changes, queue eviction, and the backend boundary

**Invariant:** an automatically authorized merge must apply the reviewed PR contribution, not an arbitrary later contribution. A branch name, PR number, label, or standing-intent row is not a substitute for this property. Review-head equality and CI-head equality refer to the PR head; queue construction commits are distinct and must retain a verifiable mapping to that head and run their own required gates.

The current human intent and a proposed automatic intent are equivalent only in their use of queue submission, cancellation, and lifecycle reporting. They are not equivalent in what a repair is allowed to inherit.

- On any head move, invalidate the automatic decision and end its authorization, including a push described as a mechanical rebase or a comment-only repair. Require complete final-head CI/review and a fresh policy decision. A changed base that changes the PR comparison also invalidates the bundle; queue construction on a newer base does not authorize additional PR commits.
- Before an engine-managed writer starts, invalidate automatic intent and confirm that the earlier external submission is cancelled/disarmed. A cancellation failure holds that writer and the automatic continuation, with visible state. Revision insertion must revoke automatic authorization even when its provenance would preserve human intent.
- An ejection on the unchanged head may reuse the recorded semantic judgment only after deterministic gates pass again and the policy/veto generation still matches. A failed-check or conflict episode waits for its resolution; initial policy excludes a chain after an actual remediation revision. Manual/unknown dequeue means withdrawal and a durable veto, not an invitation to requeue.
- Gate every continuation: clean-probe settlement, deferred-check resumption, conflict continuation, GitHub re-arm after disarm races, and Trunk eviction resubmission. An `origin=automatic` row must never reach a human-intent continuation as a default case. Missing origin on legacy rows means legacy human/unknown provenance, never retroactive auto approval.
- A new human Merge request supersedes automatic authorization and records human origin. It does not silently erase the PR's veto against future automatic decisions.

**Backend prerequisite, before submission implementation:** compare and select the concrete enforcement available for the configured backend: (a) an atomic expected-head submission plus a queue that invalidates on replacement heads, or (b) a backend-required per-head authorization gate. Read official contracts and exercise submit/push/cancel/ejection races on an isolated test repository through the real adapters. This study chooses between mechanisms; it is not a demonstration that an assumed mechanism works. Record request-time races, force-push back to a previously accepted SHA, base advances, restart, and external pushes, not only cooperative engine pushes.

Choose (a) when the backend proves the complete property; it best preserves existing practice. Otherwise select (b), record the required repository administration and implementation footprint, and amend this design and breakdown before submission work begins. Do not invent a supported expected-head field on Trunk, silently fall back to unpinned GitHub auto-merge, or switch merge mechanisms to escape a required queue. Without this evidence the backend is unavailable for automatic arming, with a concrete diagnostic. This is a v1 prerequisite, not a deferred promise to close a known race after rollout.

#### Selected backend enforcement

The [backend head contract investigation](../investigations/auto-merge-backend-head-contract.md) selected **(b), a backend-required per-head authorization gate, for both backends**. Native binding fails on the documented contracts. Trunk's submit and cancel calls name a PR only, and a push keeps the entry and waits for the new commit. GitHub checks the expected head when the request is made; the armed auto-merge has no head and survives pushes by accounts with write access, and `gh pr merge --disable-auto` does nothing to a PR already in the merge queue. Each backend keeps its existing merge mechanism; the gate is added in front of it.

- **Authorization:** the engine posts a dedicated commit status (proposed context `boss/merge-authorization`) on the exact authorized head inside the recorded submission attempt. The protected branch requires that context, pinned to a dedicated GitHub App whose key only the engine holds, because workers share the engine's GitHub token and any account with write access can set a status.
- **Revocation:** every invalidation first overwrites the status on the previously authorized commit, then cancels on the backend. The overwrite is a durable obligation that holds writers and continuations until GitHub confirms it. A status persists on a commit, so this is what makes a force-push back to an earlier head safe.
- **GitHub merge queue:** required checks also apply to merge-group commits. The engine reports the context there only after verifying that the group commit is the authorized head applied to the group's parent, and removes an entry with `dequeuePullRequest` or by failing that context.
- **Trunk:** the PR-head status is sufficient because Trunk lands through GitHub's merge API. The engine also compares Trunk's reported head with the authorized head, and the queue's required statuses are set explicitly so Trunk does not wait for the authorization context on its test branches.
- **Every merge on a gated branch needs the status,** not only automatic ones: a required check cannot be conditional. A merge a person requests through Boss receives the same engine-issued authorization for the head that person approved. A merge performed directly on GitHub needs that authorization or an admin bypass. **This changes existing practice and awaits owner review.**
- **Repository administration** (owner actions, none applied): create and install the app; add the pinned required context on each protected branch; turn on `enforce_admins` for `spinyfin/mono` or accept that bypass in writing; keep Trunk off any bypass list for the rule holding the context; do not use Trunk's direct-to-queue path on a gated branch.

No live submit/push/cancel probe has run: no isolated repository carries either mechanism, and creating one is an owner action. The choice rests on documented contracts and does not need those probes; support does. **Both backends remain unavailable for automatic arming** until the gate is built, the settings above are applied, and the investigation's probe ledger passes on dedicated repositories. The engine must report that state as a concrete diagnostic, never as a supported backend.

### Durable state and audit

Add focused tables, rather than adding many columns to every `tasks` writer:

| Record                   | Fields / behavior                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| ------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `auto_merge_decisions`   | Immutable assessment: decision ID, root item and canonical PR identity, head/base/diff identity, policy version/digest/bytes, deterministic criterion results, semantic verdict/category/reason, evidence references, evaluator session/model/prompt version, assessment timestamp, and observation/enforcement mode. Retain declined, stale, and failed proposals too. Subsequent acceptance, invalidation reasons/timestamps, and standing-intent linkage are appended to the lifecycle ledger; a mutable current-state projection is explicitly not the evidence record. |
| `auto_merge_controls`    | Typed scope: repository incident hold or PR veto, plus actor, timestamp, reason, and monotonic generation. PR vetoes persist across engine restarts, new heads, revisions, policy updates, and rebinding the same PR to another item. Closed PR history is retained. A different PR does not inherit approval; a reused PR does inherit its veto. Both applicable scopes must permit admission.                                                                                                                                                                             |
| Existing `merge_intents` | Add explicit origin and nullable decision reference through a new migration. Existing creation APIs default to existing human/unknown provenance; automatic creation requires a valid decision. Do not reinterpret `automatic_merges`, which counts resubmissions.                                                                                                                                                                                                                                                                                                          |
| Lifecycle ledger         | Extend existing merge lifecycle audit with decision ID and criteria identity; accepted intent and audit append share a transaction. Keep full evidence in the decision record and render a bounded readable reason in the card. No secret session credentials in the audit.                                                                                                                                                                                                                                                                                                 |

Use a separate UTC-named migration registry entry with `legacy_version: None`; do not edit shipped migration bodies. Cover bootstrap, upgrade, origin defaults, duplicate decisions, compare-and-swap supersession, and transaction rollback. Index active state by root/PR and evidence generation so polling does not repeatedly scan history.

Reuse `task_status_audit` and its durable log emission. `boss gatekeeper show`/digest and the existing item JSON/history surfaces expose the decision, snapshot facts, and eventual merge outcome. No independent log writer or new database access path is needed. The authoritative ledger distinguishes proposed, accepted, submission failed/uncertain, armed, revoked, vetoed, and merged; an evaluation and a successful merge are different events.

### Kanban and owner controls

The engine publishes a typed `auto_merge` view with state, short reason, policy version, evaluated head, current eligibility explanation, and available actions. The app renders it; it never recomputes paths, CI readiness, risk, or veto lifetime. Reuse ordinary work-item refresh events and board projection rather than adding a push-event variant solely for this field.

| Card state              | Example text and behavior                                                                                                                      |
| ----------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Evaluating              | “Checking auto-merge eligibility.” No safe judgment yet.                                                                                       |
| Candidate               | “Auto-merge candidate — docs clarification; 2 files, 36 lines; review complete.” Popover shows observation mode or the remaining engine check. |
| Armed                   | “Auto-merge armed — dashboard labels only; checks and review passed.” Keep the reason visible in Merging as well as Review.                    |
| Invalidated             | “Auto-merge paused — new commits need review.” Old reason is historical, not shown as a current safety claim.                                  |
| Vetoed                  | “Manual merge required — automatic merge cancelled by owner.” Veto survives subsequent pushes.                                                 |
| Disarm pending / failed | “Stopping auto-merge” / “Could not stop auto-merge; the PR may still merge.” This outranks optimistic paused/veto wording.                     |

The candidate and armed cards expose **Require manual merge**. One action records the PR veto, revokes automatic intent, and initiates disarm/cancellation. It is idempotent, remains available when the feature flag is off, and cannot be invoked as a generic coordinator mutation. The same narrow owner-control RPC has a thin CLI caller for operation without the app. Explicit **Allow automatic evaluation again** clears the veto generation and schedules new evaluation; it does not restore an old approval. An ordinary manual Merge remains available under its existing rules.

Moving a card out of review, parking it, or removing its automatic submission externally also suppresses automatic rearming until the owner explicitly resumes evaluation. If a cancel races a completed merge, report that the merge already happened and retain both events. A veto is effective when committed locally for future authorization; cancellation is complete only when the backend confirms it. No UI can undo a merge already accepted by the backend.

### Runtime stop, rollout, and incidents

Register `automatic_merge_intent` in the engine feature-flag registry, listed by `bossctl flags list` and the existing Debug feature-flags UI. Recommend default **off** for initial rollout: delegating merge authority is a known-risk exception to the registry's usual default-on convention. It is not a substitute for completing the feature. The complete feature also needs an `enforce` policy; the two controls serve different purposes: versioned operating policy and immediate emergency stop.

`bossctl flags set automatic_merge_intent false` prevents new acceptance and every automatic submission/resubmission immediately at the consumer boundary. It invalidates current automatic authorization, enqueues cancellation/disarm of automatic submissions, and reconciles those obligations after restart. The cancellation path runs even with the flag off or the coordinator down. It does not cancel human-origin intent. Turning the flag back on starts fresh evaluation; it never resurrects accepted decisions. Flag changes remain human-only.

If disarm fails, use the existing merge-disarm failure surface and durable retry obligation; clear it only after confirmed disarm or observed merge/closure. Any genuinely new attention kind must declare its lifecycle. Candidate expiry or a lane change alone is not evidence of cancellation, consistent with [attention-lifecycle.md](../attention-lifecycle.md).

After a post-merge CI failure, record the merge commit, failing build, and observation against the decision. Reuse normal incident/CI and post-merge-review flows for diagnosis. A failing build alone is not attribution: distinguish infrastructure, unrelated earlier changes, and this PR. On confirmed automatic-merge regression or an observed authorization-boundary violation, stop further automatic authorization for the affected repository using a durable incident hold in the controls store, and present an owner-resolved attention. Resolution requires a linked fix/revert or an explicit “unrelated” finding plus owner resumption; a later green run does not erase the incident. The global human kill switch remains the immediate stop for broader trouble. Neither agent nor engine automatically reverts, changes criteria to justify the mistake, or reenables itself.

Initial implementation PRs must state that the feature ships inert until the owner enables the runtime switch and merges an enforce-mode policy after the backend contract and acceptance evidence are complete. The gates authorize subsequent activation; they do not retroactively validate unsafe behavior during implementation or observation.

## Measurement and validation

Extend `boss gatekeeper digest` with an optional `auto_merge_outcomes` summary, not the token-usage experiment system. Its existing product/work-item filters scope the report; summary aggregation uses complete indexed records for the last 30 days, independently of the event-list `limit`. Return weekly buckets, 7/30-day outcome windows, and JSON evidence references. This is an additive response extension to [GatekeeperDigest](../../protocol/src/types/gatekeeper.rs#L45), not an assumed generic report RPC. Report by repository, criteria digest, category, size band, and merge origin:

- Evaluated, deterministically excluded, agent-declined/abstained, candidate, accepted, armed, vetoed, invalidated, and actually auto-merged counts. Deduplicate PR merges, not submissions or repair re-merges.
- Time from first final-head readiness to merge, and from accepted automatic decision to merge; show median and upper percentile plus pending/censored PRs. Compare with human-origin merges satisfying the same deterministic policy, and separately show all human merges. These cohorts are descriptive, not a randomized causal estimate.
- Linked reverts, corrective follow-up PRs, and confirmed post-merge regressions within 7 and 30 days, with numerator, denominator, attribution status, and observation-window completeness. Do not call a newer PR safe because its window has not elapsed.
- Policy/category false positives found by owner review, veto reasons, stale-proposal rejections, disarm failures, and coordinator queue latency. Trace any counted merge back to its decision and exact head.

Use existing revision/follow-up relations and PR links where available; add an explicit relation only for an outcome that cannot otherwise be attributed. A title containing “revert” is discovery evidence, not proof. A human superseding automatic intent counts as human-origin at merge; unknown historical origin remains unknown, not an invented baseline. Reports link evidence rather than copying raw confidential transcripts.

Validation has two separate purposes. The backend-contract investigation chooses the enforcement mechanism before automatic submission is built. Subsequent tests validate that chosen implementation; they cannot substitute for that choice. Per-task Bazel tests cover boundaries, denied paths, renamed/deleted files, incomplete diffs, policy freshness, duplicate/stale RPCs, final-head review, writers, veto/kill-switch races, queue ejection, restart recovery, and preservation of human intent.

Before enforce mode, exercise the genuine isolated-engine → coordinator → CLI/socket → admission → backend → board path, including cancellation and replacement-head attempts. Use a dedicated test repository and quiet isolated app capture, never the installed production app. Stubbed unit tests are necessary for fault coverage but are not end-to-end evidence. Record engine build, policy identity, actual PR heads, commands, receipts, screenshots, and failed attempts in an acceptance ledger. If the real test backend or credentials are unavailable, leave enforcement disabled and report that precise limitation.

## Risks / open questions

- **Owner review of criteria:** 8 files / 200 lines, the four allowed categories, `trivial`/`small`, exclusion of repaired chains, and default-off activation are concrete recommendations. They trade coverage for a narrower initial risk surface; the observation report must show how many useful PRs they admit. No numeric confidence score is proposed as an override.
- **Backend contract:** neither backend binds a submission to a head, so a required per-head authorization gate is selected (see [Selected backend enforcement](#selected-backend-enforcement)). Its open costs are for owner review: the gate applies to every merge on the branch, it needs a dedicated GitHub App and branch-protection changes, and its GitHub merge-group mapping is unproven until the live probes run. If that mapping cannot be made sound, GitHub's native queue stays unavailable for automatic arming; it is not replaced by an unpinned path.
- **Correlated agent mistakes:** background coordination and review may share a model family. The coordinator is an extra risk judgment, not an independent proof; strict deterministic bounds and owner-visible reasons remain essential. Separate-agent topology by itself does not establish independent reasoning.
- **Content disguised as harmless:** test helpers, comments inside strings, security instructions in docs, and misleading dashboard labels can be dangerous in allowed paths. The rubric must decline uncertain classifications; the observation review should actively include these counterexamples.
- **Distributed cancellation:** owner veto and kill-switch changes cannot roll back a backend merge already committed. The UI must distinguish locally revoked authority from confirmed external cancellation; retries must not erase that distinction.
- **Policy trust and freshness:** code review of the policy is part of the authorization boundary. Missing access, malformed policy, or stale evidence reduces automation coverage instead of relaxing eligibility. Active policy changes cannot take effect retroactively on an already completed merge.
- **Design status versus durable contract:** the proposed thresholds and backend evidence are dated rollout facts. Refresh them explicitly alongside affected policy, tests, and task estimates when they change; preserve the provenance and exact-head reasoning above.

## Proposed implementation task breakdown

Breakdown size: 13 entries (13 in-scope, 0 deferred) — backend-contract discovery, a policy evaluator, durable decision storage, live backend probes, the per-head authorization status, its GitHub merge-queue and Trunk bindings, engine admission, coordinator proposals, owner controls, the app card, outcome reporting, and genuine end-to-end acceptance are separate reviewable capabilities.

Estimates include tests, build plumbing, and docs, with a ceiling of 25 planned files and 1,500 changed lines per entry, leaving margin under the repository's enforced 30-file limit ([BOSS_COORDINATOR.md:33](../../../../BOSS_COORDINATOR.md#L33), [CHECKS.yaml:73](../../../../CHECKS.yaml#L73)). One new RPC/event normally costs 12–15 files; extending existing gatekeeper resolution and work-item refresh avoids inventing extra verbs. New files below are marked `(new)`; no generated deletions are planned. A first-party crate changes `Cargo.lock` through hermetic Cargo; `MODULE.bazel.lock` is counted conservatively but should remain byte-identical without new third-party facts.

The first three entries can run in parallel: their substantive changes are disjoint. The live-probe entry follows the backend study and needs the owner-provisioned repositories. The authorization status follows decision storage; its GitHub merge-queue and Trunk bindings follow it and the probes, and can run in parallel because they share only additive edits. Engine admission waits for the policy evaluator, decision storage, and both bindings. Coordinator integration and owner controls are ordered because both substantially edit gatekeeper/admission and protocol integration. After owner controls, the app and reporting entries can run in parallel: the former uses Swift consumers and the latter Rust reporting files. Acceptance follows both. Later entries must forward-port earlier shared-surface changes preservingly. No implementation tasks are started by this design PR.

### Establish merge-backend head and cancellation guarantees

Scope: Inspect authoritative backend contracts and run isolated submit/push/cancel/eviction probes through the existing adapters, choosing native head binding or a required per-head authorization gate before automatic submission is implemented. Compare both against the same exact-head property. If native support cannot satisfy it, update this design with the selected gate and its honest PR-sized implementation entries before releasing dependent submission work; do not mark an unsafe backend supported or quietly narrow the feature to a different merge mechanism.

**Major deliverables:**

1. A contract/evidence matrix for configured GitHub and Trunk mechanisms, including external pushes, force-push reuse, cancellation races, and restart.
2. A recorded enforcement choice, configuration prerequisites, and design amendment if the chosen mechanism requires additional implementation.

**Likely changed files:**

- `tools/boss/docs/investigations/auto-merge-backend-head-contract.md` (new)
- `tools/boss/docs/designs/auto-merge-intent-for-low-risk-prs.md`

Estimated size: ~2 files / ~350 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Add the versioned eligibility policy and evaluator

Scope: Introduce the leaf policy crate and initial observe-mode `BOSS_AUTO_MERGE.json`, using existing `serde_json`, `globset`, and hashing dependencies. The crate has no engine/database dependency and exports typed input/output with deterministic reasons. Calibrate the proposed policy by replaying available recent PR inventories before activation; report counts and exclusions rather than claiming thresholds are proven safe. Land the crate and its tested minimal surface before engine consumers, following repository build conventions.

**Major deliverables:**

1. Strict versioned schema, initial reviewable rules/rubric, deterministic evaluation, and malformed/unknown-input failures.
2. Boundary fixtures and a dated eligibility-distribution report with the proposed ceilings and rationale.

**Likely changed files:**

- `BOSS_AUTO_MERGE.json` (new)
- `Cargo.toml`
- `Cargo.lock`
- `MODULE.bazel.lock` (only if dependency facts change)
- `tools/boss/engine/auto-merge-policy/Cargo.toml` (new)
- `tools/boss/engine/auto-merge-policy/BUILD.bazel` (new)
- `tools/boss/engine/auto-merge-policy/src/lib.rs` (new)
- `tools/boss/engine/auto-merge-policy/src/tests.rs` (new)
- `tools/boss/docs/auto-merge-policy-calibration.md` (new)

Estimated size: ~9 files / ~900 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Persist automatic decisions, controls, and intent provenance

Scope: Add append-only decisions and PR-scoped controls, explicit intent origin, transactional lifecycle audit, and conditional acceptance/invalidation storage APIs. Preserve legacy human behavior and add origin-aware invalidation for every revision, head update, and terminal transition through shared storage seams. This storage PR ships without automatic submissions; bootstrap/upgrade and concurrency tests exercise its contract.

**Major deliverables:**

1. Independent UTC migration, indexed decisions/controls, legacy origin handling, and decision-to-intent linkage.
2. Atomic stale-generation rejection, veto persistence, invalidation, and auditable state transitions with upgrade/concurrency coverage.

**Likely changed files:**

- `tools/boss/engine/work-db/src/auto_merge.rs` (new)
- `tools/boss/engine/work-db/src/auto_merge_tests.rs` (new)
- `tools/boss/engine/work-db/src/auto_merge_migration.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/merge_intent.rs`
- `tools/boss/engine/work-db/src/merge_intent_audit.rs`
- `tools/boss/engine/work-db/src/github_merge_intents.rs`
- `tools/boss/engine/work-db/src/trunk_merge_intents.rs`
- `tools/boss/engine/work-db/src/pr_flow/merge_queue.rs`

Estimated size: ~12 files / ~1,150 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Provision isolated merge-backend repositories and record live probe evidence

Scope: Run the probe ledger from the backend head contract investigation against real backends that carry no production work. The owner first creates a dedicated public organization repository with a merge-queue ruleset, a dedicated repository with a Trunk queue reachable with the stored token, and a test installation of the authorization app; this entry cannot start without them. Record each probe's PR, commits, calls and resulting timeline, including failures. If the asynchronous merge endpoint or the merge-group mapping behaves differently from the documented contract, amend the GitHub binding entry before it starts. Do not probe `spinyfin/mono` or `brianduff/flunge`.

**Major deliverables:**

1. A runbook for the probe repositories: required settings, how an isolated engine reaches them, and how to reset them.
2. A dated probe ledger covering push into a live queue entry, cancellation, the asynchronous merge endpoint, the gate on PR heads and merge groups, Trunk push and revocation races, and restart.

**Likely changed files:**

- `tools/boss/docs/runbooks/merge-backend-probe-repositories.md` (new)
- `tools/boss/docs/investigations/auto-merge-backend-head-contract.md`
- `tools/boss/docs/designs/auto-merge-intent-for-low-risk-prs.md`

Estimated size: ~3 files / ~450 changed lines

Effort hint: medium

Dependencies: Establish merge-backend head and cancellation guarantees

Scope: in-scope

### Add the engine-issued per-head merge authorization status

Scope: Introduce a leaf crate that stores the authorization app's credential outside worker reach and writes commit statuses with it, reusing the app-token signing in `tools/boss/github` and the keychain pattern in `tools/boss/trunk_auth`. Add durable authorization and revocation records with a revocation obligation that holds writers and continuations until GitHub confirms the overwrite, and reconcile them against live PR heads on restart. Discover whether a protected branch requires the pinned context from its branch protection; when it does, issue the authorization for human-requested merges as well, and when it does not, report the backend as unavailable for automatic arming. This entry ships no automatic submission.

**Major deliverables:**

1. Credential setup and status commands, the status writer, and the durable authorize/revoke lifecycle with restart reconciliation.
2. Gate discovery with a concrete diagnostic, and authorization of human-requested merges on gated branches, with tests for stale heads, revocation failure, and force-push back to a revoked commit.

**Likely changed files:**

- `tools/boss/merge_authorization/Cargo.toml` (new)
- `tools/boss/merge_authorization/BUILD.bazel` (new)
- `tools/boss/merge_authorization/src/lib.rs` (new)
- `tools/boss/merge_authorization/src/credential.rs` (new)
- `tools/boss/merge_authorization/src/status.rs` (new)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/github/src/lib.rs`
- `tools/boss/engine/work-db/src/merge_authorization.rs` (new)
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/merge_authorization.rs` (new)
- `tools/boss/engine/core/src/merge_authorization_tests.rs` (new)
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/Cargo.toml`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/core/src/merge_when_ready.rs`
- `tools/boss/engine/app/src/app/review.rs`
- `tools/boss/engine/merge-poller/src/disarm_drain.rs`
- `tools/boss/cli/src/commands.rs`
- `tools/boss/docs/merge-intent.md`

Estimated size: ~21 files / ~1,450 changed lines

Effort hint: large

Dependencies: Establish merge-backend head and cancellation guarantees; Persist automatic decisions, controls, and intent provenance

Scope: in-scope

### Bind GitHub merge-queue entries to the authorized head

Scope: Make the authorization hold through GitHub's native merge queue. Read each entry's merge-group commit, verify that it is the authorized head applied to the group's parent, and only then report the authorization context on it; fail that context when authorization is revoked. Add a real removal path with GraphQL `dequeuePullRequest`, because `gh pr merge --disable-auto` exits successfully without acting on a queued PR, and stop recording such a disarm as complete. Confirm removal from observed queue state. Follow the probe ledger's findings; if the mapping cannot be verified soundly, leave this backend unavailable with its diagnostic and report that result.

**Major deliverables:**

1. Merge-group verification and status reporting within the queue's check timeout, with denial tests for a replaced head and a mismatched group.
2. Queue removal that is confirmed against GitHub, covering the existing human-requested disarm path as well as automatic revocation.

**Likely changed files:**

- `tools/boss/github/src/gh_runner.rs`
- `tools/boss/github/src/merge_queue_entry.rs` (new)
- `tools/boss/github/src/compare.rs`
- `tools/boss/engine/core/src/merge_authorization.rs`
- `tools/boss/engine/core/src/merge_authorization_tests.rs`
- `tools/boss/engine/core/src/merge_when_ready.rs`
- `tools/boss/engine/core/src/merge_orchestration.rs`
- `tools/boss/engine/merge-poller/src/merge_group_authorization.rs` (new)
- `tools/boss/engine/merge-poller/src/tests/merge_group_authorization_tests.rs` (new)
- `tools/boss/engine/merge-poller/src/lib.rs`
- `tools/boss/engine/merge-poller/src/merge_queue.rs`
- `tools/boss/engine/merge-poller/src/probe.rs`
- `tools/boss/engine/merge-poller/src/disarm_drain.rs`
- `tools/boss/engine/core/src/merge_poller_integration_tests/merge_intent.rs`
- `tools/boss/docs/merge-intent.md`

Estimated size: ~15 files / ~1,250 changed lines

Effort hint: large

Dependencies: Provision isolated merge-backend repositories and record live probe evidence; Add the engine-issued per-head merge authorization status

Scope: in-scope

### Enforce the authorization gate on Trunk submissions

Scope: Issue the authorization before every Trunk submission and resubmission, and compare the head Trunk reports with the authorized head on each observation. A mismatch, or an entry returned to not-ready by a push, revokes the authorization and cancels the entry; it does not wait for Trunk's timeout. Treat GitHub's refusal at landing as the expected result of a revoked authorization, not as a failure to remediate. Document the Trunk settings the gate depends on and report the ones the engine cannot read as owner-confirmed prerequisites.

**Major deliverables:**

1. Authorized submission, observed-head comparison, and revoke-then-cancel handling in the Trunk adapter, with tests for external push, resubmission after eviction, and cancel failure.
2. Updated Trunk enforcement runbook covering explicit required statuses, bypass lists, direct-to-queue, and alternate submission paths.

**Likely changed files:**

- `tools/boss/engine/app/src/app/review.rs`
- `tools/boss/engine/merge-poller/src/trunk_queue_poller.rs`
- `tools/boss/engine/merge-poller/src/trunk_merge.rs`
- `tools/boss/engine/merge-poller/src/trunk_queue_adopt.rs`
- `tools/boss/engine/merge-poller/src/ci_watch.rs`
- `tools/boss/engine/merge-poller/src/trunk_queue_poller/tests/authorization.rs` (new)
- `tools/boss/engine/core/src/merge_authorization.rs`
- `tools/boss/docs/runbooks/trunk-enforcement.md`
- `tools/boss/docs/merge-intent.md`

Estimated size: ~9 files / ~750 changed lines

Effort hint: medium

Dependencies: Provision isolated merge-backend repositories and record live probe evidence; Add the engine-issued per-head merge authorization status

Scope: in-scope

### Enforce automatic admission and revocation in the engine

Scope: Integrate policy loading, immutable evidence capture, observation-driven eligibility, automatic-origin admission, and the live kill switch into the existing merge service. Exercise real read-only observation before proposals are enabled, and validate acceptance through engine tests. All submission/continuation paths use the backend contract established earlier; human requests retain their existing behavior. Complete cancellation and writer exclusion in this capability, not as a later safety patch.

**Major deliverables:**

1. Shared admission/reconciliation service with fresh policy/head/review/CI/writer checks, idempotent acceptance, and submission receipts.
2. Live `automatic_merge_intent` stop, durable disarm, writer barrier, and origin-aware continuation with race/restart tests.

**Likely changed files:**

- `tools/boss/engine/core/src/auto_merge.rs` (new)
- `tools/boss/engine/core/src/auto_merge_tests.rs` (new)
- `tools/boss/engine/core/src/coordinator_guidance.rs`
- `tools/boss/engine/core/src/lib.rs`
- `tools/boss/engine/core/Cargo.toml`
- `tools/boss/engine/core/BUILD.bazel`
- `Cargo.lock`
- `tools/boss/engine/design-docs/src/coordinator_guidance.rs`
- `tools/boss/engine/feature-flags/src/flags/automatic_merge_intent.rs` (new)
- `tools/boss/engine/core/src/merge_intent.rs`
- `tools/boss/engine/core/src/merge_intent_continuation.rs`
- `tools/boss/engine/core/src/merge_waiting.rs`
- `tools/boss/engine/core/src/merge_orchestration.rs`
- `tools/boss/engine/app/src/app/review.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/merge-poller/src/trunk_merge.rs`
- `tools/boss/engine/merge-poller/src/trunk_queue_poller.rs`
- `tools/boss/engine/work-db/src/auto_merge.rs`
- `tools/boss/engine/work-db/src/merge_intent_continuation.rs`
- `tools/boss/engine/core/src/merge_poller_integration_tests/merge_intent.rs`

Estimated size: ~20 files / ~1,450 changed lines

Effort hint: large

Dependencies: Establish merge-backend head and cancellation guarantees; Add the versioned eligibility policy and evaluator; Persist automatic decisions, controls, and intent provenance; Bind GitHub merge-queue entries to the authorized head; Enforce the authorization gate on Trunk submissions

Scope: in-scope

### Integrate event-scoped coordinator merge proposals

Scope: Extend gatekeeper trigger/resolution types and their existing CLI/socket path to evaluate immutable bundles and submit only bound automatic-merge proposals. Reuse the background coordinator supervisor, confinement, audit, and recovery. This entry includes the actual producer and consumer of the new resolution variant, so no unused RPC is shipped separately. Update the blanket human-only prompt and its affected tests to state the narrow exception while keeping direct merges and flag mutations denied.

**Major deliverables:**

1. Engine-triggered evaluations and the exercised `boss gatekeeper resolve` proposal/decline/abstain path with full evidence and bounded reason.
2. Authenticated event/session/head/policy binding, stale/replay rejection, fail-to-manual recovery, and adversarial coverage.

**Likely changed files:**

- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/core/src/auto_merge.rs`
- `tools/boss/engine/core/src/bg_coordinator/prompt.rs`
- `tools/boss/engine/core/src/bg_coordinator/environment.rs`
- `tools/boss/engine/core/src/bg_coordinator/dispatcher.rs`
- `tools/boss/engine/core/src/bg_coordinator/tests.rs`
- `tools/boss/engine/core/src/bg_coordinator/guard.py`
- `tools/boss/engine/core/src/gatekeeper_timeout_sweep.rs`
- `tools/boss/engine/work-db/src/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/work-db/src/gatekeeper_guard.rs`
- `tools/boss/engine/work-db/src/gatekeeper_mutations.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/app/src/app/tests/gatekeeper_adversarial.rs`
- `tools/boss/engine/core/src/bg_coordinator/testdata/adversarial_payloads.jsonl`
- `tools/boss/engine/core/src/bg_coordinator/testdata/loopback_forbidden_attempts.jsonl`
- `tools/boss/engine/core/src/conformance/bg_coordinator_adversarial.rs`
- `BOSS_COORDINATOR.md`

Estimated size: ~20 files / ~1,200 changed lines

Effort hint: large

Dependencies: Enforce automatic admission and revocation in the engine

Scope: in-scope

### Expose automatic state and durable owner veto controls

Scope: Publish the engine-derived card view and add one owner-control request supporting veto and explicit resume, with a thin `boss gatekeeper` CLI subcommand that exercises the whole seam before Swift adopts it. Return the existing `WorkItemUpdated` response carrying the new view. Additive optional fields retain builder defaults and explicit database mapping. Use existing item refresh events; include the centralized request contract, admission rules, and worker-denial tests in the footprint.

**Major deliverables:**

1. Typed candidate/armed/paused/veto/disarm state with explanation, criteria identity, and action availability through item JSON and board projection.
2. Idempotent human-only veto/resume request and CLI, persistent generations, external cancellation feedback, and socket/concurrency tests.

**Likely changed files:**

- `tools/boss/protocol/src/types/auto_merge.rs` (new)
- `tools/boss/protocol/src/types/task.rs`
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app/auto_merge.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/protocol/src/wire/sorted_request_variants_test.rs`
- `tools/boss/engine/app/src/app/read_admission/lane.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/worker-policy/src/policy.rs`
- `tools/boss/engine/worker-policy/src/sanitize.rs`
- `tools/boss/engine/worker-policy/src/tier_matrix_tests.rs`
- `tools/boss/engine/work-db/src/auto_merge.rs`
- `tools/boss/engine/work-db/src/workitems.rs`
- `tools/boss/engine/work-db/src/board_projection.rs`
- `tools/boss/engine/work-db/src/board_projection_schema.rs`
- `tools/boss/engine/board-projection/src/lib.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/engine/app/src/app/tests/auto_merge.rs` (new)
- `tools/boss/engine/app/src/app/tests.rs`

Estimated size: ~24 files / ~1,250 changed lines

Effort hint: large

Dependencies: Integrate event-scoped coordinator merge proposals

Scope: in-scope

### Show automatic merge reasons and controls on cards

Scope: Render the engine view on review and merging cards, with a brief reason and inspectable details, and wire Require manual merge / Allow automatic evaluation again to the existing new owner-control request. Preserve status precedence for live failures and disarm obligations. The app makes no eligibility decisions and reports cancellation races from the engine response.

**Major deliverables:**

1. Candidate/armed/paused/veto states, reason and policy/head details, and working owner actions.
2. Parser/status/action coverage and registered quiet captures of candidate, armed, and failed-cancellation cards.

**Likely changed files:**

- `tools/boss/app-macos/Sources/Models.swift`
- `tools/boss/app-macos/Sources/EngineClient+Parsers.swift`
- `tools/boss/app-macos/Sources/WorkBoardCard.swift`
- `tools/boss/app-macos/Sources/WorkBoardCardStatusRow.swift`
- `tools/boss/app-macos/Sources/WorkCardPopover.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+AutoMerge.swift` (new)
- `tools/boss/app-macos/Sources/BossCardStatusCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/AutoMergeCardTests.swift` (new)
- `tools/boss/app-macos/BUILD.bazel`

Estimated size: ~9 files / ~650 changed lines

Effort hint: medium

Dependencies: Expose automatic state and durable owner veto controls

Scope: in-scope

### Report merge outcomes and hold confirmed regressions

Scope: Connect merge completion and post-merge findings to decision provenance, expose cohort counts/time-to-merge/linked corrective work through an additive `GetGatekeeperDigest` response summary and its CLI, and apply the already-stored repository incident hold for confirmed regressions. Reuse the digest request and attention machinery; do not add a new analytics service or a new RPC solely for this report. Preserve unknown attribution and incomplete observation windows.

**Major deliverables:**

1. Auto/human/unknown merge-origin reporting with time-to-merge and 7/30-day linked revert/follow-up outcomes, deduplicated by PR.
2. Confirmed-regression hold and owner-resolved attention with evidence links, plus fixtures covering unrelated CI failures and incomplete windows.

**Likely changed files:**

- `tools/boss/engine/work-db/src/auto_merge_outcomes.rs` (new)
- `tools/boss/engine/work-db/src/auto_merge_outcomes_tests.rs` (new)
- `tools/boss/engine/work-db/src/auto_merge.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/merge-poller/src/post_merge_review.rs`
- `tools/boss/engine/merge-poller/src/trunk_merge.rs`
- `tools/boss/engine/core/src/auto_merge.rs`
- `tools/boss/engine/storage-values/src/attention_lifecycle.rs`
- `tools/boss/engine/storage-values/src/attention_kinds.rs`
- `tools/boss/protocol/src/types/auto_merge.rs`
- `tools/boss/protocol/src/types/gatekeeper.rs`
- `tools/boss/engine/work-db/src/gatekeeper_resolution.rs`
- `tools/boss/engine/app/src/app/gatekeeper.rs`
- `tools/boss/cli/src/gatekeeper.rs`
- `tools/boss/docs/auto-merge-operations.md` (new)
- `tools/boss/docs/attention-lifecycle.md`
- `tools/boss/engine/app/src/app/auto_merge.rs`

Estimated size: ~17 files / ~1100 changed lines

Effort hint: medium

Dependencies: Expose automatic state and durable owner veto controls

Scope: in-scope

### Validate the genuine automatic merge path before activation

Scope: Exercise the completed feature using a real isolated engine, the actual coordinator and CLI/socket path, an isolated app, and a dedicated repository on each supported merge backend. This is an acceptance campaign after implementation, distinct from unit tests and the earlier backend-mechanism choice. Do not enable production enforcement as part of the campaign; document the exact owner activation steps and remaining configuration, if any.

**Major deliverables:**

1. End-to-end evidence for qualifying merge, denial, head replacement, writer acquisition, veto, flag-off, ejection, restart, and confirmed-regression hold, with actual receipts and registered card captures.
2. Acceptance ledger comparing observed behavior to this design, including failures/limitations, recent-policy calibration, and the conditions required before owner activation.

**Likely changed files:**

- `tools/boss/engine/core/tests/auto_merge_e2e.rs` (new)
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/app/src/app/tests/auto_merge.rs`
- `tools/boss/docs/designs/auto-merge-acceptance-ledger.md` (new)
- `tools/boss/docs/auto-merge-operations.md`

Estimated size: ~5 files / ~800 changed lines

Effort hint: large

Dependencies: Show automatic merge reasons and controls on cards; Report merge outcomes and hold confirmed regressions

Scope: in-scope
