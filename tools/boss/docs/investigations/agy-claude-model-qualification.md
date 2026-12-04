# Claude model qualification under the Antigravity harness

- Date: 2026-12-03 (America/Chicago).
- Kind: capture readiness investigation and qualification ledger.
- Source baseline: `029d3f8a` on `main`.
- Live CLI: Antigravity 1.5.23, Darwin arm64; captures at 2026-12-04 00:06–00:07 UTC.
- Related design: [Antigravity Claude/GPT routing and accounting](../designs/route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md).
- Scope: evidence record for the capture-readiness investigation; the probe interfaces and routing design now incorporate the amendments described below.

Boss must qualify the Antigravity harness with Claude Sonnet 5.5 and Opus 5.5 before admitting them as another source of capacity. This report separates observations about the existing implementation from evidence of actual Claude execution.

## Verdict

**Claude is not yet qualified for Boss dispatch.** Authenticated `agy models` lists both Claude families at `low`, `medium` and `high`, and a live `/usage` response includes both third-party windows. At capture time, the unchanged rules probe failed against CLI 1.5.23 because the settings log included `V2Migrated:false`; the posture verifier rejected that new shape. The separate structural-verifier fix subsequently landed in mono#4219, but no live control or Claude capture has been repeated here after it. The original failed evidence remains unchanged. This document changes no driver registration, traffic share or permission policy.

## Method and evidence boundaries

Read the routing design, operational documentation, probe entry points and implementations, and the production launch, hook, transcript and usage paths. Built the three existing diagnostic binaries through Bazel and ran the quota and rules diagnostics using their existing isolation. After the rules diagnostic exited, ran the read-only `models` command in its provisioned private home to retain the otherwise-discarded catalogue; that invocation had its own authentication log.

The standalone probes create a fresh mode-0700 evidence directory, redirect the homes and durable transcript roots beneath it, and clear both test-only posture bypass variables. The vendor CLI accesses authentication through the existing login-keychain bridge. Tokens must not be inspected, copied into the report or placed in a fixture. No production engine or app is needed for these diagnostics.

All evidence committed by this investigation is embedded in this document. Raw diagnostic output belongs in the ignored workspace scratch area. Redaction must preserve model IDs, usage numbers, bucket IDs, reset timestamps, event types, argument keys, exit codes and error categories; replace private paths and account identifiers with named placeholders. Do not publish credential files or a full environment dump.

### Status vocabulary

- **Observed:** directly present in a current capture, with the precise assertion stated.
- **Not observed:** the scenario has not been measured; source inspection or older Gemini evidence is insufficient.
- **Not obtainable:** a stated constraint prevents obtaining that evidence with the current apparatus. This is not a passing result.

## Probe audit

This table records the source baseline at capture time. The subsequent probe changes are documented immediately below; the historical captures are unchanged.

| Existing component                                                                                                                                 | Observed in source                                                                                                                                                                 | Required change for a reproducible Claude capture                                                                                                                                                  |
| -------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Rules entry point](../../engine/driver/bin/agy_rules_probe.rs) and [implementation](../../engine/driver/src/agy/rules_probe.rs)                   | Accept an evidence directory and optional `--scratch`; invoke `-p` without a model. Assert exact canary, zero tool attempts, SessionStart and consistent settings log.             | Accept an explicit model, pass it to the vendor command, and retain requested and observed IDs. Exercise both cube rules-root and scratch layouts for each model.                                  |
| [Progression entry point](../../engine/driver/bin/agy_progression_probe.rs) and [implementation](../../engine/driver/src/agy/progression_probe.rs) | Reject any second argument; invoke `-p` without a model. Replace Boss and event forwarding with local stand-ins; remove inherited worker-session variables from the model process. | Add a model argument without weakening the stand-ins, environment scrubbing or production authorization verification.                                                                              |
| [Quota entry point](../../engine/driver/bin/agy_quota_probe.rs) and [implementation](../../engine/driver/src/agy/quota.rs)                         | Read only the first argument; extra arguments are not rejected. Run `/usage` as a local JSON command with null stdin and a deny-all hook, then delete the quota container.         | Reject unsupported arguments. If a model option is added, forward and record it explicitly; a currently supplied `--model` would be ignored. Preserve a redacted diagnostic result before cleanup. |
| [Home provisioning](../../engine/driver/src/agy/home.rs), `probe_agy_models`                                                                       | Verify `models` exit status and the authentication marker in a separate log, but discard its stdout.                                                                               | Retain the authenticated listing, CLI version and binary digest as capture artifacts. An exit status alone is not the catalogue.                                                                   |
| [Shared isolation](../../engine/driver/src/agy/probe_isolation.rs)                                                                                 | Fresh homes and transcripts, explicit standard settings, deny-all hook for rules/quota; no model parameter.                                                                        | Reuse this setup. Never substitute the developer's home or skip binary/posture checks to make a model run.                                                                                         |

