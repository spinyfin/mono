# Kiro workers: persistent sessions with enforced permissions and measured accounting

- Date: 2026-12-02 (local); trials completed 2026-12-03 UTC.
- Status: **not qualified; dependent implementation stopped**; no implementation or allocation change.
- Baseline: repository parent `22da8f18`; local `kiro-cli 3.8.1`.
- Related design: [Antigravity driver](antigravity-driver-fourth-driver-google-gemini-cli.md).

The central bet is that Kiro's persistent V3 terminal session can meet Boss's lifecycle and authorization contracts without replacing Boss's pane architecture. Credit reporting is observed, but token and cache accounting parity is not yet established; this design does not equate those properties.

## Verdict

Use a `kiro` driver following Antigravity's isolated per-run environment, guarded initial prompt, hook adapters and durable transcript pattern. Qualify the actual terminal and usage surfaces before implementing that driver. Ship at **0% traffic**, retain existing allocations, and refuse production eligibility until the qualification and end-to-end acceptance requirements below pass. Approval of this design does not certify that Kiro already meets the project's accounting goal.

## Qualification amendment — 2026-12-03

The [qualification report](../investigations/kiro-driver-qualification.md) and [hook, terminal and accounting follow-up](../investigations/kiro-hook-and-accounting-followup.md) supersede the discovery-only evidence below. CLI 3.8.1 / KAS 0.66.145 is an evidence baseline, **not** a production-qualified version. Failure of an outer PreToolUse hook permits an otherwise trusted read; explicit denial and supervised child failures do block. Native ask plus PermissionRequest is a candidate requiring configuration integrity and bounded handling of unanswered approval prompts. Exact provider input/output/cache counters remain unavailable; input-padding credit slopes cannot satisfy token-experiment parity.

