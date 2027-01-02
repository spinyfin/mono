# Operational docs workers should know

- Boss iOS TestFlight provisioning, pipeline registration and release recovery:
  [`tools/boss/docs/runbooks/boss-ios-testflight-release.md`](runbooks/boss-ios-testflight-release.md)
- Remote screenshot service fleet release and install (gated `CAPTURE_RELEASE=1`
  pipeline, canary-then-serial LaunchAgent rollout, mTLS, Screen Recording
  preflight, rollback):
  [`tools/boss/docs/runbooks/remote-screenshot-service.md`](runbooks/remote-screenshot-service.md)

- Connecting a phone to the laptop engine over Tailscale (turning on the
  client API listener, pairing, listing and revoking devices, turning remote
  access off):
  [`tools/boss/docs/runbooks/ios-tailscale-setup-and-device-install.md`](runbooks/ios-tailscale-setup-and-device-install.md)
- Boss macOS app rules (no modal dialogs for non-actionable status or
  error messages; which inline/banner/log surface to use instead):
  [`tools/boss/app-macos/AGENTS.md`](../app-macos/AGENTS.md)
- Bazel / Xcode LaunchServices pin on macOS hosts:
  [`tools/boss/docs/mac-toolchain-xcode-pinning.md`](mac-toolchain-xcode-pinning.md)
- Boss forensic surfaces (`engine-audit.log`, per-task cost / transcripts):
  [`tools/boss/docs/forensic-surfaces.md`](forensic-surfaces.md)
- Worker liveness contract (what the agent indicator derives from; how the
  engine converges when it has lost track of a live worker):
  [`tools/boss/docs/worker-liveness-contract.md`](worker-liveness-contract.md)
- Worker prompt delivery (how a brief is pasted and submitted, what proves
  the driver accepted it, when the engine presses Return again, and where
  each step is logged):
  [`tools/boss/docs/worker-prompt-delivery.md`](worker-prompt-delivery.md)
- Failure-signal lifecycle (what raises an attention item / the card's
  "Failed to start" banner, and what specifically lowers it again):
  [`tools/boss/docs/attention-lifecycle.md`](attention-lifecycle.md)
- Attention health report (`boss report attention [--since <window>] [--json]`:
  card questions by derived producer, attention groups, engine signals and stale
  kinds, unstarted automation-created tasks, and the background reviewer filter):
  [`tools/boss/docs/attention-report.md`](attention-report.md)
- Post-crash orphan recovery:
  [`tools/boss/docs/post-crash-recovery.md`](post-crash-recovery.md)
- Revision review hold (why a finished revision stays `active`, the head its
  hold is released by, what a completion records, and what to compare when
  one stays held with nothing running):
  [`tools/boss/docs/revision-review-hold.md`](revision-review-hold.md)
- Merge intent (why a Merge click outlives its attempt, when the engine
  turns GitHub auto-merge off and requests the merge again, what ends a
  request, and the log record for each):
  [`tools/boss/docs/merge-intent.md`](merge-intent.md)
- Draft PR publication (when a run's PR opens as a draft, what makes the
  engine mark it ready for review, the GitHub calls it costs, and why a PR
  is still a draft):
  [`tools/boss/docs/draft-pr-publication.md`](draft-pr-publication.md)
- CI continuation (runs that deliver a PR before CI finishes, how a launch
  opts in, what holds the card, and what happens when checks pass, fail or
  never start):
  [`tools/boss/docs/ci-continuation.md`](ci-continuation.md)
- Execution recovery pointers (the three bookmarks per execution, how they
  get damaged, and how dispatch reconciles or retires them):
  [`tools/boss/docs/execution-recovery-pointers.md`](execution-recovery-pointers.md)