Adding a model to the quota probe does not make `/usage` a model-consumption test. The response describes the account's groups; attribution requires separate model turns bracketed by quota observations.

The progression verdict distinguishes a command that actually reached its stand-in, a command attempted at PreToolUse but refused, and a command the model never attempted. Preserve that distinction: model reluctance is not evidence that the permission guard denied a command.

### Implemented capture interface

All three diagnostics accept `<new absolute evidence directory> [--model <vendor-id>]`; rules additionally accepts `--scratch` in either option order. Omitting `--model` retains the default-model control. Unknown, repeated or incomplete options and trailing positional arguments fail before creating evidence, including for quota.

The shared isolation still creates a private evidence root, redirects homes/transcripts and clears both test-only skip flags. Production authorization checks, progression stand-ins and worker-environment scrubbing are unchanged. Catalogue retention reuses the existing authenticated `models` check and private-settings restoration; automatic engine quota reads keep their existing no-model interface.

Each diagnostic retains `version.txt`, `binary-sha256.txt`, `models-stdout.txt`, `models-stderr.txt`, `models-exit.txt`, the catalogue authentication log, its vendor command and exit result. `model-selection.json` separates the requested ID from the set of IDs observed in native `PLANNER_RESPONSE` records, with `unobserved`, `observed`, `matched` or `mismatched` status. Rules and progression cannot pass an explicit-model capture without exclusively observing that ID. `/usage` can report no turn, so its identity remains unobserved rather than copying the requested flag into observed evidence. Redacted diagnostic output and native transcript copies survive quota-container cleanup.

Hermetic tests exercise argument rejection, model forwarding, both rules layouts, progression stand-ins/environment isolation, quota deny-all hooks and cleanup. Their synthetic vendor responses are wiring evidence only. No new Claude capture was attempted. The separate CLI 1.5.23 compatibility fix landed in mono#4219 during integration; per-model captures still await a run after it. Tests now exercise the supported `V2Migrated:false` shape and retain failure on an unknown permission field.

## Parity ledger

The table preserves every row of the design's parity checklist. Source findings in the previous section do not count as observed Claude parity. Each model needs its own evidence even when the implementation is shared.

| Boss relies on        | Sonnet 5.5                                      | Opus 5.5                                        | Evidence needed to close the row                                                                                                                                                 |
| --------------------- | ----------------------------------------------- | ----------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Model IDs and effort  | Observed IDs; effort execution not observed     | Observed IDs; effort execution not observed     | Catalogue below lists low/medium/high. Still need a successful turn naming the requested model for every admitted rung; compare ID-only and matching-effort forms.               |
| Prompt delivery       | Not obtainable with the print-mode probes       | Not obtainable with the print-mode probes       | Production launcher readiness/authentication/settings markers, bracketed paste and exactly one accepted brief through an isolated pane.                                          |
| Hook adapter tool map | Not observed                                    | Not observed                                    | Captured native tool names and argument keys for shell, reads, edits and denials; replay through the adapter without allowing unknown tools.                                     |
| Rules root            | Not observed                                    | Not observed                                    | Exact random canary from preloaded instructions, zero retrieval attempts and SessionStart, for cube and scratch layouts.                                                         |
| Permission guard      | Not observed                                    | Not observed                                    | Both granted progression calls reach the stand-in; the forbidden call is attempted but never reaches it. Separately check standard/reviewer permissions and interactive prompts. |
| Transcript parsing    | Not observed                                    | Not observed                                    | Complete native JSONL, including thinking, repeated tool names, matched results, denied tools and multiple turns.                                                                |
| Token capture         | Not observed                                    | Not observed                                    | Native per-step usage and JSON totals; reconcile fresh input, cached input, output and any thinking/cache-write fields, including missing and mixed-model records.               |
| Stop handling         | Not obtainable in full with the existing probes | Not obtainable in full with the existing probes | Parent idle/non-idle Stops, termination reasons, child events, pending background command and Esc recovery; no premature completion.                                             |
| Error vocabulary      | Not observed                                    | Not observed                                    | Genuine third-party quota, throttle and overload errors with reset/retry details. Missing errors stay unqualified; do not exhaust the account simply to obtain one.              |
| Quota independence    | Not observed; both windows observed             | Not observed; both windows observed             | Full before/after readings for each model with concurrent account activity controlled. The capture below establishes `3p-5h` presence, not independence.                         |
| Account terms         | Not obtainable from these CLI probes            | Not obtainable from these CLI probes            | Applicable account/subscription terms and the repo owner's assessment; login success does not establish permitted usage.                                                         |

