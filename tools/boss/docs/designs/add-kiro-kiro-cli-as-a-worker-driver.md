# Kiro workers: persistent sessions with enforced permissions and measured accounting

- Date: 2026-12-02 (local); trials completed 2026-12-03 UTC; verdict amended 2026-12-03; model menu qualified 2026-12-07.
- Status: **conditionally qualified** for a local Mac, on the terms in the [qualification amendment](#qualification-amendment--2026-12-03) and the [model and effort qualification](#model-and-effort-qualification--2026-12-07). This document changes no traffic allocation.
- Baseline: repository parent `22da8f18`; local `kiro-cli 3.8.1`.
- Related design: [Antigravity driver](antigravity-driver-fourth-driver-google-gemini-cli.md).

The central bet is that Kiro's persistent V3 terminal session can meet Boss's lifecycle and authorization contracts without replacing Boss's pane architecture. Measurement supports that bet on stated terms: file approvals go through Kiro's native ask mode and are answered by Boss policy, shell calls are admitted only through the mandatory pre-execution Boss guard, and usage is accounted in Kiro credits as a unit of its own. Kiro reports no provider token or cache counts, and this design derives none.

## Verdict

Kiro is **conditionally qualified** as a worker driver. Build a `kiro` driver following Antigravity's isolated per-run environment, guarded initial prompt, hook adapters and durable transcript pattern, on these conditions:

1. **Permissions.** File capabilities use Kiro's native `ask` mode with a PermissionRequest hook, because a missing or timed-out approval leaves the prompt unanswered and nothing runs. Shell uses native `allow` only with an exact, integrity-validated `boss-PreToolUse-shell` deny-only guard: Kiro's shell parse/safety evaluator can require a human even after PermissionRequest allows. The guard translates every failure to exit 2, has an adapter-owned 30 s deadline, and is rendered with Kiro's outer timeout disabled (`timeout: 0`). Both the Rust profile validator and the standalone integrity verifier reject a missing or altered guard.
2. **Cost accounting.** Kiro credits are the authoritative usage unit for Kiro runs. They are recorded as their own unit, never converted into estimated tokens and never mixed into token totals.
3. **Terminal control.** The measured cancel, queue and exit behavior of the terminal is written into the driver's control contract.
4. **Hosts.** Local Mac only. Installing or signing in Kiro on remote worker hosts is out of scope.

The driver ships at **0% traffic** with existing allocations retained. Production eligibility still requires the end-to-end acceptance below and enablement by the repo owner. These terms were approved by the repo owner on 2026-12-03 and replace the earlier not-qualified verdict.

## Qualification amendment — 2026-12-03

The [qualification report](../investigations/kiro-driver-qualification.md) and [hook, terminal and accounting follow-up](../investigations/kiro-hook-and-accounting-followup.md) supersede the discovery-only evidence below. On CLI 3.8.1 / KAS 0.66.145 they measured:

- A trusted tool guarded only by PreToolUse runs when the hook exits 1, prints malformed output, names a missing executable or times out. An explicit denial (exit 2) blocks. A supervisor inside the hook can turn its child's failures into denials, but not a timeout of the hook itself. The shell guard therefore disables Kiro's outer timeout (`timeout: 0`) and owns the deadline in the adapter: the live stall trial kept a guard running under Kiro until the adapter's 30 s deadline, then observed the process-group kill and no shell side effect.
- Under a native `ask` rule with no tool trust, a missing or timed-out PermissionRequest hook leaves the approval prompt unanswered and the read does not run. In the terminal the read ran only after an explicit Allow once.
- An allow decision from a PreToolUse hook skips PermissionRequest entirely.
- Installed-binary inspection of CLI 3.8.2 found the shell-specific exception: `crates/agent/src/agent/shell_permission/mod.rs` contains `shell_permission: parse failed, asking` and `parser blind spot detected, downgrading Allow to Ask`. Kiro can therefore ask after a PermissionRequest allow, so shell moved to native `allow` behind the exact deny-only `boss-PreToolUse-shell` guard rather than relying on PermissionRequest. The investigation README records the binary identity and the live parse-error/stall evidence.
- Escape cancels the active turn without a Stop hook, and a queued prompt then runs as a new turn. Stop stdin carries no turn identity.
- Usage is reported in credits. No provider input, output or cache counters appear in the stream or in the native records.

The first verdict on this evidence was not qualified: the approval path was proven only for reads, and exact token accounting was unavailable. The repo owner decided on 2026-12-03 that both gaps are recoverable. The verdict is now **conditionally qualified** on four terms:

| Term             | Decision                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     | Specified in                                                                     |
| ---------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| Permissions      | File capabilities use native `ask` plus PermissionRequest. Shell uses native `allow` only behind the exact `boss-PreToolUse-shell` deny-only guard, with `timeout: 0`, exit-2 translation and an adapter-owned 30 s deadline, because Kiro's shell evaluator can require a human after PermissionRequest allows. Unanswered prompts are detected and fail the turn loudly; no prompt is ever auto-answered. The driver owns its Kiro configuration, verifies it at launch and refuses to start on a mismatch. Each mediated capability is qualified on its own before the driver exposes it. | [Permissions and relay](#permissions-and-relay)                                  |
| Cost accounting  | Credits are the authoritative unit for Kiro runs, stored and shown as credits. Token-based comparisons exclude Kiro. Cost views show Kiro credits separately, in the CLI and in the macOS app's Token Usage window. The measured credits-per-context slope stays a documented, approximate, input-only reference, unused for accounting.                                                                                                                                                                                                                                                     | [Telemetry and cost](#telemetry-and-cost)                                        |
| Terminal control | Cancellation without Stop, queued input that survives cancellation, a Stop that names no turn, and an exit that needs confirmation are each written into the control contract.                                                                                                                                                                                                                                                                                                                                                                                                               | [Session lifecycle and controls](#session-lifecycle-and-controls)                |
| Hosts            | Local Mac only. A remote host is not eligible for Kiro and fails admission explicitly.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | [Install, authentication and versioning](#install-authentication-and-versioning) |

Two earlier positions changed. Exact provider token and cache parity is no longer an entry condition for Kiro: the goal is correct credit accounting, with Kiro left out of token comparisons rather than blocked by them. Native ask plus PermissionRequest was chosen for file capabilities, and what remains is specified work that carries its own evidence.

A later shell amendment narrows the second position: native ask plus PermissionRequest is not the shell enforcement path because Kiro's own shell parse/safety evaluator can still require a human after that hook allows. Shell instead uses native `allow` only with the mandatory deny-only `boss-PreToolUse-shell` guard and the integrity, timeout and supervisor constraints in [Permissions and relay](#permissions-and-relay). This amendment does not weaken file mediation or permit any other native `allow`.

The admitted floor is CLI 3.8.2 / KAS 0.66.145. The CLI floor was raised from 3.8.1 because the native shell allow and disabled outer timeout were measured only on 3.8.2; see the [shell guard trials](../investigations/kiro-driver-artifacts/README.md#timeout-0-and-the-adapter-owned-deadline). The same-major admission policy was approved by the repo owner on 2026-12-08. Each component must have the same major version as its floor and be at or above it; all other versions, including missing or malformed versions, are refused. The measurements below remain observations of the baseline builds, rather than new measurements of every admitted build.

Qualification no longer blocks the nine dependent implementation entries. Each may start when the entry condition written into it in the [task breakdown](#proposed-implementation-task-breakdown) holds; the report's [revised entry conditions](../investigations/kiro-driver-qualification.md#revised-implementation-entry-conditions) mirror them. Merging this document adds no driver, registers no model and moves no traffic. Production traffic still requires completed end-to-end acceptance and enablement by the repo owner. No alternate transport is selected.

## Model and effort qualification — 2026-12-07

Approved prior headless observations on CLI 3.8.1 / KAS 0.66.145 are transcribed in [ergo-model-evidence.json](../investigations/kiro-driver-artifacts/ergo-model-evidence.json). The terminal matrix is recorded separately in [terminal-model-evidence.json](../investigations/kiro-driver-artifacts/terminal-model-evidence.json), generated by the reproducible Bazel probe at `//tools/boss/docs/investigations/kiro-driver-artifacts:model_probe`. The repo owner approved Amazon Ergo as the primary Standard-work model without effort control on 2026-12-07 at 01:20 UTC.

- Catalogue default remains `auto`. It is not admitted.
- `amazon-ergo`, `claude-sonnet-5.5` and `claude-opus-5.5` are the qualified ids.
- In the approved headless observations, passing each of `low`, `medium`, `high`, `xhigh` and `max` on Ergo prints `[warn] failed to set effort '<rung>': model 'amazon-ergo' offers no effort levels`, exits 0, and leaves `session.json` `effortLevel` null. Spawn refuses those combinations.
- A subsequent no-effort Ergo inference returned assistant marker `KIRO_ERGO_OK`, `stopReason=end_turn`, and `0.15771260364842454` credits in a successful `usage_summary` whose turn identity matched the turn. Effective effort is recorded as unsupported.

The terminal matrix separately measures Ergo without effort and both Claude models at all five rungs, with fresh and explicitly resumed sessions, native turn boundaries and correlated credits. Ergo omits `effortLevel`; its terminal `/effort` command reports that effort is unavailable.

The menu lives in `tools/boss/engine/driver/src/kiro/model_menu.rs`. Registration uses this measured menu: Amazon Ergo is the Standard default without effort control, Sonnet remains a Standard alternative, and Opus serves investigation and review roles. Kiro declares no awaiting-input capability, remains at zero default allocation, is eligible only on the local Mac even when pinned, and is not applicable to token experiments. The existing launcher verifies effective model and effort before the brief; registration does not repeat or broaden the qualification. Production enablement still requires the separate end-to-end acceptance and a deliberate allocation change by the repo owner.

## Goals

- Dispatch Kiro workers in leased cube workspaces on a local Mac, with the existing execution ownership, recovery and teardown lifecycle.
- Apply the same Boss policy decisions to Kiro tool calls. Every approval is answered by that policy, an approval prompt nobody answers fails the turn instead of waiting, and nothing widens approval beyond CLI defaults.
- Support initial briefs, follow-ups, probes, interruption, explicit-session resume, live activity and `bossctl agents transcript`.
- Attribute observed usage to the correct execution in Kiro credits, shown separately from token usage and preserving missing-data semantics. Token-based comparisons, including token experiments, leave Kiro out.
- Expose Kiro models and supported reasoning choices without changing the owner's driver traffic policy.

## Non-goals

Changing existing driver behavior or traffic shares; replacing cube with Kiro cloud sandboxes; adding Crew orchestration; implementing direct AWS inference; enabling arbitrary MCP servers, Powers, workflows or delegated agents. No new cross-driver experiment comparison or automatic credential acquisition. No installation, sign-in or admission of Kiro on remote worker hosts. No conversion of credits into tokens, and no token-experiment enrolment for Kiro. These are exclusions, not deferred implementation tasks.

## Evidence and method

The initial trial validates CLI discovery, a headless turn and explicit resume. It is not a comparison of terminal versus ACP architectures and is not an end-to-end Boss acceptance test. The separate qualification task has since run against the proposed terminal approach; its results, and the decision taken on them, are in the [qualification amendment](#qualification-amendment--2026-12-03). The rest of this section records the discovery pass as it stood.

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

No terminal keystroke, permission-denial, expired-login, remote-host or concurrent-session trial was run in this discovery pass. It ran in an unattended worker session whose rules disallow interactive stdin-driven sessions. That rule was read as excluding any terminal controller, and the deliverable also excluded prototype code, so the pass stayed headless. Those limitations are material: the headless results in this section cannot show persistent-pane prompt delivery, Stop hooks, interrupt behavior or terminal transcripts.

That was a reading of the rule, not a limit of the environment. The follow-up later ran the terminal and permission trials with a scripted controller, and the report [explains why the first attempt did not](../investigations/kiro-driver-qualification.md#why-the-first-attempt-ran-no-terminal-trials). Expired-login and concurrent-session trials are still unrun and belong to the launch entry; remote hosts are out of scope. No private Kiro database was read or reverse-engineered.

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
4. **Trusted tools guarded by PreToolUse alone.** This is rejected for file capabilities. An explicit denial blocks. But when the hook exits 1, prints malformed output, names a missing executable or runs past its outer timeout, Kiro runs the trusted tool. Native ask with PermissionRequest fails the other way: while the approval is unanswered, nothing runs, and Kiro's shell evaluator can additionally downgrade a PermissionRequest allow to a human-required ask.

   Shell is the one deliberate exception, and only as a closed construction. Native shell `allow` is rendered only together with the exact `boss-PreToolUse-shell` deny-only `PreToolUse` hook, and the profile validator refuses shell `allow` without it. The installed command ends in `|| exit 2`, so an ordinary hook failure, malformed output or missing adapter becomes Kiro's blocking exit code rather than an informational error. The hook object sets `timeout: 0`, which disables Kiro's outer timeout; the adapter runs the complete guard chain in a supervised child process group with a 30 s deadline and terminates that group on expiry, so a stalled guard cannot leave shell running. The Rust and standalone integrity validators require the hook name, matcher `^execute_bash$`, `timeout: 0`, and the exact deny-only command, and refuse drift. The live `shell_approval_test` replaced a shared policy guard with a 45 s sleeper: Kiro did not time the hook out, the adapter killed the guard at its 30 s deadline, and the shell command's side-effect marker was never created. That evidence is what makes the exception acceptable for shell; it does not generalize to arbitrary trusted tools.

## Chosen approach

### Qualification and admission

Target explicit V3 on a local Mac. CLI 3.8.1 / KAS 0.66.145 remains the original measured baseline; the current floor is CLI 3.8.2 / KAS 0.66.145. The 2026-12-08 owner decision admits same-major versions at or above each floor and refuses all others; both executable preflight and the pre-brief log verifier enforce that rule.

The conditional verdict rests on what is already measured: native ask blocks an unapproved read in the terminal; a PermissionRequest hook can answer the approval; a missing or timed-out approval hook leaves the prompt unanswered with no tool run; the terminal's prompt, Stop, cancel, queue, exit and resume behavior; the native transcript layout; and credit reporting.

The rest is specified here and carried by the implementation entries as their own evidence: mediation of each capability beyond file reads, the configuration-integrity check, bounded handling of an unanswered prompt, and authentication isolation, expiry and concurrent runs.

A capability that has not been qualified stays denied in the driver's profile. That narrows what a Kiro worker can do; it does not fail the verdict. Three properties are mandatory. If configuration integrity cannot be verified, if an unanswered prompt cannot be detected and failed without allowing the call, or if file writes or shell commands cannot be mediated through their enforcement paths, the conditional verdict fails, and this document and the dependent scopes are amended together before more implementation.

Until the registration entry, no production `kiro` capability declaration exists. Earlier PRs may exercise an unregistered driver in fixtures and an isolated real engine, but cannot route normal work to it.

### Install, authentication and versioning

The owner installs Kiro on the local Mac from the upstream distribution, outside execution startup. Boss resolves an absolute executable, records its version and identity in runtime state, and checks that it has the same major version as the qualified floor and is at or above it. Do not run `kiro-cli update` or download a latest binary in dispatch. Disable automatic updates using a verified supported setting before admission; a binary that changes fails the next launch check.

Remote worker hosts are out of scope. This design does not install Kiro on a remote host, sign one in or qualify one, and a Kiro run is never placed on one. Admission for a remote host fails with an explicit not-supported reason instead of a missing-binary error, so the exclusion reads as a decision. Supporting a remote host later is new work with its own design and measurements.

Use the shared scoped-home/environment provisioning patterns, with private per-run configuration, session state and transcript storage. Do not share mutable session state between runs. The trials show that a fresh HOME loses the login and that relocating `KIRO_HOME` alone does not isolate authentication, so the measured working arrangement is the owner's signed-in HOME with a private `KIRO_HOME`. The launch entry must establish the credential location and refresh behavior, including expiry and two runs at once, before choosing the minimum credential material a run can see. Never copy a whole personal HOME or log credentials.

The owner signs in using `kiro-cli login`. API keys are documented for headless automation and are not assumed to authenticate the persistent TUI.

Preflight distinguishes binary missing, unsupported version, login missing/expired, quota exhausted and network failure. `whoami` is a cheap identity hint; perform an authenticated admission check and classify launch failures as well. An auth failure produces the existing host/driver actionable failure with the login remedy, never a browser launched inside an unattended pane or an endless retry. Keep working sessions' credentials and reauthentication policy separate from workspace retention.

### Session lifecycle and controls

The pane launches `kiro-cli chat --v3` from the cube workspace through `initial_prompt.rs`/`initial_prompt.py`, with the driver's private agent profile, the qualified model and an empty tool-trust list. The launcher holds the private brief until the CLI is ready **and** the [configuration-integrity check](#configuration-integrity) has passed. Do not pass the work brief as initial argv.

Bind the first authenticated parent session to the Boss run and lease. Store that mapping in driver runtime state. Correlate all progress, permission and transcript records to it; child sessions cannot end the parent's turn. Use hook callbacks through `boss-event` together with the native session records; do not declare unconnected stdout ingress.

The terminal trials fixed the following behavior on the baseline version, and the control contract is written against it:

- Enter while a turn is running steers that turn by default. Ctrl-S toggles between Steer and Queue; it does not submit.
- Escape cancels the running turn. The native record ends the turn with `stopReason="cancelled"`, and no Stop hook fires.
- A prompt queued before the cancel is not dropped. It runs as a new turn after the cancelled one.
- Stop hook stdin carries the session, the event name and the working directory. It carries no turn identity.
- Ctrl-C at an idle composer only arms an exit confirmation. A second Ctrl-C exits 0.
- An untrusted workspace stops at a trust screen at startup. The trials passed `--trust-workspace`, which trusts the workspace for that launch.
- The terminal displayed high effort despite `--effort low` until `/effort low` was sent.
- `--resume-id` reopens the same session with a fresh turn. A missing session fails instead of starting a new conversation.

| Operation       | Required behavior                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Initial prompt  | One brief delivery, after the integrity check has passed. Before releasing the brief, the launcher sets effort in-session with `/effort`, verifies the static scope inventory, Kiro's configuration report and `session.json`, and submits one fixed check line that the driver's `UserPromptSubmit` hook blocks with exit status 2 (zero model calls, zero credits, nothing added to conversation history). The brief is then delivered once and confirmed by a parent `turn_start`, inside which `SessionStart` is also confirmed; failed readiness never exposes the brief. |
| Follow-up/probe | Delivered only at a confirmed turn boundary. Boss holds input that arrives mid-turn in its own queue and never types it into Kiro's composer during a turn, where Enter would steer the running turn and a queued prompt would outlive a cancel. An interrupting probe first completes the interrupt plan.                                                                                                                                                                                                                                                                     |
| Turn end        | The native `turn_end` record for the bound parent session is the authority; a Stop hook corroborates it. Because Stop names no turn, a Stop is attributed through the native turn record and Boss's generation counter, never by arrival order. Deduplicate hook and transcript replay by session and turn. Never infer completion from output silence or a process exit.                                                                                                                                                                                                      |
| Interrupt       | Send Escape, the measured cancel key. Expect no Stop: the cancelled boundary is the native `turn_end` with `stopReason="cancelled"`. The interrupt completes only when two things are settled. The active generation has a recorded boundary, and no pending input remains: input Boss was holding is delivered or discarded as the interrupt plan says, and a turn started from input already queued inside Kiro is cancelled as well. Retries are bounded, and a cancel that does not settle fails loudly. `interrupt()` and `interrupt_plan()` follow the same rule.        |
| Resume          | Persist the explicit session ID and isolated state, then use `--resume-id`; never choose the newest session by cwd. A missing session is a failure, not a fresh conversation. Rerun the integrity check and re-establish the observed model and effort before the next prompt.                                                                                                                                                                                                                                                                                                 |
| Teardown        | Stop prompt delivery, drain final records, and terminate the owned pane and process through existing teardown. A single Ctrl-C at idle only arms the exit confirmation, so teardown does not rely on it. Retain forensic transcripts and clean only the run-owned mutable state.                                                                                                                                                                                                                                                                                               |

Lifecycle equality means execution ownership, correct turn boundaries and control outcomes, not identical hook names. Run IDs and generation/turn correlation must survive engine restart so a delayed Stop or a replayed record cannot settle a newer turn.

### Permissions and relay

Reuse `PermissionInput`, `PermissionArtifacts`, `host-execution/src/worker/permissions.rs`, shared path/publication guards and the guarded PTY admission relay. Translate Kiro calls to that policy boundary in `kiro/hooks.rs`; do not duplicate the policy in Kiro-specific string allowlists.

The invariant is that every potentially mutating operation is authorized against its effective operands before it executes, including file tools, shell, nested execution and MCP. Unknown tool IDs or uninspectable execution paths are denied. Keep reviewer and other restricted kinds deny-by-default with the same allowed operations as today; standard workers receive ordinary Boss policy, not an unrestricted CLI grant.

#### Enforcement path

The driver's private agent profile gives the file capabilities it exposes a native `ask` rule, gives shell native `allow` only with the mandatory closed guard described below, and gives every other capability a native `deny` rule. The session launches with an empty tool-trust list (`--trust-tools=`) and never with a trust-all option. No tool is trusted, so file tools run only through an explicit PermissionRequest allow and shell runs only through the mandatory pre-execution guard.

A PermissionRequest hook installed by the driver answers each file-tool approval. It forwards the tool, its input and the effective operands to the shared Boss policy through `boss-event`, and prints an explicit allow only when that policy authorizes the call. Every other outcome is an explicit deny with a message for the model: a policy denial, an evaluation error, an unknown tool, or an operand the adapter cannot inspect. The adapter never deliberately hands a decision back to a prompt.

This path fails closed. In the trials a missing approval executable and an approval hook that ran past its deadline both left the prompt unanswered, and no tool result appeared until the call was explicitly allowed.

For file capabilities, PreToolUse is not the enforcement path. A trusted tool behind a PreToolUse guard runs when that hook exits 1, prints malformed output, is missing or times out. The driver may still render such a hook that only denies, as an earlier refusal with a clearer message, but nothing depends on it running. It must never print an allow decision: a PreToolUse allow skips PermissionRequest, so the [integrity check](#configuration-integrity) treats any hook able to allow early as a mismatch.

For shell only, native `allow` plus the `boss-PreToolUse-shell` PreToolUse hook is the enforcement path. Installed-binary inspection of CLI 3.8.2 found the reason: `crates/agent/src/agent/shell_permission/mod.rs` logs `shell_permission: parse failed, asking` and `parser blind spot detected, downgrading Allow to Ask`. A PermissionRequest allow therefore does not reliably keep shell out of the interactive prompt. The closed shell construction is:

- the profile renderer emits native `allow` for `shell` only together with one `boss-PreToolUse-shell` hook with matcher `^execute_bash$`, `timeout: 0`, and command `<permission-adapter> --pre-tool-use-deny-only || exit 2`;
- the `|| exit 2` suffix converts ordinary hook failures to Kiro's blocking exit code, and the adapter rejects unexpected stdout rather than treating it as success;
- `timeout: 0` disables Kiro's outer hook timeout, and the adapter supervises the whole guard chain in one process group with a 30 s deadline, killing that group on expiry;
- the Rust profile validator and the standalone Python integrity verifier require that exact hook name, matcher, zero timeout and deny-only command, so shell `allow` without the guard, or with a drifted guard, refuses launch.

This is not a general PreToolUse allow: the guard never prints an allow decision and never bypasses Boss policy, it only denies earlier or stays silent on success. A stalled guard is denied by the adapter, not by Kiro's hook timeout. The live `shell_approval_test` exercises the real CLI with a 45 s policy guard under this profile and verifies the adapter's 30 s kill, absent shell side effect, and absence of any approval prompt.

Kiro documents that PermissionRequest runs only when policy evaluation ends in a prompt, and that it cannot answer protected-path, organization or administration prompts or approve changed input. Those prompts reach the pane unanswered and are handled as below.

#### Unanswered approval prompts

An approval prompt that reaches the pane means the approval path broke. The adapter is missing, crashed, timed out or printed output Kiro rejected, or Kiro raised a prompt the hook is not allowed to answer. Nothing runs while the prompt is open, and nobody is there to answer it. The driver handles it in four steps:

1. **Detect.** The native session record marks the open prompt as a `pending_interaction` of type `tool_approval`, with its tool call and turn. The driver treats it as unanswered when no resolution follows within a fixed deadline, set longer than the rendered hook timeout so a slow but working adapter is not misread. An adapter that reports its own failure through `boss-event` shortens the wait. The approval text in the pane corroborates the record but is not the trigger.
2. **Fail loudly.** The turn fails with a typed permission-relay failure that names the tool and capability and says the approval was never answered. It is a driver failure on the run. It is never reported as a worker waiting for input, and never as a call the policy denied.
3. **Never allow.** The driver sends no approving keystroke, selects no allow option, writes no runtime allow rule, and does not retry with tool trust or a wider profile. The only pre-authorized shell grant is the static native `allow` rendered at provisioning together with the mandatory guard; it is never a response to a prompt. Nothing is auto-allowed on an unanswered-prompt path or any recovery from it.
4. **Stop.** By default the run ends through existing teardown with the prompt still unanswered, so the tool cannot have run. Keeping the session alive by selecting Deny once is permitted only after its own terminal trial shows the selection cannot land on an allow option and the session continues cleanly.

The deadline is a driver constant recorded with the evidence, not a per-run setting. Measured across twelve concurrent mediated tool calls on two simultaneous CLI 3.8.1 / KAS 0.66.145 sessions provisioned via `install_kiro_permissions` and running the full production adapter chain after the real pre-handshake/check-line/post-handshake gates and verified session binding (`kiro-permission-adapter.py`, `kiro-auth-policy.json`, attested per-run `boss-event`, and shared guard subprocesses) sharing one host login and one isolated Unix event socket (`77.0`–`625.0` ms end-to-end `tool_call`-to-`tool_result` turnaround, `165.0` ms median, `12/12` `boss-event`-relayed `PermissionRequest` events, `0` `pending_interaction` fallbacks; see [terminal-evidence.jsonl](../investigations/kiro-driver-artifacts/terminal-evidence.jsonl)), the rendered `PermissionRequest` hook timeout is fixed at `KIRO_PERMISSION_HOOK_TIMEOUT_SECS = 30` (covering `boss-event`'s 12 s connect-retry budget with >2x margin and 48x normal concurrent turnaround) and the unanswered-approval deadline is fixed at `KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS = 45` (15 s beyond the hook timeout).

Committed terminal evidence in [terminal-evidence.jsonl](../investigations/kiro-driver-artifacts/terminal-evidence.jsonl) currently covers the missing-adapter and adapter-past-deadline cases (`pending-approval-missing.jsonl` and `pending-approval-timeout.jsonl`). Live CLI 3.8.1 / KAS 0.66.145 terminal captures have not yet been obtained for an adapter-reported failure or for unanswerable prompt classes (protected-path, organization, administration, or changed-input prompts), so the native record shape of those unanswerable classes is not yet observed. Until live captures are committed, unanswerable prompt classes are handled by the generic `pending_interaction` unanswered-deadline path (`KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS = 45`) rather than class-specific naming, and adapter-reported failure handling is verified with constructed hook/sidecar fixtures and isolated-engine tests. Capturing and replaying sanitized terminal evidence for those two remaining cases requires an authenticated host `kiro-cli` login (and an organization-managed account for organization/administration prompts) and remains an open qualification gap before enabling the Kiro driver.

#### Configuration integrity

The approval path is only as sound as the configuration Kiro actually loads. Kiro merges permissions and hooks from several scopes, and one extra hook that allows early defeats the whole path. On CLI 3.8.1 / KAS 0.66.145, `SessionStart` does not fire at session creation or at the idle composer — it runs only inside the first real model turn — while same-name workspace agent profiles silently shadow user-local profiles of the same name and permission files leave no trace in Kiro's configuration report. As approved by the repo owner on 2026-12-03, the driver therefore combines static digest and scope verification, Kiro's own configuration report, `session.json` inspection, and a pre-brief check line stopped by the driver's `UserPromptSubmit` hook:

- **Own.** Each run gets a private `KIRO_HOME` and a scoped `HOME` rendered by the driver under an explicit allow-list environment (stripping configuration-injection and endpoint-override variables such as `KIRO_DEFAULT_SETTINGS`, `KIRO_AGENT_CONFIG_DIR`, `KIRO_API_KEY`, `KIRO_FEATURE_*`, `CLOUD_CONFIG_ENDPOINT`, `GLOBAL_ENV_FILE`, `ASBX_KIRO_MANDATORY_MCPS`, `KIRO_TEST_*` and `Q_*` twins). The rendered `KIRO_HOME` holds the agent profile and its tool list, the native permission rules, the hook definitions with their timeout on the hook object, `settings/cli.json` (`{"app.disableAutoupdates": true}`), and optional Boss worker rules under `steering/`. MCP and Powers are turned off. Nothing in it is edited by hand or inherited from an earlier run, and any legacy secret store copied into `KIRO_HOME` fails admission.
- **Verify.** At launch and at every resume, before the brief is released, the driver checks five things in order:
  1. **Rendered digests.** Every file rendered by the driver (`agents/boss-worker.json`, `settings/cli.json`, hook scripts, and Boss's worker rules file when present) reads back with the SHA-256 digest written at provisioning, and no rendered hook can emit an early `PreToolUse` allow. The only native shell `allow` is valid only with the exact `boss-PreToolUse-shell` guard, whose name, `^execute_bash$` matcher, top-level `timeout: 0` and `<permission-adapter> --pre-tool-use-deny-only || exit 2` command are verified independently of the profile digest.
  2. **On-disk scope inventory.** Every on-disk location Kiro reads contains only driver-rendered content: `<KIRO_HOME>/hooks/`, `<KIRO_HOME>/agents/`, `<KIRO_HOME>/settings/` (`mcp.json`, `permissions.yaml`, `permissions.json`, `kiroignore`, `cli.json`), `<KIRO_HOME>/workspace-roots/<key>/permissions.yaml|.json` (where `<key>` is the first 16 hex digits of SHA-256 over sorted NUL-joined workspace paths), `<KIRO_HOME>/steering/`, `<KIRO_HOME>/skills/`, `<KIRO_HOME>/powers/`, `<KIRO_HOME>/identities/*/settings/kiro-agent.json`, `<KIRO_HOME>/enterprise-management/`, `<workspace>/.kiro/` (`hooks/`, `agents/`, `settings/`, `steering/`, `skills/`), `<workspace>/.agents/skills/`, `<workspace>/.amazonq/`, the scoped `$HOME/.kiro/` and `$HOME/.agents/skills/`, `/Library/Application Support/Kiro/managed-settings.json`, and macOS managed preferences (`dev.kiro.cli`, `dev.kiro.desktop`). Repository instruction files are admitted only as exact-case `AGENTS.md` files at any depth that are VCS-tracked (see step 3); `CLAUDE.md` is not admitted because kiro-cli does not load it as steering, so an admitted-but-never-loaded file would only widen the allow-list. Engine-written `.kiro/.gitignore` (`*\n`) is also allowed.
  3. **Merged configuration report and KAS log.** Launching with `KIRO_DUMP_CONFIGURATION=1` and `KIRO_DUMP_CONFIGURATION_DIR` pointed at a run-private directory produces per-session resolution snapshots before any prompt. The driver reads the bound session's latest snapshot and refuses any `hook`, `agent`, `mcp-server`, `skill`, `steering` or `workflow` resource whose layer is neither `kiro-agent-defaults` (built-ins) nor an expected driver-rendered `user-local` file (`agents/boss-worker.json` and optional Boss worker steering) or an allowed workspace instruction file, and requires the active `user-local` `agent` entry to resolve to `<KIRO_HOME>/agents/boss-worker.json`. Resolved settings may come only from `kiro-agent-defaults`, `client-defaults`, `session`, `client-connection` (`codeReview`), `kiro-agent` (`knowledge`), `user-synced` (`cloudMemory`), and the allow-listed `kiro-service` keys (`validation`, `cloudMemory`, `modelFallback/*`); any `organization`, `machine`, `user-local` or `workspace` setting contribution fails the check. In `kiro.log`, the driver requires exactly one numeric-triplet `KiroCLI/` and `KAS/` token, each on the same major version and at or above its qualified floor, and verifies `Initializing persistence at <KIRO_HOME>/sessions` (refusing `agent.userConfigDir.ignored`; CLI 3.8.1 / KAS 0.66.145 does not emit `agent.userConfigDir.resolved` at `debug` or `trace`), and requires positive automatic-update suppression confirmation in the launcher log; missing confirmation remains pending until the bounded startup deadline fails the launch.
     The allowed workspace instruction set is derived at verification time from the workspace's tracked files (`jj file list --ignore-working-copy` in a jj workspace, `git ls-files` in a git checkout): an entry qualifies only if its basename is exactly `AGENTS.md`, its first path component is not `.kiro`, `.agents`, `.amazonq`, `.git` or `.jj`, and both the entry's parent directory and its symlink-resolved target canonicalise strictly inside the workspace. The dump's `readFrom.uri` (decoded as a `file://` URI with empty or `localhost` host; query, fragment, `;`, backslash, NUL and `.`/`..` segments are rejected) must name one of those entries, and any `value.uri` must be a string equal to it. "Tracked" means present in the last jj snapshot (the gate does not snapshot, since that would mutate the workspace) or in the git index, so an `AGENTS.md` a worker creates but has not yet snapshotted is rejected, fail-closed, and the error says so. The Rust verifier and the in-pane Python verifier share this contract and are exercised against the same rejection matrix.

     Observed on kiro-cli 3.8.2 (default `KIRO_DUMP_CONFIGURATION=1` launch to the composer, no prompt, isolated per-run `HOME`/`KIRO_HOME`, scratch git repo; run 2026-12-09): `workspace`-layer `steering` items were emitted for the root `AGENTS.md`, a nested tracked `tools/sub/AGENTS.md`, an untracked `untracked/AGENTS.md`, a symlinked file `alias/AGENTS.md`, and `linkdir/sub/AGENTS.md` reached through an untracked directory symlink. Each item's `readFrom.uri` and `value.uri` are the same non-canonical `file://` path under the launch directory. Not loaded: root and nested `CLAUDE.md`, lowercase `agents.md`, an `AGENTS.md` inside a directory matched by `.gitignore`, a gitignored directory symlink back to the workspace root (`bazel-<workspace>`-style), a gitignored directory symlink to a subtree, and an un-ignored directory symlink cycle back to the root. Kiro therefore honours `.gitignore` for steering discovery, so Bazel's convenience symlinks do not surface steering; the untracked-but-loaded cases above are rejected by the tracked-file gate (covered by the rejection matrix in `kiro/integrity_tests.rs`).

  4. **In-session effort and `session.json`.** Because the terminal ignores `--effort` until `/effort <level>` is submitted, the launcher sends `/effort <level>` when an effort is requested, then reads `<KIRO_HOME>/sessions/<workspace-key>/<session-id>/session.json` and verifies `_meta.kiro.modeId` (`boss-worker`), `modelId`, `effortLevel` and `rootPaths`.
  5. **Held check-line proof, then first-turn `SessionStart`.** Only after the static, report and `session.json` checks pass does the launcher submit one fixed check line that the driver's `UserPromptSubmit` hook blocks with exit status 2. Before releasing the brief, the launcher requires that hook's private record for the bound `session_id` alongside the native `ContextualHookInvoked` entry and zero `turn_start` records (if the hook was not in force and a turn started, launch fails before the brief). Once the brief starts the first real turn, `SessionStart` is confirmed for the bound `session_id`; its absence fails the run. Because `UserPromptSubmit` receives every prompt on stdin, the driver's hook checks only for the fixed check-line token and never logs prompt text.

- **Refuse.** On any mismatch the launch stops before the brief is delivered, with a failure naming the file, resource, setting or scope that differed. There is no degraded mode and no fallback to trusted tools.
- **Hold.** Boss policy denies writes to the Kiro configuration roots, so a worker cannot edit its own guard. Digests are rechecked at every turn boundary and drift fails the run. This stays until a trial measures whether Kiro reloads configuration mid-session.

The session is launched with `--trust-workspace`, the measured configuration, so workspace-scoped Kiro configuration would load. A checkout that carries its own Kiro hooks, agents, MCP servers, skills, steering under `.kiro/` or permission rules therefore fails the check and is refused in v1. That is the fail-closed choice; supporting such a repository needs its own design.

#### Capabilities to qualify

The trials qualified one capability through one tool: file reads through `read_file`. Every other capability the driver exposes needs the same evidence first and stays denied until it has it. Confirmed against CLI 3.8.1 / KAS 0.66.145, the complete set of eighteen capability names is `all`, `builtin`, `filesystem`, `fs_read`, `fs_write`, `shell`, `web_fetch`, `web_search`, `mcp`, `subagent`, `skill`, `power`, `context`, `diagnostics`, `workflow`, `sessions`, `code_review` and `sandbox_network` (`all` excludes `sandbox_network`). Until the approval adapter lands and individual capabilities are qualified, the driver's rendered profile sets `effect: "deny"` on all eighteen capabilities.

| Capability                            | v1 position                 | Notes                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| ------------------------------------- | --------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `all`, `builtin`, `filesystem`        | Never granted               | Aggregate Cedar meta-capabilities (`compileToCedar` expands a `deny` on an umbrella into unconditional `forbid` rules on its child leaf actions, overriding `ask`). Kept `deny` on the unconfigured profile; omitted in favor of all 15 explicit leaf rules once `ask` is armed.                                                                                                                                                                                                                                                                                                                                                          |
| `fs_read`                             | Qualified (`ask`)           | Qualified across `read_file`, `list_directory`, `file_search`, and `grep_search` (`list_directory`, `file_search`, and `grep_search` disclose schemas via `load_resource` and still fire `PermissionRequest` with their own `tool_name` and operands).                                                                                                                                                                                                                                                                                                                                                                                    |
| `fs_write`                            | Qualified (`ask`)           | Qualified across `fs_write` (create/overwrite), `str_replace` (edit), `fs_append` (append), and `delete_file` (`targetFile` delete). IDE LSP rename methods (`semantic_rename`, `smart_relocate`) are client-only; CLI renames run through `execute_bash` or `fs_write` + `delete_file`.                                                                                                                                                                                                                                                                                                                                                  |
| `shell`                               | Qualified (`allow` + guard) | Qualified on CLI 3.8.2 with `execute_bash` (`command` and `permission.resource` carry the full command line). Kiro's shell evaluator can require a human after a PermissionRequest allow, so the native `allow` is valid only with the exact `boss-PreToolUse-shell` deny-only guard (`^execute_bash$`, `timeout: 0`, exit-2 translation), the adapter's `KIRO_SHELL_GUARD_DEADLINE_SECS = 30` process-group deadline, and integrity validation. Interactive background process tools (`control_bash_process`, `control_pwsh_process`, `control_process`, `list_processes`, `get_process_output`, `job_list`, `job_cancel`) are excluded. |
| `web_fetch`, `web_search`             | Denied until qualified      | Not needed for v1; verified stripped before `PermissionRequest` when `effect: "deny"`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `mcp`                                 | Denied                      | MCP servers are off in the profile; enabling one is a non-goal.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `subagent`                            | Denied                      | A delegated agent must be shown to stay under the parent's rules and hooks before it is exposed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `skill`, `power`                      | Denied                      | Powers are off; enabling them is a non-goal.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `context`, `diagnostics`              | Denied until qualified      | No side effects are expected, but none is measured.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `workflow`, `sessions`, `code_review` | Denied                      | Confirmed present in 3.8.1; enabling workflows, cross-session access or built-in code review is a non-goal.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `sandbox_network`                     | Denied (not used)           | Excluded from `all`; applies when Kiro's command sandbox is on, which v1 does not enable, and is explicitly denied alongside the other 17.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |

Qualifying a capability is a terminal trial on the baseline version that shows five things:

1. The native permission rule is honored with no tool trust: the call does not run before the required Boss decision.
2. The enforcement hook fires for it, and the tool name and operands are sufficient for Boss policy to decide on what will actually execute (`PermissionRequest` for `fs_read`/`fs_write`, the deny-only `PreToolUse` shell guard for `shell`).
3. A policy allow lets the call run, and a deny blocks it and returns the message to the model.
4. A missing, broken, or stalled enforcement hook blocks the call (an unanswered prompt for `ask`; exit-2 translation and the adapter deadline for the shell guard), with no tool result.
5. No tool with the same effect is reachable under another capability or outside the rules.

If `fs_write` or `shell` cannot meet these, the conditional verdict fails as described under [Qualification and admission](#qualification-and-admission).

Upstream describes input rewriting, but v1 needs only the measured deny path: an unsupported rewrite becomes a deny with corrected-command guidance, following Codex's precedent.

### Models, reasoning and selection

Keep a driver-qualified model catalogue: a Claude model reached through Kiro is still driver `kiro`, with Kiro billing and lifecycle. The observed catalogue includes Claude 5.5/5/4.x variants, GPT-5.6 Sol/Terra/Luna, Grok 4.7, Amazon Ergo, Kimi K3, DeepSeek, MiniMax, GLM and Qwen, plus `auto`. This is a dated discovery result, not permission to enable every model.

Qualified v1 menu, approved by the repo owner on 2026-12-07 at 01:20 UTC:

| Role                                | Model                                   | Effort                                                                                                                          |
| ----------------------------------- | --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| Engine default and Standard work    | Amazon Ergo (`amazon-ergo`)             | Unsupported. Every Boss effort level runs Ergo identically. Effective effort is recorded as absent, never as a fabricated rung. |
| Qualified Standard alternative      | Claude Sonnet 5.5 (`claude-sonnet-5.5`) | `trivial/small/medium/large/max` → `low/medium/high/xhigh/max`                                                                  |
| Investigation and every review role | Claude Opus 5.5 (`claude-opus-5.5`)     | Same five-rung map                                                                                                              |

Do not offer Kiro `auto`: an unobserved model switch inside a session would leave the run's credits unattributable to a model. Reject a user-requested unsupported combination rather than silently lowering it, including Ergo plus any effort rung: CLI 3.8.1 warns `failed to set effort '<rung>': model 'amazon-ergo' offers no effort levels` and still infers, so spawn must refuse that combination instead of relying on the warning. A launch flag does not establish the effective effort on Claude 5.5: the session starts at `high` until `/effort <rung>` is sent. The driver sets that rung in the session and observes `session.json` before releasing the brief, and again after resume. For Ergo the gate sends no `/effort` and requires `effortLevel` to be absent or null. An explicit per-task Design `xhigh` request on Ergo is refused during spawn resolution rather than dropped like a mapped Boss effort level.

Boss auto-model selection may choose among qualified Kiro models only after the owner allocates Kiro traffic. Register the driver's allocation entry with zero weight, preserve saved shares, and test both fresh and existing settings. Installation, qualification, explicit model availability and traffic allocation are distinct decisions; no migration changes other drivers' weights.

### Telemetry and cost

Kiro credits are the authoritative usage unit for Kiro runs. They are recorded as credits, never converted into estimated tokens, and never added into token totals.

**Capture.** Extend the current incremental capture path, using native transcript records, not model statements or terminal screenshots. Preserve raw provenance, version, session and turn identifiers. Kiro reports one turn's credits through `turn_completion`, `metadata.meteringUsage`, cumulative `session_usage` and the native `usage_summary`. These are overlapping representations, not separate charges. Fold by session and turn identity and treat cumulative totals as replacements, including after resume. Never match records by comparing credit amounts, because the same amount appears with different floating-point representations. Kiro splits credits into main, auxiliary and delegated portions; keep them apart with their source, since the stream's cumulative total matched the main portion, not main plus auxiliary.

**Storage.** Extend storage with a nullable provider-credit amount, its unit and its provenance, using a unique UTC migration ID with `legacy_version: None` and leaving existing rows unknown. A Kiro run's input, output and cache token classes are stored as unknown, not zero. Context percentages and tokenization estimates are not usage and are written to no token column.

**No conversion.** No code path turns credits into tokens. The follow-up measured about 8 to 10.2 credits per million added context units from input padding alone. That figure stays in the [follow-up](../investigations/kiro-hook-and-accounting-followup.md#credit-to-token-investigation) as an approximate, input-only reference for a reader sizing a run by eye. Capture, storage, reports and experiments do not use it.

**Token-based views.** Token totals, ratios, rankings and charts leave Kiro runs out, and state how many runs were left out instead of showing them as zero. Kiro is not an applicable driver for any [token experiment](../token-experiments.md): a family first launched on Kiro records `not_applicable` through the driver-scoped enrolment added in mono#4125, and is counted on the existing left-out line.

**Cost views.** Credits are shown as credits, with their own column or line and their own totals, in the `boss cost` reports and in the macOS app's Token Usage window. In that window the Breakdown tab (tree, grouped views and the run inspector) and the Top runs tab show credits. The Over time and Experiments tabs are token-based; the window states how many Kiro runs they leave out. A Kiro credit total is never summed with another driver's tokens or dollars.

**Dollars.** v1 derives no dollar figure from credits. Never apply Anthropic or OpenAI API pricing to Kiro credits because the model names match; subscription allowance, overage and invoice spend are different quantities. Estimated-dollar views list Kiro runs as unpriced with a named cause, as other subscription drivers are listed today. A dollar estimate is a later decision that needs a recorded credit rate and valuation basis.

The report path carries `driver=kiro`, the resolved model, run and turn identity, usage completeness and the credit unit through persistence and presentation.

### Transcripts, status and hung-worker detection

Implement `TranscriptSessionNormalizer` and a contained per-run transcript path using `transcript_store.rs`. Preserve user/assistant messages, tool arguments/results, approvals, errors and usage; redact credentials. The terminal trials found session records at `$KIRO_HOME/sessions/<workspace-key>/<session-id>/` (`session.json` and `messages.jsonl`), with an index under `$KIRO_HOME/session-index/` and a launch log under `$KIRO_HOME/logs/`. That layout is the measured baseline for CLI 3.8.1 / KAS 0.66.145, not a stable upstream contract; every admitted launch still verifies the required layout and integrity evidence before releasing the brief. No runtime dependency on scraping private databases.

The same normalized parent-session events feed live activity and semantic progress checkpoints. Tool start/end events update tool state; parent turn end alone closes the turn. Preserve open background work and handle reconnect replay/rotation/partial lines without duplicate activity or cost. Native heartbeat output must not reset the semantic-progress clock. Existing hung-worker policy sees current evidence and can probe/reap; do not add a Kiro-specific silence timer.

`bossctl agents transcript` and retained transcripts after teardown must resolve the same execution. There is no remote transcript retrieval, because no Kiro run is placed on a remote host. Do not declare AwaitingInputSignal or CommandOutcomeObservation merely because Kiro offers hooks; require a measured signal with those semantics. A `pending_interaction` record is a permission-relay failure in progress, handled under [unanswered approval prompts](#unanswered-approval-prompts). It is never surfaced as a worker waiting for a person.

### Licensing and rollout

Kiro's license identifies the CLI as AWS Content under the AWS Customer Agreement (or the applicable written agreement) and AWS Intellectual Property License. Upstream documents headless CI and automation, so there is evidence of supported automated use; that is not a conclusion that every subscription, shared credential arrangement or model is permitted. The host owner must use an entitled account under the applicable organization policy. Do not redistribute the executable or pool personal credentials as part of this driver. Confirm the account's automation/model terms and content-collection setting during host qualification.

The feature ships inert: zero Kiro traffic and no changes to existing shares. Only the repo owner enables allocation after acceptance. Only a local Mac can pass admission; a remote host is not eligible, whatever the allocation says. The final acceptance run uses a real isolated Boss engine, actual cube workspace, actual Kiro and normal event/transcript/cost consumers. Synthetic fixtures alone cannot establish the integration.

## Risks / open questions

- **Most capability mediation is still unmeasured.** File reads, file writes and shell have qualified enforcement paths. If those paths regress, the conditional verdict fails and the design is amended. Other capabilities simply stay denied.
- **An unanswered prompt ends the run.** A broken or slow approval adapter costs a run instead of risking a wrong approval. That is the intended trade and the failure names its cause, but an unreliable adapter would show up as lost runs. The deadline and the adapter's reliability need measurement under concurrent runs, which the approval adapter entry carries.
- **Configuration integrity depends on knowing every merged scope.** The scope list comes from upstream documentation, and an unlisted scope would make the check incomplete. If user-scope configuration in the owner's HOME is still merged when `KIRO_HOME` is private, an owner with personal Kiro hooks cannot run the driver until that scope can be excluded.
- **Configuration and authentication isolation need measurement.** A fresh HOME loses the login, and relocating `KIRO_HOME` alone does not isolate it. Expiry, refresh and two runs sharing one login are unmeasured; the launch entry carries those measurements. Do not assume the Antigravity credential strategy transfers unchanged.
- **Credits are not comparable across drivers.** Kiro runs drop out of token comparisons and token experiments, so those cannot be used to judge Kiro against another driver. Credits show how much Kiro a run used, not whether Kiro was cheaper.
- **Version drift is visible.** The `/usage` mismatch and V2-only ACP flags show why documentation and local help need versioned fixtures. Same-major CLI and KAS versions at or above 3.8.2 / 0.66.145 are admitted without new measurements, so behaviour drift within a major is only caught where the launch integrity checks cover it; below-floor, other-major, and unparseable versions are refused.
- **Remote hosts are excluded.** Work placed on remote hosts gets no Kiro capacity from this design.

## Proposed implementation task breakdown

Breakdown size: 10 entries (10 in-scope, 0 deferred) — the completed qualification feeds a guarded ask-mode launcher and then its approval adapter, then terminal lifecycle and transcript integration, with credit storage, credit capture with CLI reporting, and the macOS Token Usage window as separate seams, followed by model registration and genuine end-to-end acceptance on a local Mac.

All estimates include tests and build plumbing, stay within 25 files/1,500 lines per PR (the completed qualification entry is the one exception, recorded below), and leave margin under the repository's enforced 30-file limit. The first entry is complete: it produced the investigation reports and the conditional verdict above. Each of the nine dependent entries opens with its entry condition, and starts when that condition holds and its dependencies have merged. None of them enables traffic.

Lifecycle and credit storage can run in parallel after the launcher because they touch distinct files. Transcript integration follows lifecycle because both touch the driver entry point; reporting follows transcript and credit storage. Later shared-file edits must forward-port earlier changes without replacing them wholesale.

The launch and usage work were each split before approval, along the boundaries that would otherwise have been forced on overflow: the launcher (private home, profile, preflight and measurements) lands before the approval adapter and its capability evidence, and engine capture with the CLI lands before the macOS window. The measurements the design assigns to the launcher, and the concurrent-run deadline measurement, each have a named home in an entry's deliverables.

### Qualify Kiro terminal, permissions and usage contracts

Validate the selected persistent-terminal approach against the actual CLI on a local Mac, before implementation. Capture versioned evidence for hook precedence and failure, prompt/Stop/interrupt/resume, terminal transcripts and usage provenance. This entry is complete. Its outcome is the conditional verdict in the [qualification amendment](#qualification-amendment--2026-12-03): native ask with PermissionRequest for file capabilities, the mandatory deny-only PreToolUse guard for shell, credits as the usage unit, and remote hosts out of scope. It implemented no driver and no alternate transport. The size below is the landed size of the investigation together with the amendment to this document (mono#4162); that pull request exceeded the per-entry line limit.

Major deliverables:

1. Reproducible trial matrix with commands, versions, redacted records and observed versus unsupported properties.
2. Launch, control and accounting contracts with a feasibility verdict, amended into this design and the dependent scopes.

Likely changed files:

- `tools/boss/docs/investigations/kiro-driver-qualification.md` (new)
- `tools/boss/docs/investigations/kiro-hook-and-accounting-followup.md` (new)
- `tools/boss/docs/investigations/kiro-driver-artifacts/*` (~8 new evidence files)
- `tools/boss/docs/designs/add-kiro-kiro-cli-as-a-worker-driver.md`

Landed size: 11 files / ~1714 changed lines (1621 additions, 93 deletions), over the 1,500-line per-entry limit

Effort hint: large

Dependencies: none

Scope: in-scope

### Implement guarded Kiro launch and host admission

Entry condition: the conditional verdict above is recorded, and the baseline CLI is installed and signed in on a local Mac. Add the driver entry point with a private per-run Kiro home, the ask-mode agent profile, pinned-version and login preflight, and the configuration-integrity check that gates the brief. This entry also carries the measurements the design assigns to the launcher: where the credential lives and how it refreshes, including expiry and two runs at once; confirmation of the merged configuration-scope list against the installed version; and a verified, supported setting that disables automatic updates. Admission is local only: a remote host fails with an explicit not-supported reason. Keep the driver unregistered for production; exercise the real entry point through driver fixtures and isolated launch tests, so this is an exercised vertical launch capability and not an unused abstraction.

Major deliverables:

1. Private per-run Kiro home and ask-mode profile, pinned-version and login preflight with actionable errors, the remote-host not-supported failure, and a verified automatic-update suppression setting that admission requires.
2. Recorded measurements of the credential location and refresh behavior (expiry, refresh failure, two runs at once on one login) and of the merged configuration scopes on the installed version, with committed evidence. The credential strategy and the integrity check's scope list are fixed from these records; if a scope cannot be excluded, amend this design.
3. Launch and resume integrity check that withholds the brief on mismatch, with Bazel tests for foreign hooks, digest drift, an early-allow hook, restricted worker kinds and startup failure before brief delivery.

Likely changed files:

- `tools/boss/engine/driver/src/kiro.rs` (new)
- `tools/boss/engine/driver/src/kiro/{environment,home,profile,hooks,integrity,pane_command,classify_error,tests}.rs` (~8 new files)
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/initial_prompt.rs`
- `tools/boss/engine/driver/src/initial_prompt.py`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/docs/investigations/kiro-driver-artifacts/{auth_probe.py,auth-evidence.jsonl,scope-evidence.jsonl}` (~3 new files)
- `tools/boss/docs/investigations/kiro-hook-and-accounting-followup.md`

Estimated size: ~16 files / ~1100 changed lines

Effort hint: large

Dependencies: Qualify Kiro terminal, permissions and usage contracts

Scope: in-scope

### Mediate Kiro tool approvals through shared policy

Entry condition: the guarded launch entry has merged, so a private home, profile and integrity check exist to attach the adapter to. Add the PermissionRequest adapter over the shared Boss policy, and qualify `fs_read`, `fs_write` and `shell` through their enforcement paths in the terminal, committing the evidence. A capability without that evidence stays denied, and if writes or shell cannot be mediated, stop and amend this design. This entry also measures the unanswered-approval deadline and the adapter's reliability with two runs at once, which the design's risks name, and fixes the deadline from that measurement.

Major deliverables:

1. PermissionRequest adapter over shared Boss policy, wired into the profile and the integrity check.
2. Committed terminal qualification evidence for file reads, file writes and shell covering allow, deny, a missing hook and a timed-out hook.
3. Approval deadline and adapter reliability measured with two concurrent runs, with the measured deadline recorded in the design.

Likely changed files:

- `tools/boss/engine/driver/src/kiro.rs`
- `tools/boss/engine/driver/src/kiro/{permissions,permissions_tests}.rs` (~2 new files)
- `tools/boss/engine/driver/src/kiro/{profile,hooks,integrity}.rs`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/host-execution/src/worker/permissions.rs`
- `tools/boss/engine/host-execution/src/worker/tests/permissions_tests.rs`
- `tools/boss/docs/investigations/kiro-driver-artifacts/{terminal_probe.py,terminal-evidence.jsonl,evidence_test.py,README.md}` (~4 files)

Estimated size: ~14 files / ~1000 changed lines

Effort hint: large

Dependencies: Implement guarded Kiro launch and host admission

Scope: in-scope

### Integrate Kiro turn progress and control verbs

Entry condition: the approval adapter entry has merged, so a session can be started with the approval path and integrity check in place. Derive turn state from the native session records, with hook callbacks as corroboration, through the existing driver contracts. Implement the measured terminal behavior: a cancelled turn that ends without Stop, a Stop that names no turn, input delivered only at a confirmed boundary, an interrupt that completes only when the active generation and pending input are both settled, and teardown that does not rely on a single Ctrl-C. This entry also owns the unanswered-approval failure, because it reads the same native records: detect the open prompt, fail the turn with a typed permission-relay failure, stop the run and never select allow. Introduce no other liveness reducer and change no other driver.

Major deliverables:

1. Parent-correlated progress and exactly-once turn boundaries, covering cancellation without Stop, attribution of a Stop that names no turn, replay, and late events across engine restart.
2. Boundary-only prompt and probe delivery, interrupt completion that settles the active generation and pending input, explicit-ID resume with the integrity check rerun, and owned-process teardown with failure classification.
3. Unanswered-approval detection with a bounded deadline, a typed turn failure and a run stop that never selects allow, with fixture and isolated-engine tests built from committed terminal evidence.

Likely changed files:

- `tools/boss/engine/driver/src/kiro.rs`
- `tools/boss/engine/driver/src/kiro/{progress,turn_boundary,turn_end_recovery,pending_input,approval_watch,progress_tests,control_tests}.rs` (~7 new files)
- `tools/boss/engine/driver/src/kiro/hooks.rs`
- `tools/boss/engine/driver/src/kiro/home.rs`
- `tools/boss/engine/driver/src/kiro/classify_error.rs`
- `tools/boss/engine/driver/src/kiro/testdata/*.jsonl` (~4 new files)
- `tools/boss/engine/driver/BUILD.bazel`

Estimated size: ~16 files / ~1400 changed lines

Effort hint: large

Dependencies: Mediate Kiro tool approvals through shared policy

Scope: in-scope

### Integrate durable Kiro transcripts

Entry condition: turn progress has merged, so transcripts attach to correctly bounded turns. Normalize the measured native session records (`session.json` and `messages.jsonl` under the run's private Kiro home) into existing transcript consumers, retaining execution identity and credit records across resume and teardown. Keep approval and pending-interaction records as evidence of what was asked and how it was answered. Exercise `bossctl agents transcript` through its existing interface; no new RPC verb is needed, and there is no remote retrieval.

Major deliverables:

1. Contained durable transcript resolution and normalization for text, tools, approvals, errors and credit records.
2. Replay, truncation, redaction and retention coverage using real captured terminal records.

Likely changed files:

- `tools/boss/engine/driver/src/kiro.rs`
- `tools/boss/engine/driver/src/kiro/{transcript,transcript_tests}.rs` (~2 new files)
- `tools/boss/engine/driver/src/kiro/home.rs`
- `tools/boss/engine/driver/src/kiro/testdata/transcript.jsonl` (new)
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/core/src/conformance/native_transcript.rs`

Estimated size: ~7 files / ~700 changed lines

Effort hint: medium

Dependencies: Integrate Kiro turn progress and control verbs

Scope: in-scope

### Persist provider credits with explicit provenance

Entry condition: the credit decision above is recorded; no measurement is outstanding for storage. Extend run-cost storage with a nullable provider-credit amount and its unit, keeping the main, auxiliary and delegated portions apart with their source. Credits are stored beside the token classes and dollars, never inside them: a Kiro run writes no token column, and nothing in this entry converts one unit into another. Replacement is idempotent and keyed on session and turn identity, not on comparing amounts. This is the storage capability used by the usage entry; migration and persistence round-trip tests exercise it independently, and existing records are preserved.

Major deliverables:

1. Credit unit, portion and provenance storage values, with an independent UTC migration and bootstrap/upgrade support.
2. Round-trip and replay tests proving unknown stays unknown, token classes stay unset for a credit-only run, replacement is idempotent, and existing drivers' data is unchanged.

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

### Capture Kiro usage and report credits in the CLI

Entry condition: durable transcripts and credit persistence have merged. Fold the native credit records into incremental cost capture, and show credits as credits in the `boss cost` reports. Token totals, ratios, rankings and charts leave Kiro runs out and state how many were left out. Nothing converts credits to tokens or dollars, and estimated-dollar views list Kiro as unpriced with a named cause. The protocol fields that carry credits, the excluded-run counts and the unpriced cause land here so the macOS window can consume them in the next entry.

Major deliverables:

1. Deduplicated credit capture with provenance, cumulative replacement and unknown token classes.
2. Protocol and CLI presentation of credits as a separate unit, with credit-only totals, the unpriced cause and the count of Kiro runs left out of token views.
3. Exclusion of Kiro from token totals, ratios, rankings, charts and experiment comparisons with visible counts, and captured-fixture tests for resume/replay, mixed-driver windows and experiment filtering.

Likely changed files:

- `tools/boss/engine/core/src/run_cost.rs`
- `tools/boss/engine/core/src/run_cost/{native,native_tests}.rs` (~2 files)
- `tools/boss/engine/core/src/run_cost/testdata/kiro.jsonl` (new)
- `tools/boss/engine/core/src/cost_report.rs`
- `tools/boss/engine/usage-report/src/{record,rows,fold,classify,series,tests}.rs` (~6 files)
- `tools/boss/protocol/src/types/usage_report.rs`
- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/cli/tests/kiro_cost.rs` (new)
- `tools/boss/cli/BUILD.bazel` (a new `rust_test` target for `kiro_cost`; CLI integration tests are declared one by one)
- `tools/boss/docs/run-token-usage.md`

Estimated size: ~17 files / ~950 changed lines

Effort hint: large

Dependencies: Integrate durable Kiro transcripts; Persist provider credits with explicit provenance

Scope: in-scope

### Show Kiro credits in the Token Usage window

Entry condition: usage capture and CLI reporting have merged, so the protocol already carries credits, excluded-run counts and the unpriced cause. Show credits as credits in the macOS app's Token Usage window: its Breakdown tab (tree, grouped views and run inspector) and its Top runs tab. The token-based Over time and Experiments tabs leave Kiro runs out and say how many were left out. Estimated-dollar views list Kiro as unpriced with the named cause. A stored credit must never display as dollars or as zero tokens.

Major deliverables:

1. Credit presentation in the Breakdown and Top runs tabs, formatted as a separate unit with credit-only totals.
2. Visible excluded-run counts in the Over time and Experiments tabs, and the unpriced cause in dollar views.
3. Formatter and tree-builder tests covering credit-only runs, mixed-driver windows and the excluded counts.

Likely changed files:

- `tools/boss/app-macos/Sources/TokenUsageModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostFormatter.swift`
- `tools/boss/app-macos/Sources/TokenUsageFormatter.swift`
- `tools/boss/app-macos/Sources/TokenUsageTree.swift`
- `tools/boss/app-macos/Sources/TokenUsageWindow.swift`
- `tools/boss/app-macos/Sources/TokenUsageTopRunsView.swift`
- `tools/boss/app-macos/Sources/TokenUsageOverTimeView.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentsView.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageFormatterTests.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageTreeBuilderTests.swift`

Estimated size: ~11 files / ~700 changed lines

Effort hint: medium

Dependencies: Capture Kiro usage and report credits in the CLI

Scope: in-scope

### Register qualified Kiro models with zero allocation

Entry condition: the Token Usage window entry has merged, so a registered driver's runs are accounted in credits from the first run. Register the driver's measured capabilities and the already-qualified model/effort menu, adding Kiro to existing driver selection surfaces with zero allocation. Eligibility is local Mac only: a remote host is never eligible, whatever the allocation says, and an unsupported model or effort fails admission instead of being lowered. Effort is set in the session and confirmed from the terminal before the brief, except Amazon Ergo which records effort as unsupported. Declare no awaiting-input capability. Declare Kiro not applicable to every token experiment, so its launches record `not_applicable`. Preserve all existing shares on fresh configuration, upgrades and explicit settings edits.

Major deliverables:

1. Driver registration with capability declarations, wiring the qualified model and reasoning menu already implemented in `kiro/model_menu.rs`, and in-session effort confirmation.
2. Zero-default allocation, local-only eligibility and token-experiment inapplicability across selection surfaces, without changing any existing weight.
3. Owner setup documentation for install, sign-in, the pinned version and credits, with tests proving zero-share and remote-host exclusion.

Likely changed files:

- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/src/kiro.rs`
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/feature-flags/src/experiments.rs`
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
- `tools/boss/docs/token-experiments.md`

Estimated size: ~17 files / ~1050 changed lines

Effort hint: medium

Dependencies: Show Kiro credits in the Token Usage window

Scope: in-scope

### Verify Kiro through the genuine Boss execution path

Entry condition: registration has merged with zero allocation. Run the completed integration in an isolated Boss engine with actual Kiro on a local Mac. Exercise dispatch, the integrity-gated brief, an allowed and a denied call for every exposed capability, a missing and a timed-out approval adapter, probes, Escape cancellation with input pending, resume after engine restart, transcript retrieval, credit capture and its presentation in the CLI and the Token Usage window (through an isolated capture instance), and teardown. For remote hosts, confirm only that admission refuses them. This gate blocks owner enablement; it does not gate the implementation entries before it.

Major deliverables:

1. Real end-to-end evidence and regression fixtures covering every goal, including auth expiry, a refused launch on configuration mismatch, and a permission-relay failure that ends the run with no tool run.
2. Acceptance ledger reconciling observed credits with stored and reported credits in the CLI and the Token Usage window, and recording each capability's qualification status, Kiro's absence from token comparisons and the unchanged zero allocation; any missing mandatory property remains a failed acceptance item.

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
