# Runbooks: steps that check themselves and that agents can do

- **Date:** 2026-12-31
- **Status:** Proposed design
- **Related docs:** [Boss iOS app: automated release process and TestFlight delivery](boss-ios-app-release-process-and-testflight.md), [Release Boss iOS to TestFlight](../runbooks/boss-ios-testflight-release.md), [CI worker host runbook](../../../remote-execution/runbooks/ci-worker-runbook.md), [Engine as a Service](engine-as-a-service-networked-engine-api-with-a-remote-coordinator-chat.md), [Task persistence, parking, and autonomous progression](task-persistence-parking-and-autonomous-progression.md)

Required setup and operational work in Boss — registering Apple portal identifiers, loading Buildkite cluster secrets, or onboarding a new CI machine — currently arrives either as static prose inside a human-owned task or in a standalone localhost checklist script where ticks are unverified claims. This design makes Runbooks the first-class interaction surface for `human_driven` setup and operations tasks: Markdown steps persist their run state in the engine, run read-only machine checks that tick themselves when reality matches, and execute eligible automated steps after explicit owner approval for anything that changes an outside service. When implemented, the repo owner and automated actions work through one live surface where verified state is distinct from claims, secrets never pass through chat or logs, and downstream tasks unblock automatically once every step verifies.