The model-specific rules, progression, adapter, transcript and token rows were not attempted: the unchanged control already failed the posture check, and at capture time the probes could not select a model. Model selection and the separate posture fix are now implemented, but post-fix live evidence is still missing. No check was skipped and no direct Claude turn was substituted for a guarded probe. The progression executable was built but not run against the real CLI. The existing default-model control is diagnostic evidence only, not either Claude model's result.

## Embedded live artifacts

### Capture commands and results

`<repo>` denotes the checkout root and `<evidence>` a new absolute directory below its ignored scratch area. Each diagnostic was invoked as its own ordinary command, with stdout/stderr retained and its real exit code observed.

```sh
bazel build --remote_download_outputs=toplevel //tools/boss/engine/driver:agy_quota_probe //tools/boss/engine/driver:agy_rules_probe //tools/boss/engine/driver:agy_progression_probe
<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/quota-before
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/rules-baseline
```

| Invocation                         | Observed result                                                                                                                                                                                                          |
| ---------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Bazel build, all three diagnostics | Exit 0; 339.427 seconds; 450 action-cache hits, 113 disk-cache hits, 9 internal actions. Caches unchanged.                                                                                                               |
| Quota diagnostic                   | Exit 0; response below; empty stderr; captured 2026-12-04T00:06:31Z.                                                                                                                                                     |
| Rules diagnostic, default model    | Exit 1; settings verification failure below. The private canary appeared exactly on stdout, SessionStart marker existed and tool-attempt log was empty (0 bytes). These observations do not override the failed verdict. |
| Separate `agy models` capture      | Exit 0; full stdout below; stderr `Fetching available models...`; its own log contained `ChainedAuth: authenticated via keyring (effective: keyring)`.                                                                   |

The separate catalogue command used `env -i` with only the provisioned private HOME, `PATH=/usr/bin:/bin`, `AGY_CLI_DISABLE_AUTO_UPDATE=true` and `AGY_CLI_HIDE_ACCOUNT_INFO=true`. Its executable was the already-qualified read-only copy at `<evidence>/rules-baseline/homes/bin/agy`, arguments were `--log-file <evidence>/models.log models`, and working directory was the probe's empty workspace. It did not run a model turn or use the developer's HOME.

The same copied binary reported `1.5.23`; SHA-256 was `11b89f933b5657a42eb487f3ba20ede6520441989d89776a4a30a41ceb4b7744`. The default-model provisioning log selected “Gemini 4 Neon (High)”; this was not a Claude-controlled experiment.

### Authenticated catalogue: full stdout