All seven dependent implementation scopes remain stopped with automatic dispatch disabled, as recorded at qualification. Merging the investigation does not resume them or enable traffic. Their [revised entry conditions](../investigations/kiro-driver-qualification.md#revised-implementation-entry-conditions) now govern the decomposition below:

- Launcher and host admission require isolated authentication, qualified terminal controls, and failure-safe mediation of every supported capability on named hosts.
- Progress and transcripts require terminal-created records, generation-safe normal/cancelled boundaries, explicit resume, and replay/containment evidence.
- Credit persistence requires main/auxiliary provenance and deduplication; usage experiments remain ineligible without exact provider token/cache categories.
- Model registration keeps the production-qualified version set empty and all existing allocations unchanged; genuine Boss acceptance follows successful qualification and implementation.

Positive qualification and a reviewed design amendment are required before dependent implementation resumes. Production traffic additionally requires completed end-to-end acceptance and enablement by the repo owner. No alternate transport or relaxed accounting requirement is selected by this amendment.

## Goals

- Dispatch Kiro workers in leased cube workspaces on local Mac and remote worker hosts, with the existing execution ownership, recovery and teardown lifecycle.
- Apply the same Boss policy decisions to Kiro tool calls, with no unattended approval dialogue and no approval widening from CLI defaults.
- Support initial briefs, follow-ups, probes, interruption, explicit-session resume, live activity and `bossctl agents transcript`.
- Attribute observed usage and costs to the correct execution and compare experiment treatment and control within Kiro, preserving missing-data semantics.
- Expose Kiro models and supported reasoning choices without changing the owner's driver traffic policy.

## Non-goals

Changing existing driver behavior or traffic shares; replacing cube with Kiro cloud sandboxes; adding Crew orchestration; implementing direct AWS inference; enabling arbitrary MCP servers, Powers, workflows or delegated agents. No new cross-driver experiment comparison or automatic credential acquisition. These are exclusions, not deferred implementation tasks.

## Evidence and method

The initial trial validates CLI discovery, a headless turn and explicit resume. It is not a comparison of terminal versus ACP architectures and is not an end-to-end Boss acceptance test. The separate qualification task below validates the proposed terminal approach; a failure requires a visible design amendment before dependent implementation, not an automatic switch to another transport.

### Repository wiring inspected

Paths below are relative to `tools/boss/`.

| Driver      | Existing integration and relevance                                                                                                                                                                                                                                                                                                                |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Claude      | `engine/driver/src/claude.rs`: persistent pane, rendered settings, lifecycle hooks, model menu and native transcript access. Declares awaiting-input and command-outcome capabilities.                                                                                                                                                            |
| Codex       | `engine/driver/src/codex.rs` and `codex/progress.rs`: persistent TUI, scoped configuration, deny-only interception and rollout JSONL. Rich progress explicitly does not guarantee command exit-status fidelity or a human-wait signal.                                                                                                            |
| Grok        | `engine/driver/src/grok.rs`, `grok/hooks.rs`, `grok/permissions.rs`: interactive pane, adapted hooks and per-run transcript observation. Interrupt recovery is separate because interruption can skip Stop. Approval notifications can occur without a human wait.                                                                                |
| Antigravity | `engine/driver/src/agy.rs`, `agy/home.rs`, `agy/permissions.rs`, `agy/pane_command.rs`, `agy/transcript.rs`: latest driver template; per-run HOME, settings/hook attestation before the brief, native transcript normalization, isolated parent-session correlation. Its permission relay tests exercise the real shared initial-prompt launcher. |

`engine/driver/src/registry.rs` rejects built-in `StdoutJsonl` ingress and `OneTurnPerProcess`: production does not wire the former and no longer distinguishes expected one-turn exits from worker death. These are recorded architectural decisions, not inferred preferences. `hook_settings.rs` composes run/lease/socket identity into `boss-event`; reuse that forwarder and the existing guards rather than a second event bus or policy evaluator.

`engine/core/src/run_cost.rs` tails durable transcripts; `run_cost/native.rs` already folds Grok and Antigravity usage with deduplication and optional categories. `engine/usage-report/`, `protocol/src/types/usage_report.rs` and [token experiments](../token-experiments.md) are the consumers. Remote workers currently record no experiment arms; adding Kiro must not silently change that policy.

Follow [worker liveness](../worker-liveness-contract.md), [prompt delivery](../worker-prompt-delivery.md) and [run teardown](../run-process-teardown.md). A balanced tool call or quiet pane is not a completed turn; an idle composer is not evidence of waiting on a person.

### Local trial results

Commands ran against the installed executable, in this leased workspace, without granting tools or asking Kiro to edit files. Account identifiers are deliberately omitted. All commands below exited 0.

| Command                                                                                                                                                          | Observed result                                                                                                                                                                       |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `kiro-cli --version`                                                                                                                                             | `kiro-cli 3.8.1`; resolved at `~/.local/bin/kiro-cli`.                                                                                                                                |
| `kiro-cli whoami`                                                                                                                                                | Existing Google login reported. This alone does not prove credentials remain usable; the subsequent inference did.                                                                    |
| `kiro-cli chat --help`                                                                                                                                           | Supports explicit V3, `--resume-id`, `--effort`, `--trust-tools`, `--no-interactive` and `--output-format stream-json`. Headless defaults differ from interactive defaults.           |
| `kiro-cli acp --help`                                                                                                                                            | Persistent ACP command exists, although absent from top-level help. Model/effort/trust flags are V2-only; V3 must use session configuration.                                          |
| `kiro-cli chat --list-models --format json`                                                                                                                      | Returned 24 entries, default `auto`, model identifiers, context windows and credit multipliers.                                                                                       |
| `kiro-cli chat --v3 --no-interactive --trust-tools= --output-format stream-json 'Reply with exactly KIRO_BOSS_TRIAL_OK. Do not call tools or change any files.'` | Returned the marker, session identity, correlated `turn_start`, `turn_completion`, `turn_end`, and 0.04802387064676617 credits. Stream declared ACP protocol version 1 and engine V3. |
| Same flags plus `--resume-id <returned-session-id>` and a prompt asking for the previous marker                                                                  | Same session, different turn identity; returned `KIRO_BOSS_TRIAL_OK`, `runFinished.status=success`, `stopReason=end_turn`, 0.02709518076285241 credits.                               |
| `kiro-cli chat --v3 --resume-id <returned-session-id> --no-interactive --trust-tools= '/usage'`                                                                  | Model replied that `/usage` was a client command; no usage table. Exit 0 therefore does not prove a slash command was handled.                                                        |

The stream contained context percentages and context-component token estimates, but no provider input/output/cache-read accounting fields. A context estimate is not a billed-token count. The resumed turn's raw stream was inspected for its metadata and final result. The first run also reported that the local sandbox was disabled. No claim of OS isolation follows from `--trust-tools=`.

No terminal keystroke, permission-denial, expired-login, remote-host or concurrent-session trial was run. This worker session prohibits interactive stdin-driven sessions, and this deliverable excludes prototype code. Those limitations are material: the headless result cannot prove persistent-pane prompt delivery, Stop hooks, interrupt behavior or terminal transcript parity. No private Kiro database was read or reverse-engineered.

### Current upstream sources

Read on the date above; command observations take precedence where the installed version differs.

- [Installation](https://kiro.dev/docs/getting-started/installation/): Mac/Linux distribution and update paths, including the install script and Homebrew migration.
- [Authentication](https://kiro.dev/docs/getting-started/authentication/): browser login, remote device flow, and subscription/admin restrictions on API keys for automation.
- [Headless mode](https://kiro.dev/docs/cli/headless/): explicit harness selection, noninteractive trust behavior and hook support. Its advertised `/usage` behavior was not reproduced by the invocation above.
- [Hook triggers](https://kiro.dev/docs/hooks/types/) and [actions](https://kiro.dev/docs/hooks/actions/): lifecycle hooks, tool interception, and V3 PermissionRequest behavior.
- [ACP](https://kiro.dev/docs/cli/acp/): persistent JSON-RPC sessions; V3 configuration differs from V2 flags.
- [Models](https://kiro.dev/docs/models/) and [effort](https://kiro.dev/docs/models/effort/): model-dependent reasoning controls.
- [License](https://kiro.dev/license/) and [billing](https://kiro.dev/docs/billing/): applicable AWS agreements and credit billing. The license page still references a removed dashboard command, so it is not a reliable CLI operating guide.

## Alternatives considered

1. **One headless process per turn.** The trial proves this can answer and resume a session and gives a useful machine-readable stream. It is rejected for the worker transport because Boss explicitly rejects this lifetime; enabling it would require rebuilding exit classification and recovery across the runner. The historical Codex one-shot design was reversed for this reason. Headless invocations remain appropriate for qualification, not worker lifecycle equivalence.
2. **Persistent ACP client hosted by Boss.** This is a credible alternative with structured prompts, cancellation and permission requests. It is not rejected as inherently unsafe: existing Grok code already consumes ACP-shaped usage. However, consuming records is not owning a persistent bidirectional client. Kiro ACP would require a new client/controller, pane presentation and controls, permission routing, reconnect handling and production ingress wiring. The proposed terminal route reuses those existing Boss facilities. If terminal qualification fails, compare ACP's measured coverage and implementation cost in an amended design; do not quietly introduce a controller behind the driver.
3. **Native trust-all with no Boss interception.** Rejected because it grants tool execution without the command/path/publication guards. Existing drivers sometimes use permissive native settings, but retain separate mandatory Boss interception. The relevant invariant is that every side-effecting call gets the policy decision, not the spelling of the CLI permission flag.

## Chosen approach

### Qualification and admission

Target explicit V3 on an exactly qualified CLI version; 3.8.1 is the discovery baseline, not yet a production-qualified release. Qualification must capture genuine CLI records and terminal behavior on Mac and the intended remote OS. Establish native transcript locations/schema, auth isolation, hook precedence and failure behavior, interrupt and resume semantics, and usage provenance. It must run before the launcher implementation, so its gate has authority over that implementation.

Until qualification succeeds, no production `kiro` capability declaration is justified. Later PRs may exercise an unregistered driver in fixtures and an isolated real engine, but cannot route normal work to it. A failed mandatory property updates this document and downstream task scopes together. In particular, if no reliable input/output/cache-read source exists, full token-experiment parity remains blocked; reporting credits does not satisfy that requirement.

### Install, authentication and versioning

Hosts install Kiro using the upstream Mac or Linux distribution, outside execution startup. Boss resolves an absolute executable, records its version and identity in runtime state, and checks an exact qualified-version allowlist. Do not run `kiro-cli update` or download a latest binary in dispatch. Qualify upgrade behavior and disable automatic updates using a verified supported setting before admission; a binary that changes fails the next launch check.

Use the shared scoped-home/environment provisioning patterns, with private per-run configuration, session state and transcript storage. Do not share mutable session databases between runs. Qualification must establish the supported credential location and refresh behavior before selecting the minimum credential material to provision; never copy a whole personal HOME or log credentials. The local social login trial proves account access, not portable per-run auth isolation.

For a local host, the owner signs in using `kiro-cli login`. A remote worker host uses its own supported device login; external identity-provider device flow has documented restrictions. API keys are documented for headless automation and are not assumed to authenticate the persistent TUI. Do not distribute the Mac's login store to remote hosts.

Preflight distinguishes binary missing, unsupported version, login missing/expired, quota exhausted and network failure. `whoami` is a cheap identity hint; perform an authenticated admission check and classify launch failures as well. An auth failure produces the existing host/driver actionable failure with the host name and login remedy, never a browser launched inside an unattended pane or an endless retry. Keep working sessions' credentials and reauthentication policy separate from workspace retention.

### Session lifecycle and controls

The pane launches `kiro-cli chat --v3` with the qualified model and effort, from the cube workspace, through `initial_prompt.rs`/`initial_prompt.py`. The launcher holds the private brief until the CLI is ready **and** the installed authorization chain is attested. Use a private run profile; configuration from the checkout must not remove guards or enable unmediated tools. Do not pass the work brief as initial argv before readiness/trust is established.

Bind the first authenticated parent session to the Boss run and lease. Store that mapping in driver runtime state. Correlate all progress, permission and transcript records to it; child sessions cannot end the parent's turn. Use hook callbacks through `boss-event`, with native transcript observation where necessary, rather than declaring unconnected stdout ingress. The discovery stream's ACP envelope is evidence about headless output only; terminal capture must establish its own schema.

| Operation       | Required behavior                                                                                                                                                                                                                                   |
| --------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Initial prompt  | One delivery, confirmed by parent prompt/turn evidence; failed readiness never exposes the brief.                                                                                                                                                   |
| Follow-up/probe | Existing pane prompt transport at a confirmed turn boundary. Queue mid-turn input unless qualification proves safe delivery; interrupting probes first complete the interrupt plan.                                                                 |
| Turn end        | Parent Stop plus qualified correlation, or equivalent native terminal record. Deduplicate hooks/transcript replay by session and turn. Never infer completion from output silence or a process exit.                                                |
| Interrupt       | Measure the actual keystroke and bounded retry/settle policy. Supply both `interrupt()` and `interrupt_plan()` consistently. If Stop is absent on cancel, use a measured recovery observer as Grok/Antigravity do. No guessed Ctrl-C/Escape timing. |
| Resume          | Persist explicit session ID and isolated state, then use `--resume-id`; never choose the newest session by cwd. Re-establish guards, model/effort and observation before the next prompt.                                                           |
| Teardown        | Stop prompt delivery, drain final records, terminate the owned pane/process through existing teardown, retain forensic transcripts, and clean only the run-owned mutable state. Resume failure must not silently create an empty conversation.      |

Lifecycle equality means execution ownership, correct turn boundaries and control outcomes, not identical hook names. Run IDs and generation/turn correlation must survive engine restart so delayed Stop or replay cannot settle a newer turn.

### Permissions and relay

Reuse `PermissionInput`, `PermissionArtifacts`, `host-execution/src/worker/permissions.rs`, shared path/publication guards and the guarded PTY admission relay. Translate Kiro calls to that policy boundary in `kiro/hooks.rs`; do not duplicate the policy in Kiro-specific string allowlists.

The invariant is that every potentially mutating operation is authorized against its effective operands before it executes, including file tools, shell, nested execution and MCP. Unknown tool IDs or uninspectable execution paths are denied. Disable unsupported delegation/tool surfaces in the private profile; qualification must prove they cannot escape the parent guard. Keep reviewer and other restricted kinds deny-by-default with the same allowed operations as today; standard workers receive ordinary Boss policy, not an unrestricted CLI grant.

Use PreToolUse for mandatory guards and PermissionRequest to answer remaining native approvals from the same decision. Never return an `ask` result in an unattended worker. Kiro documents that PermissionRequest errors or invalid output can fall through to a prompt, and protected/admin prompts cannot be answered by that hook. Therefore the adapter returns an explicit deny on evaluation errors; independently, the launcher/pane monitor treats any unresolved approval as a run failure and stops it. A hook timeout or disappearance must not be handled by enabling trust-all.

Upstream describes input rewriting, but v1 only needs a measured deny path: unsupported rewrites become deny-with-corrected-command guidance, following Codex's precedent. Establish that native allow rules cannot bypass mandatory PreToolUse and that workspace hooks cannot override a denial. Attest and recheck policy after initialization; fail closed before the first work prompt when hook discovery, trust or settings differ. Approval failure must be bounded and visible, not misreported as a human-waiting worker.

### Models, reasoning and selection

Keep a driver-qualified model catalogue: a Claude model reached through Kiro is still driver `kiro`, with Kiro billing and lifecycle. The observed catalogue includes Claude 5.5/5/4.x variants, GPT-5.6 Sol/Terra/Luna, Grok 4.7, Amazon Ergo, Kimi K3, DeepSeek, MiniMax, GLM and Qwen, plus `auto`. This is a dated discovery result, not permission to enable every model.

Proposed v1 menu: qualified Claude Sonnet 5.5 for ordinary work and Opus 5.5 for high-reasoning/review roles, subject to availability and entitlement. Map Boss effort `trivial/small/medium/large/max` to `low/medium/high/xhigh/max` for those models. The trial's model metadata advertised all five levels. Resolve existing reasoning modes through the driver's model menu and supported effort set; never invent a separate reasoning flag. Reject a user-requested unsupported combination rather than silently lowering it. Verify the resolved model and effort after resume, where initial flags may not override saved configuration.

Do not select Kiro `auto` for experiments: an unobserved intra-session model switch would confound attribution. Boss auto-model selection may choose among qualified Kiro models only after the owner allocates Kiro traffic. Register the driver's allocation entry with zero weight, preserve saved shares, and test both fresh and existing settings. Installation, qualification, explicit model availability and traffic allocation are distinct decisions; no migration changes other drivers' weights.

### Telemetry and cost

Extend the current incremental capture path, using qualified native transcript records, not model statements or terminal screenshots. Preserve raw provenance, version, session and turn identifiers. The trial emitted the same turn's credits through `turn_completion`, `metadata` and cumulative `session_usage`; these are overlapping representations, not three charges. Fold by session/turn and replay identity, and treat cumulative totals as replacements, including after resume.

Provider input, output, cache-read and cache-write categories remain independently optional. Do not substitute context percentages, tokenization estimates or zero for missing usage. The qualification task must find and document a supported exact token/cache source and its inclusion rules. If it cannot, mark usage unavailable and keep Kiro out of token experiments and production acceptance until the goal is explicitly revised or upstream supplies that evidence.

Record measured credits separately from USD. Never apply Anthropic/OpenAI API pricing to Kiro credits just because the model names match. Extend storage with a nullable provider-credit amount and provenance; use a unique UTC migration ID with `legacy_version: None`, leaving existing rows unknown. An optional USD estimate requires a recorded effective credit rate and valuation basis; subscription allowance, overage and actual invoice spend are different quantities. With no verified rate, show credits and unknown USD.

The report path must carry `driver=kiro`, resolved model, run/turn identity, experiment arms, usage completeness and credit units through persistence and presentation. Treatment/control comparisons filter to Kiro and compatible model/effort/version cohorts, retain existing family-arm assignment, and disclose excluded incomplete runs. A credit-based comparison must be labeled credits, never token savings. Do not enroll remote executions contrary to existing experiment policy.

### Transcripts, status and hung-worker detection

Implement `TranscriptSessionNormalizer` and a contained per-run transcript path using `transcript_store.rs`. Preserve user/assistant messages, tool arguments/results, errors and usage; redact credentials. Session files exist (explicit resume was observed), but their terminal format and location remain a qualification output, not an assumed stable SQLite schema. No runtime dependency on scraping private databases.

The same normalized parent-session events feed live activity and semantic progress checkpoints. Tool start/end events update tool state; parent turn end alone closes the turn. Preserve open background work and handle reconnect replay/rotation/partial lines without duplicate activity or cost. Native heartbeat output must not reset the semantic-progress clock. Existing hung-worker policy sees current evidence and can probe/reap; do not add a Kiro-specific silence timer.

`bossctl agents transcript`, retained transcripts after teardown and remote transcript retrieval must all resolve the same execution. Do not declare AwaitingInputSignal or CommandOutcomeObservation merely because Kiro offers hooks; require a measured signal with those semantics. Approval prompts indicate a launch/policy defect, not normal waiting for a person.

### Licensing and rollout

Kiro's license identifies the CLI as AWS Content under the AWS Customer Agreement (or the applicable written agreement) and AWS Intellectual Property License. Upstream documents headless CI and automation, so there is evidence of supported automated use; that is not a conclusion that every subscription, shared credential arrangement or model is permitted. The host owner must use an entitled account under the applicable organization policy. Do not redistribute the executable or pool personal credentials as part of this driver. Confirm the account's automation/model terms and content-collection setting during host qualification.

The feature ships inert: zero Kiro traffic and no changes to existing shares. Only the repo owner enables allocation after acceptance. Both local and remote supported hosts must pass admission; a remote host that lacks the required binary/login/capabilities fails explicitly. The final acceptance run uses a real isolated Boss engine, actual cube workspace, actual Kiro and normal event/transcript/cost consumers. Synthetic fixtures alone cannot establish the integration.

## Risks / open questions

- **Accounting is the largest unresolved feasibility issue.** Credits were observed; exact provider tokens/cache reads were not. The project cannot claim full parity while this remains unresolved. Qualification may conclude that upstream work or a revised goal is necessary.
- **Persistent terminal evidence is incomplete.** Headless resume is not proof of TUI hooks, transcript access, mid-turn input or cancellation. The first task is a hard predecessor, not a late acceptance gate excusing speculative implementation.
- **Configuration and authentication isolation need measurement.** A global signed-in account and a private run HOME may interact with macOS credential storage or Linux refresh locks. Do not assume the Antigravity credential strategy transfers unchanged.
- **Hook failure can prompt.** Qualification must cover missing/malformed/timed-out hooks, native policy precedence, protected paths and hostile workspace configuration. No traffic is allowed on a partial permission mapping.
- **Version drift is visible.** The `/usage` mismatch and V2-only ACP flags show why documentation and local help need versioned fixtures. Unknown upgrades fail admission until requalified.
- **No separate human policy decision is requested by this draft.** The recommendation is to retain the stated parity requirement and resolve feasibility before implementation. If the study disproves it, amend this design for review rather than quietly relaxing the requirement or inventing missing usage.

## Proposed implementation task breakdown

Breakdown size: 8 entries (8 in-scope, 0 deferred) — qualification gates a guarded launcher, then lifecycle and transcript integration, with separate credit storage and reporting seams followed by model registration and genuine end-to-end acceptance.

All estimates include tests and build plumbing, stay below 25 files/1,500 lines per PR, and leave margin under the repository's enforced 30-file limit. Lifecycle and credit storage can run in parallel after the launcher because they touch distinct files. Transcript integration follows lifecycle because both touch the driver entry point; reporting follows transcript and credit storage. Later shared-file edits must forward-port earlier changes without replacing them wholesale. No implementation starts until the design is approved.

### Qualify Kiro terminal, permissions and usage contracts

Validate the selected persistent-terminal approach on the actual Mac and remote host CLI, before implementation. Capture versioned evidence for auth isolation, hook precedence/failure, prompt/Stop/interrupt/resume, terminal transcripts and exact token/cache provenance. If a mandatory property fails, publish a design amendment and stop dependent tasks; this task does not implement an alternative transport.

Major deliverables:

1. Reproducible trial matrix with commands, versions, redacted records and observed versus unsupported properties.
2. Qualified launch/configuration and accounting contracts, or an explicit feasibility verdict updating the design and downstream scopes.

Likely changed files:

- `tools/boss/docs/investigations/kiro-driver-qualification.md` (new)
- `tools/boss/docs/investigations/kiro-driver-artifacts/*` (~6 new evidence files)
- `tools/boss/docs/designs/add-kiro-kiro-cli-as-a-worker-driver.md`

Estimated size: ~8 files / ~900 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Implement guarded Kiro launch and host admission

Add the driver entry point with private environment provisioning, version/auth checks, qualified native settings, mandatory tool interception and shared initial-prompt relay. Keep it unregistered for production until later capabilities pass; exercise the real entry point through driver fixtures and isolated launch tests, so this is an exercised vertical launch capability rather than an unused abstraction.

Major deliverables:

1. Isolated local/remote environment, pinned-version preflight, actionable auth errors and retained runtime identity.
2. Permission adapter and prompt admission that deny unsupported calls and fail on missing guards or unresolved approvals.
3. Bazel tests covering allowed/denied operands, restricted worker kinds, malicious config and startup failure before brief delivery.

Likely changed files:

- `tools/boss/engine/driver/src/kiro.rs` (new)
- `tools/boss/engine/driver/src/kiro/{environment,home,permissions,hooks,pane_command,classify_error,tests}.rs` (~7 new files)
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/initial_prompt.rs`
- `tools/boss/engine/driver/src/initial_prompt.py`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/host-execution/src/worker/permissions.rs`
- `tools/boss/engine/host-execution/src/worker/tests/permissions_tests.rs`

Estimated size: ~14 files / ~1400 changed lines

Effort hint: large

Dependencies: Qualify Kiro terminal, permissions and usage contracts

Scope: in-scope

### Integrate Kiro turn progress and control verbs

Implement qualified parent-session hook normalization, prompt/probe delivery, interrupt recovery and teardown through the existing driver contracts. Carry turn correlation through normal engine consumers without introducing another liveness reducer or changing other drivers.

Major deliverables:

1. Parent-correlated progress and exactly-once turn boundaries, including replay and late events.
2. Measured probe, interrupt, explicit resume and teardown behavior with failure classification.
3. Fixture and isolated-engine tests for cancellation, restart, child events and pending work.

Likely changed files:

- `tools/boss/engine/driver/src/kiro.rs`
- `tools/boss/engine/driver/src/kiro/{progress,turn_boundary,turn_end_recovery,progress_tests,control_tests}.rs` (~5 new files)
- `tools/boss/engine/driver/src/kiro/hooks.rs`
- `tools/boss/engine/driver/src/kiro/home.rs`
- `tools/boss/engine/driver/src/kiro/testdata/*.jsonl` (~3 new files)
- `tools/boss/engine/driver/BUILD.bazel`

Estimated size: ~12 files / ~1200 changed lines

Effort hint: large

Dependencies: Implement guarded Kiro launch and host admission

Scope: in-scope

### Integrate durable Kiro transcripts

Normalize the qualified native terminal transcript into existing transcript consumers, retaining execution identity and usage records across resume and teardown. Exercise `bossctl agents transcript` and remote transcript transport through their existing interfaces; no new RPC verb is needed.

Major deliverables:

1. Contained durable transcript resolution and normalization for text, tools, errors and accounting evidence.
2. Replay, truncation, redaction, retention and remote retrieval coverage using real captured records.

Likely changed files:

- `tools/boss/engine/driver/src/kiro.rs`
- `tools/boss/engine/driver/src/kiro/{transcript,transcript_tests}.rs` (~2 new files)
- `tools/boss/engine/driver/src/kiro/home.rs`
- `tools/boss/engine/driver/src/kiro/testdata/transcript.jsonl` (new)
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/core/src/conformance/native_transcript.rs`
- `tools/boss/engine/core/src/remote_transcript.rs`

Estimated size: ~8 files / ~750 changed lines

Effort hint: medium

Dependencies: Integrate Kiro turn progress and control verbs

Scope: in-scope

### Persist provider credits with explicit provenance

Extend run-cost storage to retain nullable native credits and their source separately from token categories and USD. This is the storage capability used by the next task; migration and persistence round-trip tests exercise it independently. Preserve existing records and define idempotent replacement semantics.

Major deliverables:

1. Credit/provenance storage values, independent UTC migration and bootstrap/upgrade support.
2. Persistence round-trip and replay tests proving unknown values remain unknown and existing drivers' data is unchanged.

Likely changed files:

- `tools/boss/engine/storage-values/src/lib.rs`
- `tools/boss/engine/storage-values/src/tests.rs`
- `tools/boss/engine/work-db/src/schema_kiro_credits.rs` (new)
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_migration_tests.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/run_rows.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/engine/work-db/src/tests/run_context_shape_tests.rs`
- `tools/boss/engine/work-db/BUILD.bazel`

Estimated size: ~11 files / ~700 changed lines

Effort hint: medium

Dependencies: Implement guarded Kiro launch and host admission

Scope: in-scope

### Capture and report Kiro usage and experiment completeness

Feed the qualified transcript accounting into incremental cost capture and expose credits, token availability and valuation provenance through existing reports. Include the thin protocol/CLI/app consumers in this PR so a stored credit cannot be displayed as dollars or zero tokens. Reuse existing experiment dimensions and exclusions.

Major deliverables:

1. Deduplicated turn/cumulative usage capture, optional token/cache fields and correct credit versus USD units.
2. Report consumers showing missing data and Kiro-only experiment cohorts; no fabricated token savings.
3. Captured-fixture tests for resume/replay, partial categories, mixed models and experiment filtering.

Likely changed files:

- `tools/boss/engine/core/src/run_cost.rs`
- `tools/boss/engine/core/src/run_cost/{native,native_tests}.rs` (~2 files)
- `tools/boss/engine/core/src/cost_report.rs`
- `tools/boss/engine/core/src/cost_pricing.rs`
- `tools/boss/engine/usage-report/src/{record,rows,fold,tests,series_experiment_tests}.rs` (~5 files)
- `tools/boss/protocol/src/types/usage_report.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostFormatter.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentComparison.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageCostFormatterTests.swift`
- `tools/boss/cli/tests/kiro_cost.rs` (new)
- `tools/boss/engine/core/src/run_cost/testdata/kiro.jsonl` (new)
- `tools/boss/docs/run-token-usage.md`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~21 files / ~1400 changed lines

Effort hint: large

Dependencies: Integrate durable Kiro transcripts; Persist provider credits with explicit provenance

Scope: in-scope

### Register qualified Kiro models with zero allocation

Register the complete driver's measured capabilities and model/effort resolution, adding Kiro to existing driver selection surfaces with zero allocation. Preserve all existing shares on fresh configuration, upgrades and explicit settings edits; unsupported host/model combinations fail admission.

Major deliverables:

1. Driver registration and qualified model/reasoning menu with explicit selection validation.
2. Zero-default allocation and selection/reporting labels without changing any existing weights.
3. Operator setup/auth/version documentation and selection tests proving zero-share exclusion.

Likely changed files:

- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/src/kiro.rs`
- `tools/boss/engine/driver/src/kiro/{model_menu,model_menu_tests}.rs` (~2 new files)
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/protocol/src/types/driver_split.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/traffic_split_tests.rs`
- `tools/boss/engine/app/src/app/tests/driver_traffic_split.rs`
- `tools/boss/bossctl/src/traffic_split.rs`
- `tools/boss/app-macos/Sources/DriverTrafficSplit.swift`
- `tools/boss/app-macos/Tests/BossTests/DriverTrafficSplitTests.swift`
- `tools/boss/app-macos/Sources/Settings/DriverQuotaSection.swift`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~15 files / ~1000 changed lines

Effort hint: medium

Dependencies: Capture and report Kiro usage and experiment completeness

Scope: in-scope

### Verify Kiro through the genuine Boss execution path

Run the completed integration in an isolated Boss engine with actual Kiro on Mac and a remote worker host. Exercise dispatch, guarded prompts, actual allowed/denied tools, probes, interrupts, resume after engine restart, transcript retrieval, costs and teardown. This gate blocks owner enablement, not implementation already governed by the earlier qualification gate.

Major deliverables:

1. Real end-to-end evidence and regression fixtures covering every goal, including auth expiry and permission relay failure without unattended prompts.
2. Acceptance ledger reconciling observed tokens/credits with reports and demonstrating unchanged zero allocation; any missing mandatory property remains a failed acceptance item.

Likely changed files:

- `tools/boss/engine/core/src/conformance/kiro_goldens.rs` (new)
- `tools/boss/engine/core/src/conformance/mod.rs`
- `tools/boss/engine/core/BUILD.bazel`
- `tools/boss/engine/driver/src/kiro/testdata/acceptance-*.jsonl` (~3 new files)
- `tools/boss/docs/designs/kiro-driver-acceptance-ledger.md` (new)
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~8 files / ~800 changed lines

Effort hint: large

Dependencies: Register qualified Kiro models with zero allocation

Scope: in-scope