- Self-update attempt log (where the durable update trail lives, how to
  follow one attempt across the old app, the relaunch helper and the new
  app, and where a rollback's reason is recorded):
  [`tools/boss/docs/update-attempt-log.md`](update-attempt-log.md)
- Crash watchdog (why an abort always kills the app, and
  `BOSS_CRASH_WATCHDOG_SECONDS`):
  [`tools/boss/docs/crash-watchdog.md`](crash-watchdog.md)
- Codex coordinator launch policy (routine network reads and temporary files,
  consent boundaries, runtime rollback, and when sessions pick up changes):
  [`tools/boss/docs/coordinator-codex-launch-policy.md`](coordinator-codex-launch-policy.md)
- Coordinator session-directory prompt (`CLAUDE.md`, `AGENTS.md`, and
  merged `.claude/settings.local.json`): `tools/boss/engine/coordinator-prompt`,
  invoked from `coordinator_tmux::start_new` when `engine_coordinator_prompt_render`
  is on (the macOS app's `CoordinatorInstructions.swift` is the kill-switch
  fallback).
- Coordinator session handoff (what the outgoing coordinator session
  writes, how the incoming one is briefed, and the three states it can
  report):
  [`tools/boss/docs/coordinator-session-handoff.md`](coordinator-session-handoff.md)
- Per-product coordinator guidance (`BOSS_COORDINATOR.md` at a product
  repo's root: coordinator-only rules, how the engine loads them from
  GitHub, and why they never go in `AGENTS.md`):
  [`tools/boss/docs/coordinator-product-guidance.md`](coordinator-product-guidance.md)
- Per-repo worker guidance (`BOSS.md` at a product repo's root: Boss-specific
  rules injected into coding workers' prompts, which executions get it, what
  the prompt carries when GitHub is down, and when to use it instead of
  `CLAUDE.md` / `AGENTS.md`, `BOSS_COORDINATOR.md` or the dispatch preamble):
  [`tools/boss/docs/repo-boss-guidance.md`](repo-boss-guidance.md)
- Worker tool environment (why bare `checkleft` resolves to the repo's
  Bazel build in a worker, how the composed `PATH` is sealed across
  driver tool shells, and what that seal does not cover):
  [`tools/boss/docs/worker-tool-environment.md`](worker-tool-environment.md)
- Background-sweep telemetry (per-pass duration / items / pass-count
  metrics for the envelope watchdog, terminal-work sweep, dead-pane
  terminal scan, JSONL tail poll and recovery-pointer passes, tick
  intervals for the two singleton sweeps, and what each one's cost scales
  with):
  [`tools/boss/docs/background-sweep-telemetry.md`](background-sweep-telemetry.md)
- Deferred-scope triage (why a declared remainder sits in Backlog, that
  review requires `background_coordinator` and an origin pull request,
  what fail-open does not do, and when one stalled-review attention is
  filed):
  [`tools/boss/docs/deferred-scope-triage.md`](deferred-scope-triage.md)
- Work DB read volume (how the engine attributes `state.db` page reads to
  a caller and statement, the `work DB heavy read` / `db read summary` /
  `database size report` log lines, and the rules and read-budget test that
  keep a timer-driven read from walking a table):
  [`tools/boss/docs/work-db-read-volume.md`](work-db-read-volume.md)
- Merge poller detection pass (the order a pass works in, what an abandoned
  pass does and does not lose, the `merge_detection_stalled` health issue,
  and the per-phase timing to read when a pass is slow):
  [`tools/boss/docs/merge-poller-detection-pass.md`](merge-poller-detection-pass.md)
- CI repair outcomes (durable next-CI, band-aid, and elapsed measurements
  for a CI-fix push, independent of `ci_remediations.status`):
  [`tools/boss/docs/ci-repair-outcomes.md`](ci-repair-outcomes.md)
- Answer latency (the per-hop log lines from clicking an answer on a
  question card to the card clearing, in the app and the engine, and which
  reads an answer does and does not wait for):
  [`tools/boss/docs/operator-answer-latency.md`](operator-answer-latency.md)
- Owner answers (how an answer to a progression question is carried out by
  the engine, which board changes an answer can carry, and what such a
  question may not ask the owner to do):
  [`tools/boss/docs/owner-answers.md`](owner-answers.md)
- Dispatch focus mode (`bossctl dispatch focus`: restrict automatic
  dispatch to chosen projects/products; scope rules, precedence against the
  pause and force-launch, the `focus_mode` hold reason):
  [`tools/boss/docs/dispatch-focus-mode.md`](dispatch-focus-mode.md)
- Run process teardown (how the engine and cube find and kill what a run
  left running in its workspace, why working directory rather than process
  group, and how a workspace's Bazel server is told apart and spared):
  [`tools/boss/docs/run-process-teardown.md`](run-process-teardown.md)
- Rejected review findings (how a revision worker rejects a finding with
  evidence, when the repo owner is asked to confirm or overturn, what the next
  review round is told, and `boss report findings`):
  [`tools/boss/docs/finding-dispositions.md`](finding-dispositions.md)
- Boss.app code signing and notarization (why releases are signed with a
  Developer ID so privacy grants such as Developer Tools survive updates,
  what the release step signs and checks, how the identity is kept in the
  Buildkite secrets and imported per job so any Mac in the release pool can
  sign, the one-time setup, verifying a release, and rotating the certificate):
  [`tools/boss/docs/boss-app-signing.md`](boss-app-signing.md)
- Driver traffic split, `agy-3p` enablement/observation/rollback, Codex Sol,
  Amazon Bedrock OpenCode ACP (5% `bedrock_opencode_trial_5pct` procedure
  and quantitative graduation gates),
  and API key storage (how the shares renormalise under work-kind and
  quota restrictions, how to pin, fund, observe, and roll back `agy-3p` from
  0%, and where the Anthropic summary key lives):
  [`tools/boss/docs/driver-traffic-and-api-key-settings.md`](driver-traffic-and-api-key-settings.md)
- Claude provider quota and usage credits (monetary headroom, conservative
  credit parsing, freshness, and the runtime credit-aware switch):
  [`tools/boss/docs/claude-driver-quota.md`](claude-driver-quota.md)
- Codex provider quota and ChatGPT credits (credit coverage of plan holds,
  the `codex_credit_aware` flag):
  [`tools/boss/docs/codex-driver-quota.md`](codex-driver-quota.md)
- Antigravity provider quota (`agy` Gemini and `agy-3p` Claude and GPT models
  quota-group windows from one lazy `/usage` read, unused-bucket reset
  sentinels, conservative `agy` hold inheritance on `agy-3p`, and the manual
  probe):
  [`tools/boss/docs/agy-driver-quota.md`](agy-driver-quota.md)
- Antigravity worker authentication (shared login across `agy` and `agy-3p`,
  cross-process credential owner lock, per-run `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`
  file token lifecycle, and `credential-files-*.json` inventories):
  [`tools/boss/docs/agy-worker-credentials.md`](agy-worker-credentials.md)
- `agy-3p` acceptance ledger (genuine isolated-engine
  pinned runs to merged pull requests, boundary checks, integration fault fixes,
  and open caveats before funding the share):
  [`tools/boss/docs/designs/antigravity-claude-gpt-acceptance-ledger.md`](designs/antigravity-claude-gpt-acceptance-ledger.md)
- Kiro (`kiro`) acceptance ledger (isolated-engine zero-share observations,
  native-dialect fixtures, and failed live dispatch items before funding the
  share; allocated traffic stays at 0%):
  [`tools/boss/docs/designs/kiro-driver-acceptance-ledger.md`](designs/kiro-driver-acceptance-ledger.md)
- Kiro V3 agent and V2 removal (workers and the credit probe always launch
  `--v3` and ignore the host's own engine choice):
  [`tools/boss/docs/investigations/kiro-v3-agent-qualification.md`](investigations/kiro-v3-agent-qualification.md)
- Router shadow decisions (what `router_shadow` records beside each legacy
  driver decision, how to turn it off, where the rows are, and what a router
  fault logs):
  [`tools/boss/docs/router.md`](router.md)
- Profiling a slow Rust compile (taking the compiler's self-profile through
  Bazel, reading it by phase, query and function, and measuring a fix; the
  engine `app` crate is the worked example):
  [`tools/rustc-profile/README.md`](../../rustc-profile/README.md) and
  [`tools/boss/docs/investigations/engine-app-compile-cost-2026-12-28.md`](investigations/engine-app-compile-cost-2026-12-28.md)
- Operator runbooks:
  [`tools/boss/docs/runbooks/`](runbooks/)