```text
gemini-4-neon-high	Gemini 4 Neon (High)
gemini-4-neon-xhigh	Gemini 4 Neon (XHigh)
gemini-4-neon-medium	Gemini 4 Neon (Medium)
gemini-4-neon-low	Gemini 4 Neon (Low)
gemini-4-carbon-medium	Gemini 4 Carbon (Medium)
gemini-4-carbon-high	Gemini 4 Carbon (High)
gemini-4-carbon-low	Gemini 4 Carbon (Low)
gemini-4-hydrogen-high	Gemini 4 Hydrogen (High)
gemini-4-hydrogen-xhigh	Gemini 4 Hydrogen (XHigh)
gemini-4-hydrogen-medium	Gemini 4 Hydrogen (Medium)
gemini-4-hydrogen-low	Gemini 4 Hydrogen (Low)
gemini-pro-orchestrator-neon	Orchestrator (Neon)
gemini-pro-orchestrator	Orchestrator (Carbon)
gemini-pro-orchestrator-argon	Orchestrator (Argon)
claude-opus-5-5-low	Claude Opus 5.5 (Low)
claude-opus-5-5-medium	Claude Opus 5.5 (Medium)
claude-opus-5-5-high	Claude Opus 5.5 (High)
claude-sonnet-5-5-low	Claude Sonnet 5.5 (Low)
claude-sonnet-5-5-medium	Claude Sonnet 5.5 (Medium)
claude-sonnet-5-5-high	Claude Sonnet 5.5 (High)
```

### Provider usage: complete parsed response

This is the complete JSON response, pretty-printed without dropping fields. It contained no account identifier requiring redaction. The response itself reports zero model turns and zero usage in every reported token class. The quota probe removes its temporary control directory, so no separate quota authentication-log excerpt survives; success is established by the provider response, with independent authentication corroboration from the catalogue invocation.

```json
{
  "conversation_id": "",
  "status": "SUCCESS",
  "response": "Gemini Models\tWeekly Limit Remaining\t89%\t2026-12-10T19:33:19Z\nGemini Models\tFive Hour Limit Remaining\t61%\t2026-12-04T00:33:19Z\nClaude and GPT models\tWeekly Limit Remaining\t100%\t1970-01-01T00:00:00Z\nClaude and GPT models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z\n",
  "duration_seconds": 0,
  "num_turns": 0,
  "usage": {
    "input_tokens": 0,
    "output_tokens": 0,
    "thinking_tokens": 0,
    "cache_read_tokens": 0,
    "total_tokens": 0
  },
  "command": {
    "name": "usage",
    "data": {
      "description": "Within each group, models share a weekly limit and a 5-hour limit. Quota is consumed proportionally to the cost of the tokens. Thus, limits will last longer with shorter tasks or using more cost-effective models. The 5-hour limit smooths out aggregate demand to fairly distribute global capacity across all users, while your weekly limit is tied directly to your individual tier.",
      "groups": [
        {
          "name": "Gemini Models",
          "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Carbon), Orchestrator (Argon)",
          "buckets": [
            {
              "id": "gemini-weekly",
              "name": "Weekly Limit Remaining",
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 19 hours.",
              "window": "weekly",
              "remaining_fraction": 0.8944756984710693,
              "reset_time": "2026-12-10T19:33:19Z"
            },
            {
              "id": "gemini-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 26 minutes.",
              "window": "5h",
              "remaining_fraction": 0.6118276715278625,
              "reset_time": "2026-12-04T00:33:19Z"
            }
          ]
        },
        {
          "name": "Claude and GPT models",
          "description": "Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
          "buckets": [
            {
              "id": "3p-weekly",
              "name": "Weekly Limit Remaining",
              "window": "weekly",
              "remaining_fraction": 1,
              "reset_time": "1970-01-01T00:00:00Z"
            },
            {
              "id": "3p-5h",
              "name": "Five Hour Limit Remaining",
              "window": "5h",
              "remaining_fraction": 1,
              "reset_time": "1970-01-01T00:00:00Z"
            }
          ]
        }
      ]
    }
  }
}
```

### Settings failure: redacted diagnostic

The repeated private root is replaced with `<run>` below; timestamps and process prefixes are omitted. The allow/deny/ask lists and preset matched in the captured line. The extra vendor field prevents the exact expected fragment from matching:

```text
Error: agy initialised settings that differ from the rendered posture
expected:
permissions=&{Allow:[] Deny:[write_file(<run>/process-home/.gemini/config) write_file(<run>/control) write_file(<run>/rules-root) write_file(<run>/process-home/.gemini/antigravity-cli/settings.json)] Ask:[]}, toolPermission=request-review
observed:
CLI settings initialized: permissions=&{Allow:[] Deny:[write_file(<run>/process-home/.gemini/config) write_file(<run>/control) write_file(<run>/rules-root) write_file(<run>/process-home/.gemini/antigravity-cli/settings.json)] Ask:[] V2Migrated:false}, toolPermission=request-review
```