**Summary verdict:** Keep one GitHub-readable Markdown format (extending `ci-worker-runbook.md`'s `- [ ] Title {#id who=...}` step headers with fenced `runbook-check` and `runbook-act` blocks) for both inline task briefs and reusable repository files (`tasks.doc_path`), while storing all per-run state, redacted check evidence, and audit history in `WorkDb` bound 1:1 to `human_driven` tasks. Use the owner-chosen **Split Workbench** screen design on Mac (chosen 2026-12-31 from the clickable prototype in PR #5875): a persistent left step outline with `All` / `Needs you` / `Agent steps` filters, the selected step's workbench on the right, and a private terminal in the window (defaulting to **Below**; final placement `Below`, `Beside`, or `Drawer` is still open). Treat PR #5875's `RunbookPrototype` strictly as a reference with zero production imports, and keep PR #5875 unmerged to be closed once the real screen and terminal ship (per owner decision, 2027-01-01; no prototype-deletion task is in the plan). Ship the smallest v1 that makes Boss iOS TestFlight setup self-checking and collaborative on Mac across 14 focused single-capability PRs: pure parser/linter crate, `WorkDb` persistence behind `RUNBOOK_SURFACE` (with no unused Phase-2 trust columns, plus undo of `UNVERIFIABLE_DONE`), read-only check runner covering the five TestFlight check kinds (`engine_state`, `asc_api`, `buildkite_api`, `apple_signing_files`, `composite`, plus `none`) with REST cluster-secret list+policy checks, active-build polling, hourly-schedule-safe build matching on `S7`, and `BossFullVersion` build-number binding on `S8`, typed `boss.client.v1.RunbookService`, `BossClientKit` local Unix-socket transport, single-step approved declarative action runner behind `RUNBOOK_STEP_AGENT`, then three Mac Split Workbench PRs (read-only workbench and navigator, local `Security.framework` signing verification, approval and agent-action states), Keychain-authenticated Buildkite secret uploader using `write_secrets` / `read_secrets_details` / `read_clusters`, authoring lint enforcement behind `RUNBOOK_AUTHORING_GATE` plus the converted TestFlight runbook, and three private-terminal PRs (panel with privacy and close confirmation, **Put in terminal** with prompt readiness, post-command checking). Defer nine single-capability Phase-2 entries: iPhone Runbook UI, `"Do everything you can"` wave execution over declared actions, sandboxed `command_probe` / `ssh_probe` checks + trust approval, extracting `serve.py`'s Markdown parser into a Python library, moving the parser tests and migrating its three consumers onto that library, multi-host target selection + `ci-worker-runbook.md` migration, removing `serve.py`'s state store/HTML renderer/HTTP server, deleting the leftover `serve.py` re-export shim, and bounded ACP model-driven step sessions. Drop and replace the held clickable `- [ ]` task-description checkbox change.

## Scope vs. the ask

1. **What was asked** — Project goal: _"Required setup and operations are shown as a runbook that a person and agents complete together: steps are saved, check themselves where possible, and an agent does the ones it can, with approval for anything that changes an outside service."_ Design brief: start from `tools/remote-execution/runbooks/ci-worker-runbook.md`, `serve.py`, and `human_driven` tasks in Review's Needs Attention; design against both Boss iOS TestFlight setup (`tools/boss/docs/runbooks/boss-ios-testflight-release.md`) and CI worker host onboarding (`ci-worker-runbook.md`); settle definition vs. run, step states, read-only checks, agent execution with outside-service approval, command/secret safety, Mac and iPhone surfaces (with half-done TestFlight screens), and authoring rules; _"Prefer the smallest first version that makes the TestFlight example useful: persistent steps, the first few kinds of check, and an agent doing one step after approval. List what is left for later"_; use the typed RPC service rather than ad hoc messages; and decide whether the held change turning `- [ ]` items in task descriptions into real checkboxes is still wanted or replaced.

   Added by the repo owner on 2026-12-31, while this design was in review: _"the runbook ... should offer me a terminal (using ghostttykit) as part of the window, since sometimes I need to run commands to fulfil steps."_ The follow-up asks for it in the first version on the Mac, with these rules: a command from a runbook is typed at the prompt and never run for the owner; the step's check can run by itself after a command finishes; the terminal is private to the owner; agents do not use it; a session to another machine is offered but not started; and closing it while something is running asks first.

   Chosen by the repo owner on 2026-12-31 after trying the clickable prototype in PR #5875: _"split workbench feels like the best option. Let's use this as the design."_ Two terminal requirements were also found while trying the prototype: **Put in terminal** must wait until the shell is at its prompt so a multi-line command can never partly run by itself, and a finished command triggers the step's real check — a command that failed must never tick the step.

2. **What this design solves** — Turns `human_driven` setup and operations tasks into persistent, self-checking collaborative runbooks over `boss.client.v1.RunbookService`, delivering the complete 8-step TestFlight setup loop on Mac in v1 using the settled Split Workbench layout, with the owner's own terminal inside the window (defaulting to **Below**; placement still undecided) and PR #5875 kept open as reference to be closed unmerged once the real screen ships (14 single-capability v1 tasks total), plus nine single-capability deferred Phase-2 tasks (iPhone Runbook UI, wave execution over declared actions, `command_probe`/`ssh_probe` checks + trust approval, extracting `serve.py`'s parser into `runbook_parser.py`, moving the parser tests and migrating its three Python consumers onto that library, multi-host selector + `ci-worker-runbook.md` migration, removing `serve.py`'s state store/HTML/HTTP server, deleting the leftover `serve.py` re-export shim, and ACP model-driven step sessions).

3. **Scope changes** —
   1. **Decision S1 (Scope v1 to Mac single-target runbooks and the five TestFlight check kinds; defer the iPhone Runbook screen, executable `command_probe` / `ssh_probe` checks + trust UI + multi-host `serve.py` retirement, and `"Do everything you can"` wave execution to Phase 2):** Following _"Prefer the smallest first version that makes the TestFlight example useful: persistent steps, the first few kinds of check, and an agent doing one step after approval"_, `boss-runbook-format` parses `classes:`, `hosts:`, and `hosts=` front matter/attributes from day one so the grammar never forks, while v1 runtime execution ships only what TestFlight exercises: single-target runs, the five v1 check kinds (`engine_state`, `asc_api`, `buildkite_api`, `apple_signing_files`, `composite`, plus `none`), active-build polling, and the Mac Runbook tab. In v1, executable probe/shell blocks (`command_probe`, `ssh_probe`, shell actions) are refused outright at parse/check time, `github_api` checks are omitted until a runbook needs them, and the iPhone Runbook screen is deferred because TestFlight Step `S8` self-checks automatically through the phone's existing `SessionService.Handshake` while Step `S7` can be approved on the Mac.
   2. **Decision S2 (In v1, `"Do this for me"` executes a fixed, declared service action after owner approval rather than spawning an open-ended LLM model session; defer ACP model-driven step sessions to Phase 2):** The brief asks for _"an agent doing one step after approval."_ Every automated step in TestFlight (`S4` creating the `Boss Internal` beta group, `S6` creating the inert Buildkite pipeline and hourly schedule, and `S7` setting `BOSS_IOS_TESTFLIGHT_ENABLED=1` and starting a `main` build) is a fixed REST operation against App Store Connect or Buildkite. Running declared typed actions (`asc.create_internal_beta_group`, `buildkite.upsert_pipeline`, `buildkite.set_env_and_create_build`) through the SHA-256 external-mutation approval gate delivers deterministic diff previews with zero model-token spend or open-ended tool loops in v1, while general headless ACP model sessions (`agent_prompt` + `propose_step_mutation` + host capability grants) are deferred to Phase 2 alongside multi-host diagnostic steps.
   3. **Decision S3 (Drop and replace the held clickable `- [ ]` task-description checkbox change):** Do not land clickable checkboxes that rewrite `- [ ]` to `- [x]` in `tasks.description`. Mutating task descriptions conflates unverified claims with verified state, breaks on repository-backed runbooks (`tasks.doc_path`), collides with concurrent brief drafts, and brings back manual claim-ticking where machine checks belong. Ordinary GFM task lists in non-runbook prose remain read-only.
   4. **Decision S4 (Add a private terminal to the v1 Mac runbook window — new scope, for owner signoff):** The original brief did not include a terminal; the owner's 2026-12-31 request quoted above adds it and asks for it in v1. Entries 12–14 add the terminal as three single-capability PRs (panel + privacy + close confirmation; **Put in terminal** with prompt readiness; post-command checking), taking the v1 plan to 14 tasks. Per the owner's 2027-01-01 decision, PR #5875 stays unmerged as reference and is closed once Entries 7–9 and 12–14 ship, so no prototype-deletion task is planned. The terminal builds on the finished Runbook tab and nothing else in the TestFlight loop waits for it, so TestFlight setup can be used before the terminal lands. Following the 2026-12-31 prototype walkthrough, `Boss.app` checks the finished command's exit status **locally in memory** so a failed command never triggers a tick, and waits for the shell's prompt signal before typing; the rest of Boss (logs, RPCs, `WorkDb`, and chat) still receives only _"a command finished"_ (never the command, its output, or its exit code). A small shell hook written for Boss supplies the prompt/finish marks rather than Ghostty's own zsh script, which is GPLv3.

4. **Not delivered** — A general-purpose workflow engine (no loops, arbitrary branching scripts, cron triggers, or cross-task orchestration beyond Boss's existing `work_dependencies`); manual checkboxes on steps that have a machine check; Markdown runbook editing or local `.p12` file-picker flows on iPhone; `github_api` checks (until a concrete runbook requires them); a terminal on iPhone; any way for an agent to read or type in the runbook terminal, or for a runbook to run a command there without the owner pressing Return; saved terminal history; and automatic check detection of non-blocking Apple Paid Applications tax/banking amendments that Apple's App Store Connect REST API does not expose (detailed in Walkthrough 1, Step S1).

## Goals

- Present `human_driven` setup and operational tasks as an interactive Runbook inside Boss (not a second to-do list), surfacing in **Review ▸ Needs Attention** once task prerequisites settle and completing the task when every applicable step is verified.
- Separate the immutable Markdown runbook definition (inline in `tasks.description` or reusable in git via `tasks.doc_path`) from engine-owned per-run state (`WorkDb`), preserving completed step state across prose edits and step reordering.
- Keep claims strictly separate from verified truth: read-only checks with hard timeouts and secret redaction tick steps `CHECKED` automatically, surface `FAILED` reasons and `REGRESSED` (_"was true, no longer passes"_) drift, and mark genuinely uncheckable steps (`kind: none`) distinctly.
- Execute eligible automated steps (`"Do this for me"` single-step declared actions in v1; ACP model sessions and `"Do everything you can"` wave execution in Phase 2), pausing with an exact mutation preview for owner approval before changing any outside service, spending money, or taking an irreversible action, handing back incomplete work cleanly, and letting the step's own check — never the action runner's claim — decide completion.
- Enforce command and secret safety: untrusted PR, web, or unapproved agent text never runs commands automatically (v1 refuses executable shell probes outright; Phase 2 gates them on trusted `main` or one-click digest approval), and secrets flow directly from the person to their destination store without entering chat, logs, transcripts, or `WorkDb`.
- Give the owner a real terminal inside the Mac runbook window for steps that need commands: it types a step's command without running it, lets the step check itself when a command finishes, and keeps what is typed and shown private to the owner.
- Serve clients exclusively over typed `boss.client.v1` gRPC RPCs (`RunbookService` + `NavigatorCard.runbook`), gate every new external call, action runner, and authoring refusal behind a runtime `KillSwitch`, and mechanically require machine checks on multi-step `human_driven` tasks.

### Goal metrics

None of these holds today:

1. **Self-checking TestFlight runbook end-to-end:** All 8 steps of `tools/boss/docs/runbooks/boss-ios-testflight-release.md` parse cleanly, persist in `WorkDb`, and transition to `CHECKED` strictly via the five v1 check kinds (`asc_api`, `apple_signing_files`, `buildkite_api`, `composite`, and `engine_state: paired_device_connected`) with **0** manual ticks and **0** secret values read, logged, or stored in `WorkDb` (today: prose-only document with 0 machine checks and manual `boss task complete`).
2. **External-mutation approval enforcement:** 100% of external-service mutations (`buildkite`, `asc`) block in `AWAITING_APPROVAL` displaying the exact target and payload digest, refuse execution without a matching `ApproveStepAction(proposal_sha256)`, and transition to `CHECKING` rather than `CHECKED` when the action exits (today: no step-level action runner or external-service approval card exists).
3. **Zero legacy wire growth:** **0** new variants added to `boss_protocol::FrontendRequest` or `FrontendEvent`; 100% of runbook reads and mutations travel over `boss.client.v1.RunbookService`.
4. **Authoring gate against `"please verify"` lists:** With `RUNBOOK_AUTHORING_GATE` enabled, 100% of multi-step `human_driven` task proposals lacking `{#id}` step headers and `runbook-check` declarations (or an explicit `kind: none` reason) are rejected synchronously at proposal/plan validation time.
5. **Terminal that never acts or shares by itself:** Across single-line, multi-line, trailing-newline, carriage-return, and comment/heredoc test commands (including when clicked while the terminal is still closed), **Put in terminal** hands **0** line-break or control bytes to the terminal, never auto-types into a running command, and **0** commands start before the owner presses Return. It applies one prompt-readiness rule across all five cases: (a) first line at the local shell waits for `OSC 133;A` before `PS1` (refusing and offering **Copy** if absent); (b) next line of an unfinished loop, open quote, or here-document waits for the zsh hook's `OSC 133;A;k=s` continuation mark on `PS2` (refusing and offering **Copy** if absent); (c) next separate line while a previous command is still running (`133;C` without `133;D` or `133;A;k=s`) waits for `133;D` then `133;A` without typing ahead (**Cancel waiting** types nothing); (d) another foreground program refuses by default, names the program, and types one line only after explicit **Type Anyway** confirmation (default **Cancel**); and (e) an open `ssh <host>` session with no prompt marks (whose initial **Open session to `<host>`** follows (a)) never auto-types or hangs on `133;A`, warns that no prompt marks are available, and types one line only after explicit **Type Line** confirmation. A command exiting `0` triggers the step's real check (ticking `CHECKED` only if the check passes, with **0** further clicks), while a failed command (`exit_code != 0`) or unknown status triggers **0** ticks; and **0** bytes of terminal text or exit codes appear in logs, `WorkDb`, RPCs or chat unless the owner sends a selection (today: the runbook window has no terminal, so every command is copied to another app and every check waits for the owner to come back and ask for it).

## Non-goals

- Building a general workflow/DAG orchestrator (retries with custom backoff DSLs, loops, conditionals beyond `hosts=` target filtering and `after=` step prerequisites, or background daemon jobs when no task is active).
- Creating a standalone Runbooks backlog separate from Boss tasks (`tasks` with `human_driven = true` remain the single unit of scheduling and dependency blocking).
- Allowing manual check-off overrides on verifiable steps (if a step's check is wrong, fix the check definition in the runbook rather than teaching people to bypass failing checks).
- Turning the runbook terminal into a second agent surface or a recorder (no agent access, no transcript, no replay, no "run this step's commands for me" button).
- Supporting arbitrary secret storage inside `WorkDb` (Boss never becomes a general password manager; secrets go straight to Buildkite, Apple Keychain, or `tools/boss/credential-store`).
- Desktop authoring or local Mac Keychain/file-picker actions on iOS (`app-ios` in Phase 2 focuses on live progress, check refresh, remote step approval, `check=none` physical step confirmation, and asking the coordinator about a step).

## Starting point and the held checkbox change

### What we keep and retire from `ci-worker-runbook.md` and `serve.py`

[`ci-worker-runbook.md`](../../../remote-execution/runbooks/ci-worker-runbook.md) (4,877 lines covering 15 macOS, local Linux, and Azure Spot hosts) and [`serve.py`](../../../remote-execution/runbooks/serve.py) (1,629 lines) proved several durable ideas in daily fleet work:

| Aspect in `ci-worker-runbook.md` + `serve.py`                                                                                          | Decision                        | Rationale                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| :------------------------------------------------------------------------------------------------------------------------------------- | :------------------------------ | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Markdown step header `- [ ] Title {#id who=... hosts=...}` with indented child blocks (prose, tables, fenced code with `Copy` buttons) | **Keep & extend**               | Reads cleanly on GitHub and in plain editors while giving parsers stable `#id` anchors that survive reordering and section edits.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| Front-matter `classes:` and `hosts:` mappings, `hosts=` step filtering (matching host name, class, or OS), and `<host>` substitution   | **Keep**                        | Expresses a 15-host heterogeneous runbook in one file without duplicating sections per machine. Parsed by `boss-runbook-format` in v1; multi-host UI selector lands in Phase 2.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| Run state stored outside git, keyed by stable `step_id`, retaining retired IDs harmlessly                                              | **Keep (move to `WorkDb`)**     | State edits never dirty git working copies or collide across concurrent runs. Moving state from `~/.local/state/ci-runbook/<host>.json` into `WorkDb` binds runs to Boss tasks, audit logs, and remote iOS clients.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       |
| `who=` vocabulary (`at-mac`, `laptop`, `browser`, `screen-sharing`, `claude`)                                                          | **Keep & normalize**            | Normalize primary actor semantics to `person`, `agent`, and `either`, while preserving `at-mac`, `laptop`, `browser`, and `screen-sharing` as human location badges (`who=person` subtypes) and accepting `who=claude` as a backward-compatible alias for `who=agent`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| Unverified ticks (`POST /api/tick/<host>/<id>`) and standalone localhost Python HTTP server                                            | **Replace & retire in Phase 2** | Ticks in `serve.py` are claims with no verification, no secret redaction, no approval gate, and no Needs Attention integration. `serve.py` stays untouched during v1 while TestFlight proves single-target runbooks; Phase 2 (Entries 17–22) lands `command_probe`/`ssh_probe` checks (Entry 17), extracts the Markdown parser into `runbook_parser.py` (Entry 18) and moves the parser tests plus migrates `serve`'s three Python consumers onto that library (Entry 19), adds multi-host selection and imports `~/.local/state/ci-runbook/*.json` as `legacy_claim` metadata (Entry 20), removes `serve.py`'s state store, HTML renderer, and HTTP server plus docs and server tests and rewrites the walkthrough test's HTTP case against the parser (Entry 21), and deletes the leftover `serve.py` re-export shim (Entry 22) while keeping `runbook_parser.py` so every entry stays under the 1,500-line plan limit. |

### Relationship to `human_driven` tasks (one task model, one attention surface)

`human_driven` tasks already exist in `WorkDb` (`tasks.human_driven = 1`): dispatch admission refuses to spawn a Cube PR worker on them (`tools/boss/engine/work-db/src/dispatch/execution.rs`), `boss task complete` requires a human actor and summary, and `navigator_projection.rs` classifies unblocked `Todo | Active` `human_driven` rows as `nav::Wait::HumanWork` so Review's **Needs Attention** surfaces them once their `work_dependencies` prerequisites settle.

A runbook is **how a `human_driven` task is rendered and completed**, never a parallel work-item table:

1. While upstream implementation PRs (for example, landing `//tools/testflight` and `.buildkite/pipeline-boss-ios-release.yml`) are still open, the dependent `human_driven` setup task sits quietly in Backlog (`WaitingDependency`).
2. The moment its prerequisite tasks reach `done`, the task enters **Review ▸ Needs Attention**, the engine initializes its `runbook_runs` row and evaluates initial read-only checks (when `RUNBOOK_SURFACE` is on), and clicking the card opens `WorkNavigatorDetail` directly to the **Runbook** tab (`NavigatorDetailSlot.runbook`).
3. When every applicable step reaches `CHECKED` (all steps machine-verified), the engine transitions the `human_driven` task to `done` automatically with a structured completion summary of the verified checks and unblocks any downstream tasks via the existing dependency cascade. If one or more steps used `kind: none` (`UNVERIFIABLE_DONE`), the Runbook banner presents a single **Complete task** button so a human explicitly signs off on the unverified step(s).

### Verdict on the held `- [ ]` task-description checkbox change

A small change currently on hold turns `- [ ]` items inside task descriptions into clickable checkboxes. **It is replaced by Runbooks and should be dropped rather than landed as a first piece:**

1. **Mutating `tasks.description` corrupts the definition/run boundary.** Rewriting `- [ ]` to `- [x]` inside `tasks.description` mixes run state into definition text, conflicts with `WorkNavigatorBrief` live drafts, and cannot work at all for reusable repository-backed runbooks (`tasks.doc_path` pointing at `tools/boss/docs/runbooks/...`), where ticking a step must never modify tracked git files.
2. **It reintroduces manual claim-ticking where checks belong.** Making bare `- [ ]` lines clickable encourages authors and agents to keep filing unverified prose checklists instead of `{#id}` steps backed by machine checks, directly contradicting _"do not bring back ticking by hand where a check can do it."_
3. **Zero UI or data-model code transfers.** A runbook step row renders a 9-state verification badge, live check evidence, copyable code snippets, `Check now`, `Do this for me` / `Approve`, direct secret upload, and `Ask about step…` — none of which builds on toggling a character offset inside `Textual`'s `AttributedString`. Non-runbook Markdown briefs keep rendering `- [ ]` / `- [x]` as read-only GFM glyphs.

## Alternatives considered

### Alternative A: Interactive `- [ ]` checkboxes mutating Markdown + agent HTTP/RPC tick claims

Extend `serve.py`'s claim model into Boss: render `- [ ]` items as clickable checkboxes (storing ticks in `tasks.description` or a `{task_id, step_id, ticked_by}` table) and give agents a `TickRunbookStep` RPC to mark steps done after running commands.

- **Why rejected:** A tick records only that a human or agent _believed_ an action succeeded. In practice (`flunge` builds `#220`–`#224` and `#315`), setup steps routinely look done while an agreement gate, mismatched `.p12`/profile certificate SHA-1, or missing cluster secret ACL silently breaks the release. Moreover, once a step is ticked by claim, nothing ever detects regression (`REGRESSED`) when a certificate expires, a pending Apple agreement appears, or someone flips `BOSS_IOS_TESTFLIGHT_ENABLED=0`. Precedent check: `serve.py` used claim-ticking only because it was a zero-dependency local Python script with no access to Boss's `credential-store`, `paired_clients`, or `//tools/testflight`; inside Boss, the engine has direct read access to those exact sources.

### Alternative B: Dispatch automated runbook steps as ordinary Cube PR workers

Reuse `ExecutionRunner` as-is by spawning a Cube repository worker (`jj` workspace lease + `tools/test-sandbox`) whenever the owner clicks **Do this for me** on a step.

- **Why rejected:** Normal Cube workers are intentionally sandboxed for **repository code changes that end in a GitHub PR**: their `HOME` is isolated, `tools/test-sandbox` blocks host credentials, they hold no Buildkite admin token, App Store Connect API key, Azure CLI login, or host `SSH_AUTH_SOCK`, and their completion gate requires a non-empty `jj diff` and a PR. Runbook steps configure external services (`Buildkite`, `App Store Connect`, `Azure`) or remote hosts over SSH after code has _already_ merged to `main`. Forcing runbook steps through Cube workspaces either punches holes in the PR-worker sandbox or fails every external API call. Precedent check: Boss already separates PR workers from engine-hosted operator execution (`tools/boss/engine/coordinator-chat` and `acp-worker`); a dedicated `RunbookStepRunner` keeps Cube PR workers strictly hermetic.

### Alternative C: Arbitrary shell scripts for every check instead of typed check adapters + Phase-2 trust-gated probes

Follow CI pipeline syntax by making every step's check a raw `sh -c "..."` shell block evaluated on open.

- **Why rejected:** Evaluating arbitrary shell on open creates an immediate code-execution hazard whenever a task brief or unmerged PR contains a runbook, forcing a manual "Approve shell script" gate in front of _every_ runbook open — even for routine Buildkite, App Store Connect, or Boss `paired_clients` checks. Worse, raw shell scripts must be handed API keys in environment variables (risking accidental stdout leakage into check evidence) and cannot wake event-driven on internal engine events (such as `SessionService.Handshake` when the TestFlight iPhone connects). Typed read-only adapters (`engine_state`, `asc_api`, `buildkite_api`, `apple_signing_files`, `composite`) inject credentials inside the Rust transport, restrict HTTP verbs to `GET`, extract only non-secret fields, and allow v1 to ship with **zero shell execution**, reserving trust-gated `command_probe` / `ssh_probe` strictly for Phase 2 (`ci-worker-runbook.md`).

### Alternative D: Structured YAML/JSON workflow files instead of GitHub-readable Markdown

Define runbooks in `.runbook.yaml` files (or JSON blobs in `WorkDb`) rather than Markdown documents.

- **Why rejected:** Both existing runbooks in this repository — [`boss-ios-testflight-release.md`](../runbooks/boss-ios-testflight-release.md) and [`ci-worker-runbook.md`](../../../remote-execution/runbooks/ci-worker-runbook.md) — carry rich operational prose, architecture rationale, tables, warning callouts, and recovery notes that engineers read directly on GitHub and in code review diffs. Moving definitions to YAML degrades prose into escaped multi-line strings and breaks GitHub rendering. Keeping valid CommonMark/GFM with `{#id ...}` step headers and fenced `runbook-check` / `runbook-act` YAML blocks gives machine-parseable precision while remaining clean, readable Markdown on GitHub.

### Alternative E: Other ways to give the owner a terminal

Four other shapes were considered for running a step's commands on the Mac.

- **Copy only, with commands run in a separate terminal app:** Works today and stays available as `Copy`. **Why rejected as the only way:** Boss cannot tell when a command finishes in another app, so every step needs a trip back and a click, which is what the owner asked to avoid.
- **A Run button that types the command and presses Return:** **Why rejected:** It breaks the owner's rule that they read a command and run it themselves. It also means runbook text, which can come from an unmerged branch, would execute with the owner's own logins.
- **Bundle Ghostty's own shell integration scripts:** They emit the "command finished" signal this design needs. **Why rejected:** The zsh script is GPLv3 (it is derived from Kitty's), and Ghostty finds the scripts through a resources folder that would also change how the worker and coordinator panes start. A small first-party hook used only by this terminal gives the same signal.
- **Host the shell in `tmux`, so it survives an app restart:** **Why rejected:** A `tmux` server keeps the screen contents where any process of the same user can read them (`tmux capture-pane`), which breaks the privacy rule.

## Chosen approach

### 1. Architecture and definition vs. run

The subsystem splits cleanly across four focused boundaries with one-directional dependency edges and zero new code inside `engine/core` or legacy `engine.sock`:

```mermaid
flowchart LR
    MD["Markdown Definition<br/>(tasks.description or tasks.doc_path)"] --> FMT["boss-runbook-format<br/>(pure parser, digests, linter)"]
    FMT --> WDB["work-db<br/>(runbook_runs, step_states, events)"]
    FMT --> CHK["runbook-checks<br/>(5 v1 read-only adapters & active-build poller)"]
    FMT --> ACT["runbook-step-runner<br/>(approval preview, SHA-256 gate, declared actions)"]
    ACT -->|"post-action trigger"| CHK
    CHK -->|"sole writer of CHECKED"| WDB
    ACT -->|"claims, proposals, handbacks"| WDB
    WDB --> GRPC["client-grpc: RunbookService<br/>(boss.client.v1 over engine.grpc.sock & Tailscale TLS)"]
    CHK --> GRPC
    ACT -->|"StepActionExecutor trait"| GRPC
    GRPC --> KIT["BossClientKit<br/>(UDS + TLS transport, RunbookStreamStore)"]
    KIT --> MAC["app-macos (v1)<br/>(Navigator Runbook tab, local signing verifier, Keychain secret writer, private terminal)"]
    KIT -.->|"Phase 2"| IOS["app-ios (deferred)<br/>(Runbook sheet & mobile approval)"]
```

**Typed gRPC transport across Mac and iPhone (`BossClientKit` over `engine.grpc.sock`):** Following _"Calls between components use the typed RPC service, not new ad hoc messages"_, `app-macos` connects to `<state_root>/engine.grpc.sock` (which `engine/app` already binds alongside `engine.sock`, authenticating local processes via kernel `LOCAL_PEERPID`) by adding a `.unixDomainSocket(path:)` plaintext transport option to `BossClientKit` (`//tools/boss/app-ios/ClientKit:boss_client_kit`, which already compiles for both `@platforms//os:macos` and `@platforms//os:ios`). `app-macos` (v1) and `app-ios` (Phase 2) therefore share one protobuf contract and one `RunbookStreamStore` implementation with zero new `FrontendRequest` or `FrontendEvent` variants.

**Decoupling self-checking UI from step-action execution (`StepActionExecutor` seam):** `client-grpc` depends on a narrow `StepActionExecutor` trait rather than concrete `runbook-step-runner`. Before `runbook-step-runner` is wired (or whenever the `RUNBOOK_STEP_AGENT` kill switch is `off`), a default `UnconfiguredStepActionExecutor` omits `"runbook-step-agent/1"` from `SessionService.Handshake` and answers `StartStepAgent`, `ApproveStepAction`, and `CancelStepAction` with `FAILED_PRECONDITION` (`DISABLED_FLAG_TRAILER = "runbook_step_agent"` when flag-disabled). `app-macos` hides **Do this for me** whenever `"runbook-step-agent/1"` is absent, allowing self-checking runbooks to land and work on Mac without waiting on the action runner.

#### Definition format (`tools/boss/runbook-format`)

One parser handles **both** one-off inline runbooks (written directly in `tasks.description`) and reusable repository runbooks (stored in git, such as `tools/boss/docs/runbooks/boss-ios-testflight-release.md`, and linked via the task's existing `doc_path` / `doc_repo_remote_url` / `doc_branch` columns). A task has a runbook when its linked `doc_path` (or `tasks.description` when `doc_path` is unset) contains YAML front matter with `kind: runbook` or at least one `{#id ...}` step item:

````markdown
---
kind: runbook
title: Release Boss iOS to TestFlight
order: sequential
---

# Release Boss iOS to TestFlight

Short framing prose that renders normally on GitHub and under the Runbook header.

- [ ] Explicit App ID `dev.spinyfin.bossios` exists {#app-id who=person after=agreements}

  Confirm Explicit App ID `dev.spinyfin.bossios` under team `6ZYE3S7J62` in
  [Apple Developer Identifiers](https://developer.apple.com/account/resources/identifiers/list).

  ```runbook-check
  kind: asc_api
  endpoint: /v1/bundleIds?filter[identifier]=dev.spinyfin.bossios&limit=50
  expect:
    exact_field:
      path: data[*].attributes
      where: { identifier: "dev.spinyfin.bossios", seedId: "6ZYE3S7J62" }
  evidence: "Explicit App ID {{seedId}}.{{identifier}} (id {{id}})"
  ```
````

Step grammar rules:

- **Step header (`- [ ] Title {#id attrs...}`):**
  - `#id` (required): `[a-z0-9][a-z0-9_-]{0,47}`, unique in the document, never reused when retired. Displayed in uppercase (`S1`, `APP-ID`) in compact badges.
  - `who` (required): `person` (or `ci-worker-runbook.md`'s physical location refinements `at-mac`, `laptop`, `browser`, `screen-sharing`, all parsed as `ActorKind::Person { location }`), `agent` (with `claude` accepted as a synonym), or `either` (a person can do it directly or click **Do this for me**).
  - `after` (optional): comma-separated `#id` prerequisites (`after=secrets,create-pipeline`). When front matter sets `order: sequential` (default), omitting `after` implies `after=<previous applicable step>`; `after=none` opts an independent step out so it can run early (for example, Step `S6` creating the inert Buildkite pipeline while the person works through Apple portal Steps `S1`–`S5`).
  - `approval` (optional): `required | auto`. Any action mutating an external service, spending money, or marked irreversible is **always** forced to `approval=required` by `runbook-step-runner`, even if the author omitted the attribute.
  - `hosts` (optional): comma-separated target names, classes, or OS tokens from front matter (`hosts=mac`, `hosts=azure-spot`, `hosts=horza,balveda`).
- **Indented step body:** Everything indented at least 2 spaces beneath the `- [ ]` line belongs to that step (prose, links, tables, copyable code fences, plus one `runbook-check` fence and an optional `runbook-act` fence). On GitHub, `runbook-check` and `runbook-act` render cleanly as indented code blocks; in Boss, the Runbook UI strips them out of prose and renders them as live check/action controls.
- **Commands, fill-in values, and applicable hosts:** A code fence tagged `sh`, `bash`, `zsh` or `console` inside a step is a command for the owner; Boss shows it with **Copy** and **Put in terminal**. A name in angle brackets (`<host>`, `<path-to-profile>`), the form `ci-worker-runbook.md` already uses, marks a value the owner must supply. A bracketed name that also has a closing tag in the same block (`<string>…</string>` in an XML file) is ordinary text. No new syntax is needed, and the engine never executes these fences. `boss-runbook-format` lists each step's commands, the values they need, and the host names that apply to the step (resolved from front matter `hosts:` / `classes:` and the step's `hosts=` attribute). `RunbookService` (`WatchRunbook`) sends all three with each step, so the Mac and the iPhone show the same commands and the Mac can offer **Open session to `<host>`** in v1 without re-parsing Markdown in Swift or waiting for Phase-2 target selection.
- **Separate prose vs. check/action digests:** For every step, `boss-runbook-format` computes `prose_sha256` (title + instructional Markdown), `check_fingerprint_sha256` (canonicalized `runbook-check` spec), and `act_fingerprint_sha256` (canonicalized `runbook-act` spec) so editing prose instructions never invalidates finished steps. Because v1 refuses executable probe/shell blocks outright, v1 computes no `executable_blocks_sha256` digest; Phase 2 (Entry 17) adds `executable_blocks_sha256` alongside executable probes.

#### Engine run state (`tools/boss/engine/work-db`)

Run state lives exclusively in `WorkDb` (`state.db`), added in a single UTC-timestamped migration (`YYYYMMDD_HHMM_runbook_runs_and_steps` in `schema_migration_registry.rs`). The v1 schema stores only columns read in v1 — it does **not** create `trust_state` or `approved_executable_sha256`, which Phase 2 (Entry 17) adds in its own migration when executable probes land:

| Table                 | Primary / Unique Keys                          | Key Columns                                                                                                                                                                                                                                                                                               | Purpose                                                                                                                                                                                                      |
| :-------------------- | :--------------------------------------------- | :-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `runbook_runs`        | `id` PK; `UNIQUE(work_item_id, target_key)`    | `work_item_id`, `target_key` (`""` in v1; `<host>` in Phase 2 Entry 20), `source_kind` (`inline_description` \| `repo_doc`), `source_path`, `definition_sha256`, `created_at`, `updated_at`                                                                                                               | Binds a task to its active runbook instance and last reconciled definition digest.                                                                                                                           |
| `runbook_step_states` | `PRIMARY KEY (run_id, step_id)`                | `state` (durable state), `check_kind`, `check_fingerprint_sha256`, `check_stale` (0/1), `last_checked_at`, `satisfied_at`, `regressed_at`, `evidence_summary`, `evidence_detail_json`, `failure_reason`, `claimed_by`, `claimed_at`, `claim_note`, `handback_json`, `pending_proposal_json`, `updated_at` | Current verified state, redacted structured evidence (`S3` local signing facts; `S7` verified TestFlight build numbers read by `S8`), separate claim/handback record, and pending approval payload per step. |
| `runbook_step_events` | `id` PK; index `(run_id, step_id, created_at)` | `run_id`, `step_id`, `event_kind`, `actor`, `proposal_sha256`, `summary`, `detail_json`, `created_at`                                                                                                                                                                                                     | Append-only audit trail of check passes/failures/regressions, approvals, action runs, and definition reconciliations.                                                                                        |

**Load-bearing invariant across mid-run definition edits:** _A step's `CHECKED` state asserts that reality satisfies that step's `check_fingerprint_sha256` contract, keyed by `step_id`, independent of document order or surrounding prose._ When the Markdown definition changes mid-run:

1. **Prose, title, link, or ordering change (`check_fingerprint_sha256` unchanged):** Finished steps (`CHECKED` or `UNVERIFIABLE_DONE`) keep their exact state, `satisfied_at`, and evidence untouched.
2. **Check contract edited (`check_fingerprint_sha256` changed on an already-`CHECKED` step):** Historical `satisfied_at` is preserved, `check_stale = 1` is set, and the engine automatically queues a fresh check evaluation on next open. If the new check passes, `CHECKED` continues seamlessly; if it fails, the step enters `REGRESSED` explaining that the updated check did not pass.
3. **Added or removed steps:** New `#id` steps initialize at `BLOCKED` or `READY` and immediately run their initial open check; removed `#id` rows remain in `runbook_step_states` for audit history and are excluded from active `checked / applicable_total` counts.

### 2. Step states: keeping claims apart from checked truth

Claims (`"action runner finished HTTP call"`, `"person clicked Check now"`) and verified truth (`"check observed the expected external/local state"`) live on separate columns and never share an enum value. Only `runbook-checks` can write `CHECKED`:

```mermaid
stateDiagram-v2
    [*] --> Blocked: after= prerequisites unmet
    [*] --> Ready: prerequisites met (or after=none)
    Blocked --> Ready: prerequisites become Checked / UnverifiableDone
    Blocked --> Checked: open check finds state already true
    Ready --> Checking: open / refocus / terminal command finished / Check now / RecordLocalSigningCheck
    Ready --> AwaitingApproval: Prepare builds external-mutation proposal
    Ready --> AgentRunning: pre-approved / non-external action starts
    Ready --> UnverifiableDone: owner marks done (ONLY when kind=none)
    UnverifiableDone --> Ready: owner clicks Undo mark done
    AwaitingApproval --> AgentRunning: owner clicks Approve
    AwaitingApproval --> Ready: owner clicks Not now
    AgentRunning --> Checking: action exits 0 (claim recorded)
    AgentRunning --> Failed: action hands back with what remains
    Checking --> Checked: check passes (records evidence & satisfied_at)
    Checking --> Ready: passive check (open / refocus / terminal) sees "not set up yet" (never satisfied)
    Checking --> Failed: explicit Check now / post-action check / malformed input fails
    Checking --> Regressed: check fails AND satisfied_at was previously set
    Failed --> Checking: Check now / terminal command finished
    Failed --> AwaitingApproval: StartStepAgent retry after owner repairs credentials
    Regressed --> Checking: Check now / refocus / terminal command finished after repair
    Regressed --> AwaitingApproval: StartStepAgent retry after owner repairs credentials
    Checked --> Checking: periodic / manual re-check
```

Every required condition has a distinct, unambiguous state and presentation:

| State               | Meaning                                                                                 | How entered                                                                                                                                                                               | UI badge & behavior                                                                                                                                                      |
| :------------------ | :-------------------------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `BLOCKED`           | **Cannot start yet**                                                                    | One or more `after=` steps are not yet `CHECKED` / `UNVERIFIABLE_DONE` (and this step's own passive check is not already true).                                                           | Muted lock icon; names exact unmet step IDs (`Cannot start yet · Waiting on S5, S6`).                                                                                    |
| `READY`             | **Ready for you** (`who=person`/`either`) or **Ready for automated step** (`who=agent`) | Prerequisites met; step has not yet been attempted or passive open check saw clean "not created yet" baseline.                                                                            | Highlighted border (`Your turn` for person; `Do this for me` button when `"runbook-step-agent/1"` is active). Auto-expanded when first in line.                          |
| `AWAITING_APPROVAL` | **Waiting for your approval**                                                           | `RunbookStepRunner` prepared an outside-service, spend, or irreversible action proposal (`pending_proposal_json`).                                                                        | Blue approval card showing exact target, plain-language changes, undo note, collapsible exact requests, and **Approve** / **Not now**.                                   |
| `AGENT_RUNNING`     | **Automated action running**                                                            | `RunbookStepRunner` is executing the approved step action.                                                                                                                                | Animated spinner with elapsed time and live status line (`Creating schedule "0 * * * *"…`) + `View log`.                                                                 |
| `CHECKING`          | **Checking…**                                                                           | `runbook-checks` is actively probing reality (bounded by timeout).                                                                                                                        | Inline spinner on the step's check badge; layout never jumps.                                                                                                            |
| `CHECKED`           | **Checked and true**                                                                    | `runbook-checks` returned `Pass` with redacted evidence.                                                                                                                                  | Green verified seal (`✓`), evidence summary + relative timestamp, collapsed to 1 line by default, **no untick checkbox**.                                                |
| `FAILED`            | **Failed with the reason**                                                              | Check failed after an action run, after explicit **Check now**, or due to malformed material (e.g. expired `.p12`); OR action runner handed back incomplete work.                         | Amber/red alert badge, expanded body with exact failure reason or handback summary (`what succeeded` + `what remains`).                                                  |
| `REGRESSED`         | **Was true, is not any more**                                                           | Step had `satisfied_at != NULL` (was previously `CHECKED`), and a later check returned `Fail`.                                                                                            | Prominent orange-red `Was true · Regressed` badge (`Was checked 14:10 · Now HTTP 403 PLA Update available`); re-surfaces card in Needs Attention if task is open.        |
| `UNVERIFIABLE_DONE` | **Marked done (no automatic check)**                                                    | Owner clicked `Mark done (unverified)` on a step explicitly declared `kind: none`. **Undo mark done** calls `MarkUnverifiableStepDone` with `done=false` and returns the step to `READY`. | Distinct outlined check with caption `Marked done by owner · No automatic check (<reason>)` — never wears the green `Checked` seal. Action bar shows **Undo mark done**. |

**Why passive initial-open checks distinguish "not set up yet" from `FAILED`:** When the owner opens a fresh 8-step setup runbook for the first time, 0 of 8 resources exist yet. Running all checks on open is essential — if 3 steps were already completed earlier in Safari, they immediately tick themselves `CHECKED` — but marking the remaining 5 unstarted steps red `FAILED` would bury real errors in false alarms. Check adapters return `CheckOutcome::{Pass, NotYetPresent, FailMalformed}`: on a passive open check with `satisfied_at == NULL` and no prior attempt, `NotYetPresent` keeps the step `READY` (or `BLOCKED`) with quiet baseline evidence (`Not found yet · checked on open`), whereas `FailMalformed` (such as a `.p12` whose Team ID does not match `6ZYE3S7J62`), any post-action check, or an explicit **Check now** click transitions non-passing steps to `FAILED` with the full reason.

### 3. Checks: kinds, local signing data path, triggers, and redacted evidence

#### Check kinds (`tools/boss/engine/runbook-checks`)

| Check `kind`          | Release                     | Read-only mechanism & credentials                                                                                                                                                                                                                                                                                                                                                                                  | Timeout (default / max)      | What evidence shows (redacted)                                                                                                                                                                                                                                                                   |
| :-------------------- | :-------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :--------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `engine_state`        | **v1**                      | In-process read-only queries against `WorkDb` (`paired_device_connected` parsing `paired_clients.last_client_version` as `"<version> (<build>)"` and binding `<build>` to `S7`'s verified TestFlight build numbers).                                                                                                                                                                                               | `2s` / `5s`                  | Device name, platform, `BossFullVersion` (`1.0.0 (42)`), and connection timestamp (`Brian's iPhone · Boss iOS 1.0.0 (42) at 15:46:04`).                                                                                                                                                          |
| `asc_api`             | **v1**                      | Reuses `//tools/testflight` JWT minting (`APP_STORE_CONNECT_*` from `credential-store` or local signing env) and issues **only HTTP `GET`** to `https://api.appstoreconnect.apple.com/v1/...`.                                                                                                                                                                                                                     | `15s` / `30s`                | Resource IDs, bundle IDs, SKUs, beta group names, `hasAccessToAllBuilds`, `processingState`, or Apple `errors[0].code`/`detail`. Never logs JWTs or `.p8` material.                                                                                                                              |
| `buildkite_api`       | **v1**                      | Authenticated HTTP `GET` to `https://api.buildkite.com/v2/...` (pipelines, schedules, builds, and cluster secrets). Secret checks use the REST list endpoint `GET /v2/organizations/{org}/clusters/{cluster_id}/secrets` (`read_secrets_details`), which returns each secret's `key` and `policy` and never the value. Cluster id comes from `GET /v2/organizations/{org}/clusters` (`read_clusters`). No GraphQL. | `10s` / `20s`                | Pipeline slug, repository, cronline, env-var boolean flags (`BOSS_IOS_TESTFLIGHT_ENABLED`), build number/state, present/missing secret **key names**, and whether each secret's `policy` YAML admits `pipeline_slug: mono-boss-ios-release` (values are write-only in Buildkite and never read). |
| `apple_signing_files` | **v1**                      | `Boss.app` parses owner-picked `.p12` + `.mobileprovision` in memory via `Security.framework`, zeroes secret buffers, and sends **only non-secret X.509/CMS facts** via `RecordLocalSigningCheck` (`LocalAccess::OperatorOnly`); `runbook-checks` evaluates expectations and expiry.                                                                                                                               | `5s` / `15s`                 | Certificate Common Name, `OU` Team ID, SHA-1 fingerprint, certificate & profile `notAfter` expiry dates, profile distribution type (`get-task-allow=false`, 0 devices), and match verdict.                                                                                                       |
| `composite`           | **v1**                      | Ordered `all_of: [...]` list of v1 sub-checks evaluated in `runbook-checks` (used by Step `S7` to require Buildkite build `passed` **and** App Store Connect build `VALID`).                                                                                                                                                                                                                                       | Sum of sub-checks (`<= 60s`) | Per-clause pass/fail breakdown (`1/2 passed: Buildkite #1 passed · Waiting on ASC processingState=PROCESSING`).                                                                                                                                                                                  |
| `none`                | **v1**                      | No machine check runs; requires non-empty `reason` explaining why no machine check is possible.                                                                                                                                                                                                                                                                                                                    | —                            | Displays `No automatic check: <reason>` and enables `Mark done (unverified)`.                                                                                                                                                                                                                    |
| `command_probe`       | **Phase 2** (refused in v1) | Local subprocess inside a read-only Seatbelt (macOS) / bubblewrap (Linux) profile denying writes outside `/tmp/runbook-probe-XXXXXX`, gated on `approved_executable_sha256`.                                                                                                                                                                                                                                       | `15s` / `60s`                | Exit code + up to `4 KiB` of secret-scrubbed stdout/stderr summary (e.g., `az vm list-usage` Spot vCPU quota in `ci-worker-runbook.md`).                                                                                                                                                         |
| `ssh_probe`           | **Phase 2** (refused in v1) | Multiplexed read-only SSH probe (`ssh -o BatchMode=yes -o ConnectTimeout=5 <host> ...`) for multi-host fleet runbooks (`ci-worker-runbook.md`), gated on `approved_executable_sha256`.                                                                                                                                                                                                                             | `20s` / `60s`                | Target `<host>`, exit code, and secret-scrubbed probe output.                                                                                                                                                                                                                                    |

_(Option not taken in v1: a `github_api` read-only adapter fits the same pattern as `buildkite_api` and can be added in ~120 lines once a runbook requires GitHub environment or release checks; no TestFlight step needs it.)_

#### Exact data path, trust boundary, and post-deletion re-check for `apple_signing_files` (Step S3)

Step `S3` must satisfy three constraints simultaneously: (1) the `.p12` private key and export password must never cross IPC or hit disk logs; (2) the engine's `runbook-checks` crate must remain the sole evaluator of `runbook-check` expectations and the sole writer of `CHECKED`; and (3) `boss-ios-testflight-release.md` explicitly instructs the owner to **delete the `.p12` file from disk** immediately after storing it in Buildkite, so later `Check all` runs cannot re-read a file path.

The end-to-end mechanism resolves all three:

1. **In-memory local extraction in `Boss.app` (`LocalAppleSigningVerifier.swift`):** On an `apple_signing_files` step, the owner selects the exported `.p12` and downloaded `.mobileprovision` in `NSOpenPanel` and enters the `.p12` export password into an `NSSecureTextField`. `Boss.app` invokes `SecPKCS12Import` and `SecCMSVerify` / DER plist decoding in process memory, extracts **only non-secret public X.509 and profile metadata** (`LocalSigningFacts`: `cert_subject_cn`, `cert_team_id`, `cert_sha1_hex`, `cert_not_after_ms`, `profile_name`, `profile_uuid`, `profile_team_id`, `profile_app_id`, `profile_get_task_allow`, `profile_device_count`, `profile_cert_sha1s`, `profile_expires_at_ms`), immediately zeroes the `.p12` `Data` buffer and password string, and calls `RunbookService.RecordLocalSigningCheck(work_item_id, step_id, facts)` over `<state_root>/engine.grpc.sock`.
2. **Trust boundary (`LocalAccess::OperatorOnly`):** `MethodPolicyTable` restricts `RecordLocalSigningCheck` to `LocalAccess::OperatorOnly` with `device_allowed: false`. Kernel `LOCAL_PEERPID` guarantees the caller is a local process owned by the Mac operator; workers and remote paired devices are refused before reaching the handler. Submitting facts never directly sets `CHECKED` — a forged or mismatched fact struct still goes through `runbook-checks::apple_signing`.
3. **Engine evaluation and later re-checks after `.p12` deletion (`runbook-checks/src/apple_signing.rs`):** `runbook-checks` compares `LocalSigningFacts` against the step's `runbook-check` rules (`team_id == "6ZYE3S7J62"`, `app_id == "6ZYE3S7J62.dev.spinyfin.bossios"`, `get_task_allow == false`, `device_count == 0`, `cert_sha1_hex in profile_cert_sha1s`, and `now < min(cert_not_after_ms, profile_expires_at_ms)`). If any check fails (for example, a development profile with `get-task-allow: true` or a mismatched certificate), `runbook-checks` writes `FAILED` naming the exact mismatch; if all pass, it persists the non-secret `LocalSigningFacts` in `runbook_step_states.evidence_detail_json` and writes `CHECKED`. On any subsequent passive open or `Check all` after the `.p12` has been deleted from disk:
   - If no facts have ever been submitted -> `NotYetPresent` (`Select .p12 and .mobileprovision to verify`).
   - If persisted `LocalSigningFacts` still satisfy the step's current `runbook-check` rules **and** `now < min(cert_not_after_ms, profile_expires_at_ms)` -> remains `CHECKED` (`Cert & profile match · valid until 2027-02-23`).
   - If `now >= min(cert_not_after_ms, profile_expires_at_ms)` (certificate or profile expired!) or the runbook's expected Team/Bundle ID changed -> transitions `CHECKED -> REGRESSED` (`Signing certificate or profile expired on 2027-02-23; export and verify a new pair`). Clicking **Verify new files…** on `S3` lets the owner re-run `SecPKCS12Import` whenever rotating signing material.

#### Hourly-schedule stability on Step S7 and TestFlight build-number binding on Step S8

Steps `S7` and `S8` have two subtle correctness hazards that ordinary "check the latest build / check the marketing version" rules get wrong:

1. **Why `S7` cannot simply inspect the newest `main` Buildkite build (or a fixed `per_page=25` window after verification):** Step `S6` creates an hourly schedule (`0 * * * *` UTC) on `mono-boss-ios-release`. As documented in [`boss-ios-testflight-release.md`](../runbooks/boss-ios-testflight-release.md), scheduled runs with no iOS source changes since the last `boss-ios-v*` tag exit `passed` in under 30 seconds **without uploading a build to App Store Connect**. Inspecting only the latest `main` build (`#43`) would regress `S7` after 1 hour, and intersecting only the 25 most recent `main` builds (`per_page=25`) with App Store Connect `VALID` builds would still push a verified build `#42` out of the pagination window after ~25 hourly no-op runs (~1 day), falsely regressing manually started builds.
   - **Exact two-stage `S7` verification rule (works identically for approved-action and manual Buildkite starts across any number of later hourly builds):** `S7`'s `composite` check always requires `env.BOSS_IOS_TESTFLIGHT_ENABLED == "1"` on `flunge/mono-boss-ios-release`, then resolves the build as follows:
     1. **Once `S7` has recorded `verified_build_number: N` in `runbook_step_states.evidence_detail_json` (regardless of whether `#N` was action-started or manually started):** Every subsequent check fetches build `N` **directly by number** in Buildkite (`GET /v2/organizations/flunge/pipelines/mono-boss-ios-release/builds/{N}`) and App Store Connect (`GET /v1/builds?filter[app]={app_id}&filter[version]={N}&limit=1`). Because neither query uses a recent-builds pagination window, 30 or 3,000 subsequent hourly no-op `main` builds never evict `#N` or regress `S7`. If `#N` later expires after TestFlight's 90-day window, `S7` runs the recent-builds search below once to adopt any newer `passed + VALID` release build `#M > N` before reporting `REGRESSED`. Expiry is read from the build's separate `expired` attribute in App Store Connect, not from `processingState`: a build can finish processing as `VALID` and still have expired. Entry 3 confirms both fields against a real expired build's response before relying on them, and the recent-builds search skips expired builds.
     2. **Before `verified_build_number` exists (initial verification):** If `buildkite.set_env_and_create_build` recorded `pinned_build_number: N` in `S7`'s action claim, `runbook-checks` fetches build `N` **directly by number** (`GET .../builds/{N}` and `GET /v1/builds?filter[app]={app_id}&filter[version]={N}&limit=1`), polling via `poller.rs` while `scheduled`/`running` or ASC `PROCESSING` (and reporting `FAILED` if `#N` fails or ASC marks it `INVALID`). If a person started the build manually in Buildkite (no `pinned_build_number`), `runbook-checks` uses the recent-builds search (`GET .../builds?branch=main&per_page=25` intersected with `GET /v1/builds?filter[app]={app_id}&sort=-uploadedDate&limit=25` where `processingState == "VALID"`) **only until the first match `#N` is found**.
     3. **Recording `verified_build_number`:** On first match, `S7` persists `{ "marketing_version": "1.0.0", "verified_build_number": 42 }` in `evidence_detail_json` and enters `CHECKED`; all later re-checks take path (1) directly by number.
2. **Why `S8` cannot accept just any `1.0.0` iOS handshake:** Before TestFlight is set up, the owner's iPhone may already carry a cable-installed development build (`install-on-iphone.sh`). If that build reported `1.0.0`, opening it after `S7` passed would falsely mark `S8` `CHECKED`, auto-complete the runbook task, and unblock downstream work without TestFlight ever being tested.
   - **Source-verified wire field (`HandshakeRequest.client_version` -> `paired_clients.last_client_version`):** In [`sign-boss-ios.sh`](../../app-ios/scripts/sign-boss-ios.sh) (lines 50–52), TestFlight CI signing stamps `CFBundleShortVersionString = "$version"` (`"1.0.0"`), `CFBundleVersion = "$build"` (`"$BUILDKITE_BUILD_NUMBER"`), and **`BossFullVersion = "$version ($build)"` (`"1.0.0 (42)"`)** into `Info.plist`. In [`AppModel.swift`](../../app-ios/Sources/AppModel.swift) (lines 94–99), `AppModel.currentIdentity` reads `BossFullVersion` first and sends it verbatim in `HandshakeRequest.client_version` (`session.proto` field 4) and `RedeemPairingTokenRequest.client_version`, which the engine persists in `paired_clients.last_client_version` (`paired_clients.rs:362`). Cable-installed development builds never run `sign-boss-ios.sh` and report `"0.0.0-dev-unstamped"` (or unstamped/git strings without a parenthesized integer build number). No `.proto` or iOS code change is needed to carry this fact.
   - **Exact `S8` verification rule:** `S8`'s `engine_state: paired_device_connected` check (`from_step_evidence: "enable-and-build"`) reads `marketing_version` and `verified_build_number` from `S7`'s `evidence_detail_json`, parses `paired_clients.last_client_version` strictly as `"<marketing_version> (<integer_build>)"`, and requires an unrevoked `client_platform == "ios"` device with `last_seen_at >= S7.satisfied_at`, `marketing_version == S7.marketing_version`, and `integer_build >= S7.verified_build_number`. Connecting a cable-installed build (`"0.0.0-dev-unstamped"` or bare `"1.0.0"`) or an older TestFlight build (`"1.0.0 (41)"` when `S7` verified `42`) leaves `S8` unticked in `READY`.

#### Triggers, active-build polling (`poller.rs`), and `RUNBOOK_SURFACE` shutoff

Per `BOSS_COORDINATOR.md`'s limits and kill-switch rules, **every** `runbook-checks` evaluation checks `flags.is_enabled(&RUNBOOK_SURFACE)` first — turning `RUNBOOK_SURFACE` `off` immediately stops all Apple and Buildkite HTTP calls, cancels active-build poll timers, and disables automatic task completion:

1. **On open (and once on unblocking into Needs Attention):** Evaluates applicable checks with max concurrency `3` per runbook and a `30s` freshness window (`now - last_checked_at < 30s` reuses cached state) so rapid tab switching or cold starts never burst Buildkite or App Store Connect.
2. **On window refocus after external link activation:** When the owner clicks an external portal link inside an expanded `READY` / `FAILED` step (such as `Open App Store Connect ↗`) and brings `Boss.app` back to focus, only **that single step's check** re-runs automatically (debounced to `5s`).
3. **Immediately after an action or local submission:** Runs synchronously when `RunbookStepRunner` finishes a step action, when `RecordLocalSigningCheck` arrives, or when `RunbookDirectSecretSheet` finishes uploading secrets.
4. **When a command finishes cleanly in the runbook terminal (Mac, Entry 14):** Only when the command finishes with `exit_code == 0` (checked locally inside `Boss.app`; never sent over RPC or logged) does the followed step re-run its real check. A failed command (`exit_code != 0`) or unknown exit status does **not** trigger auto-checking and must never tick the step. Clean completions within `5s` of each other share one check, run after the last of them. The `30s` open-freshness window does not apply, because the owner has just changed something. The request says why it was made (`TERMINAL_COMMAND_FINISHED`), so "not set up yet" leaves the step `READY` with quiet evidence (`Not found yet · checked after your command`) instead of marking it `FAILED` halfway through a series of commands.
5. **On explicit request:** **Check now** on one step or **Check all** in the runbook toolbar (single-flighted per `(run_id, step_id)` via `tools/boss/engine/single-flight`).
6. **Bounded active-build polling (`runbook-checks/src/poller.rs`, Entry 3):** Owned by `runbook-checks`. Whenever a `buildkite_api`, `asc_api`, or `composite` check observes an in-flight transition (`build.state in ["scheduled", "running"]` or `asc.processingState == "PROCESSING"`), `poller.rs` schedules bounded re-checks at `10s -> 20s -> 30s` intervals while the Runbook stream has active subscribers (or for up to `30 minutes` after `ApproveStepAction` triggered that step's build), cancelling immediately on terminal `VALID`, `INVALID`, `failed`, `canceled`, or `RUNBOOK_SURFACE` shutoff. `engine_state: paired_device_connected` (Step `S8`) uses **zero polling**: `SessionService.RedeemPairingToken` and `SessionService.Handshake` notify `runbook-checks` directly so `S8` self-checks the instant the iPhone connects.

### 4. Automated step execution and external-change approval

```mermaid
sequenceDiagram
    participant Owner as Owner (Mac in v1; Mac or iPhone in Phase 2)
    participant UI as Runbook UI (BossClientKit)
    participant Svc as RunbookService (Engine)
    participant Runner as RunbookStepRunner (0700 scratch)
    participant Ext as Outside Service (Buildkite / ASC)
    participant Check as runbook-checks (Runner + Poller)

    Owner->>UI: Click "Do this for me" on Step S7
    UI->>Svc: StartStepAgent(work_item_id, step_id="enable-and-build")
    Svc->>Runner: Prepare declared action buildkite.set_env_and_create_build
    Runner-->>Svc: ExternalActionProposal(targets, exact PATCH+POST diff, sha256)
    Svc-->>UI: WatchRunbook delta: S7 = AWAITING_APPROVAL (proposal card)
    Owner->>UI: Review exact diff & click "Approve"
    UI->>Svc: ApproveStepAction(work_item_id, step_id, proposal_sha256)
    Svc->>Runner: Execute ONLY approved mutation matching proposal_sha256
    Runner->>Ext: PATCH pipeline ENABLED=1 + POST /builds on main
    Ext-->>Runner: Build #1 created
    Runner-->>Svc: Action exited 0 (records claim, NEVER Checked)
    Svc->>Check: Evaluate composite check & arm active-build poller (10s..30s)
    Check->>Ext: GET build #1 & GET /v1/builds
    Ext-->>Check: Build #1 passed + processingState == "VALID"
    Check-->>Svc: CheckOutcome::Pass (redacted evidence)
    Svc-->>UI: WatchRunbook delta: S7 = CHECKED, S8 = READY ("Your turn")
```

Key properties of `RunbookStepRunner` (`tools/boss/engine/runbook-step-runner`, gated by default-on `RUNBOOK_STEP_AGENT`):

- **Where it runs and with which credentials:** Runs on the engine host inside an ephemeral `0700` per-attempt directory `<state_root>/runbook-runs/<run_id>/<attempt_id>/`, never in a Cube PR workspace. It reads only the service credential required by the declared action (`boss.buildkite.api-token` or `APP_STORE_CONNECT_*` from `tools/boss/credential-store`) and never accesses `state.db` or unrelated credentials.
- **One execution mode in v1 (declared typed service actions); ACP model sessions in Phase 2:**
  - **v1 (Entry 6 — declared typed service actions):** `"Do this for me"` executes a fixed, declared action from the step's `runbook-act` block — `asc.create_internal_beta_group` (`S4`), `buildkite.upsert_pipeline` (`S6`), or `buildkite.set_env_and_create_build` (`S7`) — with zero LLM session. During `Prepare`, the runner reads current remote state (for example, the existing pipeline environment) and constructs a deterministic `ExternalActionProposal` containing the target service, exact HTTP method/URLs, structured field diff, reversibility note, and `proposal_sha256`. Execution blocks in `AWAITING_APPROVAL` until `ApproveStepAction` supplies that exact `proposal_sha256`.
  - **Phase 2 (Entries 16 & 23 — `"Do everything you can"` wave execution and bounded ACP model sessions, split as independent capabilities):** Entry 16 adds `RunAllEligibleAgentSteps` (`"Do everything you can"`) directly over v1's declared actions, traversing `after=` waves without crossing unapproved or `who=person` gates. Independently, Entry 23 adds `agent_prompt` backed by a short-lived headless ACP session (`tools/boss/engine/acp-worker`) with explicit capability grants (`ssh:<host>`, `azure:Boss`) whose mutating tools stay locked behind `propose_step_mutation` using the exact same `AWAITING_APPROVAL` card and `proposal_sha256` check.
- **Clean handback when an action cannot finish:** If the external API returns an error (for example, the Buildkite token lacks `write_pipelines` permission), `RunbookStepRunner` records `handback_json` (`what_succeeded`, `error_summary`, `remaining_manual_steps`), transitions the step to `FAILED`, and updates Needs Attention (`Action failed on S6: grant write_pipelines or create pipeline in Buildkite`) so the person can either fix the token and retry or finish the step manually (whereupon S6's `buildkite_api` check ticks it `CHECKED`). **Retry after repair:** from `FAILED` or `REGRESSED`, **Do this for me** / **Retry with agent** calls `StartStepAgent` again, which rebuilds the proposal and returns the step to `AWAITING_APPROVAL` (or `AGENT_RUNNING` for a pre-approved non-external action). The diagram's `Failed --> AwaitingApproval` and `Regressed --> AwaitingApproval` edges are those retries; they do not skip the approval card.

### 5. Safety: untrusted text, light check trust, and direct secret flow

1. **Untrusted text never executes commands.**
   - **v1 refuses executable blocks outright:** `boss-runbook-format` and `runbook-checks` reject `command_probe`, `ssh_probe`, and shell `runbook-act` blocks in v1. The five v1 check adapters execute **zero shell** and issue only HTTP `GET` requests to hardcoded origins (`api.appstoreconnect.apple.com`, `api.buildkite.com`) for tasks in the owner's `WorkDb`. Cluster secret listing uses the REST list endpoint, not GraphQL, so the token does not need GraphQL API access. Text from a pull request, web page, or agent brief cannot run commands or redirect traffic to an arbitrary host.
   - **Phase 2 lightweight probe trust (Entry 17):** When `command_probe` and `ssh_probe` are introduced in Entry 17 (ahead of the `ci-worker-runbook.md` migration in Entry 20), Entry 17 adds `executable_blocks_sha256` to `boss-runbook-format` and an additive `work-db` migration adding `trust_state` and `approved_executable_sha256` to `runbook_runs`. Repository runbooks read from the product's merged default branch (`main`) are auto-trusted (`trusted_repo_default_branch`, having already passed PR review and branch protection), whereas inline or unmerged runbooks require a one-click local-operator `TrustExecutableChecks(executable_blocks_sha256)` approval showing the exact command (or command diff if an existing probe changed). Because `executable_blocks_sha256` hashes only executable probe/action blocks, prose edits never re-prompt.
2. **Secrets go straight from `Boss.app` to Buildkite via macOS Keychain — never through chat, logs, transcripts, or `WorkDb` (Entry 10).**
   - **Which credential `Boss.app` uses to write Buildkite cluster secrets and how it gets it (`BuildkiteTokenKeychainStore.swift`):** Writing cluster secrets to Buildkite (`POST https://api.buildkite.com/v2/organizations/{org}/clusters/{cluster_id}/secrets`) requires a user **Buildkite API Access Token** (`bkua_...`) carrying `write_secrets` (create/update secret values and policies), `read_secrets_details` (list secrets' `key` and `policy`; values are never returned), and `read_clusters` (resolve the Default cluster id). An agent registration token cannot manage cluster secrets. GraphQL is not used, so the token sheet does not ask for GraphQL API access. `Boss.app` reads and stores this token in the **macOS Login Keychain** under `service = "boss.buildkite.api-token"` (`kSecAttrAccessibleWhenUnlockedThisDeviceOnly`), shared with `tools/boss/credential-store` so `runbook-checks` (`buildkite_api`) and `runbook-step-runner` (`S6`, `S7`) can reuse the same Keychain item without shell environment variables. When `boss.buildkite.api-token` is not yet in Keychain, `RunbookDirectSecretSheet` displays a one-time `NSSecureTextField` token prompt with (a) a one-click **Import from `~/.config/bk.yaml`** button when the Buildkite CLI is already configured on the Mac and (b) a deep link to `https://buildkite.com/user/api-access-tokens/new` pre-selecting the required scopes (`write_secrets`, `read_secrets_details`, `read_clusters`, `read_pipelines`, `write_pipelines`, `write_builds`). If Buildkite replies `403 Forbidden` due to missing `write_secrets` or `read_secrets_details`, the sheet names that exact missing scope.
   - **Direct ephemeral upload (`BuildkiteClusterSecretWriter.swift`):** On Step `S5`, the owner selects the `.p12` and `.mobileprovision` files via `NSOpenPanel` (base64-encoded in `Boss.app` memory) and enters the `.p12` export password and distribution identity into `NSSecureTextField`s. `Boss.app` uploads each of the four **new** iOS secrets (`BOSS_IOS_DISTRIBUTION_IDENTITY`, `BOSS_IOS_DISTRIBUTION_P12_BASE64`, `BOSS_IOS_DISTRIBUTION_P12_PASSWORD`, `BOSS_IOS_PROVISIONING_PROFILE_BASE64`) directly to Buildkite's Default cluster with policy `- pipeline_slug: mono-boss-ios-release` over an ephemeral `URLSession` (`URLSessionConfiguration.ephemeral`: zero URL cache, zero disk cookies, zero request-body logging), zeroes every secret buffer on exit, and never sends secret values over `RunbookService` or `CoordinatorService`.
   - **Granting pipeline access on the four shared secrets without reading or rewriting their values:** The four shared secrets (`BOSS_DEVELOPER_TEAM_ID` and `APP_STORE_CONNECT_KEY_ID` / `ISSUER_ID` / `PRIVATE_KEY`) already exist for other pipelines. After the four new uploads, the sheet lists those four via REST (`key` + `policy` only). If any policy does not already include `pipeline_slug: mono-boss-ios-release`, it offers **Grant `mono-boss-ios-release` access**, which `PUT`s only `description` and `policy` on `https://api.buildkite.com/v2/organizations/{org}/clusters/{cluster_id}/secrets/{id}` — Buildkite's [description-and-policy endpoint](https://buildkite.com/docs/apis/rest-api/clusters/secrets#update-a-secrets-description-and-access-policy), which rejects a `value` body. Existing policy rules for other pipelines are kept; the new `pipeline_slug` rule is appended. Values are never `GET` or `PUT`.
   - **S5 check (names and policy):** `RunbookService.RunCheck(work_item_id, step_id: "buildkite-secrets")` lists secrets over REST and requires all eight `key`s to exist **and** each `policy` YAML to include a rule with `pipeline_slug: mono-boss-ios-release`. A secret that exists but whose policy does not admit `mono-boss-ios-release` returns `NotYetPresent` on a passive open/refocus check, so S5 stays `READY` with quiet evidence (`APP_STORE_CONNECT_KEY_ID exists, not yet shared with mono-boss-ios-release · checked on open`); it becomes `FAILED` (`S5: APP_STORE_CONNECT_KEY_ID exists but does not admit mono-boss-ios-release`) only after an explicit **Check now** or a post-action check, matching the "missing cluster secret ACL" failure this design says self-checking should catch once the owner has acted.
   - **Defense-in-depth output scrubbing (`runbook-checks/src/redact.rs`):** Every check evidence string and error detail is scrubbed before SQLite write or gRPC serialization, redacting `Authorization:` / `Bearer` headers, `gho_*` / `ghp_*` / `github_pat_*` / `bkua_*` tokens, PEM blocks (`-----BEGIN ...`), JWTs (`eyJ...`), and contiguous base64 runs over 80 characters.

3. **The runbook terminal runs only what the owner runs, and shares only what the owner sends (Entries 12–14).** The terminal in the Mac runbook window is the owner's own shell, with the owner's own logins, so runbook text must never be able to act through it. The rules below are requirements; [Terminal in the runbook window](#terminal-in-the-runbook-window-v1--entries-12-14) says how each is met.
   - A command from a runbook is typed without running it, and **0** line-break or control bytes from runbook text reach the terminal. **Put in terminal** applies one prompt-readiness rule across all five cases: (a) first line at the local shell waits for `OSC 133;A` (`PS1`), refusing with **Copy** if absent; (b) next line of an unfinished loop, quote, or here-document waits for `OSC 133;A;k=s` (`PS2`), refusing with **Copy** if absent; (c) next separate line while the previous command is running (`133;C` without `133;D` or `133;A;k=s`) waits for `133;D` then `133;A` without typing ahead; (d) another foreground program refuses unless the owner confirms **Type Anyway** (default **Cancel**); and (e) an open `ssh <host>` session with no marks (started via **Open session to `<host>`** under (a)) never auto-types or hangs on `133;A`, warns that no prompt marks are available, and types one line only after the owner confirms **Type Line**.
   - Values the owner must supply are marked, and the command is not typed until they are filled in.
   - Nothing typed or shown leaves the terminal for an agent, chat, logs, RPCs or saved evidence (nor does a command's exit code — `Boss.app` inspects it only in memory to avoid ticking on failures). The one exception is a selection the owner chooses to send after seeing exactly what will be sent.
   - No RPC, tool or command lets an agent read the terminal or type in it.
   - The step's own real check decides whether the step is done. A finished command with exit status `0` is only a reason to run that check; a failed command never ticks the step.

### 6. Surfaces on Mac and iPhone

#### Settled Mac screen design: Split Workbench (chosen 2026-12-31 from PR #5875)

On 2026-12-31, the repo owner tried the stand-alone clickable macOS prototype in PR #5875 (`tools/boss/app-macos/RunbookPrototype/`, commit `9c493055`) and settled the Mac screen design on **Split Workbench**:

> _"split workbench feels like the best option. Let's use this as the design."_

**Reference-only rule for the prototype.** `//tools/boss/app-macos/RunbookPrototype` (23 added files plus 1-line visibility entries in `CrashWatchdog/BUILD.bazel`, `ProcessExitGuard/BUILD.bazel`, and `ghosttykit.BUILD`) is a **reference only**. Production code (`//tools/boss/app-macos` and its libraries) must **not** import or depend on it. Per the owner's 2027-01-01 decision, PR #5875 stays open as a reference only and will be closed unmerged once Entries 7–9 and 12–14 ship, so the plan contains no prototype-deletion task.

The earlier HTML pictures attached to this doc were drawn before the prototype existed and depict an earlier single-list layout. What follows records what the owner actually saw in PR #5875 (`SplitWorkbenchDesignView.swift`, `StepDetailComponents.swift`, `RunbookTerminalController.swift`, `RunbookTerminalViews.swift`, `RunbookGhosttyTerminal.swift`, `README.md`, and their supporting `NeedsAttentionViews.swift`, `PrototypeAppViews.swift`, `RunbookStore.swift`, `RunbookModels.swift`, `RunbookTheme.swift`, `TestFlightFixture.swift`, and `CIWorkerFixture.swift` files) and notes where production differs.

##### Layout the owner saw

- **Left Work Navigator sidebar (`265pt`, toggleable with `⌘0`, `NeedsAttentionViews.swift`):** Groups runbook cards alongside sample PR/worker rows under **Needs Attention**, **Working**, and **Done** (plus a **Board Card** toggle showing full Kanban cards). Each runbook card shows a green progress bar (`done/total`), an owner-action line (`Needs your approval on …`, `Check needs attention on …`, `Your turn: …`, `Agent working · nothing waiting on you`, or `Done …`), and — when an agent step is active — a spinner row (`Agent on <code>: <title>`). When only an agent step is working and zero steps wait on the owner, the card moves to **Working**; it stays in **Needs Attention** whenever any approval, failure, regression, or owner step needs action.
- **Runbook summary banner above the split (`RunbookSummaryBannerView`):** Displays the runbook title and project pill, **Open session to horza** (when the runbook targets a remote host), **Check all** (`⌘⇧R`), and tabular status counts separating `checked`, `marked done (not checkable)`, `waiting for you`, `agent working`, and `waiting on earlier steps`. Beneath those counts sits a tinted **"What to do next"** callout bar naming the highest-priority step (`needsApproval` → `wasTrueNowFailing` → `failedOrStuck` → `waitingForOwner` → `readyForAgent` → `agentWorking` → complete), with a **Go to `<code>`** button whenever another step is currently selected. _(The prototype banner also showed **Do everything you can** / **Stop agent wave**; wave execution remains deferred to Entry 16 in Phase 2, so v1 omits that button.)_
- **Two-pane Split Workbench (`SplitWorkbenchDesignView.swift`):**
  - **Left step outline (`340pt` wide, `surface.opacity(0.55)`):** Fixed top filter bar with three capsule pills showing live counts — **All (`N`)**, **Needs you (`N`)**, and **Agent steps (`N`)** — above a divider and a scrollable list grouped by runbook section. Each outline row shows a `16×16` state icon (or mini spinner for `agentWorking` / `checking`), bold monospaced step code, title (up to 2 lines), 1-line status subtitle, and `· Not checkable` when `checkSpec` is manual. The selected row sits on `surfaceElevated` with a `1.5pt` accent border; unselected rows needing the owner keep a `1pt` state-colored border.
  - **Right step workbench (`ScrollView`, `maxWidth: 820`, `22pt` padding):** Two `surfaceElevated` rounded cards (`11pt` radius, `1pt` border):
    1. **Step header card:** `<section> · Step X of Y`, **↑** / **↓** chevron buttons (disabled at step 1 / last step), bold monospaced code (`title3`), step title (`title3.semibold`), `StepStatusBadge` capsule, actor label (`You · …`, `Agent can do`, or `Agent or you · …` with person/sparkles icon), and `After <codes>` prerequisites when present.
    2. **Step detail card (`FullStepDetailBodyView`):** State banner/card when active (approval, agent progress, agent stuck handback, failed check, or regressed check), prose instructions, external portal link chips (`label ↗`), copyable code snippets (with **Put in terminal**, **Copy**, and highlighted `<placeholder>` / empty `VAR=''` tokens for shell commands), collapsible `CheckEvidenceDisclosureView` (or dashed `UncheckableNoticePill`), and `StepActionBarView` (primary actions, **Check now** / **Check again**, **Mark done (not checked)** / **Undo mark done**, and question button; the prototype's `Simulate` flask menu is prototype-only and does not ship in production).
- **Terminal as part of the window (`RunbookTerminalContainerView`):** Wraps the Split Workbench so the live GhosttyKit terminal sits inside the same window without losing state when toggling visibility (`⌘J`), resizing, switching steps, or changing placement (**Below**, **Beside**, or **Drawer**). See [Terminal in the runbook window](#terminal-in-the-runbook-window-v1--entries-12-14).

##### How selection behaves

- Clicking an outline row selects that step (`selectStep(id)`), updating the right workbench immediately without resetting the terminal or other steps' state.
- **↑** / **↓** in the workbench header (and menu shortcuts `⌘[` / `⌘]`) step by `±1` through the **full** `steps` array, clamped at step 1 and the last step — even when an active outline filter hides an adjacent step.
- Clicking **Go to `<code>`** in the summary banner, opening a runbook from its **Needs Attention** card, or switching the runbook picker jumps straight to `nextUpHeadline().stepID` (highest-priority actionable step).
- `ScrollViewReader` scrolls the outline row to `.center` with a `0.15s` animation whenever `selectedStepID` changes. _(Prototype note: it scrolled only on `.onChange`, not on initial view appearance; production Entry 7 also scrolls to the selected step on open so 47-step runbooks start at the active step.)_
- Changing the outline filter pill (**All** / **Needs you** / **Agent steps**) filters only the visible rows in the outline; it keeps the current `selectedStepID` open on the right.

##### How every step state looks in the outline and workbench

Colors are semantic light/dark pairs (`RunbookTheme.swift`) using standard Boss macOS text sizes (`13pt` body, `15pt` `title3`, `11pt` caption): green for verified truth, neutral slate-violet (dashed border) for unverified owner claims, warm amber for owner turns, cobalt blue for outside-service approval, teal-indigo for agent ready/working, terracotta red for failed checks/stuck handback, and orange-red for regressions.

| State (`StepRunState` / category)                                             | Left outline row                                                                                                                                          | Right workbench (`StepStatusBadge` + `FullStepDetailBodyView`)                                                                                                                                                                                                                                                                                                                                                   |
| :---------------------------------------------------------------------------- | :-------------------------------------------------------------------------------------------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Checked and true** (`checked`)                                              | Green `checkmark.seal.fill`, code + title, subtitle `whenLabel` (e.g. `Checked 14 minutes ago`).                                                          | Green `whenLabel` seal; collapsed `CheckEvidenceDisclosureView` showing `<whenLabel> · <observed>` (expands to `Check`, `Rule`, `Result`, `When`, and **Check now**). No untick checkbox; action bar shows **Check again**.                                                                                                                                                                                      |
| **Marked done by you · Not checked** (`markedDoneByOwner`, `kind: none` only) | Slate-violet `person.crop.circle.badge.checkmark`, subtitle `Marked done by you (not checked)` plus `· Not checkable`.                                    | Dashed slate-violet `Marked done by you · Not checked` badge; dashed `UncheckableNoticePill` (`"Cannot be checked automatically"` + reason); action bar shows **Undo mark done**. Never uses the green verified seal.                                                                                                                                                                                            |
| **Agent change waiting for approval** (`needsApproval`)                       | Cobalt `hand.raised.fill`, cobalt `1pt` border (or `1.5pt` accent when selected), bold cobalt subtitle `Needs your approval`.                             | Cobalt `Needs your approval` badge and `PlainApprovalCardView`: `"Approve outside-service change"`, `preparedWhen`, plain-language **`Where`**, bulleted **`What will change`**, undo/safety note (`arrow.uturn.backward.circle`), collapsed **`Exact requests (N)`** disclosure with selectable monospace payloads, **`Approve`** (`⌘Return`), **`Not now`**, and `"Step checks itself after the change runs"`. |
| **Was true · No longer passes** (`regressed`)                                 | Orange-red `arrow.uturn.backward.circle.fill`, orange-red border, bold subtitle `Was true · No longer passes`.                                            | Orange-red `Was true · No longer passes` badge and `CheckFailureBannerView`: `"Was true, no longer passes"`, `wasTrueWhen → failedWhen`, selectable failure reason, `"Checked via <source>"`, and **Check again**. Evidence disclosure auto-expands showing `Previously` and `Now`.                                                                                                                              |
| **Check failed** (`checkFailed`)                                              | Terracotta `exclamationmark.triangle.fill`, terracotta border, bold subtitle `Check failed`.                                                              | Terracotta `Check failed` badge and `CheckFailureBannerView`: `"Check failed"`, `failedWhen`, selectable failure reason, `"Checked via <source>"`, and **Check again**. Evidence disclosure auto-expands showing `Result` and `When`.                                                                                                                                                                            |
| **Agent got stuck · Needs you** (`agentStuck`)                                | Terracotta `exclamationmark.triangle.fill`, terracotta border, bold subtitle `Agent got stuck · Needs you`.                                               | Terracotta badge and `AgentStuckHandbackCardView`: `"Agent paused and handed this step back to you"`, `whenLabel`, **`Done so far`**, **`What is left`**, **Check now**, and **Retry with agent**.                                                                                                                                                                                                               |
| **Agent preparing / working** (`agentPreparing` / `agentWorking`)             | Mini `ProgressView` spinner (`agentWorking`) or teal icon (`agentPreparing`), subtitle `Agent preparing…`, `Agent working…`, or `Agent done · Checking…`. | Matching badge + `AgentProgressBannerView`: spinner, `"Agent working on this step"` (or `"Agent finished action — checking result…"`), stage text, progress bar, **Stop**, and `"Runs in separate agent runner — never uses your private terminal."`                                                                                                                                                             |
| **Checking…** (`checking`)                                                    | Mini `ProgressView` spinner, subtitle showing the check reason (`Checking…`, `Checking on open…`, etc.).                                                  | Muted pill with mini spinner and reason text; layout stays fixed.                                                                                                                                                                                                                                                                                                                                                |
| **Ready for you** (`pending` → `waitingForOwner`)                             | Amber `person.fill`, amber border, bold amber subtitle `Your turn (<actor>)`.                                                                             | Amber `Your turn` badge; instructions, links, snippets (**Put in terminal** + **Copy**), check disclosure (e.g. `Checked 2 minutes ago: 6 of 8 secret names found…`), **Check now**, **Do this for me** (when `who=either`), or **Mark done (not checked)** (when `kind: none`).                                                                                                                                 |
| **Ready for agent** (`pending` → `readyForAgent`)                             | Teal `sparkles`, subtitle `Ready for agent`.                                                                                                              | Teal `Ready for agent` badge; action bar offers **Do this for me** (capability-gated on `runbook-step-agent/1`) and **Check now**.                                                                                                                                                                                                                                                                               |
| **Cannot start yet** (`pending` → `cannotStartYet`)                           | Muted `lock.fill`, subtitle `Waiting for <codes>`.                                                                                                        | Muted `Waiting for <codes>` badge; action bar replaces action buttons with lock label `Waiting for <codes> to finish first`.                                                                                                                                                                                                                                                                                     |

##### Both runbooks exercised in the prototype

- **10-step TestFlight fixture (`TestFlightFixture.swift`, `S1`–`S10`):** Four sections — _Apple portal provisioning_ (`S1`–`S4`, where `S4` is an uncheckable `api-key-role` step), _App Store Connect setup_ (`S5`–`S6`), _Buildkite pipeline & secrets_ (`S7`–`S8`), and _First release & phone check_ (`S9`–`S10`). Covers all five starting situations: (1) _Just opened_ (`S1`–`S2` tick on open), (2) _Half done_ (`S1`–`S3`, `S5`–`S6` checked, `S4` marked done not checked, `S7` waiting for owner with `base64 -i <path-to-exported-cert.p12> | pbcopy`, `S8` agent working, `S9`–`S10` locked), (3) _Failed check & step no longer true_ (`S1` regressed with 403 PLA update, `S3` failed check with a Development profile listing 2 devices and `get-task-allow=true`), (4) _Agent change needs approval_ (`S9` approval card patching `BOSS_IOS_TESTFLIGHT_ENABLED` `"0" → "1"` and starting a `main` build), and (5) _Everything done_ (`S10` verified `1.0.0 (42)`). **Difference from Walkthrough 1:** The prototype fixture splits `api-key-role` (`S4`) and separates `app-record` (`S5`) from `internal-group` (`S6`) for 10 steps total, whereas Walkthrough 1's `boss-ios-testflight-release.md` currently has 8 steps (`S1`–`S8`); Entry 11 keeps the 8-step executable runbook specification in Walkthrough 1.
- **47-step CI worker `horza` fixture (`CIWorkerFixture.swift`, `A0`–`L10`):** Nine sections — `A. At the machine & Azure VM` (7), `B. SSH access and hand-off` (3), `C. Power, login and background noise` (8), `D. Packages and sandbox tools` (3), `E. Tailscale & hub link` (6), `F. Ephemeral NVMe storage` (2), `J. NativeLink remote-execution worker` (9), `K. Monitoring` (2, with `K14` `notCheckable`), and `L. Prove it, then lock it down` (7). Mixes 27 `agent`, 14 `owner`, and 6 `either` steps (4 external-approval steps: `A17`, `A18`, `J26`, `J27`) plus `Open session to horza` (`ssh bduff@horza`). Exercises long-runbook scannability across all five situations — for example _Half done_ (first 23 steps done, `E3` waiting on owner, `E8` agent working), _Failed & regressed_ (`E8` regressed to DERP relay, `E9` cold-burst upload failed at `38 Mbps`), and _Needs approval_ (`J27` releasing `horza` from quarantine) — where the `340pt` outline with **All (47)** / **Needs you** / **Agent steps** pills keeps navigation compact while the right workbench stays at a fixed reading width.

##### Other three designs considered and not chosen

- **In-Place List** (`InPlaceChecklistDesignView.swift`) — considered, not chosen.
- **Focused Guide** (`FocusedGuideDesignView.swift`) — considered, not chosen.
- **Your Queue vs Agents** (`SplitLanesDesignView.swift`) — considered, not chosen.

Only the reason the owner gave is recorded: _"split workbench feels like the best option. Let's use this as the design."_

The pictures below are HTML mocks of that chosen Split Workbench (and of the terminal) for the 8-step TestFlight run at 4 of 8 checked, matching Walkthrough 1. They live next to this doc at [`runbooks-self-checking-pictures/`](runbooks-self-checking-pictures/) so they can be opened in a browser; the PNGs were captured from those HTML files with headless Chrome.

![Chosen Split Workbench: half-done TestFlight run at 4 of 8 checked, S5 selected](https://github.com/user-attachments/assets/2da8eb58-467c-44ab-85c7-c13ab3a18e94)

#### Terminal in the runbook window (v1 — Entries 12–14)

The owner can open a real terminal inside the Mac Split Workbench window, run a step's commands there, and watch the step's real check tick it when a command succeeds. It is built from the GhosttyKit terminals the app already has (`tools/boss/app-macos/Sources/Ghostty/`) — **not** from `RunbookPrototype/RunbookGhosttyTerminal.swift`.

![Default Below terminal in the Split Workbench, S5 command typed and not run](https://github.com/user-attachments/assets/7c4f31c1-ff2b-4d38-829d-7bcf91420943)

![A finished command (exit 0) runs S5's real check; a failed command would not](https://github.com/user-attachments/assets/cf62ab45-fba7-4ac7-9eb7-7d0e6fe3e073)

![Type Anyway confirmation when another program is in front of the shell](https://github.com/user-attachments/assets/aba67a54-b387-4529-89b9-51724512a71c)

![Ask about selection sheet with editable preview before Send to chat](https://github.com/user-attachments/assets/8c876308-a47f-48ed-8530-017b73b49e9d)

PR #5875 exercised a real GhosttyKit terminal in all three placements (`Below`, `Beside`, and `Drawer`). The HTML mocks above are the pictures this design uses.

**Placement (still open; `Below` is the default).** The owner has **not** decided terminal placement yet. PR #5875 offers three placements in the terminal header switcher, and Split Workbench defaults to **Below**:

- **Below (default):** Full-width bottom dock beneath the Split Workbench (min `180pt`, prototype default `265pt`, max `68%` of container height) with a horizontal drag handle. The outline and right workbench keep scrolling above it.
- **Beside:** Right-side split beside the Split Workbench (min `340pt`, prototype default `470pt`, max `62%` of container width) with a vertical drag handle and a compact two-row header so controls fit cleanly.
- **Drawer:** Slide-up floating card (`12pt` corner radius, border, shadow, horizontal inset `16pt`, bottom inset `10pt`, max `72%` height) over the workbench.

What the owner saw in the terminal pane (`RunbookTerminalViews.swift`): a header bar showing `Your Terminal`, abbreviated working directory, either a `"Command running"` spinner pill or `"Private · Not read by agents or saved"` lock badge, optional **Open session to `<host>`**, **Auto-check step** checkbox, **Ask about selection…**, the three-icon placement switcher, and **Hide** (`×`). Directly beneath the header appear, when active, a staged-command banner (`"Typed at prompt for <CODE> (not run) — …"`), a transient hint bar, or the selection-question preview bar (editable `TextEditor` excerpt, warning to remove secrets first, question field, **Send Question**, **Cancel**). Dragging the splitter resizes the panel (fixing the prototype's cumulative `DragGesture.translation` bug by capturing the starting size once per drag), and **Hide** / `⌘J` puts it away without ending the shell.

- There is one shell per open runbook. It keeps running, with its history on screen, while the owner moves between steps, hides the panel, switches placement, or looks at another tab or task. `TerminalPaneSession.claimHost(into:)` and `returnHostHome()` already move a live terminal between containers without starting a second shell; the panel uses them.
- The shell is the owner's own login shell, started the way the app's other terminals start it: no command is configured, so GhosttyKit opens the user's default shell with their usual settings.
- It starts in the owner's home folder, like the coordinator's terminal. Boss does not know which checkout on the Mac belongs to the owner: the checkouts it manages belong to agents, and starting there would put the owner in the middle of an agent's work. Runbook commands that need a folder should name it. _(PR #5875 defaulted to `BUILD_WORKSPACE_DIRECTORY` when present; production uses `~`.)_
- The panel's title bar names the step it is following (`Following S5`), which is the step whose check runs when a command succeeds. It is the step whose command was last put in the terminal, or else the selected step.

**Put in terminal (updated from prototype walkthrough).** Each command in a step has **Put in terminal** next to **Copy** (with `<placeholder>` and empty `VAR=''` values highlighted by `HighlightedCommandTextView`). It opens the panel if needed, checks the five prompt-readiness cases below before typing, types at most one line without line-break or control bytes, moves keyboard focus there, and stops. The owner reads it and presses Return.

**New requirement — exact prompt-readiness rule across all five cases:** While trying PR #5875, `RunbookTerminalController.putInTerminal` waited only a fixed startup timer (`age >= 0.45s` and up to `12 × 50ms` for `rootShellPid > 0`) and `TerminalStagePlan.make` kept internal `\n` while calling `ghostty_surface_text` without verifying prompt readiness or bracketed paste. That lets a command appear before the prompt and lets a multi-line command partly run by itself. In production, **Put in terminal** never uses a fixed sleep and never hands line-break bytes to the terminal. Instead, it applies one explicit rule across all five cases:

| Case                                                                 | Situation when the owner clicks **Put in terminal** / **Put next line**                                                      | What Boss waits for and what it does                                                                                                                                                                                                                                                                                                                                                                                       |
| :------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **(a) First line at the local shell**                                | Starting a single-line command, line 1 of a multi-line command, or **Open session to `<host>`** in the local shell.          | Waits for the local shell's primary prompt-ready mark (`OSC 133;A`, emitted by the Boss zsh hook before `PS1`), then types line 1 (zero line-break bytes) and stops for Return. If no `133;A` mark arrives within the startup wait (for example, an unsupported shell or startup script overriding `ZDOTDIR`), it types nothing, explains why, and offers **Copy**.                                                        |
| **(b) Next line of an unfinished command**                           | Continuing a loop, open quote, or here-document already started in the local shell (no `133;D` yet).                         | Waits for the Boss zsh hook's continuation prompt-ready mark (`OSC 133;A;k=s`, emitted inside `PS2`), then types only line `k` (zero line-break bytes) and stops for Return. If no `133;A;k=s` mark arrives (for example, a shell that overwrote `PS2`), it types nothing, explains why, and offers **Copy** for the remaining line(s).                                                                                    |
| **(c) Next separate line while a previous command is still running** | The local shell started a command (`133;C`) and has sent neither `133;D` nor `133;A;k=s`.                                    | Waits without typing ahead into the running command's stdin. Once the command finishes and the shell emits `133;D` followed by `133;A`, it proceeds (or enables typing the next line). Clicking **Cancel waiting** types nothing.                                                                                                                                                                                          |
| **(d) Another foreground program running**                           | A program other than the login shell or a recognized `ssh <host>` session is in front (for example `top`, `less`, or `vim`). | Does **not** type automatically. Names the program and asks (`top is running here. Type the command anyway?`) with **Cancel** as default and **Type Anyway**. Only if the owner confirms **Type Anyway** does Boss type the single line (zero line-break bytes, never Return) — the sole override to waiting for a prompt mark.                                                                                            |
| **(e) Open session to the runbook's host (no prompt marks)**         | An `ssh <host>` session to the runbook's host is open; the remote shell sends no OSC 133 marks.                              | The initial **Open session to `<host>`** follows **(a)** (`133;A` on the local shell). Once connected, Boss never auto-types and does not hang waiting for a mark the remote shell cannot send: the panel warns `Connected to <host> (no prompt marks — confirm the remote prompt is ready)` and types one line (zero line-break bytes, never Return) only when the owner clicks **Type Line** (**Cancel** types nothing). |

_(Implementation seam note for Entry 13: verify whether the pinned `GhosttyKit.xcframework` surfaces both `OSC 133;A` and `OSC 133;A;k=s` semantic-prompt events to `Boss.app`; if not, extend the callback seam with a semantic-prompt-state event carrying only prompt kind and exit status — never by scraping command or password text from the terminal screen.)_

The app's existing `submitText(_:)` cannot be reused for this, because it always sends Return after the text. GhosttyKit's paste call is not safe by itself either: when the program in the terminal has not turned on bracketed paste, it turns each line break into a Return, which runs the line. GhosttyKit offers no way to ask which mode is on. So the rule is applied before the text reaches the terminal, in a small pure function (`RunbookCommandInsertion`) with its own tests:

| The command in the runbook                                                                   | What is typed                                                                                                                                                                                                                                                                                                                                                                                           |
| :------------------------------------------------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| One line                                                                                     | The line, without any line break at its end.                                                                                                                                                                                                                                                                                                                                                            |
| One line ending in a newline or carriage return                                              | The same; the ending is dropped.                                                                                                                                                                                                                                                                                                                                                                        |
| Lines joined with a trailing `\`                                                             | One line, joined.                                                                                                                                                                                                                                                                                                                                                                                       |
| Several separate lines                                                                       | The first line (case (a)). The button becomes **Put next line (2 of 3)**, and each press types one more line — waiting for `133;A;k=s` if the shell is collecting a continuation line (case (b)), waiting for `133;D` then `133;A` if the previous separate line is still running (case (c)), or asking per line inside an unmarked `ssh <host>` session (case (e)). The owner presses Return for each. |
| Comment-only lines (`# ...`) and trailing `# ...` comments                                   | Outside a here-document, comment-only lines are shown as untyped notes (never typed into the prompt), and the first-party zsh hook enables `INTERACTIVE_COMMENTS` so trailing `# ...` comments are ignored by zsh instead of passed as command arguments. Comment-looking lines inside a here-document are still typed as content.                                                                      |
| Contains a value to fill in, such as `<host>`                                                | Nothing yet. The value is highlighted in the command, with a labelled field for it under the command. **Put in terminal** is available once every field has a value. This matters because a shell reads `<host>` as "read from the file `host`" and would run something the author did not mean. Values stay in memory and are not saved.                                                               |
| Contains any other control character, or invisible characters that change how the line reads | Nothing. The row says why. What the owner reads must be what is typed.                                                                                                                                                                                                                                                                                                                                  |

Cases (c), (d), and (e) above govern anything running in the foreground while the owner clicks **Put in terminal** or **Put next line**. If the owner has already typed something at the prompt, the command is added at the cursor and nothing of theirs is erased.

**When a command finishes, the step runs its real check — and a failed command never ticks the step (updated from prototype walkthrough).**

```mermaid
sequenceDiagram
    participant Owner
    participant Term as Runbook terminal (owner's shell)
    participant App as Boss.app
    participant Eng as RunbookService and runbook-checks

    Owner->>App: Put in terminal on step S5
    App->>Term: Wait for prompt, type command, no Return
    Owner->>Term: Read it, press Return
    Term-->>App: Command finished (exit_code kept in Boss.app only)
    alt exit_code == 0
        App->>Eng: RunCheck(S5, reason: TERMINAL_COMMAND_FINISHED)
        Eng-->>App: S5 CHECKED (if real check passes), or READY ("not found yet")
    else exit_code != 0 or unknown
        App-->>Owner: Show command-failed note; do NOT trigger a tick
    end
```

- **The signal.** GhosttyKit reports `GHOSTTY_ACTION_COMMAND_FINISHED` when the shell marks the start and end of a command with standard terminal sequences (OSC 133). The report carries an exit code and a duration, not the command or its output. `GhosttyRuntime` ignores it today and gains a case for it that applies to the runbook terminal only. _(PR #5875 did not use OSC 133; it polled `foregroundPid` every `0.25s` after `0.48s` and triggered `0.35s` after Return — production uses the OSC 133 hook instead so builtins, empty Returns, and unfinished multi-line input are never misread.)_
- **The shell hook.** Shells do not send those marks by themselves, and Boss does not ship Ghostty's integration scripts. Entry 13 adds a small zsh file, used only by this terminal through a per-terminal `ZDOTDIR`. It restores the owner's own `ZDOTDIR`, loads their startup files as usual, enables `INTERACTIVE_COMMENTS`, and emits OSC 133 marks: `133;A` before `PS1` (primary prompt ready), `133;A;k=s` in `PS2` (continuation prompt ready for loops, open quotes, and here-documents), `133;C` when a command starts, and `133;D;<exit_code>` when it finishes. It changes no file of the owner's. A trial with zsh 5.9 on macOS sent the primary and finish marks after commands that succeeded and failed and once at the end of a loop or here-document, sent none for an empty Return or a line that did not parse, and still loaded the owner's own startup files; Entry 13 tests the `PS2` `133;A;k=s` mark on a real zsh pseudo-terminal as well. Entry 14 uses the same `133;D;<exit_code>` mark for post-command checking.
- **New requirement — real check only, and a failed command never ticks the step:** In PR #5875, `RunbookStore.runCheckAfterTerminalCommand` flipped the step straight to `.checked` after `0.55s` without inspecting exit status or running a check. In production, a finished command **always** runs the step's real `runbook-checks` check (`RunCheck` with reason `TERMINAL_COMMAND_FINISHED`) — never marks `CHECKED` directly. **`Boss.app` checks `exit_code` locally in memory:** when `exit_code == 0`, it sends `RunCheck`; when `exit_code != 0` or exit status is unknown, it does **not** trigger the check and must **never** tick the step (leaving **Check now** available if the owner explicitly wants to probe). The `exit_code` itself still never crosses RPC, enters logs, or persists in `WorkDb`, preserving Decision S4's privacy rule. Steps with `kind: none` are never ticked this way.
- **When there is no signal.** Other shells, and commands typed inside a session to another machine, send no OSC 133 marks. For **Put in terminal**, an unsupported local shell refuses to type and offers **Copy** (cases (a) and (b)), while an open `ssh <host>` session warns that no prompt marks are available and types one line only after **Type Line** confirmation (case (e)). For checking, the step is checked when the session exits cleanly (`exit_code == 0`), when the owner comes back to Boss after opening one of the step's links, or with **Check now**. In v1 the checks read Apple, Buildkite and Boss itself; a step that only changes something on this Mac needs the Phase 2 `command_probe` check (Entry 17) before it can tick itself.

**What stays private.** The terminal may show passwords and keys, so the app treats its contents as the owner's alone. The existing terminals do share some of what they show, so each of those paths is switched off here:

- It has its own role (`PaneRole.runbook`), so code that watches or addresses worker and coordinator panes never finds it.
- The pane monitor, which reads the visible text of agent panes twice a second, is off.
- It is not registered with the terminal diagnostics log or the spawn diagnostics log, and its title is fixed (`Runbook terminal`), because shells often put the running command in the title.
- What it shows is kept in memory only and is gone when it closes. Boss saves no transcript. The owner's shell still keeps its own history file, as it does in any terminal; Boss does not read it.
- Nothing about it goes over RPC except the check request, which names the step and the reason (no command, output, or exit code).

**Asking about something in the terminal.** The owner selects some output and chooses **Ask about selection…**. A sheet (or preview bar matching the prototype's editable `TextEditor`) shows a field for the question and the exact text that will be sent, which can be edited or cut down. **Send to chat** sends the question, that text and the step's name to Boss's existing Coordinator Chat; **Cancel** sends nothing, and nothing is placed in the chat before then. **Ask about S5…** on the step itself is unchanged and never includes terminal text.

**Agents do not use it.** An automated step runs in the engine through `RunbookStepRunner`, and its progress and log appear in the step's own row (`View log`). An agent never types here, and the owner's commands never appear in a step's log.

**Runbooks about another machine.** When a runbook names hosts in its front matter, `WatchRunbook` sends the resolved host list for each step and the panel offers **Open session to horza** (or a short menu when the step applies to several). **Open session to horza** follows case **(a)**: it waits for the local shell's `133;A` prompt mark, types `ssh horza`, and leaves Return to the owner. Once the `ssh horza` session is open, subsequent commands follow case **(e)**: because the remote shell sends no OSC 133 marks, Boss never auto-types and asks the owner to confirm each line with **Type Line** (zero line-break bytes, never Return). A name is offered only if it is made of letters, digits, dots, dashes and underscores and starts with a letter or digit, so it cannot be read as an `ssh` option. This needs no multi-host support, so it works in v1; Entry 20's host picker later narrows it to the chosen host and fills in `<host>` in commands.

**Closing while something is running.** Closing the terminal, closing the window or quitting Boss asks first when a command is still running: `ssh is still running in the runbook terminal`, with **Keep It Open** (the default) and **Close and Stop It**. Hiding the panel or changing tab does not ask, because nothing stops. Boss treats the terminal as busy when GhosttyKit says the cursor is not at a prompt or when the shell is not the program in front; if it cannot tell, it asks. Boss currently observes only `NSWindow.willCloseNotification` (which is too late to cancel closing) and quits without asking; Entry 12 intercepts the close **before** `willClose` (via `MainWindowQuit.swift` / a pre-close check, updating `QuitConfirmationTests.swift`) and intercepts app termination so **Keep It Open** cancels both.

**If it has to be turned off.** A default-on `runbook_terminal` feature flag, read by the app the way `native_diff_viewer` is, hides the panel and **Put in terminal** and stops checks triggered by commands. **Copy** and the rest of the runbook keep working. A terminal that is already open stays until the owner closes it.

**Still open.**

- **Terminal placement** (`Below`, `Beside`, or `Drawer`): **Below** is the default; the owner has not decided yet.
- Starting height (prototype used `265pt` for `Below`, `470pt` for `Beside`), and whether the panel opens automatically the first time a command is put in it.
- Exact location and wording for value fields, **Put next line**, and **Open session to…**.
- Whether the runbook stays solely a tab of the Work Navigator or also opens in its own window. ("Window" in this section means whichever window shows the runbook.)

##### Conflicts resolved from the earlier draft and PR #5875

| Earlier draft or prototype                                                                                                             | What wins now                                                                         | Why / impact                                                                                                                                                                                  |
| :------------------------------------------------------------------------------------------------------------------------------------- | :------------------------------------------------------------------------------------ | :-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Earlier draft: `(no filter chip bar — already-verified steps collapse automatically)` and Entry 7 `"without unrequested filter chips"` | **Split Workbench outline filters** (`All` / `Needs you` / `Agent steps` with counts) | Owner explicitly chose Split Workbench from PR #5875; Entry 7 updated.                                                                                                                        |
| Earlier draft: single vertical list collapsing verified rows                                                                           | **Persistent left outline + right workbench** showing the selected step               | Core Split Workbench layout chosen on 2026-12-31; Entry 7 updated.                                                                                                                            |
| Earlier draft: `"The exit code is ignored"`                                                                                            | **Failed command (`exit_code != 0` or unknown) never ticks the step**                 | Prototype walkthrough requirement. `Boss.app` checks `exit_code` locally in memory and still sends no exit code over RPC or to logs.                                                          |
| PR #5875: `putInTerminal` waits `0.45–0.60s` timer and pastes internal `\n`                                                            | **Unified 5-case prompt-readiness rule (cases (a)–(e)) + zero line-break bytes**      | Prototype walkthrough requirement so multi-line commands never partly run unasked, while covering `PS2` continuations, running commands, other programs, and unmarked `ssh` sessions cleanly. |
| PR #5875: `runCheckAfterTerminalCommand` unconditionally flips step to `.checked`                                                      | **Trigger real `RunbookService.RunCheck` on `exit_code == 0` only**                   | Prototype walkthrough requirement; only `runbook-checks` may write `CHECKED`.                                                                                                                 |
| PR #5875: `Do everything you can` wave button in summary banner                                                                        | **Deferred to Phase 2 (Entry 16)** per Decision S1                                    | Keeps v1 scoped to single-step approved actions; v1 summary banner omits the wave button.                                                                                                     |
| PR #5875: inline Q&A panel with sample answers                                                                                         | **Existing `CoordinatorChatPanel` handoff** (`Ask about step…`)                       | Avoids a second chat widget; the prototype simulated answers inline because it has no engine.                                                                                                 |
| PR #5875: `TestFlightFixture.swift` has 10 steps (`S1`–`S10`)                                                                          | **Walkthrough 1 stays 8 steps (`S1`–`S8`)** in `boss-ios-testflight-release.md`       | Fixture split `api-key-role` (`S4`) and separated `app-record` (`S5`) / `internal-group` (`S6`); design notes both accurately.                                                                |
| PR #5875: `BUILD_WORKSPACE_DIRECTORY` start dir & `0.25s` PID polling                                                                  | **`~` start dir & OSC 133 zsh hook**                                                  | Prevents landing in agent checkouts and avoids misdetecting builtins, empty Returns, or unfinished input.                                                                                     |
| PR #5875: `Approve` / `Not now` vs earlier draft `Approve & Run` / `Cancel`                                                            | **Prototype plain-language approval card (`Approve` / `Not now`)**                    | Owner reviewed this card in Split Workbench; Entry 9 adopts its layout and copy while binding `Approve` to `ApproveStepAction(proposal_sha256)`.                                              |

#### External-service approval card, Coordinator Chat step Q&A, and regressed state

![Mac S7 declared-action approval card, Coordinator Chat prefilled from Ask about S7, and regressed-step inset](https://github.com/user-attachments/assets/3c91afb2-840a-4678-94b8-ed6f7d088bee)

- **Approval gate (`S7` at `6 of 8 verified`):** Shows the SHA-256-bound proposal from declared action `buildkite.set_env_and_create_build` targeting `flunge/mono-boss-ios-release`, the exact `PATCH` (`BOSS_IOS_TESTFLIGHT_ENABLED: "0" -> "1"`) and `POST /builds` parameters, the `composite` completion check rule, and **Approve** / **Not now** (using the plain-language `Where`, `What will change`, undo note, and collapsible `Exact requests` layout seen in PR #5875).
- **Asking a question about a step (`Ask about S7…`):** Rather than building a second embedded chat widget inside Runbooks, clicking **Ask about S7…** reveals/focuses Boss's existing `CoordinatorChatPanel` and prefills a structured step-context attachment (`work_item_id`, `step_id`, step title, current state, and latest redacted check evidence) so the owner asks their question in the product's main Coordinator conversation.
- **Drift / regression (`Was true · Regressed`):** If a previously `CHECKED` step later fails a re-check (for example, a new Apple PLA blocks `/v1/profiles` or `S3`'s recorded certificate `notAfter` passes), the row promotes immediately to `Was true · Regressed` (`"Was true, no longer passes"` in the Split Workbench banner) showing both when it was last verified and why it now fails.

#### iPhone companion views (`tools/boss/app-ios`, Phase 2 — Entry 15)

![iPhone companion views: approving S7 over Tailscale at 6/8 and automatic self-checking to 8/8 on TestFlight connect](https://github.com/user-attachments/assets/faad6b85-2caa-488c-9011-a882e2b906c0)

- **In v1 (no iOS UI changes needed for TestFlight):** Step `S8` (`Install from TestFlight on iPhone and connect to Boss`) self-checks automatically on Mac as soon as the TestFlight iPhone app pairs or connects and completes its existing `SessionService.Handshake`, which updates `paired_clients.last_client_version` and wakes `runbook-checks`.
- **In Phase 2 (Entry 15):** `WorkItemDetailSheet` on iOS adds `RunbookDetailSection` over `RunbookStreamStore` so the owner can monitor runbook progress away from the desk, tap **Approve** on `AWAITING_APPROVAL` steps over Tailscale, confirm `kind: none` physical hardware steps at a server rack, and tap **Ask Coordinator about step…** into mobile `CoordinatorChat`.
- **Steps with commands (no terminal on the phone):** The phone shows the command with its values to fill in highlighted, a **Copy** button, and the line `Run this in the terminal on your Mac`. There is no **Put in terminal**, no session to a host, and no view of what is in the Mac's terminal. When the command has been run on the Mac and the check passes, the step ticks itself on the phone too. In v1 the phone has no Runbook screen, so such a step appears only on the Mac.

![Phase 2 iPhone command step: Copy and “Run this in the terminal on your Mac”, no Put in terminal](https://github.com/user-attachments/assets/8879697d-cea1-41a3-973e-7da6d9314b64)

#### Typed v1 RPC contract (`tools/boss/protocol-client/proto/boss/client/v1/runbook.proto`)

All communication uses unary and server-streaming gRPC on `boss.client.v1` (gRPC-Web compatible, gated by `proto/breaking` in `CHECKS.yaml`):

```protobuf
syntax = "proto3";
package boss.client.v1;

import "boss/client/v1/common.proto";

service RunbookService {
  // Snapshot + live deltas + cursor resume for a work item's runbook.
  rpc WatchRunbook(WatchRunbookRequest) returns (stream RunbookFrame);
  // Trigger an immediate read-only check on one step (or all steps when step_id is empty).
  // `reason` says why: EXPLICIT, REFOCUS or TERMINAL_COMMAND_FINISHED. Only EXPLICIT may
  // turn "not set up yet" into FAILED. No terminal text or exit code is ever part of this request.
  rpc RunCheck(RunCheckRequest) returns (RunCheckResponse);
  // Local operator only (engine.grpc.sock, device_allowed=false): submit non-secret
  // X.509/CMS facts extracted in-memory by Boss.app for apple_signing_files evaluation.
  rpc RecordLocalSigningCheck(RecordLocalSigningCheckRequest) returns (RecordLocalSigningCheckResponse);
  // Owner confirmation for steps explicitly declared `kind: none` (refused for checkable steps).
  // Request field `bool done = 3`: true marks UNVERIFIABLE_DONE; false undoes it back to READY
  // (the **Undo mark done** control). Omitted/default in proto3 is false, so clients always set it.
  rpc MarkUnverifiableStepDone(MarkUnverifiableStepDoneRequest) returns (MarkUnverifiableStepDoneResponse);
  // Start single-step action ("Do this for me"); pauses at AWAITING_APPROVAL if external.
  // Legal from READY, FAILED, and REGRESSED so the owner can fix a token and retry.
  rpc StartStepAgent(StartStepAgentRequest) returns (StartStepAgentResponse);
  // Approve an AWAITING_APPROVAL external mutation, bound to exact proposal_sha256.
  rpc ApproveStepAction(ApproveStepActionRequest) returns (ApproveStepActionResponse);
  // Cancel a pending proposal or stop an in-flight step action attempt.
  rpc CancelStepAction(CancelStepActionRequest) returns (CancelStepActionResponse);
}
```

_(Phase 2 adds `RunAllEligibleAgentSteps` / `CancelAgentWave` in Entry 16 and `TrustExecutableChecks` in Entry 17 additively without breaking Epoch 1 clients.)_ Compact `RunbookSummary` (`uint32 checked_steps`, `uint32 total_steps`, `uint32 owner_actionable_steps`, `uint32 agent_running_steps`, `uint32 awaiting_approval_steps`, `string next_step_label`) rides additively on `NavigatorCard` (tag `15`) and `WorkItem` (tag `14`) in `board.proto` when `Handshake` advertises `"runbooks/1"`. `WatchRunbook` frames carry each step's commands, values to fill in, and applicable hosts resolved from front matter and `hosts=`. Workers are denied every `RunbookService` method in `MethodPolicyTable`.

### 7. Authoring runbooks without lowering the human-task bar

1. **The high bar for `human_driven` tasks does not move.**
   - Agents, planners, and the coordinator may create a `human_driven` task **only** when completion crosses a real capability boundary unavailable to an automated worker sandbox: human-only vendor account portals (Apple Account Holder agreements, App Store Connect New App creation, DNS/registrar), physical hardware actions (`at-mac`, cabling, BIOS), manual secret provisioning, or human-owned production launch gates.
   - Asking a person to run `bazel test`, inspect UI alignment that `component_capture` can render, or "verify that the PR works" remains strictly forbidden.
2. **Synchronous validation behind `RUNBOOK_AUTHORING_GATE` (Entry 11).**
   - Controlled by default-on typed `KillSwitch` `RUNBOOK_AUTHORING_GATE` (turning it `off` immediately restores today's acceptance of plain-prose `human_driven` tasks while leaving `boss runbook lint` advisory). When `on`, worker `create-prerequisite-task` (`human_driven = true`) proposals, `human_driven` project-plan entries, and `boss runbook lint <path>` run `boss-runbook-format::lint`:
     - Multi-step setup briefs must carry `{#id who=...}` step headers and valid `runbook-check` blocks.
     - `kind: none` requires a specific `reason` (>= 15 chars) and is rejected if the step asks the owner to verify checkable digital surfaces (`Buildkite`, `App Store Connect`, file paths, git tags) or run `bazel test` / code-review checks.
3. **Reusable Check & Action Catalog (`tools/boss/docs/runbooks/check-catalog.md`).**
   - Documents copy-pasteable `runbook-check` and `runbook-act` recipes for the five v1 check kinds and three v1 declared actions, referenced from a concise rule block in `tools/boss/engine/coordinator-prompt/src/prompt_template.txt`.

### 8. End-to-end walkthroughs of both real examples

#### Walkthrough 1: TestFlight setup for the Boss iPhone app (`tools/boss/docs/runbooks/boss-ios-testflight-release.md`, v1)

**Investigation finding on Step S1 (Apple agreements via App Store Connect API) and Step S4 (App record + internal group):**

- **Step S1 (`Accept Apple agreements`):** Apple's App Store Connect REST API v1 has **no** `/v1/agreements` resource for Developer Program License Agreements (`/v1/endUserLicenseAgreements` is per-app customer EULA text). However, as observed in `flunge` builds `#220`–`#224` and verified against `//tools/testflight/src/asc.rs`, whenever a pending Program License Agreement blocks provisioning or TestFlight uploads, `GET /v1/profiles?limit=1` returns HTTP `403` with `errors[0].code == "FORBIDDEN.REQUIRED_AGREEMENTS_MISSING_OR_EXPIRED"` (`"PLA Update available"`). **Load-bearing equivalence boundary:** `HTTP 200` on `GET /v1/profiles?limit=1` proves no PLA gate is blocking provisioning or internal TestFlight delivery (the exact property this runbook needs); it does _not_ observe Paid Applications tax/banking schedules, which never block free internal TestFlight builds and are disclosed as unexposed in the evidence caption.
- **Step S4 (`Create the app record; internal group with automatic distribution`):** Apple's REST API omits `POST /v1/apps` — the initial App record (`dev.spinyfin.bossios`, SKU `boss-ios`) **must** be created by a person in `appstoreconnect.apple.com`. By contrast, creating the internal group (`POST /v1/betaGroups` with `isInternalGroup: true, hasAccessToAllBuilds: true`) **is** supported over REST (`asc.create_internal_beta_group`). Step `S4` therefore uses `who=either`: once the person creates the App record in Safari (detected on window refocus: `App record found; group "Boss Internal" missing`), clicking **Do this for me** prepares the `POST /v1/betaGroups` approval card and creates `Boss Internal` with automatic distribution!

Start-to-finish trace of all 8 steps in v1:

| ID                          | Step & `who`                                                                                         | `after`                                                                 | How it happens in v1                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | v1 `runbook-check` & self-ticking evidence                                                                                                                                                                                                                                                 |
| :-------------------------- | :--------------------------------------------------------------------------------------------------- | :---------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `S1` (`#agreements`)        | Accept pending Apple Developer agreements (`who=person`)                                             | `none`                                                                  | On open, `asc_api` queries `GET /v1/profiles?limit=1`. If `403 REQUIRED_AGREEMENTS_MISSING_OR_EXPIRED`, owner opens `developer.apple.com/account`, accepts PLA, Cmd-Tabs back; refocus re-check ticks `S1` automatically.                                                                                                                                                                                                                                                                      | `asc_api`: `GET /v1/profiles?limit=1` -> `HTTP 200` (`Provisioning & ASC API unblocked; Paid Apps tax schedules not exposed by Apple API`).                                                                                                                                                |
| `S2` (`#app-id`)            | Explicit App ID `dev.spinyfin.bossios` exists (`who=person`)                                         | `agreements`                                                            | If local cable installs already registered `dev.spinyfin.bossios`, `S2` ticks itself `CHECKED` on initial open! Otherwise owner registers Explicit App ID in portal; refocus ticks `S2`.                                                                                                                                                                                                                                                                                                       | `asc_api`: `GET /v1/bundleIds?filter[identifier]=dev.spinyfin.bossios` matching `identifier == "dev.spinyfin.bossios"` and `seedId == "6ZYE3S7J62"`.                                                                                                                                       |
| `S3` (`#signing-files`)     | Export `.p12` certificate and download App Store profile (`who=person`)                              | `app-id`                                                                | Owner selects `.p12` + `Boss_iOS_App_Store.mobileprovision` in `Boss.app`; `SecPKCS12Import` + CMS decode extracts non-secret `LocalSigningFacts`, zeroes key/password buffers, and submits via `RecordLocalSigningCheck`. Owner deletes `.p12` after `S5`; later re-checks validate persisted expiry dates against `now`.                                                                                                                                                                     | `apple_signing_files`: `runbook-checks` verifies `OU == 6ZYE3S7J62`, `app_id == 6ZYE3S7J62.dev.spinyfin.bossios`, `get_task_allow == false`, `device_count == 0`, cert SHA-1 in profile, and `now < min(cert_not_after, profile_expires_at)`.                                              |
| `S4` (`#asc-app-and-group`) | Create ASC app record & `Boss Internal` auto-dist group (`who=either`, `approval=required`)          | `app-id`                                                                | Owner creates App record (`SKU boss-ios`) in `appstoreconnect.apple.com`; refocus check sees App ID `6739...`. Owner clicks **Do this for me** (`asc.create_internal_beta_group`) and **Approve** on `POST /v1/betaGroups`.                                                                                                                                                                                                                                                                    | `asc_api`: `GET /v1/apps?filter[bundleId]=dev.spinyfin.bossios` (`sku == "boss-ios"`) + `GET /v1/apps/{id}/betaGroups` (`name == "Boss Internal"`, `isInternalGroup == true`, `hasAccessToAllBuilds == true`).                                                                             |
| `S5` (`#buildkite-secrets`) | Store four new Buildkite cluster secrets (`who=person`)                                              | `signing-files`                                                         | Owner clicks **Upload secret directly to Buildkite…** (`RunbookDirectSecretSheet` uses Keychain `boss.buildkite.api-token` with `write_secrets` + `read_secrets_details` + `read_clusters` over `URLSessionConfiguration.ephemeral` TLS; zero chat/log/DB touch). The four new iOS secrets are created with `pipeline_slug: mono-boss-ios-release`. For the four shared secrets that already exist, **Grant `mono-boss-ios-release` access** `PUT`s only description+policy (never the value). | `buildkite_api`: REST `GET .../clusters/{id}/secrets` in the `flunge` Default cluster; confirms all 8 required `key`s exist **and** each `policy` admits `pipeline_slug: mono-boss-ios-release` (`4` new iOS + `4` shared Mac/ASC secrets). Values never read.                             |
| `S6` (`#create-pipeline`)   | Create `mono-boss-ios-release` pipeline (inert) & hourly schedule (`who=agent`, `approval=required`) | `none`                                                                  | Independent of `S1`–`S5`! Owner clicks **Do this for me** (`buildkite.upsert_pipeline`), reviews exact pipeline + `0 * * * *` schedule payload (`BOSS_IOS_TESTFLIGHT_ENABLED=0`, push/PR builds off), clicks **Approve**.                                                                                                                                                                                                                                                                      | `buildkite_api`: `GET /v2/organizations/flunge/pipelines/mono-boss-ios-release` verifying repo `spinyfin/mono`, branch `main`, `.buildkite/pipeline-boss-ios-release.yml`, push/PR disabled, and cron `0 * * * *`.                                                                         |
| `S7` (`#enable-and-build`)  | Switch on `BOSS_IOS_TESTFLIGHT_ENABLED=1` and start first build (`who=agent`, `approval=required`)   | `agreements,app-id,asc-app-and-group,buildkite-secrets,create-pipeline` | Unlocks once `S1`–`S6` are `CHECKED`. Fetches `pinned_build_number` directly by number when action-started (or searches `per_page=25` recent `main` builds only until a first match `#N` is found when manually started); once verified, persists `verified_build_number: N` and re-fetches build `N` directly by number on every later check so >25 hourly no-op builds never evict `#N`.                                                                                                     | `composite` (`buildkite_api` + `asc_api`): `BOSS_IOS_TESTFLIGHT_ENABLED == "1"`, `GET .../builds/{N}` is `passed`, and ASC `filter[version]={N}` is `VALID`; records `(marketing_version, verified_build_number)` in `evidence_detail_json`.                                               |
| `S8` (`#phone-connect`)     | Install on iPhone from TestFlight and connect (`who=person`)                                         | `enable-and-build`                                                      | Owner installs TestFlight build `1.0.0 (<N>)` on iPhone and opens Boss over Tailscale. `AppModel.currentIdentity` sends `BossFullVersion` (`"1.0.0 (<N>)"`) in `HandshakeRequest.client_version`, updating `paired_clients.last_client_version` and waking `S8`; cable (`0.0.0-dev-unstamped` / bare `1.0.0`) and older builds stay unticked.                                                                                                                                                  | `engine_state` (`paired_device_connected`, `from_step_evidence: "enable-and-build"`): unrevoked `ios` device seen after `S7.satisfied_at` with `"<version> (<build>)"` matching `S7.marketing_version` and `<build> >= S7.verified_build_number`. **8/8 verified -> Task auto-completes!** |

**The same setup using the terminal:** An owner who prefers to add `S5`'s secrets on Buildkite's own page selects `S5` in the outline and clicks **Put in terminal** on its `base64 -i <path-to-profile> | tr -d '\n' | pbcopy` command. The panel waits until the shell is at its prompt, types the command once the path is filled in, and stops. The owner reads it and presses Return. When it finishes with exit status `0`, `S5`'s real check runs and leaves it `READY` (`4 of 8 names found; 0 of 8 admit pipeline mono-boss-ios-release`), because the secret is only on the clipboard. If the command had failed (for example, a mistyped path), no tick would run. They paste it into Buildkite **and** grant `mono-boss-ios-release` on the four shared secrets' access policies (policy-only, no value rewrite), come back to Boss, and the return-to-Boss check ticks `S5` only when all eight names exist **and** every policy admits that pipeline. A command that itself changes Buildkite and exits `0` would tick the step once the real check passes.

#### Walkthrough 2: Onboarding a CI worker host (`tools/remote-execution/runbooks/ci-worker-runbook.md`, Phase 2)

`ci-worker-runbook.md` exercises multi-host fleet onboarding (`15` hosts across `6` classes) once Phase 2 layers executable probes + check trust (Entry 17), extracts `serve.py`'s parser into `runbook_parser.py` (Entry 18), moves the parser tests and migrates its three Python consumers onto that library (Entry 19), multi-host `hosts=` target selection + `ci-worker-runbook.md` migration (Entry 20) with `serve.py`'s HTTP half retired in Entry 21 and the leftover `serve.py` re-export shim deleted in Entry 22, and ACP host sessions (Entry 23) onto v1's format and `WorkDb` tables:

1. **Per-host target binding (Entry 20):** Filing a `human_driven` task _"Onboard CI worker host `horza`"_ (with `doc_path = "tools/remote-execution/runbooks/ci-worker-runbook.md"` and `target_key = "horza"`) resolves `horza -> { class: azure-spot, os: linux }` from front matter (parsed by `boss-runbook-format` since v1), filters to steps matching `horza`, `azure-spot`, `linux`, or all hosts, and substitutes `<host>` -> `horza`.
2. **Local preflight & Spot quota probes (`#a0`, `#a16`, Entry 17):** Auto-trusted because `ci-worker-runbook.md` lives on merged `main`. `#a0`'s `command_probe` checks local `ssh`, `gh`, `bk`, `jq`, `python3`, and `bazel`; `#a16`'s `command_probe` runs the read-only `az vm list-usage --subscription Boss` check and surfaces `FAILED` with exact vCPU counts (`32 used of 32`) if Spot quota blocks `balveda`.
3. **Physical BIOS step (`kind: none` on `ethicsgradient`):** Setting AC power restore to **Power On** in Beelink/NUC11 BIOS has no Linux-readable sysfs/ACPI register, so it declares `kind: none` with that reason and uses `Mark done (unverified)`. **Undo mark done** returns it to `READY`.
4. **Approved cloud spend & SSH steps (`#a18`, `#j20`–`#j27`, Entries 17 & 23):** Entry 23's ACP step agent (with `azure:Boss` and `ssh:horza` capabilities) proposes `#a18`'s `az vm create --priority Spot --eviction-policy Deallocate` via `propose_step_mutation` (`AWAITING_APPROVAL`), and subsequent worker steps verify strictly via Entry 17's read-only `ssh_probe` (`systemctl --user is-active nativelink-worker.service`, `/mnt/ephemeral/.ready`, and the `240 GiB` non-reflink `ext4` CAS cap from `mono#5371`).
5. **Commands the owner runs (Entries 12–14 terminal):** Steps such as turning off FileVault are still the owner's to run. For host `horza` the panel offers **Open session to horza**, which types `ssh horza` and waits for Return; most commands in this runbook already have the form `ssh <host> '…'`, so they finish on the Mac and trigger the step's `ssh_probe` when exit status is `0`. Commands typed inside an open session are checked when the session exits `0` or with **Check now**.
6. **Retiring `serve.py` (Entries 18–22):** Entry 18 extracts `load_runbook`, `Step`, `Code`, `Host`, and `applies_to_host` from `serve.py` into `tools/remote-execution/runbooks/runbook_parser.py` (a `py_library`) and makes `serve.py` re-export those names so the HTTP server stays green. Entry 19 moves the parser unit tests into `runbook_parser_test.py` and switches `runbook_snippets.py`, `azure_spot_vm_lifecycle_test.py`, and the parser calls in `azure_spot_walkthrough_test.py` to `import runbook_parser`; the walkthrough test keeps `import serve` and its `:serve` Bazel dependency for `test_interactive_http_walkthrough_for_spot_and_local_hosts` until Entry 21. Entry 20 then imports `~/.local/state/ci-runbook/<host>.json` into `runbook_step_states` as unverified `legacy_claim` notes and runs `ssh_probe` checks to upgrade live hosts to `CHECKED`. Entry 21 removes `serve.py`'s state store, HTML renderer, and HTTP server (everything below `default_runbook_path()` — today lines 703–1629 — plus unused imports) along with their tests and `runbooks:serve` doc references, and rewrites the walkthrough HTTP case against `runbook_parser`. Entry 22 deletes the leftover `serve.py` re-export shim and `:serve` / `:serve_test` BUILD targets while **keeping** `runbook_parser.py` — keeping every task under `planner-validation`'s 1,500-line limit.

## Risks / open questions

1. **Runtime kill switches for every new external call, action runner, and blocking check:** The three potentially breaking engine surfaces carry default-on typed `KillSwitch`es (`declare_flags!`), and the terminal has a default-on app flag:
   - `RUNBOOK_SURFACE` (`work-db` / `runbook-checks` / `client-grpc`): Turning it `off` halts **all** `runbook-checks` calls to App Store Connect and Buildkite, stops active-build polling timers, stops automatic `human_driven` task completion, omits `"runbooks/1"` from `Handshake`, and makes `app-macos` render `human_driven` tasks in the existing `Brief` tab with manual `boss task complete`.
   - `RUNBOOK_STEP_AGENT` (`runbook-step-runner` / `client-grpc`): Turning it `off` omits `"runbook-step-agent/1"` from `Handshake` and refuses `StartStepAgent` / `ApproveStepAction` while keeping read-only self-checking runbooks active.
   - `RUNBOOK_AUTHORING_GATE` (`proposal-validation` / `planner-validation`): Turning it `off` restores today's acceptance of plain-prose `human_driven` proposals and project plans while keeping `boss runbook lint` available as an advisory CLI check.
   - `runbook_terminal` (feature flag read by `app-macos`): Turning it `off` hides the terminal and **Put in terminal** and stops checks triggered by finished commands. Turning `RUNBOOK_SURFACE` `off` also hides the terminal, because it lives inside the runbook.
2. **External API rate limits and cold-open check bursts (Measured in Entry 3):** Opening an 8-step runbook must never burst Buildkite or App Store Connect. `runbook-checks` caps concurrency at `3` per runbook, single-flights `(run_id, step_id)` checks, enforces a `30s` open-freshness cache, and bounds active-build polling (`10s -> 20s -> 30s`, max `30m`). Entry 3 records cold-open and rapid tab-switch traffic measurements before finalizing limits, per `BOSS_COORDINATOR.md`.
3. **Keychain availability across LaunchServices `Boss.app` and engine daemon:** Because LaunchServices-launched `Boss.app` does not inherit `.zshrc` variables, both `BuildkiteClusterSecretWriter` (Entry 10) and `runbook-checks` / `runbook-step-runner` resolve `boss.buildkite.api-token` and `APP_STORE_CONNECT_*` from macOS Keychain (`tools/boss/credential-store`) first, falling back to `~/.config/bk.yaml` or env vars in CLI/CI sessions.
4. **Apple portal steps unexposed by App Store Connect REST v1:** As verified in Walkthrough 1, Apple's REST API exposes blocking PLA errors (`403 FORBIDDEN.REQUIRED_AGREEMENTS_MISSING_OR_EXPIRED`) and beta-group creation, but neither Paid Apps tax schedules nor `POST /v1/apps`. `S1`'s evidence caption states the exact boundary verified, and `S4` splits human portal App creation from the approved `POST /v1/betaGroups` action cleanly.
5. **Command-finished and prompt-ready signals depend on the owner's shell (Entries 13–14):** The hook covers zsh, the macOS default (`133;A` on `PS1`, `133;A;k=s` on `PS2`, `133;C`, and `133;D;<exit_code>`). A setup that forces its own `ZDOTDIR` in `/etc/zshenv`, overwrites `PS2`, or uses another shell sends no local prompt marks: **Put in terminal** then refuses to type (offering **Copy** instead of risking unprompted execution — cases (a) and (b)), while an open `ssh <host>` session warns and requires per-line **Type Line** confirmation (case (e)), and the step is checked with **Check now** or on return to Boss after opening one of its links. Entry 13 tests the hook (including `PS2` `133;A;k=s`) against a real zsh on a pseudo-terminal.
6. **A new way for terminal text to leak (Entry 12):** Every later change to the shared terminal code could re-enable reading or logging for all terminals. Entry 12 makes privacy a property of the pane role that defaults to off, and adds a test that puts a marker string on the runbook terminal's screen and fails if the marker appears in any Boss log, diagnostic file or outgoing request.
7. **Keeping large cleanups under `planner-validation`'s 1,500-line cap (resolved 2027-01-01, updated after post-merge review of PR #5865):** `MAX_CHANGED_LINES = 1,500` in `tools/boss/engine/planner-validation/src/footprint.rs` exempts only generated lockfiles. Per the owner's recorded decision (2027-01-01), PR #5875 (`RunbookPrototype/`, 26 files / 8,221 lines) stays open as reference only and will be closed unmerged once Entries 7–9 and 12–14 ship (removing the prototype-deletion entry from the plan). The Mac Split Workbench (prototype `SplitWorkbenchDesignView.swift` 291 lines + `StepDetailComponents.swift` 866 lines plus gRPC client, signing verifier, approval card, navigator, and capture scenes) is three PRs (Entries 7–9). The terminal (prototype `RunbookTerminalController.swift` 531 + `RunbookTerminalViews.swift` 466 plus Ghostty wrapper, insertion, hook, and tests) is three PRs (Entries 12–14). Retiring `serve.py` (1,629 lines) + `serve_test.py` (507 lines) is five test-passing tasks: extract `runbook_parser.py` (Entry 18, ~1,400 changed lines counting the move's additions and deletions), move the parser tests and migrate the three Python consumers (Entry 19, ~410 lines), multi-host migration (Entry 20), remove HTTP/state/HTML and rewrite the walkthrough HTTP case (Entry 21, ~1,400 lines), and delete the leftover `serve.py` re-export shim while keeping the parser library (Entry 22) — so every entry stays honest and under 1,500 lines. Note that PR #5875's branch will drift behind `main` while it stays open as a reference.

## Proposed implementation task breakdown

Breakdown size: 23 entries (14 in-scope, 9 deferred) — cut along single-capability boundaries for the smallest v1 that makes the Boss iOS TestFlight runbook self-checking and collaborative on Mac using the owner-chosen Split Workbench design (PR #5875): 1 pure boss-runbook-format parser/linter crate, 2 work-db persistence with RUNBOOK_SURFACE and undo of UNVERIFIABLE_DONE, 3 read-only runbook-checks runner with REST cluster-secret list+policy checks, composite checks, active-build polling, S7 direct build-number pinning, and S8 BossFullVersion binding, 4 RunbookService proto and client-grpc handlers (`MarkUnverifiableStepDone.done` plus StartStepAgent retry from FAILED/REGRESSED), 5 BossClientKit Unix-socket transport and RunbookStreamStore, 6 declarative RunbookStepRunner with external-mutation approval (extending `//tools/testflight` for `asc.create_internal_beta_group`), 7 read-only macOS Split Workbench and navigator integration, 8 local Security.framework signing verifier, 9 approval and agent-action states, 10 Keychain-to-Buildkite secret uploader (`write_secrets` / `read_secrets_details` / `read_clusters`), 11 RUNBOOK_AUTHORING_GATE plus TestFlight conversion and walkthrough, 12 terminal panel with privacy and close confirmation, 13 Put in terminal with prompt readiness, 14 post-command checking. Per the owner's decision (2027-01-01), PR #5875 stays open as reference only and will be closed unmerged once Entries 7–9 and 12–14 ship, so the plan has no prototype-deletion entry (14 in-scope v1 entries total). Deferred Phase-2 entries (9): iPhone Runbook UI (15), multi-step wave execution over declared actions (16), sandboxed command_probe/ssh_probe checks with trust migration and approval (17), extract `runbook_parser.py` from `serve.py` (18, ~3 files / ~1,400 lines counting both sides of the move), move the parser tests and migrate serve.py's three Python consumers onto `runbook_parser` (19, ~6 files / ~410 lines), multi-host target selector and ci-worker-runbook.md migration (20), removing serve.py's state store/HTML renderer/HTTP server plus docs and tests and rewriting the walkthrough HTTP case against the parser (21, ~6 files / ~1,400 lines), deleting the leftover serve.py re-export shim while keeping `runbook_parser.py` (22), and bounded ACP model-driven step sessions (23). Parallelism: after Entry 4 merges, Entry 5 -> Entries 7 -> 8 -> 9 -> 10, then 12 -> 13 -> 14 (Swift/macOS track) runs in parallel with Entry 6 -> Entry 11 (Rust step-runner and TestFlight walkthrough track). Success measure (none met today): all 8 steps of tools/boss/docs/runbooks/boss-ios-testflight-release.md persist in WorkDb, self-check to CHECKED via the 5 v1 check kinds with zero secret values in evidence or manual checkboxes (S5 requires all eight secret names **and** `mono-boss-ios-release` in each access policy; ignoring cable-installed or older iPhone builds on S8 and surviving >25 later hourly scheduled no-op builds on S7 for both action-started and manually-started builds), gate external Buildkite/ASC mutations on SHA-256-bound owner approval, and unblock downstream tasks automatically on 8/8 verification. For the terminal: 0 line-break bytes handed over and 0 commands started before the owner presses Return across single-line, multi-line, trailing-newline, carriage-return, and comment/heredoc commands (waiting for 133;A at PS1, 133;A;k=s at PS2, 133;D+133;A when a previous command is running, or explicit owner confirmation for another program or an unmarked ssh session); a command with exit status 0 runs the real check and ticks only if it passes, while a failed command (`exit_code != 0`) or unknown status never ticks the step; and 0 bytes of terminal text or exit codes in logs, WorkDb, RPCs or chat unless the owner sends a selection.

### Add boss-runbook-format crate for Markdown runbook parsing and check linting

Create the pure `tools/boss/runbook-format` crate that parses one-off task descriptions and repository Markdown runbooks (`tasks.doc_path`) identically. Supports `who=person|agent|either` (plus location refinements and `claude` alias), explicit `after=` step DAG edges, resolved per-step `hosts`, v1 declarative `runbook-check` and `runbook-act` blocks, explicit v1 rejection of executable shell probes, and anti-"please verify" lint validation.

Task kind: project_task

Major deliverables:

1. Create focused crate `tools/boss/runbook-format` parsing GitHub-readable step headers (`- [ ] Title {#id who=... after=... approval=... hosts=...}`), YAML front matter (`title`, `order`, `classes`, `hosts`), fenced `runbook-check` specs for the v1 check kinds (`engine_state`, `asc_api`, `buildkite_api`, `apple_signing_files`, `composite`, `none`), and declarative `runbook-act` specs (`asc.create_internal_beta_group`, `buildkite.upsert_pipeline`, `buildkite.set_env_and_create_build`) with zero engine or database dependencies; also resolve each step's applicable hosts from front matter plus `hosts=` and list each step's command blocks (`sh`, `bash`, `zsh`, `console` fences) and `<name>` values to fill in, treating a bracketed name with a matching closing tag as ordinary text
2. Refuse executable probe/shell blocks (`command_probe`, `ssh_probe`, shell actions) outright in v1 with an explicit diagnostic, computing only per-step prose, check, and action SHA-256 fingerprints (`prose_sha256`, `check_fingerprint_sha256`, `act_fingerprint_sha256`; no unused `executable_blocks_sha256` in v1) so prose edits never invalidate finished steps
3. Enforce lint rules rejecting missing check declarations (unless `kind: none` carries a non-empty reason), duplicate or invalid step ids, `after=` cycles, and uncheckable "please verify" prose steps, tested against both the TestFlight runbook and `ci-worker-runbook.md` step headers

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/runbook-format/BUILD.bazel`
- `tools/boss/runbook-format/Cargo.toml`
- `tools/boss/runbook-format/src/lib.rs`
- `tools/boss/runbook-format/src/front_matter.rs`
- `tools/boss/runbook-format/src/parser.rs`
- `tools/boss/runbook-format/src/check_spec.rs`
- `tools/boss/runbook-format/src/act_spec.rs`
- `tools/boss/runbook-format/src/lint.rs`
- `tools/boss/runbook-format/tests/existing_runbooks_parse.rs`

Estimated size: ~11 files / ~780 changed lines

Reasoning: Delivers the definition-and-parser foundation for "Required setup and operations are shown as a runbook that a person and agents complete together: steps are saved, check themselves where possible", landing the pure crate first with minimal Bazel visibility and no dead Phase-2 fields.

Scope: in-scope

Effort: medium

Dependencies: none

### Persist runbook runs, step states, and definition-change reconciliation in work-db

Add SQLite persistence and reconciliation for runbook runs and step states in `work-db` without unused Phase-2 probe-trust columns. Keeps claims (`StepClaim`) strictly separate from verified `CHECKED` state, tracks `satisfied_at` so a later failing check surfaces `REGRESSED`, and gates all runbook checks, projections, and auto-completion on `RUNBOOK_SURFACE`.

Task kind: project_task

Major deliverables:

1. Add a unique UTC-timestamped schema migration creating `runbook_runs`, `runbook_step_states`, and `runbook_step_events` in `tools/boss/engine/work-db` (omitting Phase-2 `trust_state` and `approved_executable_sha256` columns until executable probes land) plus a default-on `RUNBOOK_SURFACE` typed `KillSwitch` whose `off` state stops all external runbook check calls, active-build polling, automatic task completion, `RunbookService` RPCs, and Needs Attention runbook projection
2. Implement definition-change reconciliation keyed by stable `step_id` so finished steps keep `CHECKED` / `UNVERIFIABLE_DONE` across prose edits and step reordering, mark `check_stale` only when `check_fingerprint_sha256` changes, persist structured non-secret step evidence (`evidence_detail_json`) for S3 signing expiry re-checks and S7->S8 verified build-number handoff, and retain retired step ids out of active totals
3. Project runbook step counts, active action/approval status, and regressed-step attention onto `human_driven` tasks in `navigator_projection.rs`, completing the task automatically when all applicable checkable steps reach `CHECKED` (or offering one-click completion when any `check=none` step was owner-confirmed). Persist `UNVERIFIABLE_DONE` and accept an undo that returns the step to `READY` (the `done=false` path of `MarkUnverifiableStepDone`) with an audit event; refuse undo on checkable steps.

Likely changed files:

- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/work-db/Cargo.toml`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/flags.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/migrations/m_runbook_runs_and_steps.rs`
- `tools/boss/engine/work-db/src/runbooks.rs`
- `tools/boss/engine/work-db/src/runbook_reconcile.rs`
- `tools/boss/engine/work-db/src/navigator_projection.rs`
- `tools/boss/engine/work-db/src/tests/runbooks_tests.rs`
- `tools/boss/engine/storage-values/src/runbook.rs`
- `tools/boss/runbook-format/BUILD.bazel`

Estimated size: ~13 files / ~840 changed lines

Reasoning: Delivers "steps are saved, check themselves where possible" by storing only v1-used run state, structured evidence, regression transitions (`CHECKED` -> `REGRESSED`), and step audit history in `WorkDb` outside git, bound 1:1 to `human_driven` tasks behind `RUNBOOK_SURFACE`.

Scope: in-scope

Effort: medium

Dependencies: Add boss-runbook-format crate for Markdown runbook parsing and check linting

### Implement read-only runbook check runner, composite checks, and TestFlight check adapters

Build `tools/boss/engine/runbook-checks` covering the exact v1 TestFlight check set (`engine_state`, `asc_api`, `buildkite_api`, `apple_signing_files`, `composite`, and `none`), active-build polling, direct-by-number re-checking of S7's recorded `verified_build_number` across unlimited later hourly no-op runs, and S8 `BossFullVersion` `"<version> (<build>)"` verification.

Task kind: project_task

Major deliverables:

1. Create focused crate `tools/boss/engine/runbook-checks` gated on `RUNBOOK_SURFACE` (making zero Apple or Buildkite calls when off), with single-flighted execution, 15s default / 60s max per-check timeouts, 30s auto-open freshness cache, concurrency limit 3 per run, a check reason (explicit, refocus or terminal command finished) under which only an explicit check may turn "not set up yet" into `FAILED` and only on-open checks use the freshness cache, secret/token/PEM/base64 output scrubbing, and bounded active-build polling (`10s -> 20s -> 30s` up to 30m while an open runbook or triggered build step observes an in-flight Buildkite build or ASC `PROCESSING` build)
2. Implement `asc_api` (reusing `//tools/testflight`), `buildkite_api` (pipeline/schedule/build GETs including direct single-build lookup `GET .../builds/{number}` plus REST cluster secret listing `GET /v2/organizations/{org}/clusters/{cluster_id}/secrets` returning `key` and `policy`, requiring every listed S5 secret to exist **and** admit `pipeline_slug: mono-boss-ios-release`; a secret that exists but does not admit `mono-boss-ios-release` returns `NotYetPresent`, so a passive check keeps S5 `READY` with quiet evidence and only an explicit **Check now** or post-action check turns it `FAILED`; no GraphQL), `apple_signing_files` (evaluating non-secret X.509/CMS facts and re-checking expiry after `.p12` deletion), and `composite` (including S7's direct build-number persistence and re-check: fetch `pinned_build_number` directly by number when action-started, or use the `per_page=25` recent-builds search only until a first `passed` `main` + ASC `VALID` build match `#N` is found when manually started; once `#N` verifies, persist `verified_build_number: N` in `evidence_detail_json` and re-check build `N` directly by number in Buildkite (`GET .../builds/{N}`) and App Store Connect (`filter[version]={N}`) on every later check so >25 subsequent hourly no-op runs never push `#N` out of a pagination window; read build expiry from Apple's separate `expired` attribute rather than from `processingState`, after confirming both fields against a real expired build's response)
3. Implement `engine_state: paired_device_connected` waking event-driven on `SessionService.Handshake` / `RedeemPairingToken` and binding S8 to S7's persisted `verified_build_number`: parse `paired_clients.last_client_version` (`BossFullVersion` stamped as `"<version> (<build>)"` by `sign-boss-ios.sh` and sent in `HandshakeRequest.client_version` by `AppModel.currentIdentity`) and require an unrevoked `ios` device seen after `S7.satisfied_at` whose integer `<build>` is `>= S7.verified_build_number`, with unit tests proving >25 subsequent hourly no-op builds keep S7 `CHECKED` (both action-started and manually-started) and cable-installed (`"0.0.0-dev-unstamped"`, bare `"1.0.0"`) or older (`"1.0.0 (41)"`) iPhone connections leave S8 unticked

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/testflight/BUILD.bazel`
- `tools/testflight/src/lib.rs`
- `tools/boss/engine/runbook-checks/BUILD.bazel`
- `tools/boss/engine/runbook-checks/Cargo.toml`
- `tools/boss/engine/runbook-checks/src/lib.rs`
- `tools/boss/engine/runbook-checks/src/runner.rs`
- `tools/boss/engine/runbook-checks/src/poller.rs`
- `tools/boss/engine/runbook-checks/src/redact.rs`
- `tools/boss/engine/runbook-checks/src/engine_state.rs`
- `tools/boss/engine/runbook-checks/src/asc_api.rs`
- `tools/boss/engine/runbook-checks/src/buildkite_api.rs`
- `tools/boss/engine/runbook-checks/src/apple_signing.rs`
- `tools/boss/engine/runbook-checks/tests/adapters_and_poller_test.rs`

Estimated size: ~15 files / ~980 changed lines

Reasoning: Delivers "steps are saved, check themselves where possible" accurately across all 8 TestFlight steps, preventing both S7 false regressions from later hourly scheduled builds and S8 false completions from cable-installed or pre-existing iOS builds.

Scope: in-scope

Effort: medium

Dependencies: Add boss-runbook-format crate for Markdown runbook parsing and check linting, Persist runbook runs, step states, and definition-change reconciliation in work-db

### Expose typed RunbookService on boss.client.v1 in protocol-client and client-grpc

Add `RunbookService` to `protocol-client` and `client-grpc` following `proto/breaking` additive rules (unary + server-streaming only, resumable cursor stream), carrying per-step commands, placeholders, and resolved host names in `WatchRunbook`, enforcing `LocalAccess::OperatorOnly` on `RecordLocalSigningCheck`, and wiring the `StepActionExecutor` seam so self-checking runbooks serve immediately before `runbook-step-agent` lands.

Task kind: project_task

Major deliverables:

1. Define `boss.client.v1.RunbookService` in `tools/boss/protocol-client/proto/boss/client/v1/runbook.proto` (`WatchRunbook` snapshot/delta/cursor stream, `RunCheck` with its reason (`EXPLICIT`, `REFOCUS`, `TERMINAL_COMMAND_FINISHED`; no field for terminal text or exit code), `RecordLocalSigningCheck` carrying non-secret X.509/CMS signing facts, `MarkUnverifiableStepDone` with `bool done` (`true` marks `UNVERIFIABLE_DONE`, `false` undoes it to `READY`), `StartStepAgent` (legal from `READY`, `FAILED`, and `REGRESSED` so a repaired token can retry), `ApproveStepAction`, `CancelStepAction`). `WatchRunbook` frames carry each step's commands, values to fill in, and applicable hosts resolved from front matter and `hosts=`, plus `RunbookSummary` on `NavigatorCard` and `WorkItem` advertised via capability `runbooks/1`
2. Implement `RunbookService` handlers and `MethodPolicy` entries in `tools/boss/engine/client-grpc` gated on `RUNBOOK_SURFACE` (workers always refused; `RecordLocalSigningCheck` enforced `LocalAccess::OperatorOnly` with `device_allowed: false` on `engine.grpc.sock`; paired devices permitted read/check/approve/cancel/unverifiable-done/start-step)
3. Define a narrow `StepActionExecutor` trait in `client-grpc` whose default unconfigured implementation (active until `runbook-step-agent` lands or whenever `RUNBOOK_STEP_AGENT` is off) omits `runbook-step-agent/1` from `Handshake` and returns `FAILED_PRECONDITION` on `StartStepAgent`, `ApproveStepAction`, and `CancelStepAction`

Likely changed files:

- `tools/boss/protocol-client/BUILD.bazel`
- `tools/boss/protocol-client/proto/boss/client/v1/board.proto`
- `tools/boss/protocol-client/proto/boss/client/v1/runbook.proto`
- `tools/boss/protocol-client/src/lib.rs`
- `tools/boss/protocol-client/tests/descriptor_contract.rs`
- `tools/boss/protocol-client/tests/wire_compat.rs`
- `tools/boss/engine/client-grpc/BUILD.bazel`
- `tools/boss/engine/client-grpc/Cargo.toml`
- `tools/boss/engine/client-grpc/src/lib.rs`
- `tools/boss/engine/client-grpc/src/method_policy.rs`
- `tools/boss/engine/client-grpc/src/board_service.rs`
- `tools/boss/engine/client-grpc/src/session_service.rs`
- `tools/boss/engine/client-grpc/src/runbook_service.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/src/app/server.rs`

Estimated size: ~15 files / ~840 changed lines

Reasoning: Exposes persisted runbooks and self-checks over the engine's typed `boss.client.v1` gRPC contract so "Required setup and operations are shown as a runbook that a person and agents complete together" with zero new untyped `engine.sock` messages and without blocking UI work on the step runner.

Scope: in-scope

Effort: medium

Dependencies: Implement read-only runbook check runner, composite checks, and TestFlight check adapters, Persist runbook runs, step states, and definition-change reconciliation in work-db

### Add local Unix-socket transport and RunbookStreamStore to BossClientKit

Focused Swift SDK PR adding local Unix-domain-socket dialing (`engine.grpc.sock`) and `RunbookStreamStore` to `BossClientKit`, tested against `engine_fixture_test`.

Task kind: project_task

Major deliverables:

1. Extend `EngineEndpoint` and `BossChannelManager` in `tools/boss/app-ios/ClientKit` with a `.unixDomainSocket(path:)` plaintext transport mode for local operator connections to `<state_root>/engine.grpc.sock`, keeping TLS + pinned-CA verification required for all IPv4/IPv6 endpoints
2. Add `RunbookStreamStore` (cursor-resumable `WatchRunbook` state reducer plus typed unary helpers for `RunCheck`, `RecordLocalSigningCheck`, `MarkUnverifiableStepDone` including `done=false` undo, `StartStepAgent` retry from `FAILED`/`REGRESSED`, `ApproveStepAction`, and `CancelStepAction`) and widen `boss_client_kit` visibility to `//tools/boss/app-macos:__pkg__`
3. Verify local Unix-socket handshake, `WatchRunbook` snapshot/delta/cursor resume, and `RecordLocalSigningCheck` end-to-end in `LiveEngineGrpcIntegrationTests`

Likely changed files:

- `tools/boss/app-ios/ClientKit/BUILD.bazel`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/BossChannelManager.swift`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/KeychainCredentialsStore.swift`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/PairingURI.swift`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/RunbookStreamStore.swift`
- `tools/boss/app-ios/ClientKit/Tests/BossClientKitTests/ChannelTLSTests.swift`
- `tools/boss/app-ios/ClientKit/Tests/BossClientKitTests/RunbookStreamStoreTests.swift`
- `tools/boss/app-ios/ClientKit/Tests/BossClientIntegrationTests/LiveEngineGrpcIntegrationTests.swift`

Estimated size: ~8 files / ~520 changed lines

Reasoning: Provides the shared Swift client transport and resumable stream store over `boss.client.v1.RunbookService` so `app-macos` (and later `app-ios`) render live self-checking runbooks without duplicating gRPC framing or adding legacy `engine.sock` messages.

Scope: in-scope

Effort: small

Dependencies: Expose typed RunbookService on boss.client.v1 in protocol-client and client-grpc

### Add declarative RunbookStepRunner with external-mutation approval and check verification

Implement `tools/boss/engine/runbook-step-runner` for v1's declared Buildkite and App Store Connect actions behind `RUNBOOK_STEP_AGENT`, with SHA-256-bound approval previews, created-build pinning for S7, structured failure handbacks, and mandatory post-action check evaluation.

Task kind: project_task

Major deliverables:

1. Create focused crate `tools/boss/engine/runbook-step-runner` behind a default-on `RUNBOOK_STEP_AGENT` typed `KillSwitch` (advertising `runbook-step-agent/1` in `Handshake` when on), implementing `StepActionExecutor` in an isolated `0700` per-attempt scratch directory using `credential-store` credentials for v1's three declared external actions (`asc.create_internal_beta_group`, `buildkite.upsert_pipeline`, `buildkite.set_env_and_create_build`, recording the created `pinned_build_number` in S7's action claim)
2. Enforce the two-phase `Prepare -> AWAITING_APPROVAL -> ApproveStepAction -> Execute` contract on every external mutation, rendering the exact target URL and HTTP payload diff and refusing execution unless `ApproveStepAction` supplies the matching `proposal_sha256`
3. Record structured handback notes (`what_succeeded`, `error_summary`, `remaining_for_person`) when an action fails, and trigger the step's independent `runbook-check` (including active-build polling on S7) after every successful action so only `runbook-checks` can transition the step to `CHECKED`. `StartStepAgent` from `FAILED` or `REGRESSED` rebuilds the proposal and returns the step to `AWAITING_APPROVAL` (the retry-after-repair path). Extend `//tools/testflight` with `asc.create_internal_beta_group` (`POST /v1/betaGroups`) rather than duplicating App Store Connect JWT/HTTP in the runner.

Likely changed files:

- `Cargo.toml`
- `Cargo.lock`
- `tools/testflight/BUILD.bazel`
- `tools/testflight/src/lib.rs`
- `tools/testflight/src/asc.rs`
- `tools/testflight/src/asc_tests.rs`
- `tools/boss/engine/runbook-step-runner/BUILD.bazel`
- `tools/boss/engine/runbook-step-runner/Cargo.toml`
- `tools/boss/engine/runbook-step-runner/src/lib.rs`
- `tools/boss/engine/runbook-step-runner/src/flags.rs`
- `tools/boss/engine/runbook-step-runner/src/proposal.rs`
- `tools/boss/engine/runbook-step-runner/src/asc_actions.rs`
- `tools/boss/engine/runbook-step-runner/src/buildkite_actions.rs`
- `tools/boss/engine/runbook-step-runner/tests/approval_and_handback_test.rs`
- `tools/boss/engine/app/BUILD.bazel`
- `tools/boss/engine/app/Cargo.toml`
- `tools/boss/engine/app/src/app/server.rs`

Estimated size: ~17 files / ~860 changed lines

Reasoning: Delivers "an agent does the ones it can, with approval for anything that changes an outside service" for all three automated TestFlight steps (S4 internal beta group, S6 inert pipeline + hourly schedule, and S7 enable + trigger first build), keeping the step's own check as sole judge of completion.

Scope: in-scope

Effort: medium

Dependencies: Expose typed RunbookService on boss.client.v1 in protocol-client and client-grpc, Implement read-only runbook check runner, composite checks, and TestFlight check adapters

### Build macOS read-only Split Workbench Runbook tab and navigator integration

Build the native SwiftUI Split Workbench Runbook tab and card badges in `app-macos` as a **read-only** self-checking surface (left step outline with `All` / `Needs you` / `Agent steps` filters, right step workbench with instructions/evidence/`Check now`/`Mark done`/`Undo mark done`). Uses `RunbookPrototype` (PR #5875) as reference only without importing it. Hides `Do this for me` gracefully when `runbook-step-agent/1` is absent. Signing-file verification, approval/agent banners, and Coordinator handoff land in Entries 8 and 9 so this PR stays under the 1,500-line cap.

Task kind: project_task

Major deliverables:

1. Add `NavigatorDetailSlot.runbook` (default tab when a task has a runbook and `runbooks/1` is advertised) and Needs Attention card progress/turn badges in `tools/boss/app-macos` over `BossClientKit` -> `engine.grpc.sock` using the owner-chosen Split Workbench design (no imports or dependencies on `//tools/boss/app-macos/RunbookPrototype`): summary banner with progress counts, `Check all`, and "What to do next" callout with `Go to <code>` (omitting deferred `Do everything you can` wave button); persistent left step outline (340pt, grouped by section, `All` / `Needs you` / `Agent steps` filter pills with live counts, state icon/spinner, code, title, plain status subtitle, `· Not checkable` marker, scroll-to-selected on open and change); right step workbench (`maxWidth: 820`) with header card (`section · Step X of Y`, `↑`/`↓` prev/next, code, title, status badge, actor, `After ...`), instructions, links, snippets with `Copy` (no **Put in terminal** yet), check evidence disclosure, and `Check now` / `Check again`
2. Wire `Mark done (not checked)` and **Undo mark done** on `kind: none` steps through `MarkUnverifiableStepDone` with `done=true` / `done=false` (returning `UNVERIFIABLE_DONE` to `READY`), refused on checkable steps; capture light/dark scenes covering both 10-step-scale and 47-step-scale runbooks in the half-done and `check=none` states via `//tools/boss/app-macos:component_capture`, registering the new scene in `ComponentCaptureRegistry.scenes` in `ComponentCaptureScene.swift`

Likely changed files:

- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Sources/Models+Navigator.swift`
- `tools/boss/app-macos/Sources/NavigatorDetailPresentation.swift`
- `tools/boss/app-macos/Sources/WorkNavigatorDetail.swift`
- `tools/boss/app-macos/Sources/WorkNavigatorRow.swift`
- `tools/boss/app-macos/Sources/WorkCardBadges.swift`
- `tools/boss/app-macos/Sources/Runbooks/LocalGrpcRunbookClient.swift`
- `tools/boss/app-macos/Sources/Runbooks/WorkNavigatorRunbookView.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookOutlineView.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookWorkbenchView.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookStepComponents.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/ComponentCaptureScene.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/RunbookNavigatorComponentScene.swift`
- `tools/boss/app-macos/Tests/BossTests/WorkNavigatorRunbookTests.swift`

Estimated size: ~14 files / ~1,290 changed lines

Reasoning: The PR #5875 prototype's `SplitWorkbenchDesignView.swift` (291 lines) plus `StepDetailComponents.swift` (866 lines) exceed the previous combined ~1,080-line estimate before gRPC, signing, approval, navigator, and capture scenes. This entry keeps the whole workbench layout from `SplitWorkbenchDesignView.swift` and the read-only parts of `StepDetailComponents.swift` (header, instructions, links, snippets, evidence, status badge: about 550 of its 866 lines), leaving the signing picker (about 150 lines) to Entry 8 and the approval card plus simulated inline chat (about 215 lines) to Entry 9: about 840 ported lines, plus about 450 lines of new gRPC client, navigator integration, capture scene and tests. That ships only the read-only workbench and navigator so the chosen Split Workbench is usable for self-checking TestFlight steps (including **Undo mark done**) without waiting on signing, approval, or the terminal, while staying under the 1,500-line cap.

Scope: in-scope

Effort: medium

Dependencies: Add local Unix-socket transport and RunbookStreamStore to BossClientKit

### Add local Security.framework signing-file verifier for apple_signing_files steps

Verify `.p12` / `.mobileprovision` pairs locally in `Boss.app` via `Security.framework` and submit only non-secret X.509/CMS facts over `RecordLocalSigningCheck`. Isolated from the read-only workbench so the signing crypto and buffer-zeroing path can be reviewed on its own.

Task kind: project_task

Major deliverables:

1. Implement local in-memory `Security.framework` verification (`SecPKCS12Import` + CMS profile decode) for `apple_signing_files` steps (S3): zero the `.p12` bytes and export password immediately in `Boss.app` and submit only non-secret X.509/CMS facts over `RecordLocalSigningCheck` (with `Verify new files…` for certificate rotation)
2. Capture light/dark signing-picker and verified-evidence scenes via `//tools/boss/app-macos:component_capture`, registering the new scene in `ComponentCaptureRegistry.scenes` in `ComponentCaptureScene.swift`, and unit-test Team-ID mismatch, expired cert, Development-profile rejection (`get-task-allow=true`), and buffer zeroing after submit

Likely changed files:

- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Sources/Runbooks/LocalAppleSigningVerifier.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookWorkbenchView.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookStepComponents.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/ComponentCaptureScene.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/RunbookSigningComponentScene.swift`
- `tools/boss/app-macos/Tests/BossTests/LocalAppleSigningVerifierTests.swift`

Estimated size: ~7 files / ~380 changed lines

Reasoning: Isolates the in-process `.p12` handling that must never send secret bytes over RPC, so S3 of TestFlight can tick itself from facts extracted on the Mac.

Scope: in-scope

Effort: small

Dependencies: Build macOS read-only Split Workbench Runbook tab and navigator integration

### Add Split Workbench approval, agent-action, and Coordinator step-question states

Add the live agent-collaboration surface on the Split Workbench: SHA-256-bound external-mutation approval card, agent progress / stuck handback, failed and regressed banners with **Retry with agent**, and `Ask about step…` into existing Coordinator Chat. Hides `Do this for me` when `runbook-step-agent/1` is absent.

Task kind: project_task

Major deliverables:

1. Add state banners on the right workbench: plain-language `Where` / `What will change` / undo / collapsible `Exact requests` approval card with `Approve` and `Not now` bound to `ApproveStepAction(proposal_sha256)` / `CancelStepAction`; agent progress and stuck-handback cards; `Check failed` and `Was true, no longer passes` banners with auto-expanded evidence; capability-gated **Do this for me** (`StartStepAgent`) that is also legal from `FAILED` and `REGRESSED` so a repaired token can retry
2. Wire `Ask about step…` on each step to prefill and focus Boss's existing `CoordinatorChatPanel` composer with structured `(work_item_id, step_id, state, evidence)` context (instead of the prototype's simulated inline chat box), and capture light/dark scenes covering approval, failed check, regressed, and agent-working states on both 10-step-scale and 47-step-scale runbooks via `//tools/boss/app-macos:component_capture`

Likely changed files:

- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Sources/Runbooks/RunbookApprovalCardView.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookStepComponents.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookWorkbenchView.swift`
- `tools/boss/app-macos/Sources/Runbooks/WorkNavigatorRunbookView.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/RunbookNavigatorComponentScene.swift`
- `tools/boss/app-macos/Tests/BossTests/WorkNavigatorRunbookTests.swift`

Estimated size: ~7 files / ~540 changed lines

Reasoning: Completes "an agent does the ones it can, with approval for anything that changes an outside service" on the Mac Split Workbench, including the **Undo mark done** control already in Entry 7 and the retry-from-Failed/Regressed path added to the state machine, without folding signing or the terminal into the same PR.

Scope: in-scope

Effort: medium

Dependencies: Build macOS read-only Split Workbench Runbook tab and navigator integration, Add declarative RunbookStepRunner with external-mutation approval and check verification

### Add Keychain-authenticated direct-to-Buildkite cluster secret uploader in app-macos

Dedicated security-focused PR adding direct Buildkite cluster secret upload to the Mac Runbook Split Workbench, with explicit macOS Keychain credential acquisition (`boss.buildkite.api-token`), ephemeral TLS transport, policy-only grants on the four shared secrets, and component/unit tests.

Task kind: project_task

Major deliverables:

1. Implement `BuildkiteTokenKeychainStore` in `tools/boss/app-macos` reading a Buildkite API Access Token from macOS Login Keychain (`service = "boss.buildkite.api-token"`, entered once via `NSSecureTextField` or imported with one click from `~/.config/bk.yaml` and shared with `credential-store` for `buildkite_api` reads). The token must carry `write_secrets` (create/update secret values and policies), `read_secrets_details` (list `key` + `policy`; values are never returned), and `read_clusters` (resolve the Default cluster id). GraphQL is not used, so the token sheet does not ask for GraphQL API access. The deep link pre-selects those three scopes (plus existing pipeline/build read scopes the rest of TestFlight needs)
2. Add `RunbookDirectSecretSheet` and `BuildkiteClusterSecretWriter` for `buildkite_cluster_secrets` steps (S5): encode selected `.p12` / `.mobileprovision` files or password fields in process memory; `POST` the four **new** iOS secrets with policy `- pipeline_slug: mono-boss-ios-release` over `URLSessionConfiguration.ephemeral` (zero URL/disk cache, zero IPC/log/chat persistence); for the four **shared** secrets (`BOSS_DEVELOPER_TEAM_ID` and the three `APP_STORE_CONNECT_*`) that already exist, `PUT` only `description` and `policy` on `.../secrets/{id}` — never `value` — appending `pipeline_slug: mono-boss-ios-release` while keeping other pipelines' rules; zero buffers on exit; trigger `RunbookService.RunCheck`
3. Add unit tests against a local loopback HTTPS fake verifying cluster secret upload payloads, ACL policy attachment on create, policy-only PUT (no `value` body) for the four shared secrets, buffer zeroing, 403 remediation that names the missing `write_secrets` or `read_secrets_details` scope (never `write_clusters`), and post-upload check refresh that requires both names and `mono-boss-ios-release` in each `policy`

Likely changed files:

- `tools/boss/app-macos/Sources/Runbooks/BuildkiteTokenKeychainStore.swift`
- `tools/boss/app-macos/Sources/Runbooks/BuildkiteClusterSecretWriter.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookDirectSecretSheet.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookWorkbenchView.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/ComponentCaptureScene.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/RunbookSecretSheetComponentScene.swift`
- `tools/boss/app-macos/Sources/BossCapturePlan.swift`
- `tools/boss/app-macos/Tests/BossTests/BuildkiteClusterSecretWriterTests.swift`

Estimated size: ~8 files / ~520 changed lines

Reasoning: Isolates the security-sensitive secret-provisioning path for Step S5 so secrets required by "Required setup and operations are shown as a runbook that a person and agents complete together" travel directly from the person to Buildkite using a Keychain-stored `write_secrets` token and never enter chat, logs, or `WorkDb`. The four shared secrets get pipeline access via a policy-only PUT so S5 cannot tick while `mono-boss-ios-release` still cannot read them.

Scope: in-scope

Effort: small

Dependencies: Build macOS read-only Split Workbench Runbook tab and navigator integration

### Enforce RUNBOOK_AUTHORING_GATE, add boss runbook lint, and upgrade TestFlight runbook

Wire `RUNBOOK_AUTHORING_GATE` into proposal/plan validation, add `boss runbook lint` and coordinator authoring guidance, convert `boss-ios-testflight-release.md` to the executable 8-step format, and exercise the full `0/8 -> 8/8` TestFlight runbook including >25 subsequent hourly no-op builds for both action-started and manually-started S7 runs and cable-build rejection on S8.

Task kind: project_task

Major deliverables:

1. Add a default-on `RUNBOOK_AUTHORING_GATE` typed `KillSwitch` gating `boss-runbook-format` validation on worker `create-prerequisite-task` (`human_driven = true`) proposals and project plans (turning the switch `off` immediately restores today's acceptance of plain-prose human tasks), alongside a `boss runbook lint <path>` CLI subcommand
2. Document the v1 check and declared-action catalog in `tools/boss/docs/runbooks/check-catalog.md` and update `tools/boss/engine/coordinator-prompt` so planners, workers, and the coordinator emit self-checking runbooks while keeping the high bar for creating `human_driven` tasks
3. Upgrade `tools/boss/docs/runbooks/boss-ios-testflight-release.md` into the 8-step executable runbook (`#agreements` through `#phone-connect`) and add an end-to-end integration test walking `0/8 -> 8/8` for both an action-started S7 build and a manually-started S7 build, advancing the Buildkite fake through 30 (>25) subsequent hourly scheduled no-op/running `main` builds to prove S7 re-fetches `verified_build_number` directly by number and stays `CHECKED` past the 25-build pagination window, and proving S8 stays unticked when a cable-installed (`"0.0.0-dev-unstamped"` or bare `"1.0.0"`) or older TestFlight (`"1.0.0 (41)"`) iPhone connects before ticking `CHECKED` on `"1.0.0 (42)"`

Likely changed files:

- `tools/boss/cli/BUILD.bazel`
- `tools/boss/cli/Cargo.toml`
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/lib.rs`
- `tools/boss/cli/src/runbook_cmds.rs`
- `tools/boss/engine/proposal-validation/BUILD.bazel`
- `tools/boss/engine/proposal-validation/Cargo.toml`
- `tools/boss/engine/proposal-validation/src/flags.rs`
- `tools/boss/engine/proposal-validation/src/lib.rs`
- `tools/boss/engine/planner-validation/BUILD.bazel`
- `tools/boss/engine/planner-validation/Cargo.toml`
- `tools/boss/engine/planner-validation/src/project_plan.rs`
- `tools/boss/engine/coordinator-prompt/src/prompt_template.txt`
- `tools/boss/docs/runbooks/check-catalog.md`
- `tools/boss/docs/runbooks/boss-ios-testflight-release.md`
- `tools/boss/engine/client-grpc/BUILD.bazel`
- `tools/boss/engine/client-grpc/tests/testflight_runbook_walkthrough_test.rs`

Estimated size: ~17 files / ~800 changed lines

Reasoning: Closes the authoring loop behind `RUNBOOK_AUTHORING_GATE` and proves the complete Boss iOS TestFlight runbook delivers "Required setup and operations are shown as a runbook that a person and agents complete together: steps are saved, check themselves where possible, and an agent does the ones it can, with approval for anything that changes an outside service". `client-grpc/BUILD.bazel` is listed because that package declares each integration test explicitly.

Scope: in-scope

Effort: medium

Dependencies: Add declarative RunbookStepRunner with external-mutation approval and check verification, Expose typed RunbookService on boss.client.v1 in protocol-client and client-grpc, Implement read-only runbook check runner, composite checks, and TestFlight check adapters

### Add a private GhosttyKit terminal panel with privacy and close confirmation

Add the owner's own terminal panel to the Mac Split Workbench runbook window (default Below; placement still undecided), built on the app's existing GhosttyKit terminals and without importing `RunbookPrototype`. This PR ships the panel, `PaneRole.runbook` privacy, **Ask about selection**, and close/quit interception. **Put in terminal** and post-command checking land in Entries 13 and 14 so the estimate stays honest against the prototype's ~1,000 lines of controller + views before the Ghostty wrapper, insertion, hook, and tests.

Task kind: project_task

Major deliverables:

1. Terminal panel defaulting to Below placement (keeping Beside/Drawer open until owner decides; no imports from `RunbookPrototype`): a resizable, hideable panel in the Mac runbook window that reuses `TerminalPaneSession` and `GhosttyTerminalView` with a new `PaneRole.runbook` (one login shell per open runbook, started in `~`, kept alive across step changes); header shows `Your Terminal`, abbreviated working directory, `"Private · Not read by agents or saved"`, optional **Open session to `<host>`** (types nothing yet — Entry 13 owns typing), **Ask about selection…**, placement switcher, and **Hide** (`⌘J`)
2. Privacy and pre-close confirmation: no pane monitor, diagnostics, saved transcript or RPC that reads or types in the terminal; `Ask about selection` shows an editable preview and sends to Coordinator Chat only on `Send to chat`; intercept window close before `willClose` (via `MainWindowQuit.swift` / close-confirmation hook) and app quit while a command is running (updating `QuitConfirmationTests.swift`); gate with default-on `runbook_terminal` flag; add a marker-string leak test that fails if runbook-terminal text appears in any Boss log, diagnostic file, or outgoing request

Likely changed files:

- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Sources/Runbooks/RunbookTerminalController.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookTerminalPanelView.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookTerminalAskSheet.swift`
- `tools/boss/app-macos/Sources/Runbooks/WorkNavigatorRunbookView.swift`
- `tools/boss/app-macos/Sources/Ghostty/GhosttyRuntime.swift`
- `tools/boss/app-macos/Sources/Ghostty/GhosttyTerminalView.swift`
- `tools/boss/app-macos/Sources/Ghostty/TerminalPaneSession.swift`
- `tools/boss/app-macos/Sources/BossMacApp.swift`
- `tools/boss/app-macos/Sources/MainWindowQuit.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/ComponentCaptureScene.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/RunbookTerminalComponentScene.swift`
- `tools/boss/app-macos/Tests/BossTests/RunbookTerminalTests.swift`
- `tools/boss/app-macos/Tests/BossTests/QuitConfirmationTests.swift`
- `tools/boss/engine/feature-flags/src/flags/runbook_terminal.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`

Estimated size: ~16 files / ~1,200 changed lines

Reasoning: The prototype's `RunbookTerminalController.swift` (531) and `RunbookTerminalViews.swift` (466) total about 1,000 lines before the Ghostty wrapper, insertion, hook, and tests. This entry keeps the panel/session/placement/privacy parts of the controller (about 300 lines; the insertion and prompt-readiness parts, about 150 lines, go to Entry 13, and the post-command exit-code hook, about 80 lines, goes to Entry 14) and the panel chrome, header, placement switcher, and **Ask about selection** views (about 345 lines; the typed-not-run and **Type Anyway** surfaces, about 120 lines, go to Entry 13): about 650 ported lines, plus about 550 lines for the `PaneRole.runbook` privacy wiring, close/quit interception, zsh hook, marker leak test, capture scene and tests. Shipping the panel, privacy, and close confirmation first delivers a visible private terminal in the chosen Split Workbench without folding prompt-readiness and post-command checking into the same PR, and stays under the 1,500-line cap.

Scope: in-scope

Effort: medium

Dependencies: Build macOS read-only Split Workbench Runbook tab and navigator integration

### Add Put in terminal with unified five-case prompt readiness

Add **Put in terminal** that hands over zero line-break or control bytes, handles shell comments safely (preserving here-document lines), never presses Return, and follows one unified prompt-readiness rule across all five cases, driven by a first-party zsh hook.

Task kind: project_task

Major deliverables:

1. Each command gets **Put in terminal** beside **Copy** through pure `RunbookCommandInsertion` handing over zero line-break or control bytes, never pressing Return, typing separate lines one at a time, showing comment-only lines as untyped notes with `INTERACTIVE_COMMENTS` enabled in the zsh hook (typing `#` lines inside here-documents as content), requiring `<name>` values first, and enforcing the five prompt-readiness cases: (a) first line waits for `OSC 133;A` (`PS1`), refusing with `Copy` if absent; (b) next line of an unfinished command waits for `OSC 133;A;k=s` (`PS2`), refusing with `Copy` if absent; (c) next separate line while the previous command runs (`133;C` without `133;D`/`133;A;k=s`) waits for `133;D` then `133;A` with `Cancel waiting`; (d) another foreground program refuses unless the owner confirms **Type Anyway** (default **Cancel**); (e) an open `ssh <host>` session with no marks (started via **Open session to `<host>`** under case (a)) never auto-types or hangs on `133;A`, warns no marks exist, and types one line only after the owner confirms **Type Line**
2. Add a small first-party zsh file, used only by this terminal through a per-terminal `ZDOTDIR` (not Ghostty's GPLv3 script): restore the owner's own `ZDOTDIR`, load their startup files, enable `INTERACTIVE_COMMENTS`, and emit `OSC 133;A` (`PS1`), `OSC 133;A;k=s` (`PS2`), `133;C`, and `133;D;<exit_code>`. Tests: single-line, multi-line, trailing-newline, carriage-return, and comment/heredoc commands; cases (a)–(e) individually including absent-mark refusal, continuation-mark wait, cancel-while-running, **Type Anyway** override, and unmarked `ssh` **Type Line** confirmation; `component_capture` light/dark scenes for typed-not-run and Type Anyway

Likely changed files:

- `tools/boss/app-macos/BUILD.bazel`
- `tools/boss/app-macos/Resources/runbook-terminal-zsh/.zshenv`
- `tools/boss/app-macos/Sources/Runbooks/RunbookCommandInsertion.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookTerminalController.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookStepComponents.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookWorkbenchView.swift`
- `tools/boss/app-macos/Sources/Ghostty/GhosttyRuntime.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/RunbookTerminalComponentScene.swift`
- `tools/boss/app-macos/Tests/BossTests/RunbookCommandInsertionTests.swift`
- `tools/boss/app-macos/Tests/BossTests/RunbookTerminalTests.swift`

Estimated size: ~10 files / ~620 changed lines

Reasoning: Delivers the person's half of "a runbook that a person and agents complete together" for commands: **Put in terminal** never runs the command, and the five prompt-readiness cases learned from trying PR #5875 keep a multi-line command from partly running by itself.

Scope: in-scope

Effort: medium

Dependencies: Add a private GhosttyKit terminal panel with privacy and close confirmation

### Add post-command checking that never ticks on a failed command

Handle `GHOSTTY_ACTION_COMMAND_FINISHED` for the runbook terminal so a command that exits 0 runs the followed step's real `RunCheck`, and a failed or unknown exit never ticks the step.

Task kind: project_task

Major deliverables:

1. Handle `GHOSTTY_ACTION_COMMAND_FINISHED` for this terminal only, keeping prompt-state tracking strictly semantic (never reading command/password text); keep `exit_code` strictly local inside `Boss.app` (never sent over RPC or logged); when `exit_code == 0`, call `RunCheck` with reason `TERMINAL_COMMAND_FINISHED` for the followed step (debounced to 5s, passing no command, output or exit code); when `exit_code != 0` or exit status is unknown, do not auto-trigger a tick so a failed command can never tick the step (leave explicit `Check now` available)
2. Tests: failed command (`exit_code != 0` or unknown) never triggers a tick; successful command triggers `RunCheck` with `TERMINAL_COMMAND_FINISHED` and no exit code on the wire; `kind: none` steps are never ticked this way; `component_capture` light/dark scene of a finished command leading to the S5 check

Likely changed files:

- `tools/boss/app-macos/Sources/Runbooks/RunbookTerminalController.swift`
- `tools/boss/app-macos/Sources/Ghostty/GhosttyRuntime.swift`
- `tools/boss/app-macos/Sources/Runbooks/WorkNavigatorRunbookView.swift`
- `tools/boss/app-macos/Sources/ComponentCapture/RunbookTerminalComponentScene.swift`
- `tools/boss/app-macos/Tests/BossTests/RunbookTerminalTests.swift`

Estimated size: ~5 files / ~380 changed lines

Reasoning: Extends "steps are saved, check themselves where possible" to steps done with a command, enforcing the failed-command-never-ticks requirement learned from trying PR #5875, as its own PR after prompt-ready typing works.

Scope: in-scope

Effort: small

Dependencies: Add Put in terminal with unified five-case prompt readiness

### Add iPhone Runbook detail view, mobile external-action approval, and Coordinator step handoff

Add mobile Runbook progress, external-mutation approval, check refresh, and step-contextual Coordinator question handoff in `tools/boss/app-ios`.

Task kind: project_task

Major deliverables:

1. Render compact runbook progress (`6 / 8`) and approval/turn badges on iOS `WorkCardRowView` in `Needs Attention` and `In Progress` when the engine advertises `runbooks/1`
2. Add `RunbookDetailSection` to `WorkItemDetailSheet` in `tools/boss/app-ios` subscribing via `RunbookStreamStore` to display live self-checking steps, redacted check evidence, `Check`, `Do this for me`, `Mark done` (only on `check=none` steps) and **Undo mark done**, and native `Approve` / `Not now` cards for external mutations over Tailscale; a step with commands shows each command with its values to fill in highlighted, `Copy`, and `Run this in the terminal on your Mac`, with no terminal, no `Put in terminal` and no view of the Mac's terminal, and still ticks itself when its check passes
3. Wire `Ask Coordinator about step` on iOS to open `CoordinatorChat` with a structured step context header, verified with `BossIOSTests` unit tests and iOS simulator captures

Likely changed files:

- `tools/boss/app-ios/Sources/Work/BoardTransport.swift`
- `tools/boss/app-ios/Sources/Work/WorkPresentation.swift`
- `tools/boss/app-ios/Sources/Work/WorkCardRowView.swift`
- `tools/boss/app-ios/Sources/Work/WorkItemDetailSheet.swift`
- `tools/boss/app-ios/Sources/Work/RunbookDetailSection.swift`
- `tools/boss/app-ios/Sources/Work/RunbookStepApprovalCard.swift`
- `tools/boss/app-ios/Sources/Work/RunbookController.swift`
- `tools/boss/app-ios/Sources/Capture/WorkCaptureFixtures.swift`
- `tools/boss/app-ios/Tests/RunbookPresentationTests.swift`
- `tools/boss/app-ios/Tests/SimulatorCaptureTests.swift`

Estimated size: ~10 files / ~760 changed lines

Reasoning: Deferred from v1 per the smallest-first-version shape rule: Step S8 of TestFlight self-checks via the iPhone's existing `SessionService.Handshake` (`BossFullVersion`) without a dedicated iOS Runbook screen, so mobile Runbook browsing and remote Tailscale step approval land in Phase 2.

Scope: deferred (future / not a v1 blocker)

Effort: medium

Dependencies: Add declarative RunbookStepRunner with external-mutation approval and check verification, Add local Unix-socket transport and RunbookStreamStore to BossClientKit

### Add "Do everything you can" multi-step DAG wave execution over declared actions

Add multi-step `Do everything you can` wave traversal across `after=` edges for declared actions in `runbook-step-runner` and `app-macos`, independent of model-driven ACP step sessions.

Task kind: project_task

Major deliverables:

1. Add `RunAllEligibleAgentSteps` and `CancelAgentWave` RPCs to `boss.client.v1.RunbookService` and `BossClientKit`
2. Implement DAG wave traversal in `runbook-step-runner` over declared actions: re-check unfinished steps, execute ready non-external steps, prepare `AWAITING_APPROVAL` cards at every ready external-service gate without crossing unapproved or `who=person` steps, and advance automatically to newly unblocked declared actions as checks pass
3. Wire the `Do everything you can` toolbar button and active-wave stop banner in `app-macos`

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/runbook.proto`
- `tools/boss/engine/runbook-step-runner/src/wave.rs`
- `tools/boss/engine/runbook-step-runner/src/lib.rs`
- `tools/boss/engine/client-grpc/src/runbook_service.rs`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/RunbookStreamStore.swift`
- `tools/boss/app-macos/Sources/Runbooks/WorkNavigatorRunbookView.swift`
- `tools/boss/app-macos/Tests/BossTests/WorkNavigatorRunbookTests.swift`
- `tools/boss/engine/runbook-step-runner/tests/wave_orchestration_test.rs`

Estimated size: ~8 files / ~580 changed lines

Reasoning: Deferred from v1 per Decision S1 so single-step approved action execution (`Do this for me`) soaks first; kept independent of ACP model sessions because wave traversal runs directly over v1's declared actions.

Scope: deferred (future / not a v1 blocker)

Effort: medium

Dependencies: Add declarative RunbookStepRunner with external-mutation approval and check verification, Add Split Workbench approval, agent-action, and Coordinator step-question states

### Add sandboxed command_probe and ssh_probe checks with executable-digest trust approval

Introduce executable check probes (`command_probe`, `ssh_probe`), their `runbook_runs` trust schema migration, and the `TrustExecutableChecks` operator approval UI as one focused capability.

Task kind: project_task

Major deliverables:

1. Add `executable_blocks_sha256` computation to `boss-runbook-format` and a new UTC-timestamped `work-db` migration adding `trust_state` and `approved_executable_sha256` columns to `runbook_runs` (auto-trusting runbooks read from merged `main` while holding inline or unmerged executable probes pending approval)
2. Implement Seatbelt/bubblewrap read-only `command_probe` and multiplexed `ssh_probe` check adapters in `runbook-checks`, refusing execution unless `trust_state` authorizes the current `executable_blocks_sha256`
3. Add `LocalAccess::OperatorOnly` `TrustExecutableChecks` RPC to `RunbookService` and the inline command-preview / diff approval banner in `app-macos`

Likely changed files:

- `tools/boss/runbook-format/src/check_spec.rs`
- `tools/boss/runbook-format/src/lib.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/migrations/m_runbook_probe_trust.rs`
- `tools/boss/engine/work-db/src/runbooks.rs`
- `tools/boss/engine/runbook-checks/src/command_probe.rs`
- `tools/boss/engine/runbook-checks/src/ssh_probe.rs`
- `tools/boss/engine/runbook-checks/src/lib.rs`
- `tools/boss/protocol-client/proto/boss/client/v1/runbook.proto`
- `tools/boss/engine/client-grpc/src/runbook_service.rs`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/RunbookStreamStore.swift`
- `tools/boss/app-macos/Sources/Runbooks/RunbookTrustBannerView.swift`
- `tools/boss/engine/runbook-checks/tests/probe_trust_and_sandbox_test.rs`

Estimated size: ~14 files / ~880 changed lines

Reasoning: Deferred from v1 because no TestFlight step executes shell or SSH probes; isolated in its own security-reviewable capability PR ahead of the multi-host CI worker runbook migration.

Scope: deferred (future / not a v1 blocker)

Effort: large

Dependencies: Add Split Workbench approval, agent-action, and Coordinator step-question states, Expose typed RunbookService on boss.client.v1 in protocol-client and client-grpc, Implement read-only runbook check runner, composite checks, and TestFlight check adapters

### Extract serve.py Markdown parser into runbook_parser.py

Move `serve.py`'s Markdown parser (`load_runbook`, `Step`, `Code`, `Host`, `applies_to_host`, and its private parsing helpers) into a dedicated Python library **before** deleting anything from `serve.py`, keeping the parser importable as its own module because the new Rust `boss-runbook-format` crate is not a Python import. Moving the roughly 640-line parser is an addition in the new file plus a deletion in `serve.py`; moving the parser tests and switching the three consumers in the same PR would push this entry past the 1,500-line cap, so that work is Entry 19.

Task kind: project_task

Major deliverables:

1. Create `tools/remote-execution/runbooks/runbook_parser.py` as a `py_library` containing `load_runbook`, `Step`, `Code`, `Host`, `applies_to_host`, and the parser helpers (today roughly `serve.py` lines 59-702), leaving `default_runbook_path`, `StateStore`, and everything below the parser in `serve.py`
2. Replace the moved code in `serve.py` with imports/re-exports of every parser name its HTTP server, renderer, and tests still use, so `serve.py`, `serve_test.py`, and the three Python consumers keep working unchanged
3. Add `:runbook_parser` to `tools/remote-execution/runbooks/BUILD.bazel` and make `:serve` depend on it, leaving `:serve` a `py_binary`

Likely changed files:

- `tools/remote-execution/runbooks/runbook_parser.py`
- `tools/remote-execution/runbooks/serve.py`
- `tools/remote-execution/runbooks/BUILD.bazel`

Estimated size: ~3 files / ~1,400 changed lines (about 680 added in `runbook_parser.py` including its module header and imports, about 640 deleted from `serve.py`, plus re-exports and BUILD wiring)

Reasoning: This is a pure code move that stays under `planner-validation`'s 1,500-line cap by counting both sides of the move. Because `serve.py` re-exports the parser, every existing test stays green and this entry is independently valid; Entry 19 then moves the parser tests and migrates the consumers onto the new library.

Scope: deferred (future / not a v1 blocker)

Effort: small

Dependencies: none

### Move parser tests to runbook_parser_test.py and migrate Python consumers

Move the parser unit tests out of `serve_test.py` and switch the three existing Python consumers onto `runbook_parser` after Entry 18 extracts the library. `azure_spot_walkthrough_test.py` is only partly a parser consumer: its HTTP walkthrough case keeps `import serve` and the `:serve` Bazel dependency until Entry 21 removes the HTTP server.

Task kind: project_task

Major deliverables:

1. Move `FrontMatterTest`, `StepParsingTest`, `AppliesToHostTest`, and the `FRONT` / `BODY` / `TEXT` fixtures and `host()` helper from `serve_test.py` into a new `runbook_parser_test.py` `py_test` importing `runbook_parser`, leaving `StateStoreTest`, `RendererTest`, `RealRunbookTest`, and `HttpApiTest` in `serve_test.py`
2. Switch `runbook_snippets.py` and `azure_spot_vm_lifecycle_test.py` from `import serve` to `import runbook_parser`
3. Move the parser calls (`load_runbook`, `Step`, `steps_for`, `applies_to_host`) in `azure_spot_walkthrough_test.py` to `runbook_parser` while keeping `import serve` and the `:serve` Bazel dependency for `test_interactive_http_walkthrough_for_spot_and_local_hosts` (`serve.App`, `serve.StateStore`, `serve.make_server`) until Entry 21 rewrites that case
4. Update `BUILD.bazel`: add `:runbook_parser_test`, point `:runbook_snippets` and `:azure_spot_vm_lifecycle_test` at `:runbook_parser`, and keep both `:runbook_parser` and `:serve` in `:azure_spot_walkthrough_test` deps

Likely changed files:

- `tools/remote-execution/runbooks/runbook_parser_test.py`
- `tools/remote-execution/runbooks/serve_test.py`
- `tools/remote-execution/runbooks/BUILD.bazel`
- `tools/remote-execution/runbooks/runbook_snippets.py`
- `tools/remote-execution/runbooks/azure_spot_vm_lifecycle_test.py`
- `tools/remote-execution/runbooks/azure_spot_walkthrough_test.py`

Estimated size: ~6 files / ~410 changed lines (about 166 test lines added and 166 removed, plus consumer imports and BUILD wiring)

Reasoning: The three Python consumers depend on `serve` parser APIs and cannot import the Rust crate. Splitting the test move and consumer migration out of Entry 18 keeps both halves under the cap and leaves every test with a real replacement module; the walkthrough test's HTTP case stays on `serve` until Entry 21 removes the server.

Scope: deferred (future / not a v1 blocker)

Effort: small

Dependencies: Extract serve.py Markdown parser into runbook_parser.py

### Add multi-host target selector and migrate ci-worker-runbook.md

Add multi-host `hosts=` target selection to Boss Runbooks, equip `ci-worker-runbook.md` with self-checks, and import legacy `serve.py` state files. Parser extraction and consumer migration are Entries 18–19; `serve.py` HTTP retirement is Entries 21–22.

Task kind: project_task

Major deliverables:

1. Add per-target (`hosts=` / `classes:` front matter) run selection and `<host>` interpolation to `RunbookService`, `work-db`, and the macOS Runbook header target picker, which also fills in `<host>` in commands and limits the terminal's `Open session to <host>` to the chosen host
2. Annotate `tools/remote-execution/runbooks/ci-worker-runbook.md` steps with read-only `command_probe` / `ssh_probe` checks (and `kind: none` reasons for physical BIOS/cabling steps), keeping the `## Interactive use` section until `serve.py`'s HTTP server is removed so `serve_test.py` stays green
3. Add `boss runbook import-legacy-ci-state` to import `~/.local/state/ci-runbook/<host>.json` entries as unverified legacy claims so live probes upgrade verified hosts to `CHECKED`

Likely changed files:

- `tools/boss/protocol-client/proto/boss/client/v1/runbook.proto`
- `tools/boss/engine/work-db/src/runbooks.rs`
- `tools/boss/engine/client-grpc/src/runbook_service.rs`
- `tools/boss/app-ios/ClientKit/Sources/BossClientKit/RunbookStreamStore.swift`
- `tools/boss/app-macos/Sources/Runbooks/WorkNavigatorRunbookView.swift`
- `tools/boss/cli/src/runbook_cmds.rs`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`
- `tools/remote-execution/runbooks/BUILD.bazel`

Estimated size: ~8 files / ~720 changed lines

Reasoning: Deferred from v1 per Decision S1: migrates multi-host fleet onboarding (`ci-worker-runbook.md`) onto Boss Runbooks once `command_probe` and `ssh_probe` have landed and the Python parser library already serves the three consumers.

Scope: deferred (future / not a v1 blocker)

Effort: large

Dependencies: Add a private GhosttyKit terminal panel with privacy and close confirmation, Add sandboxed command_probe and ssh_probe checks with executable-digest trust approval, Move parser tests to runbook_parser_test.py and migrate Python consumers, Enforce RUNBOOK_AUTHORING_GATE, add boss runbook lint, and upgrade TestFlight runbook

### Remove serve.py state store, HTML renderer, HTTP server, and server docs

Retire the state-store, HTML-rendering, and HTTP-server half of `tools/remote-execution/runbooks/serve.py` — `StateStore`, `state_view`, the HTML renderer and `_PAGE` template, and the HTTP server/CLI (`App`, `Handler`, `Server`, `make_server`, `main`), meaning everything below `default_runbook_path()` (today lines 703-1629; after Entries 18–19 move the parser out, those line numbers no longer apply) — together with its tests and doc references, keeping the `runbook_parser.py` library and the thin `serve.py` re-export shim green.

Task kind: project_task

Major deliverables:

1. Delete `StateStore`, `state_view`, the HTML renderer and `_PAGE` template, and the HTTP server/CLI (`App`, `Handler`, `Server`, `make_server`, `main`) from `tools/remote-execution/runbooks/serve.py` (about 943 deleted lines in today's file, plus about 16 now-unused stdlib import/constant lines), leaving `serve.py` as a re-export of `runbook_parser`; after deliverable 3 no caller of the deleted symbols remains
2. Delete `StateStoreTest`, `RendererTest`, `HttpApiTest`, and the HTML/API assertions in `RealRunbookTest` from `tools/remote-execution/runbooks/serve_test.py` (~298 deleted lines), leaving any leftover shim tests green
3. Rewrite `test_interactive_http_walkthrough_for_spot_and_local_hosts` in `tools/remote-execution/runbooks/azure_spot_walkthrough_test.py` against `runbook_parser` (`load_runbook`, `steps_for`, `applies_to_host`) so it keeps the step-order, host-applicability, and single-VM-gate assertions without an HTTP round trip; remove that case's HTTP/`StateStore` assertions, its `import serve`, the now-unused HTTP imports, and the `:serve` entry in `:azure_spot_walkthrough_test` deps (the tick/state-store behavior it exercised is deleted with the HTTP API)
4. Switch `//tools/remote-execution/runbooks:serve` in `BUILD.bazel` from `py_binary` to a thin `py_library` re-export and remove the `runbooks:serve` instructions from `tools/remote-execution/runbooks/ci-worker-runbook.md` and `tools/remote-execution/README.md`

Likely changed files:

- `tools/remote-execution/runbooks/serve.py`
- `tools/remote-execution/runbooks/serve_test.py`
- `tools/remote-execution/runbooks/azure_spot_walkthrough_test.py`
- `tools/remote-execution/runbooks/BUILD.bazel`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`
- `tools/remote-execution/README.md`

Estimated size: ~6 files / ~1,400 changed lines

Reasoning: This removes the state store/HTML/HTTP half of the 1,629-line `serve.py` script (and 507-line `serve_test.py`) once Boss Runbooks replace the local checklist server for "Required setup and operations are shown as a runbook that a person and agents complete together", kept separate from multi-host migration and under the 1,500-line limit because Entries 18–19 already removed the parser. The estimate includes the walkthrough test rewrite (about 130 changed lines). The Python parser library from Entries 18–19 stays; only the re-export shim remains for Entry 22 to delete.

Scope: deferred (future / not a v1 blocker)

Effort: small

Dependencies: Add multi-host target selector and migrate ci-worker-runbook.md

### Delete leftover serve.py re-export shim, keeping runbook_parser.py

Remove the leftover `serve.py` re-export shim, its remaining `serve_test.py` tests, and the `:serve` / `:serve_test` Bazel targets after Entry 21 lands. **Keep** `runbook_parser.py` and `runbook_parser_test.py` — those are the replacement the three Python consumers use.

Task kind: project_task

Major deliverables:

1. Delete `tools/remote-execution/runbooks/serve.py` (the thin re-export left after Entry 21)
2. Delete leftover `serve_test.py` if any shim tests remain
3. Remove the `:serve` and `:serve_test` targets from `tools/remote-execution/runbooks/BUILD.bazel` and verify `bazel test //tools/remote-execution/runbooks/...` passes with zero remaining references to `serve` as a parser module (`runbook_parser` remains)

Likely changed files:

- `tools/remote-execution/runbooks/serve.py` (delete)
- `tools/remote-execution/runbooks/serve_test.py` (delete)
- `tools/remote-execution/runbooks/BUILD.bazel`

Estimated size: ~3 files / ~80 changed lines

Reasoning: Final cleanup of the thin `serve.py` re-export shim left after Entry 21 removed the HTTP/CLI half, without deleting the Python parser library the snippets and Azure Spot tests still import.

Scope: deferred (future / not a v1 blocker)

Effort: small

Dependencies: Remove serve.py state store, HTML renderer, HTTP server, and server docs

### Add bounded ACP model-driven step sessions with capability grants and mutation proposals

Add bounded headless ACP model step execution (`agent_prompt` + `propose_step_mutation` + capability grants) to `runbook-step-runner` as its own single-capability PR.

Task kind: project_task

Major deliverables:

1. Extend `boss-runbook-format` and `runbook-step-runner` with `agent_prompt` actions backed by short-lived headless ACP sessions (`tools/boss/engine/acp-worker`) in `0700` scratch directories
2. Implement explicit per-step capability grants (`ssh:<host>`, `azure:Boss`, `buildkite`, `repo_readonly`) denying ambient host credential access
3. Add the `propose_step_mutation` ACP tool that suspends external, paid, or irreversible commands in `AWAITING_APPROVAL` and unlocks only the exact SHA-256-approved command upon `ApproveStepAction`

Likely changed files:

- `tools/boss/runbook-format/src/act_spec.rs`
- `tools/boss/engine/runbook-step-runner/BUILD.bazel`
- `tools/boss/engine/runbook-step-runner/Cargo.toml`
- `tools/boss/engine/runbook-step-runner/src/capabilities.rs`
- `tools/boss/engine/runbook-step-runner/src/acp_step_agent.rs`
- `tools/boss/engine/runbook-step-runner/src/lib.rs`
- `tools/boss/engine/runbook-step-runner/tests/acp_step_session_test.rs`

Estimated size: ~7 files / ~620 changed lines

Reasoning: Deferred from v1 per Decision S2 because TestFlight's automated steps are fully covered by v1's declared REST actions, whereas open-ended ACP model step execution serves diagnostic SSH and cloud host-onboarding steps in Phase 2.

Scope: deferred (future / not a v1 blocker)

Effort: large

Dependencies: Add declarative RunbookStepRunner with external-mutation approval and check verification, Add sandboxed command_probe and ssh_probe checks with executable-digest trust approval

Non-blocking merge-order hints:

- Add Keychain-authenticated direct-to-Buildkite cluster secret uploader in app-macos / Add a private GhosttyKit terminal panel with privacy and close confirmation: Both add controls to RunbookWorkbenchView.swift; merge the smaller secret uploader first so the terminal task adds its panel to the settled view.
- Add Put in terminal with unified five-case prompt readiness follows the panel PR; Add post-command checking follows Put in terminal.