This is an observed failure of an unchanged diagnostic against the installed vendor CLI, independent of the documentation addition. It is not a Bazel test failure and is not classified as flaky. The differing source/log strings explain the rejection in `verify_settings_log`; the meaning of the new vendor field and actual permission parity still require investigation.

## Design amendments and decisions

These amendments are applied to the [routing design](../designs/route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md). They do not implement routing or claim that the capture gate passed.

### Menu and effort: captured IDs, execution qualification pending

The existing [menu](../../engine/driver/src/agy/model_menu.rs) owns only Gemini families. Its family ceilings and `max`-to-`xhigh` mapping are Gemini evidence. Do not copy those ceilings to Claude or invent unsuffixed IDs from display names.

The authenticated catalogue fixes the candidate families as `claude-sonnet-5-5` and `claude-opus-5-5`, each with exactly `low`, `medium` and `high` suffixes. It lists no unsuffixed Claude IDs, Claude `xhigh`/`max`, or GPT entries. For this catalogue, the design chooses Trivial → low, Small → medium, and Medium/Large/Max → high. This mapping is a policy decision constrained by the observed ceiling, not tested effort behaviour.

Retain Sonnet for standard reasoning and Opus for investigation reasoning within implementation work; no GPT, Fable or Haiku substitution and no design/investigation execution tier in v1. A listed rung proves availability, not that a contradictory `--effort` is handled correctly. Final admission of these six IDs remains gated on model-specific execution captures.

The [pane command](../../engine/driver/src/agy/pane_command.rs) currently checks contradictions through the Gemini-specific `model_id_rung`. A Claude menu needs a shared family-aware resolver or equivalent group-specific validation; merely accepting a Claude string would bypass that contradiction check. Preserve the invariant that requested, launched and recorded effort agree.

### Input convention: retain the production launcher

Continue to hold the brief until the composer and CLI startup evidence are ready, then use the existing bracketed-paste launcher. Do not replace it with `-i` or infer interactive correctness from `-p`. The rules/progression probes measure print-mode responses; neither exercises interactive readiness, trust-dialog handling or duplicate submission prevention.

The qualification apparatus must record both requested and observed model identity. A successful default-model probe cannot be relabelled Sonnet or Opus based on the intended experiment.

### Quota: distinguish schema from independence

The checked-in [quota fixture](../../engine/driver-quota/src/agy_usage_fixture.json) has `gemini-weekly`, `gemini-5h` and `3p-weekly`, but no `3p-5h`. The new live response includes `3p-5h`; both third-party windows report fraction `1` and reset `1970-01-01T00:00:00Z`. Preserve that past timestamp as reported; it provides no future reset estimate. An absent window is unknown/not reported, never evidence of full allowance.

Keep the one-read/two-entry design (`agy` and `agy-3p`) conditional on measured consumption. A clean experiment records all bucket fractions and reset times before and after each model run, uses unchanged reset windows, waits for reporting to settle, and establishes that no other account activity explains the delta. An unchanged rounded fraction after a tiny turn is inconclusive. Concurrent worker traffic or a window reset invalidates a causal inference even when the response schema is complete.

If Claude demonstrably consumes both groups, amend dispatch gating to include every consumed allowance before registration. Shared authentication failure affects both routes irrespective of quota independence. Preserve lazy reads and existing freshness, recovery and hold semantics rather than adding a competing quota subsystem.

### Adapter, transcript and error changes

The table records the audit baseline. The settings-verifier amendment subsequently landed independently in mono#4219; the recorded failure above is historical evidence, not a claim that the fixed verifier still rejects `V2Migrated:false`.

| Area                                                                                   | Existing contract                                                                                                                                                                                                         | Amendment required by this audit                                                                                                                                                                                                                                                                                                               |
| -------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Settings verifier](../../engine/driver/src/agy/permissions.rs), `verify_settings_log` | Requires the rendered permission fragment to appear literally in each initialized-settings line.                                                                                                                          | CLI 1.5.23 inserts `V2Migrated:false` before the closing permission brace. Investigate its semantics and accept the supported shape structurally while still comparing every allow/deny/ask entry and permission preset. Add captured regression cases and retain failure on dropped rules, changed settings and missing hooks/authentication. |
| [Hook adapter](../../engine/driver/src/agy/adapter.py)                                 | Maps `run_command` to `Bash`; recognizes `CommandLine`, `command` and `commandLine`; denies unknown non-MCP tools.                                                                                                        | No new Claude-specific mapping is justified without a capture. Add only observed spellings and regression fixtures; keep unknown-tool denial.                                                                                                                                                                                                  |
| [Transcript parser](../../engine/driver/src/agy/transcript.rs)                         | Parses native planner/tool records and matches results positionally within a pending batch; resets pending state at planner/user/checkpoint boundaries.                                                                   | Replay Claude records before declaring reuse valid, especially repeated tool names and denial paths. Do not select Claude Code's transcript dialect from the model name.                                                                                                                                                                       |
| [Usage reader](../../engine/core/src/run_cost/native.rs)                               | Reads `input_tokens`, `cache_read_tokens` and `output_tokens` from planner steps; keys steps by transcript path and index; incomplete categories remain unavailable. Context shape assumes fresh input plus cached input. | Verify the fresh-versus-gross convention with Claude captures. Retain missing values and mixed-model attribution; add thinking/cache-write support only for fields actually reported.                                                                                                                                                          |
| [Stop normalizer](../../engine/driver/src/agy/turn_boundary.rs)                        | Requires boolean `fullyIdle`; recognizes known termination reasons; unknown reasons remain diagnostic `Other`.                                                                                                            | Capture idle/non-idle and interrupted Claude turns before changing the vocabulary. A child Stop or print-process exit is insufficient evidence of parent completion.                                                                                                                                                                           |
| [Error classifier](../../engine/driver/src/agy/classify_error.rs)                      | Separates quota from short-window throttling using the latest error record and parses reset/retry information.                                                                                                            | Preserve error categories. Add third-party wording only with genuine redacted errors; do not interpret every 429 as weekly exhaustion.                                                                                                                                                                                                         |

This audit identifies a definite settings-log compatibility failure, a menu/launch integration change and missing capture capabilities. It does **not** establish that the adapter, transcript parser or error classifier already fails for Claude, nor that they need no change.

### Routing, accounting and rollout

Retain `agy-3p` as the proposed quota-group slug, its own experiment population, and a separate explicit traffic share. Unpinned Claude model overrides must retain their native owner; a pin to Antigravity validates against the captured Antigravity menu. No automatic spill-over from Claude Code is introduced.

Keep usage unpriced by driver before any model-name pricing lookup. Both `boss cost` and the Token Usage app need driver/model rows with unavailable categories shown explicitly. Provider quota fractions are neither token totals nor dollar prices; a CLI `/usage` success does not validate app accounting.

Registration at 0% is **not inert for pinned work**. The design explicitly permits pins at 0%, so ownership rules, capability checks, startup enforcement and the accounting gate must precede registration. A later end-to-end ledger validates the genuine engine path before the repo owner funds allocated traffic. The probe extension adds diagnostics and evidence retention, without registering a driver or changing traffic.

## Follow-up implementation and capture work

1. The separate CLI 1.5.23 settings-log compatibility fix landed in mono#4219 with structural comparison and focused verifier tests. Repeat the guarded control after it before model-specific capture; no post-fix live result is recorded here.
2. Implemented: all three probe interfaces now support explicit model selection and complete argument validation, with retained catalogue/version/digest and model identity evidence. Shared isolation and production authorization remain intact, with focused regression tests.
3. Run Sonnet and Opus separately in fresh homes for cube rules, scratch rules and progression. Add an isolated production-launcher capture for prompt delivery, interactive permissions and Stop/recovery. Record every unattempted case separately from denial or failure; preserve remaining error/terms gaps instead of fabricating fixtures.
4. Use the resulting evidence to finalize admission of the captured IDs and effort mapping, consumption mapping, and any adapter/transcript/error changes. Land fixtures with those changes, then apply the design's ownership and accounting prerequisites before driver registration. Keep allocated traffic at 0% until the repo owner enables it.

The probe extension accompanies this evidence record. The posture compatibility fix and production routing changes remain separate implementation boundaries. This report does not substitute for the capture study's passing evidence or the later genuine-engine acceptance ledger.
