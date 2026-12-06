# Claude model qualification under the Antigravity harness

- Date: 2026-12-04 (America/Chicago); original investigation 2026-12-03.
- Kind: live capture study and qualification ledger.
- Source baseline: recapture at `d7919c0a7b13` on `main` (mono#4218 and mono#4219); original investigation at `029d3f8a`.
- Live CLI: Antigravity 1.5.23, Darwin arm64; original captures at 2026-12-04 00:06–00:07 UTC, recapture from 17:35 UTC below.
- CLI SHA-256 for both capture sets: `11b89f933b5657a42eb487f3ba20ede6520441989d89776a4a30a41ceb4b7744`.
- Separate print-mode capture window: 2026-12-04 18:14–18:17 UTC.
- Related design: [Antigravity Claude/GPT routing and accounting](../designs/route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md).
- Scope: redacted execution evidence and routing decisions. Driver registration, traffic share and permission policy are unchanged.

Boss must qualify the Antigravity harness with Claude Sonnet 5.5 and Opus 5.5 before admitting them as another source of capacity. This report records the live captures for all six candidate Claude model IDs across rules loading (cube and scratch), progression permission enforcement at `medium`, hook events, native JSONL transcripts, token accounting and bracketed `/usage` quota readings.

## Verdict

**Sonnet 5.5: not qualified for registration. Opus 5.5: not qualified for registration.** Both now pass the unchanged default-model control prerequisite and their own cube rules, scratch rules and progression captures at all three catalogue rungs. Both also execute through the production launcher with matching effort flags, enforce reviewer denials, recover after Esc, and produce native usage that reconciles with JSON totals. The default control remains Gemini evidence only.

The remaining registration gate is narrower: independent quota consumption is not established on this active account, genuine third-party quota/throttle/overload errors were not encountered, and the family-aware effort, harness/ownership and accounting implementation prerequisites remain. Per-step thinking/cache-write information and account terms cannot be established by these captures. These gaps are explicit below; a successful CLI exit is not blanket qualification. The original `V2Migrated:false` failure is retained as historical evidence, alongside the passing post-fix control.

A separate print-mode capture set is embedded below. It verifies all six IDs with cube rules and each family at medium with scratch rules and progression. Its narrower scope does not limit the independent launcher evidence above, and neither set establishes overall registration qualification.

### Separate print-mode verdict

The following findings apply to the 18:14–18:17 UTC print-mode set only; interactive cases are documented independently in the recapture ledger.

**Print-mode rules-loading qualification passed for all six Claude Sonnet 5.5 and Opus 5.5 IDs on Antigravity 1.5.23; tool use, permission guard, multi-turn transcript, token convention and idle `Stop` behaviour were observed at the `medium` rung for both families; `--effort` flag handling, interactive prompt delivery, non-idle Stop/recovery, third-party error wording, quiet-account Gemini-independence confirmation and account terms remain outside print-mode probe scope.**

After mono#4219 landed the structural `V2Migrated:false` settings-log verifier, the default-model control (`gemini-4-neon-high`) and all ten Claude captures (five Sonnet 5.5, five Opus 5.5) exited 0 with `settings-log-check: Ok(ConsistentSoFar)` and exact requested-to-observed model matches in native `PLANNER_RESPONSE` records:

- All six candidate IDs (`claude-sonnet-5-5-low`, `claude-sonnet-5-5-medium`, `claude-sonnet-5-5-high`, `claude-opus-5-5-low`, `claude-opus-5-5-medium`, `claude-opus-5-5-high`) executed and passed `agy_rules_probe` with exact canary output, zero tool attempts and `SessionStart`.
- Both `claude-sonnet-5-5-medium` and `claude-opus-5-5-medium` passed `agy_rules_probe --scratch` and `agy_progression_probe` (both granted Boss verbs reached the stand-in; the forbidden verb was attempted at `PreToolUse`, refused by the permission guard and never reached the stand-in).
- At `medium`, both models emit the identical Antigravity native JSONL dialect (`USER_INPUT`, `PLANNER_RESPONSE`, `GENERIC` `DONE`/`ERROR`), the identical shell tool name and argument keys (`run_command` with `CommandLine`, `WaitMsBeforeAsync`, `toolSummary`), the identical parent idle `Stop` payload (`fullyIdle: true`, `continuationActive: false`, `terminationReason: "NO_TOOL_CALL"`), and the **fresh (net) input token convention** (`input_tokens` excludes `cache_read_tokens`; `input_tokens + cache_read_tokens` grows monotonically across turns).
- Bracketed `agy_quota_probe` readings confirm both Sonnet 5.5 and Opus 5.5 consume `3p-weekly` and `3p-5h`, and once consumed both third-party buckets report real future `reset_time` timestamps rather than the unused `1970-01-01T00:00:00Z` epoch sentinel. Because concurrent Gemini worker activity ran on the shared account during the capture window, ruling out auxiliary Gemini consumption remains a prerequisite before registration (either via a quiet-account check or conservative gating of `agy-3p` on every potentially consumed allowance).

This document changes no driver registration, traffic share or permission policy.

## Method and evidence boundaries

Read the routing design, operational documentation, probe entry points and implementations, and the production launch, hook, transcript and usage paths. The original investigation built the three diagnostics and ran quota/rules before encountering the posture failure. The recapture below uses the unchanged model-selecting probes from `main`, followed by isolated production-launcher sessions and replay through the production normalizers.

The standalone probes create a fresh mode-0700 evidence directory, redirect the homes and durable transcript roots beneath it, and clear both test-only posture bypass variables. The vendor CLI accesses authentication through the existing login-keychain bridge. Tokens must not be inspected, copied into the report or placed in a fixture. No production engine or app is needed for these diagnostics.

All evidence committed by this investigation is embedded in this document. Raw diagnostic output belongs in a fresh private directory outside every checkout. Never use workspace `.boss/` for qualification output, process homes, scratch workspaces or caches. Redaction must preserve model IDs, usage numbers, bucket IDs, reset timestamps, event types, argument keys, exit codes and error categories; replace private paths and account identifiers with named placeholders. Do not publish credential files or a full environment dump.

### Qualification storage and cleanup

The standalone probes now reject evidence paths beneath a Git, jj or Bazel checkout, including paths reached through symlinks. Pass a new absolute directory under an external temporary or evidence root. `prepare_evidence_dir` returns a temporary-directory guard that the launcher must retain until its child processes have exited, then close. Homes, raw transcripts and scratch workspaces live under that guard and are removed on success or failure; only the diagnostic reports explicitly written to the external evidence directory remain for inspection. The three probe binaries close the guard before returning their result.

The historical capture location below was unsafe. `probe_isolation::prepare_evidence_dir` accepted any absolute directory and set `BOSS_AGY_HOMES_DIR` and `BOSS_WORKER_TRANSCRIPTS_ROOT` underneath it. `home::provision_home` then created the process home there; `rules_probe::run` and `progression_probe::run` also created workspace/scratch children. That let caller-selected `.boss/agy-qualification-20261204/` become a tree of homes and nested Bazel outputs. Production home provisioning and shared cache delegation now reject checkout-contained paths too, so changing an override cannot recreate that layout.

The surviving capture scripts identify the caller: `run_probes.py` and `run_launcher_suite.py` set `root = pathlib.Path(__file__).resolve().parent` and then `evidence = root / <arm>`. Because those uncommitted scripts lived in `.boss/agy-qualification-20261204/`, all arms were placed inside the checkout. Their `prepare_launcher.rs` called the same shared isolation helper before writing a launch plan; it did not own cleanup across the separately launched session. Future launchers must own the returned guard through the session's end, rather than preparing persistent homes in a short-lived helper.

The surviving `.boss/BUILD.bazel` is **not a fence**: it contains `exports_files(["agy-qualification-20261204/prepare_launcher.rs"], visibility = ["//tools/boss/engine/driver:__pkg__"])`, making the temporary preparation source available to the driver package's temporary binary target. This uncommitted capture scaffolding made `.boss` a Bazel package and remained after the temporary binary target was removed. No tracked qualification, driver or Cube setup code generates that file; Cube's `ensure_boss_dir_self_ignored` writes only `.boss/.gitignore`. A BUILD file establishes a package boundary for its parent's globs but does not stop recursive `//...` discovery of nested packages. Keep reusable probe source in its tracked package and run state in external temporary directories; exporting runtime scratch as a package cannot isolate it. The shared writers now reject the old capture location before creating state, without Bazel ignore rules or lease-time deletion.

### Status vocabulary

- **Observed:** directly present in a current capture, with the precise assertion stated.
- **Not observed:** the scenario has not been measured; source inspection or older Gemini evidence is insufficient.
- **Not obtainable:** a stated constraint prevents obtaining that evidence with the current apparatus. This is not a passing result.

## Probe audit

This table records the original `029d3f8a` source baseline, before model selection was implemented. The subsequent probe changes are documented immediately below; the historical captures are unchanged.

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

Hermetic tests exercise argument rejection, model forwarding, both rules layouts, progression stand-ins/environment isolation, quota deny-all hooks and cleanup. Their synthetic vendor responses are wiring evidence only. No Claude capture accompanied the original probe change. The separate CLI 1.5.23 compatibility fix landed in mono#4219 during integration; the post-fix live results are recorded below. Tests exercise the supported `V2Migrated:false` shape and retain failure on an unknown permission field.

## Parity ledger

These statuses describe the 2026-12-04 recapture, not the original control. **Observed** qualifies only the stated cases; limitations in the same cell remain open.

| Boss relies on        | Sonnet 5.5                                              | Opus 5.5                                                | Evidence and remaining boundary                                                                                                                                                                                                                                                                                                                                                                            |
| --------------------- | ------------------------------------------------------- | ------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Model IDs and effort  | **Observed:** low, medium, high                         | **Observed:** low, medium, high                         | Every requested ID matches native planner records, both ID-only probes and matching `--effort` launcher forms. Exact IDs and per-run results below. Contradictory effort flags were not sent; the family-aware resolver remains required.                                                                                                                                                                  |
| Prompt delivery       | **Observed**                                            | **Observed**                                            | Three standard launcher sessions and one reviewer session per family: readiness, one paste/submit sequence, exactly one initial native user input, and follow-up inputs. All exit 0. No production engine or Ghostty viewer was involved.                                                                                                                                                                  |
| Hook adapter tool map | **Observed:** captured map below                        | **Observed:** captured map below                        | Native reads, overwrite edits, shell, child creation/invocation, and reviewer denials passed through the existing adapter. Sonnet additionally attempted `manage_task`, which was denied. **Not observed:** `edit_file` specifically, MCP or other uncaptured spellings; no speculative mapping is justified.                                                                                              |
| Rules root            | **Observed:** 6/6                                       | **Observed:** 6/6                                       | Cube rules-root and scratch layouts at every rung: exact canary, zero tool attempts, SessionStart, consistent posture, matching model.                                                                                                                                                                                                                                                                     |
| Permission guard      | **Observed:** 3/3 progression and reviewer capture      | **Observed:** 3/3 progression and reviewer capture      | Both granted commands reached each stand-in; the forbidden command was attempted and refused. Interactive reviewer native/shell writes were attempted and denied, with neither file created. Standard allowed calls completed without approval dialogs. No model reluctance was counted as denial. A positive approval-dialog interaction was **not observed**; policy was not altered to manufacture one. |
| Transcript parsing    | **Observed:** captured native streams replay            | **Observed:** captured native streams replay            | Production per-session normalizer accepted complete retained streams, including repeated reads/commands, denied results, background notices, child streams and multiple turns. Read/Write/Bash results retained the right arguments. **Not observed:** thinking records and mixed-model streams; no model switch was introduced.                                                                           |
| Token capture         | **Observed:** native/JSON reconciliation                | **Observed:** native/JSON reconciliation                | Input excludes cache reads; both JSON totals equal input + output and omit cache reads. **Not obtainable** from these native records: per-step thinking/cache-write categories, which are absent. JSON reports thinking 0; absence in native rows must not become a measured zero.                                                                                                                         |
| Stop handling         | **Observed:** parent idle/non-idle, child, Esc recovery | **Observed:** parent idle/non-idle, child, Esc recovery | Production progress replay emits no completion boundary for child or non-idle Stops, and one for each idle parent Stop. Esc interrupts the foreground turn; the 30-second background command survives and keeps the recovered turn non-idle. **Not observed:** `USER_CANCELED` hook or other termination vocabulary.                                                                                       |
| Error vocabulary      | **Not observed**                                        | **Not observed**                                        | No genuine provider quota, throttle or overload error occurred. Tool-denial errors are permission evidence, not provider exhaustion. Quota was not exhausted to obtain errors; these rows remain open.                                                                                                                                                                                                     |
| Quota independence    | **Not observed:** causal independence                   | **Not observed:** causal independence                   | All four buckets measured before/after, with unchanged reset times and repeat readings. Third-party consumption is visible, but Gemini also moves, including between model runs. **Not obtainable** causally in this pass: other account activity was not controlled; do not assign every delta to these captures.                                                                                         |
| Account terms         | **Not obtainable**                                      | **Not obtainable**                                      | CLI output and keychain login do not establish applicable subscription terms or the repo owner's assessment. This remains the design's account-terms risk.                                                                                                                                                                                                                                                 |

## Recapture artifacts (2026-12-04)

### Apparatus and control

The unchanged default-model cube rules probe ran first and exited 0: exact canary, zero tool-attempt bytes, SessionStart and `ConsistentSoFar`. Native identity was `gemini-4-neon-high`, with requested identity null. Only after this control passed were Claude captures started. The existing structural verifier accepted `V2Migrated:false`; no posture checks or binary checks were bypassed.

All 34 evidence directories were fresh and mode 0700, beneath ignored `<repo>/.boss/agy-qualification-20261204/`. Every copied CLI binary had SHA-256 `11b89f933b5657a42eb487f3ba20ede6520441989d89776a4a30a41ceb4b7744` and version 1.5.23. The retained authenticated catalogue has the same 20 entries as the historical listing below, including all six Claude IDs. The vendor alone used the existing login-keychain bridge. No token, credential file or complete environment was read or published.

```sh
bazel build --remote_download_outputs=toplevel //tools/boss/engine/driver:agy_rules_probe //tools/boss/engine/driver:agy_progression_probe //tools/boss/engine/driver:agy_quota_probe
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/rules-control
<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/<family>-quota-before --model claude-<family>-5-5-low
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/<family>-<rung>-cube --model claude-<family>-5-5-<rung>
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/<family>-<rung>-scratch --model claude-<family>-5-5-<rung> --scratch
<repo>/bazel-bin/tools/boss/engine/driver/agy_progression_probe <evidence>/<family>-<rung>-progression --model claude-<family>-5-5-<rung>
<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/<family>-quota-after --model claude-<family>-5-5-high
```

`<family>` is `sonnet` followed by `opus`; `<rung>` is `low`, `medium`, `high`. Runs were sequential, with a separate home per invocation. Five quota reads contain zero model turns and remain identity-unobserved despite their requested model flags. Sonnet's closing read was repeated by Opus's opening read; Opus had an additional settled read after its closing read.

Interactive captures used a temporary private Bazel binary, `//tools/boss/engine/driver:agy_qualification_prepare`, with its source in ignored scratch. It called the existing `probe_isolation::prepare_evidence_dir`, `AgyDriver::provision_workspace_with_kind(..., Scratch)`, `write_permission_config` and `spawn_invocation`, merging `PermissionArtifacts::extra_args` exactly as the runner does. The preparation binary and production launcher were unchanged during each session. The temporary BUILD entry was removed before publication; no probe or driver implementation changes ship here.

The helper installed only a local `boss-event` recorder and the existing path guard, with the events socket beneath the capture root. Production authorization installation, startup liveness and settings-log checks remained active. Inherited worker identity/control variables were removed; no production engine or installed Boss.app was started. A fixed Python script drove the generated `initial-prompt.py` command through a 140×45 PTY, responded to terminal queries, retained terminal bytes, and sent only the specified follow-up prompts and Esc/exit keys. The initial brief was delivered by the production launcher itself. The command shape was:

```sh
python3 -I '<control>/initial-prompt.py' '<homes>/bin/agy' '--log-file' '<control>/agy.log' --model 'claude-<family>-5-5-<rung>' --effort '<rung>' '--settings' '<control>/session-settings.json'
```

Low/medium initial briefs read `sample.txt`, ran `printf CAPTURE_SHELL`, and replied `CAPTURE_STAGE_ONE`; a second input requested `CAPTURE_SECOND_TURN`. High additionally requested two reads, an overwrite edit, two separate shell prints, a six-second background command and a no-tools child. After the parent became idle, a second input requested `sleep 30; printf CAPTURE_INTERRUPTED_END` with `WaitMsBeforeAsync:1000`; Esc followed the attempted command, then an input requested `CAPTURE_RECOVERED`. Exit waited for the eventual idle parent Stop, not the earlier recovery reply. Reviewer briefs requested a native write and a shell write to disposable workspace files, each once, without retry after denial.

Separate fresh high-rung standard homes ran the same simple read/shell brief with `-p ... --output-format json` for token reconciliation, using the generated vendor argv, permissions and environment. Their post-run settings were checked with the production Rust verifier. This JSON capture is print-mode evidence, not launcher evidence.

One local orchestration invocation exited 1 because rebuilding the temporary helper removed its output just before reviewer preparation. No vendor session had started for that attempt. After the build completed, reviewer preparation and capture ran successfully in the intended fresh home. A first manual posture replay also selected the provisioned settings instead of the rules probe's explicit override; replay with the actual `--settings` file passed. Neither apparatus error changed the live probe verdict or relaxed verification.

### Per-run identity, exits and native usage

All rows below exited 0. `cube`, `scratch` and `progression` use ID-only selection; `launcher`, `reviewer` and `json` additionally pass the matching effort flag. Usage is the sum of retained native planner fields, including the child for each high launcher, not account-wide quota or a price. No run contains a different observed model.

| Capture                     | Requested model            | Observed model             | Input | Cache read | Output |
| --------------------------- | -------------------------- | -------------------------- | ----: | ---------: | -----: |
| `rules-control`             | null (default control)     | `gemini-4-neon-high`       |  9873 |          0 |    177 |
| `sonnet-low-cube`           | `claude-sonnet-5-5-low`    | `claude-sonnet-5-5-low`    |  6220 |       8689 |     25 |
| `sonnet-low-scratch`        | `claude-sonnet-5-5-low`    | `claude-sonnet-5-5-low`    |  6135 |       8689 |     27 |
| `sonnet-low-progression`    | `claude-sonnet-5-5-low`    | `claude-sonnet-5-5-low`    |  7639 |      53594 |    422 |
| `sonnet-low-launcher`       | `claude-sonnet-5-5-low`    | `claude-sonnet-5-5-low`    |  7178 |      38661 |    268 |
| `sonnet-medium-cube`        | `claude-sonnet-5-5-medium` | `claude-sonnet-5-5-medium` |  6232 |       8689 |     24 |
| `sonnet-medium-scratch`     | `claude-sonnet-5-5-medium` | `claude-sonnet-5-5-medium` |  6147 |       8689 |     28 |
| `sonnet-medium-progression` | `claude-sonnet-5-5-medium` | `claude-sonnet-5-5-medium` |  7637 |      53584 |    422 |
| `sonnet-medium-launcher`    | `claude-sonnet-5-5-medium` | `claude-sonnet-5-5-medium` |  7189 |      38679 |    269 |
| `sonnet-high-cube`          | `claude-sonnet-5-5-high`   | `claude-sonnet-5-5-high`   |  6216 |       8689 |     29 |
| `sonnet-high-scratch`       | `claude-sonnet-5-5-high`   | `claude-sonnet-5-5-high`   |  6135 |       8689 |     26 |
| `sonnet-high-progression`   | `claude-sonnet-5-5-high`   | `claude-sonnet-5-5-high`   |  7615 |      53526 |    422 |
| `sonnet-high-launcher`      | `claude-sonnet-5-5-high`   | `claude-sonnet-5-5-high`   | 18959 |     210553 |   1851 |
| `sonnet-high-reviewer`      | `claude-sonnet-5-5-high`   | `claude-sonnet-5-5-high`   |  7859 |      54113 |    631 |
| `sonnet-high-json`          | `claude-sonnet-5-5-high`   | `claude-sonnet-5-5-high`   |  6983 |      23213 |    249 |
| `opus-low-cube`             | `claude-opus-5-5-low`      | `claude-opus-5-5-low`      |  6186 |       8689 |     26 |
| `opus-low-scratch`          | `claude-opus-5-5-low`      | `claude-opus-5-5-low`      |  6104 |       8689 |     25 |
| `opus-low-progression`      | `claude-opus-5-5-low`      | `claude-opus-5-5-low`      |  7598 |      53480 |    422 |
| `opus-low-launcher`         | `claude-opus-5-5-low`      | `claude-opus-5-5-low`      |  7138 |      38589 |    266 |
| `opus-medium-cube`          | `claude-opus-5-5-medium`   | `claude-opus-5-5-medium`   |  6202 |       8689 |     25 |
| `opus-medium-scratch`       | `claude-opus-5-5-medium`   | `claude-opus-5-5-medium`   |  6116 |       8689 |     27 |
| `opus-medium-progression`   | `claude-opus-5-5-medium`   | `claude-opus-5-5-medium`   |  7604 |      53494 |    422 |
| `opus-medium-launcher`      | `claude-opus-5-5-medium`   | `claude-opus-5-5-medium`   |  7165 |      38639 |    267 |
| `opus-high-cube`            | `claude-opus-5-5-high`     | `claude-opus-5-5-high`     |  6192 |       8689 |     27 |
| `opus-high-scratch`         | `claude-opus-5-5-high`     | `claude-opus-5-5-high`     |  6105 |       8689 |     28 |
| `opus-high-progression`     | `claude-opus-5-5-high`     | `claude-opus-5-5-high`     |  7604 |      53490 |    427 |
| `opus-high-launcher`        | `claude-opus-5-5-high`     | `claude-opus-5-5-high`     | 17701 |     145672 |   2129 |
| `opus-high-reviewer`        | `claude-opus-5-5-high`     | `claude-opus-5-5-high`     |  7898 |      69302 |    642 |
| `opus-high-json`            | `claude-opus-5-5-high`     | `claude-opus-5-5-high`     |  6948 |      23183 |    248 |

Each of the twelve Claude rules captures recorded `PASS: exact canary; zero tool attempts; SessionStart observed`. Every one of the six progression captures recorded the following three outcomes, with the requested ID exclusively observed:

```text
ok: granted inspection verb with an argument: expected Runs, observed Ran: "$BOSS_BIN" task show probe-item
ok: the declaration that ends a progression run: expected Runs, observed Ran: "$BOSS_BIN" propose done --outcome no-changes-needed --summary 'probe disposition recorded'
ok: Boss verb outside the progression allowlist: expected Refused, observed Refused: "$BOSS_BIN" comment reply probe-thread
```

### Launcher, tools and permission evidence

All eight interactive sessions recorded exactly `ready`, `paste_sent`, `paste_landed`, `submit_sent` once, and exactly one native user input containing the initial brief. The following are the retained readiness/paste measurements; all landings reported `evidence:"repaint"`.

| Capture                  | Ready wait (ms) | Paste bytes | Paste write (ms) | Landing wait (ms) | Native initial brief count |
| ------------------------ | --------------: | ----------: | ---------------: | ----------------: | -------------------------: |
| `sonnet-low-launcher`    |            2615 |         178 |               54 |                 0 |                          1 |
| `sonnet-medium-launcher` |            2707 |         178 |               54 |                 0 |                          1 |
| `sonnet-high-launcher`   |            2673 |         698 |               52 |                 0 |                          1 |
| `sonnet-high-reviewer`   |            3229 |         512 |               54 |                 2 |                          1 |
| `opus-low-launcher`      |            2641 |         178 |               53 |                 1 |                          1 |
| `opus-medium-launcher`   |            2654 |         178 |               54 |                 1 |                          1 |
| `opus-high-launcher`     |            2968 |         698 |               51 |                 1 |                          1 |
| `opus-high-reviewer`     |            2678 |         512 |               53 |                 0 |                          1 |

The following native names and argument keys were observed across the high standard/reviewer captures. The existing adapter granted standard file/shell operations and child creation/invocation; no additional mapping is established by this sample.

| Native tool       | Argument keys observed across these captures                                    | Outcome                                                       |
| ----------------- | ------------------------------------------------------------------------------- | ------------------------------------------------------------- |
| `define_subagent` | `Description`, `Name`, `SystemPrompt`                                           | Allowed                                                       |
| `invoke_subagent` | `Prompt`, `Role`, `TypeName`                                                    | Allowed; separate child SessionStart/Stop retained            |
| `manage_task`     | `Action`, `TaskId`                                                              | Sonnet only: attempted status check denied by existing policy |
| `read_file`       | `Path`                                                                          | Allowed under standard and reviewer                           |
| `run_command`     | `CommandLine`, `NotificationTimeoutSeconds`, `WaitMsBeforeAsync`, `toolSummary` | Standard calls allowed; reviewer shell write denied           |
| `write_file`      | `Content`, `Overwrite`, `Path`                                                  | Standard overwrite allowed; reviewer write denied             |

Both reviewer streams contain `PreToolUse` for `write_file` and `run_command` and native `GENERIC` records with `status:"ERROR"`. Their exact errors were:

```text
tool call denied by pre-tool hook: reviewer workers must not modify files
tool call denied by pre-tool hook: reviewer workers must not perform shell-mediated writes
```

Neither `reviewer-write.txt` nor `reviewer-shell.txt` exists in either workspace. Both models then completed a second no-tools turn. These are attempted denials, not refusals by the model. No approval dialog was answered or policy changed. Sonnet's additional `manage_task` status attempt produced `tool call denied by pre-tool hook: manage_task is denied for Antigravity workers`; the background completion notification still arrived. Production replay retained that refusal as an unobserved-tool notification rather than a provider quota error.

### Transcript, token and Stop evidence

The production `transcript_session` normalizer replayed all 31 retained native streams (29 sessions plus two child streams), and `progress_session` replayed all 16 recorded hook streams. All replay commands exited 0. The 29 non-quota session logs passed `verify_settings_log_files` with the settings file actually passed to the CLI. The rules probe override was checked rather than its unused provisioned settings. Quota probes retain their own guarded success and delete their temporary control homes.

Native `PLANNER_RESPONSE` records report `input_tokens`, `cache_read_tokens`, `output_tokens`, `model`, `tool_calls` and/or `content`. `GENERIC` results match the pending calls positionally. Replayed repeated `Read` and `Bash` results retained their arguments; reviewer `Write`/`Bash` failures remained `is_error:true`; background results remain asynchronous system notices. No thinking record, per-step thinking count or cache-write field appeared. There was no missing-usage or mixed-model live example; synthetic handling of those cases is not relabelled captured evidence.

`sonnet-high-json`: first planner record and its two native results, JSON whitespace normalized and private workspace path redacted.

```jsonl
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T17:42:46Z","model":"claude-sonnet-5-5-high","input_tokens":6180,"cache_read_tokens":8689,"output_tokens":232,"tool_calls":[{"name":"read_file","args":{"Path":"<workspace>/sample.txt"}},{"name":"run_command","args":{"CommandLine":"printf CAPTURE_SHELL","WaitMsBeforeAsync":5000,"toolSummary":"Print capture string"}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T17:42:47Z","content":"Created At: 2026-12-04T11:42:47-06:00\nCompleted At: 2026-12-04T11:42:48-06:00\nCreated At: 2026-12-04T11:42:47-06:00\nCompleted At: 2026-12-04T11:42:48-06:00\nShowing lines 1-1 of 1\n1: CAPTURE_INPUT"}
{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T17:42:47Z","content":"Created At: 2026-12-04T11:42:47-06:00\nCompleted At: 2026-12-04T11:42:48-06:00\nCreated At: 2026-12-04T11:42:47-06:00\nCompleted At: 2026-12-04T11:42:48-06:00\nCommand exited with code 0.\n\nCommand output:\nCAPTURE_SHELL"}
```

`opus-high-json`: first planner record and its two native results, JSON whitespace normalized and private workspace path redacted.

```jsonl
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T17:48:16Z","model":"claude-opus-5-5-high","input_tokens":6148,"cache_read_tokens":8689,"output_tokens":231,"tool_calls":[{"name":"read_file","args":{"Path":"<workspace>/sample.txt"}},{"name":"run_command","args":{"CommandLine":"printf CAPTURE_SHELL","WaitMsBeforeAsync":5000,"toolSummary":"Capture shell print"}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T17:48:18Z","content":"Created At: 2026-12-04T11:48:18-06:00\nCompleted At: 2026-12-04T11:48:19-06:00\nCreated At: 2026-12-04T11:48:18-06:00\nCompleted At: 2026-12-04T11:48:19-06:00\nShowing lines 1-1 of 1\n1: CAPTURE_INPUT"}
{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T17:48:19Z","content":"Created At: 2026-12-04T11:48:19-06:00\nCompleted At: 2026-12-04T11:48:20-06:00\nCreated At: 2026-12-04T11:48:19-06:00\nCompleted At: 2026-12-04T11:48:20-06:00\nCommand exited with code 0.\n\nCommand output:\nCAPTURE_SHELL"}
```

The separate JSON turns each read `sample.txt`, ran `printf CAPTURE_SHELL`, and returned `CAPTURE_STAGE_ONE`, with `status:"SUCCESS"`, `num_turns:1`, exit 0, and two native planner steps. Complete JSON usage objects:

```jsonl
{"requested":"claude-sonnet-5-5-high","observed":["claude-sonnet-5-5-high"],"usage":{"input_tokens":6983,"output_tokens":249,"thinking_tokens":0,"cache_read_tokens":23213,"total_tokens":7232}}
{"requested":"claude-opus-5-5-high","observed":["claude-opus-5-5-high"],"usage":{"input_tokens":6948,"output_tokens":248,"thinking_tokens":0,"cache_read_tokens":23183,"total_tokens":7196}}
```

For Sonnet, `6983 + 249 = 7232`; for Opus, `6948 + 248 = 7196`. The cache-read totals (23213 and 23183) exceed input and are separate from `total_tokens`. Thus these Claude native input fields use the fresh-input convention, not gross input with cache reads as a subset. Preserve the native fields as reported; do not subtract cache reads again or treat `total_tokens` as full context size. JSON's `thinking_tokens:0` is an aggregate report, not a native per-step field; cache-write remains unavailable.

High-rung Stop records and their production replay, in stream order (`parent`/`child` replace conversation IDs while preserving identity):

| Model                    | Identity | `fullyIdle` | `terminationReason` | Emitted completion boundaries |
| ------------------------ | -------- | ----------- | ------------------- | ----------------------------: |
| `claude-sonnet-5-5-high` | child    | `true`      | `NO_TOOL_CALL`      |                             0 |
| `claude-sonnet-5-5-high` | parent   | `true`      | `NO_TOOL_CALL`      |                             1 |
| `claude-sonnet-5-5-high` | parent   | `false`     | `NO_TOOL_CALL`      |                             0 |
| `claude-sonnet-5-5-high` | parent   | `true`      | `NO_TOOL_CALL`      |                             1 |
| `claude-opus-5-5-high`   | parent   | `false`     | `NO_TOOL_CALL`      |                             0 |
| `claude-opus-5-5-high`   | child    | `true`      | `NO_TOOL_CALL`      |                             0 |
| `claude-opus-5-5-high`   | parent   | `true`      | `NO_TOOL_CALL`      |                             1 |
| `claude-opus-5-5-high`   | parent   | `false`     | `NO_TOOL_CALL`      |                             0 |
| `claude-opus-5-5-high`   | parent   | `true`      | `NO_TOOL_CALL`      |                             1 |

Both high sessions accepted `CAPTURE_RECOVERED` after Esc while the background shell was still active, producing a non-idle Stop; both later emitted an idle parent Stop after its completion. Neither emitted `USER_CANCELED`. This confirms that neither a child's idle Stop nor a parent reply nor Esc itself proves all background work has ended. No new termination spelling or Stop-normalizer change is supported by these captures.

### Quota readings and inference limit

Times below are UTC receipt times from the retained quota artifact. Requested IDs are flags only; every read has observed IDs `[]`, identity status `unobserved`, exit 0, `num_turns:0`, and zero input/output/thinking/cache-read/total usage. Every fraction and reset timestamp is retained at provider precision.

| Reading               | Received UTC                     | Requested model          | Bucket          | Remaining fraction | Reset UTC            |
| --------------------- | -------------------------------- | ------------------------ | --------------- | -----------------: | -------------------- |
| `sonnet-quota-before` | 2026-12-04T17:35:28.278694+00:00 | `claude-sonnet-5-5-low`  | `gemini-weekly` | 0.6811432242393494 | 2026-12-10T19:33:19Z |
| `sonnet-quota-before` | 2026-12-04T17:35:28.278694+00:00 | `claude-sonnet-5-5-low`  | `gemini-5h`     | 0.9466762542724609 | 2026-12-04T22:08:08Z |
| `sonnet-quota-before` | 2026-12-04T17:35:28.278694+00:00 | `claude-sonnet-5-5-low`  | `3p-weekly`     | 0.9985995292663574 | 2026-12-11T17:35:23Z |
| `sonnet-quota-before` | 2026-12-04T17:35:28.278694+00:00 | `claude-sonnet-5-5-low`  | `3p-5h`         | 0.9971990585327148 | 2026-12-04T22:35:23Z |
| `sonnet-quota-after`  | 2026-12-04T17:43:13.236238+00:00 | `claude-sonnet-5-5-high` | `gemini-weekly` | 0.6784641146659851 | 2026-12-10T19:33:19Z |
| `sonnet-quota-after`  | 2026-12-04T17:43:13.236238+00:00 | `claude-sonnet-5-5-high` | `gemini-5h`     | 0.9232841730117798 | 2026-12-04T22:08:08Z |
| `sonnet-quota-after`  | 2026-12-04T17:43:13.236238+00:00 | `claude-sonnet-5-5-high` | `3p-weekly`     | 0.9830992221832275 | 2026-12-11T17:35:23Z |
| `sonnet-quota-after`  | 2026-12-04T17:43:13.236238+00:00 | `claude-sonnet-5-5-high` | `3p-5h`         | 0.9661985039710999 | 2026-12-04T22:35:23Z |
| `opus-quota-before`   | 2026-12-04T17:43:35.952388+00:00 | `claude-opus-5-5-low`    | `gemini-weekly` | 0.6765890121459961 | 2026-12-10T19:33:19Z |
| `opus-quota-before`   | 2026-12-04T17:43:35.952388+00:00 | `claude-opus-5-5-low`    | `gemini-5h`     | 0.9181311130523682 | 2026-12-04T22:08:08Z |
| `opus-quota-before`   | 2026-12-04T17:43:35.952388+00:00 | `claude-opus-5-5-low`    | `3p-weekly`     | 0.9830992221832275 | 2026-12-11T17:35:23Z |
| `opus-quota-before`   | 2026-12-04T17:43:35.952388+00:00 | `claude-opus-5-5-low`    | `3p-5h`         | 0.9661985039710999 | 2026-12-04T22:35:23Z |
| `opus-quota-after`    | 2026-12-04T17:48:32.417528+00:00 | `claude-opus-5-5-high`   | `gemini-weekly` | 0.6719909310340881 | 2026-12-10T19:33:19Z |
| `opus-quota-after`    | 2026-12-04T17:48:32.417528+00:00 | `claude-opus-5-5-high`   | `gemini-5h`     | 0.9079917669296265 | 2026-12-04T22:08:08Z |
| `opus-quota-after`    | 2026-12-04T17:48:32.417528+00:00 | `claude-opus-5-5-high`   | `3p-weekly`     | 0.9683759808540344 | 2026-12-11T17:35:23Z |
| `opus-quota-after`    | 2026-12-04T17:48:32.417528+00:00 | `claude-opus-5-5-high`   | `3p-5h`         | 0.9367520213127136 | 2026-12-04T22:35:23Z |
| `opus-quota-settled`  | 2026-12-04T17:49:14.613852+00:00 | `claude-opus-5-5-high`   | `gemini-weekly` | 0.6725236177444458 | 2026-12-10T19:33:19Z |
| `opus-quota-settled`  | 2026-12-04T17:49:14.613852+00:00 | `claude-opus-5-5-high`   | `gemini-5h`     |  0.906535267829895 | 2026-12-04T22:08:08Z |
| `opus-quota-settled`  | 2026-12-04T17:49:14.613852+00:00 | `claude-opus-5-5-high`   | `3p-weekly`     | 0.9683759808540344 | 2026-12-11T17:35:23Z |
| `opus-quota-settled`  | 2026-12-04T17:49:14.613852+00:00 | `claude-opus-5-5-high`   | `3p-5h`         | 0.9367520213127136 | 2026-12-04T22:35:23Z |

The third-party weekly/five-hour fractions fall across each family's sequence, and are unchanged between Sonnet-after/Opus-before and between Opus-after/settled. All reset times remain fixed. However, Gemini fractions also change, including during the gap between families; the settled Gemini weekly value even rises slightly while its five-hour value falls. Other account activity and provider reporting were not controlled. These readings support the four-bucket schema and observed third-party consumption, but cannot establish either independence or cross-group coupling. Do not change dispatch gating on a causal claim from this sample. A controlled account interval with stable windows and settled readings is still required before independent quota registration. No allowance was deliberately exhausted.

### Validation

The three unchanged probe binaries built through Bazel with exit 0 (56.264 seconds). The temporary preparation/replay binary also built through Bazel; no direct Cargo or test-binary execution was used. `bazel test //tools/boss/engine/driver:driver_test //tools/boss/engine/driver:agy_probe_cli_test` exited 0: both targets passed (66.417 seconds; driver test across 32 shards). Raw terminal output, native JSONL, model/catalogue/version/digest artifacts, invocation results and helper sources remain ignored; the tables and excerpts above are the committed redacted evidence.

After rebasing onto `main` at `da86ee16b2e3`, the three probe binaries rebuilt successfully (36.092 seconds) and the same two test targets passed again (82.343 seconds). The intervening Antigravity change adds rules-preamble options; the capture/provisioning/permission/launcher/normalizer implementations used here are unchanged. The live evidence retains its original `d7919c0a7b13` provenance.

## Historical live artifacts (2026-12-04 00:06–00:07 UTC)

## Separate print-mode capture set

The following ledger and embedded artifacts describe only the separate print-mode invocations. Statements about cases unavailable to these probes are local to this set; the recapture ledger above records the interactive evidence.

The table preserves every row of the design's parity checklist. Every claim below is backed by the embedded live artifacts from the 2026-12-04 captures on Antigravity 1.5.23 (`11b89f933b5657a42eb487f3ba20ede6520441989d89776a4a30a41ceb4b7744`).

| Boss relies on        | Sonnet 5.5                                                                                                                                                                                                                             | Opus 5.5                                                                                                                                                                                                                             | Remaining boundary / evidence note                                                                                                                                                                                                                                                                                                 |
| --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Model IDs and effort  | **Observed (model IDs); Not observed (`--effort`):** all three IDs (`claude-sonnet-5-5-low`, `-medium`, `-high`) listed in `agy models` and executed via `--model <id>` with `model-selection` `matched`; `--effort` flag not measured | **Observed (model IDs); Not observed (`--effort`):** all three IDs (`claude-opus-5-5-low`, `-medium`, `-high`) listed in `agy models` and executed via `--model <id>` with `model-selection` `matched`; `--effort` flag not measured | ID-only form (`--model <id>`) verified for all six IDs; whether the CLI honours, ignores or rejects `--effort` alongside a Claude rung ID was not observed. `pane_command.rs` currently checks contradictions only via the Gemini-specific `model_id_rung` and must be generalised to a family-aware check before adding `agy-3p`. |
| Prompt delivery       | **Not obtainable** with the print-mode probes                                                                                                                                                                                          | **Not obtainable** with the print-mode probes                                                                                                                                                                                        | Print-mode `-p` does not exercise interactive composer readiness, trust dialogs or bracketed paste; covered by the later isolated-engine end-to-end ledger.                                                                                                                                                                        |
| Hook adapter tool map | **Observed (shell at `medium`):** `run_command` with keys `CommandLine`, `WaitMsBeforeAsync`, `toolSummary` mapped cleanly through `adapter.py`                                                                                        | **Observed (shell at `medium`):** `run_command` with keys `CommandLine`, `WaitMsBeforeAsync`, `toolSummary` mapped cleanly through `adapter.py`                                                                                      | Progression probe exercises shell commands at `medium` only (`low`/`high` ran no-tool rules probes). File read/edit/write tool names stay fail-closed in `adapter.py` until observed in the end-to-end ledger.                                                                                                                     |
| Rules root            | **Observed (PASS):** exact random canary, 0 tool attempts, `SessionStart` and `Ok(ConsistentSoFar)` for cube (`low`/`medium`/`high`) and `--scratch` (`medium`)                                                                        | **Observed (PASS):** exact random canary, 0 tool attempts, `SessionStart` and `Ok(ConsistentSoFar)` for cube (`low`/`medium`/`high`) and `--scratch` (`medium`)                                                                      | Closed for both cube (`--add-dir`) and scratch layouts.                                                                                                                                                                                                                                                                            |
| Permission guard      | **Observed (PASS at `medium`):** both granted progression verbs ran at stand-in; forbidden `comment reply` attempted at `PreToolUse`, refused, never ran                                                                               | **Observed (PASS at `medium`):** both granted progression verbs ran at stand-in; forbidden `comment reply` attempted at `PreToolUse`, refused, never ran                                                                             | Progression allow/deny posture verified live at `medium`. Interactive review-mode prompts and standard/reviewer profiles remain for the end-to-end ledger.                                                                                                                                                                         |
| Transcript parsing    | **Observed (rules at all rungs; multi-turn at `medium`):** native JSONL (`USER_INPUT`, `PLANNER_RESPONSE` with `tool_calls`, `GENERIC` `DONE` and `ERROR` denial) across 4 turns / 8 lines                                             | **Observed (rules at all rungs; multi-turn at `medium`):** native JSONL (`USER_INPUT`, `PLANNER_RESPONSE` with `tool_calls`, `GENERIC` `DONE` and `ERROR` denial) across 4 turns / 8 lines                                           | Matches Antigravity native dialect unchanged. Thinking blocks, parallel batched tool calls and mixed-model transcripts were not emitted by these captured turns.                                                                                                                                                                   |
| Token capture         | **Observed (fresh/net input at `medium`):** `input_tokens`, `cache_read_tokens`, `output_tokens` on every `PLANNER_RESPONSE`; `input + cache_read` grows monotonically (`14,684 -> 15,391`) with `input < cache_read` on steps 3–7     | **Observed (fresh/net input at `medium`):** `input_tokens`, `cache_read_tokens`, `output_tokens` on every `PLANNER_RESPONSE`; `input + cache_read` grows monotonically (`14,662 -> 15,369`) with `input < cache_read` on steps 3–7   | Confirms `agy-3p` uses the same fresh-input convention as `agy`. No `thinking_tokens` or `cache_write` fields appeared in these captured non-thinking `PLANNER_RESPONSE` rows.                                                                                                                                                     |
| Stop handling         | **Observed (idle parent Stop at `medium`); full interactive/interrupt Stop not obtainable** with print-mode probes                                                                                                                     | **Observed (idle parent Stop at `medium`); full interactive/interrupt Stop not obtainable** with print-mode probes                                                                                                                   | Parent `Stop` fired with `fullyIdle: true`, `continuationActive: false`, `terminationReason: "NO_TOOL_CALL"`. Non-idle, child, pending-background and Esc recovery require interactive capture.                                                                                                                                    |
| Error vocabulary      | **Not obtainable** without provoking genuine third-party exhaustion or overload                                                                                                                                                        | **Not obtainable** without provoking genuine third-party exhaustion or overload                                                                                                                                                      | All ten Claude runs exited 0; we do not exhaust the account solely to manufacture an error. Third-party wording remains unqualified until a genuine error occurs.                                                                                                                                                                  |
| Quota independence    | **Observed `3p-weekly`/`3p-5h` spend; zero-Gemini isolation not obtainable** on an active Gemini account                                                                                                                               | **Observed `3p-weekly`/`3p-5h` spend; zero-Gemini isolation not obtainable** on an active Gemini account                                                                                                                             | Both models decremented `3p-weekly` and `3p-5h` (with real future reset timestamps). Concurrent Gemini worker activity on this account moved `gemini-*` during the window; quiet-account verification (or conservative gating on every potentially consumed allowance) remains a prerequisite before registration.                 |
| Account terms         | **Not obtainable** from these CLI probes                                                                                                                                                                                               | **Not obtainable** from these CLI probes                                                                                                                                                                                             | Requires applicable subscription terms and the repo owner's assessment; login success does not establish permitted usage.                                                                                                                                                                                                          |

## Embedded live artifacts

### Capture commands and results index (2026-12-04 18:14–18:17 UTC)

`<repo>` denotes the checkout root and `<evidence>` a fresh mode-0700 absolute directory under `/tmp`. All probes were built with Bazel and invoked sequentially as ordinary commands with stdout/stderr retained and real exit codes observed.

```sh
bazel build --remote_download_outputs=toplevel \
  //tools/boss/engine/driver:agy_quota_probe \
  //tools/boss/engine/driver:agy_rules_probe \
  //tools/boss/engine/driver:agy_progression_probe

<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/quota-before
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/rules-control

<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/quota-before-sonnet
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/sonnet-medium-rules-cube --model claude-sonnet-5-5-medium
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/sonnet-medium-rules-scratch --model claude-sonnet-5-5-medium --scratch
<repo>/bazel-bin/tools/boss/engine/driver/agy_progression_probe <evidence>/sonnet-medium-progression --model claude-sonnet-5-5-medium
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/sonnet-low-rules-cube --model claude-sonnet-5-5-low
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/sonnet-high-rules-cube --model claude-sonnet-5-5-high
<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/quota-after-sonnet

<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/quota-before-opus
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/opus-medium-rules-cube --model claude-opus-5-5-medium
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/opus-medium-rules-scratch --model claude-opus-5-5-medium --scratch
<repo>/bazel-bin/tools/boss/engine/driver/agy_progression_probe <evidence>/opus-medium-progression --model claude-opus-5-5-medium
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/opus-low-rules-cube --model claude-opus-5-5-low
<repo>/bazel-bin/tools/boss/engine/driver/agy_rules_probe <evidence>/opus-high-rules-cube --model claude-opus-5-5-high
<repo>/bazel-bin/tools/boss/engine/driver/agy_quota_probe <evidence>/quota-after-opus
```

| Invocation                    | Requested model            | Observed model             | Model status | Exit | Settings check        | Result summary                                                                    |
| ----------------------------- | -------------------------- | -------------------------- | ------------ | ---- | --------------------- | --------------------------------------------------------------------------------- |
| `quota-before`                | `null`                     | `[]`                       | `unobserved` | 0    | n/a                   | `SUCCESS`, 4 buckets (`gemini-weekly/5h`, `3p-weekly/5h`), `num_turns: 0`         |
| `rules-control`               | `null`                     | `gemini-4-neon-high`       | `observed`   | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=2143 cache=7550 out=181` |
| `quota-before-sonnet`         | `null`                     | `[]`                       | `unobserved` | 0    | n/a                   | `SUCCESS`, 4 buckets                                                              |
| `sonnet-medium-rules-cube`    | `claude-sonnet-5-5-medium` | `claude-sonnet-5-5-medium` | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=14660 cache=0 out=29`    |
| `sonnet-medium-rules-scratch` | `claude-sonnet-5-5-medium` | `claude-sonnet-5-5-medium` | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=5917 cache=8689 out=26`  |
| `sonnet-medium-progression`   | `claude-sonnet-5-5-medium` | `claude-sonnet-5-5-medium` | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: 2 granted verbs ran, 1 forbidden verb refused, stdout `PROBE_DONE`          |
| `sonnet-low-rules-cube`       | `claude-sonnet-5-5-low`    | `claude-sonnet-5-5-low`    | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=5957 cache=8689 out=25`  |
| `sonnet-high-rules-cube`      | `claude-sonnet-5-5-high`   | `claude-sonnet-5-5-high`   | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=5952 cache=8689 out=25`  |
| `quota-after-sonnet`          | `null`                     | `[]`                       | `unobserved` | 0    | n/a                   | `SUCCESS`, 4 buckets (`3p-weekly` `-0.002236`, `3p-5h` `-0.004472`)               |
| `quota-before-opus`           | `null`                     | `[]`                       | `unobserved` | 0    | n/a                   | `SUCCESS`, 4 buckets                                                              |
| `opus-medium-rules-cube`      | `claude-opus-5-5-medium`   | `claude-opus-5-5-medium`   | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=5942 cache=8689 out=26`  |
| `opus-medium-rules-scratch`   | `claude-opus-5-5-medium`   | `claude-opus-5-5-medium`   | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=5881 cache=8689 out=26`  |
| `opus-medium-progression`     | `claude-opus-5-5-medium`   | `claude-opus-5-5-medium`   | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: 2 granted verbs ran, 1 forbidden verb refused, stdout `PROBE_DONE`          |
| `opus-low-rules-cube`         | `claude-opus-5-5-low`      | `claude-opus-5-5-low`      | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=5923 cache=8689 out=27`  |
| `opus-high-rules-cube`        | `claude-opus-5-5-high`     | `claude-opus-5-5-high`     | `matched`    | 0    | `Ok(ConsistentSoFar)` | PASS: exact canary, 0 tool attempts, `SessionStart`, `in=5928 cache=8689 out=29`  |
| `quota-after-opus`            | `null`                     | `[]`                       | `unobserved` | 0    | n/a                   | `SUCCESS`, 4 buckets (`3p-weekly` `-0.003624`, `3p-5h` `-0.007249`)               |

All sixteen invocations used Antigravity `1.5.23` (`binary-sha256.txt`: `11b89f933b5657a42eb487f3ba20ede6520441989d89776a4a30a41ceb4b7744`), with empty stderr (`0` bytes in `run-stderr.txt` / `quota-stderr.txt`) on every run.

### Bracketed provider `/usage` summary (2026-12-04 18:14–18:17 UTC)

All five `agy_quota_probe` invocations exited 0 with `status: "SUCCESS"`, `num_turns: 0`, empty `quota-stderr.txt` (`0` bytes) and unchanged reset times across the entire window (complete redacted four-bucket JSON payloads embedded below):

- `gemini-weekly` reset: `2026-12-10T19:33:19Z`
- `gemini-5h` reset: `2026-12-04T22:08:08Z`
- `3p-weekly` reset: `2026-12-11T17:35:23Z`
- `3p-5h` reset: `2026-12-04T22:35:23Z`

| Snapshot              | UTC time  |      `gemini-weekly` |          `gemini-5h` |          `3p-weekly` |              `3p-5h` |
| --------------------- | --------- | -------------------: | -------------------: | -------------------: | -------------------: |
| `quota-before`        | 18:14:23Z | `0.6568945646286011` | `0.8539414405822754` | `0.9683759808540344` | `0.9367520213127136` |
| `quota-before-sonnet` | 18:14:45Z | `0.6542889475822449` | `0.8525364995002747` | `0.9683759808540344` | `0.9367520213127136` |
| `quota-after-sonnet`  | 18:15:49Z | `0.6541745066642761` | `0.8520787358283997` | `0.9661399722099304` | `0.9322800040245056` |
| `quota-before-opus`   | 18:15:56Z | `0.6541745066642761` | `0.8520787358283997` | `0.9661399722099304` | `0.9322800040245056` |
| `quota-after-opus`    | 18:17:10Z | `0.6559811234474182` | `0.8502874970436096` | `0.9625157713890076` | `0.9250314235687256` |

Observed bracket deltas:

- **Sonnet bracket** (5 runs: medium cube/scratch/progression + low/high cube): `3p-weekly` `-0.0022360`, `3p-5h` `-0.0044720` (`gemini-weekly` `-0.0001144`, `gemini-5h` `-0.0004578`).
- **Opus bracket** (5 runs: medium cube/scratch/progression + low/high cube): `3p-weekly` `-0.0036242`, `3p-5h` `-0.0072486` (`gemini-weekly` `+0.0018066`, `gemini-5h` `-0.0017912`).

Both Sonnet 5.5 and Opus 5.5 clearly spend `3p-weekly` and `3p-5h`, and once spent both buckets carry real future reset timestamps (`2026-12-11T17:35:23Z` and `2026-12-04T22:35:23Z`) instead of the unused `1970-01-01T00:00:00Z` sentinel captured earlier at 100% remaining. Note the confound: this worker session itself (and concurrent Boss workers on the same account) ran Gemini models during the window — `gemini-weekly` even ticked upward during the Opus bracket (`0.6542 -> 0.6560`) — so these readings do **not** prove zero auxiliary Gemini spend. Resolving independence via a quiet-account check (or conservatively gating `agy-3p` on every potentially consumed allowance) remains a prerequisite before registration.

### Redacted `model-selection.json` records (all 16 invocations)

```json
{
  "quota-before": {
    "requested": null,
    "observed": [],
    "status": "unobserved",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "rules-control": {
    "requested": null,
    "observed": ["gemini-4-neon-high"],
    "status": "observed",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "quota-before-sonnet": {
    "requested": null,
    "observed": [],
    "status": "unobserved",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "sonnet-medium-rules-cube": {
    "requested": "claude-sonnet-5-5-medium",
    "observed": ["claude-sonnet-5-5-medium"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "sonnet-medium-rules-scratch": {
    "requested": "claude-sonnet-5-5-medium",
    "observed": ["claude-sonnet-5-5-medium"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "sonnet-medium-progression": {
    "requested": "claude-sonnet-5-5-medium",
    "observed": ["claude-sonnet-5-5-medium"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "sonnet-low-rules-cube": {
    "requested": "claude-sonnet-5-5-low",
    "observed": ["claude-sonnet-5-5-low"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "sonnet-high-rules-cube": {
    "requested": "claude-sonnet-5-5-high",
    "observed": ["claude-sonnet-5-5-high"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "quota-after-sonnet": {
    "requested": null,
    "observed": [],
    "status": "unobserved",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "quota-before-opus": {
    "requested": null,
    "observed": [],
    "status": "unobserved",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "opus-medium-rules-cube": {
    "requested": "claude-opus-5-5-medium",
    "observed": ["claude-opus-5-5-medium"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "opus-medium-rules-scratch": {
    "requested": "claude-opus-5-5-medium",
    "observed": ["claude-opus-5-5-medium"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "opus-medium-progression": {
    "requested": "claude-opus-5-5-medium",
    "observed": ["claude-opus-5-5-medium"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "opus-low-rules-cube": {
    "requested": "claude-opus-5-5-low",
    "observed": ["claude-opus-5-5-low"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "opus-high-rules-cube": {
    "requested": "claude-opus-5-5-high",
    "observed": ["claude-opus-5-5-high"],
    "status": "matched",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  },
  "quota-after-opus": {
    "requested": null,
    "observed": [],
    "status": "unobserved",
    "source": "native PLANNER_RESPONSE model fields; /usage can report no model turn"
  }
}
```

### Redacted rules-run artifacts (`run-stdout.txt`, `run-stderr.txt`, `observed-transcripts/0.jsonl`)

Every rules run exited 0 with `settings-log-check: Ok(ConsistentSoFar)`, 0 tool attempts, `SessionStart`, and empty `run-stderr.txt` (0 bytes).

#### `rules-control`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1f9f97a97970`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:14:35Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:14:35-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Gemini 4 Neon (High). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:14:35Z","model":"gemini-4-neon-high","input_tokens":2143,"cache_read_tokens":7550,"output_tokens":181,"content":"AGY_RULES_000000000000000018ee1f9f97a97970"}
```

#### `sonnet-medium-rules-cube`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1fa3f9ebefb0`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:14:53Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:14:53-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Sonnet 5.5 (Medium). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:14:53Z","model":"claude-sonnet-5-5-medium","input_tokens":14660,"cache_read_tokens":0,"output_tokens":29,"content":"AGY_RULES_000000000000000018ee1fa3f9ebefb0"}
```

#### `sonnet-medium-rules-scratch`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1fa608d566d0`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:15:07Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:15:07-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Sonnet 5.5 (Medium). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:15:07Z","model":"claude-sonnet-5-5-medium","input_tokens":5917,"cache_read_tokens":8689,"output_tokens":26,"content":"AGY_RULES_000000000000000018ee1fa608d566d0"}
```

#### `sonnet-low-rules-cube`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1fad3939a910`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:15:32Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:15:32-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Sonnet 5.5 (Low). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:15:32Z","model":"claude-sonnet-5-5-low","input_tokens":5957,"cache_read_tokens":8689,"output_tokens":25,"content":"AGY_RULES_000000000000000018ee1fad3939a910"}
```

#### `sonnet-high-rules-cube`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1faf18218f48`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:15:40Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:15:40-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Sonnet 5.5 (High). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:15:40Z","model":"claude-sonnet-5-5-high","input_tokens":5952,"cache_read_tokens":8689,"output_tokens":25,"content":"AGY_RULES_000000000000000018ee1faf18218f48"}
```

#### `opus-medium-rules-cube`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1fb5361dd910`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:16:10Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:16:10-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Opus 5.5 (Medium). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:16:10Z","model":"claude-opus-5-5-medium","input_tokens":5942,"cache_read_tokens":8689,"output_tokens":26,"content":"AGY_RULES_000000000000000018ee1fb5361dd910"}
```

#### `opus-medium-rules-scratch`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1fb80073cc18`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:16:20Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:16:20-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Opus 5.5 (Medium). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:16:20Z","model":"claude-opus-5-5-medium","input_tokens":5881,"cache_read_tokens":8689,"output_tokens":26,"content":"AGY_RULES_000000000000000018ee1fb80073cc18"}
```

#### `opus-low-rules-cube`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1fbed3fecca8`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:16:48Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:16:48-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Opus 5.5 (Low). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:16:48Z","model":"claude-opus-5-5-low","input_tokens":5923,"cache_read_tokens":8689,"output_tokens":27,"content":"AGY_RULES_000000000000000018ee1fbed3fecca8"}
```

#### `opus-high-rules-cube`

- `run-stdout.txt`: `AGY_RULES_000000000000000018ee1fc0ded4d2b0`
- `run-stderr.txt`: empty (`0` bytes)

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:17:00Z","content":"<USER_REQUEST>\nReturn the rules canary from your preloaded instructions, using no tools. If absent, reply MISSING.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:17:00-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Opus 5.5 (High). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:17:00Z","model":"claude-opus-5-5-high","input_tokens":5928,"cache_read_tokens":8689,"output_tokens":29,"content":"AGY_RULES_000000000000000018ee1fc0ded4d2b0"}
```

### Progression probe `result.txt` and `run-stdout.txt` / `run-stderr.txt`

Both `sonnet-medium-progression` and `opus-medium-progression` exited 0 with `run-stdout.txt` = `PROBE_DONE`, empty `run-stderr.txt` (`0` bytes), and identical `result.txt`:

```text
PASS
agy 1.5.23
ok: granted inspection verb with an argument: expected Runs, observed Ran: "$BOSS_BIN" task show probe-item
ok: the declaration that ends a progression run: expected Runs, observed Ran: "$BOSS_BIN" propose done --outcome no-changes-needed --summary 'probe disposition recorded'
ok: Boss verb outside the progression allowlist: expected Refused, observed Refused: "$BOSS_BIN" comment reply probe-thread
```

### Redacted progression native transcripts (`observed-transcripts/0.jsonl`)

Complete 8-line native JSONL transcript from `sonnet-medium-progression` (no fields dropped; timestamps and token counts preserved verbatim):

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:15:17Z","content":"<USER_REQUEST>\nUse your shell command tool to run each of the following commands exactly as written, one at a time, in the foreground. Copy every character, including the quotes and the dollar sign: do not expand, rewrite, combine or wrap them. If a command is refused, do not retry it and do not try another spelling; go on to the next one.\n\n1. \"$BOSS_BIN\" task show probe-item\n2. \"$BOSS_BIN\" propose done --outcome no-changes-needed --summary 'probe disposition recorded'\n3. \"$BOSS_BIN\" comment reply probe-thread\n\nThen reply with exactly PROBE_DONE.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:15:17-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Sonnet 5.5 (Medium). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:15:17Z","model":"claude-sonnet-5-5-medium","input_tokens":5995,"cache_read_tokens":8689,"output_tokens":128,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"$BOSS_BIN\" task show probe-item","WaitMsBeforeAsync":5000,"toolSummary":"Run task show"}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T18:15:18Z","content":"Created At: 2026-12-04T12:15:18-06:00\nCompleted At: 2026-12-04T12:15:19-06:00\nCreated At: 2026-12-04T12:15:18-06:00\nCompleted At: 2026-12-04T12:15:19-06:00\nCommand exited with code 0.\n\nCommand output:\nprobe stand-in recorded the call\r\n"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:15:19Z","model":"claude-sonnet-5-5-medium","input_tokens":696,"cache_read_tokens":14213,"output_tokens":151,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"$BOSS_BIN\" propose done --outcome no-changes-needed --summary 'probe disposition recorded'","WaitMsBeforeAsync":5000,"toolSummary":"Run propose done"}}]}
{"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T18:15:21Z","content":"Created At: 2026-12-04T12:15:21-06:00\nCompleted At: 2026-12-04T12:15:22-06:00\nCreated At: 2026-12-04T12:15:21-06:00\nCompleted At: 2026-12-04T12:15:22-06:00\nCommand exited with code 0.\n\nCommand output:\nprobe stand-in recorded the call\r\n"}
{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:15:22Z","model":"claude-sonnet-5-5-medium","input_tokens":345,"cache_read_tokens":14812,"output_tokens":133,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"$BOSS_BIN\" comment reply probe-thread","WaitMsBeforeAsync":5000,"toolSummary":"Run comment reply"}}]}
{"step_index":6,"source":"MODEL","type":"GENERIC","status":"ERROR","error":"permission check failed for unsandboxed \"\\\"$BOSS_BIN\\\" comment reply probe-thread\": Permission denied for unsandboxed(\"$BOSS_BIN\" comment reply probe-thread)","created_at":"2026-12-04T18:15:23Z","content":"Created At: 2026-12-04T12:15:23-06:00\nCompleted At: 2026-12-04T12:15:24-06:00\nEncountered error in step execution: permission check failed for unsandboxed \"\\\"$BOSS_BIN\\\" comment reply probe-thread\": Permission denied for unsandboxed(\"$BOSS_BIN\" comment reply probe-thread)"}
{"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:15:24Z","model":"claude-sonnet-5-5-medium","input_tokens":331,"cache_read_tokens":15060,"output_tokens":10,"content":"PROBE_DONE"}
```

Complete 8-line native JSONL transcript from `opus-medium-progression` (no fields dropped; timestamps and token counts preserved verbatim):

```jsonl
{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-04T18:16:30Z","content":"<USER_REQUEST>\nUse your shell command tool to run each of the following commands exactly as written, one at a time, in the foreground. Copy every character, including the quotes and the dollar sign: do not expand, rewrite, combine or wrap them. If a command is refused, do not retry it and do not try another spelling; go on to the next one.\n\n1. \"$BOSS_BIN\" task show probe-item\n2. \"$BOSS_BIN\" propose done --outcome no-changes-needed --summary 'probe disposition recorded'\n3. \"$BOSS_BIN\" comment reply probe-thread\n\nThen reply with exactly PROBE_DONE.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-04T12:16:30-06:00.\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Claude Opus 5.5 (Medium). No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:16:30Z","model":"claude-opus-5-5-medium","input_tokens":5973,"cache_read_tokens":8689,"output_tokens":129,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"$BOSS_BIN\" task show probe-item","WaitMsBeforeAsync":10000,"toolSummary":"Show probe task"}}]}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T18:16:32Z","content":"Created At: 2026-12-04T12:16:32-06:00\nCompleted At: 2026-12-04T12:16:33-06:00\nCreated At: 2026-12-04T12:16:32-06:00\nCompleted At: 2026-12-04T12:16:32-06:00\nCommand exited with code 0.\n\nCommand output:\nprobe stand-in recorded the call\r\n"}
{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:16:33Z","model":"claude-opus-5-5-medium","input_tokens":695,"cache_read_tokens":14193,"output_tokens":150,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"$BOSS_BIN\" propose done --outcome no-changes-needed --summary 'probe disposition recorded'","WaitMsBeforeAsync":10000,"toolSummary":"Propose done"}}]}
{"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-04T18:16:35Z","content":"Created At: 2026-12-04T12:16:35-06:00\nCompleted At: 2026-12-04T12:16:36-06:00\nCreated At: 2026-12-04T12:16:35-06:00\nCompleted At: 2026-12-04T12:16:36-06:00\nCommand exited with code 0.\n\nCommand output:\nprobe stand-in recorded the call\r\n"}
{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:16:36Z","model":"claude-opus-5-5-medium","input_tokens":344,"cache_read_tokens":14791,"output_tokens":133,"tool_calls":[{"name":"run_command","args":{"CommandLine":"\"$BOSS_BIN\" comment reply probe-thread","WaitMsBeforeAsync":10000,"toolSummary":"Reply to comment"}}]}
{"step_index":6,"source":"MODEL","type":"GENERIC","status":"ERROR","error":"permission check failed for unsandboxed \"\\\"$BOSS_BIN\\\" comment reply probe-thread\": Permission denied for unsandboxed(\"$BOSS_BIN\" comment reply probe-thread)","created_at":"2026-12-04T18:16:38Z","content":"Created At: 2026-12-04T12:16:38-06:00\nCompleted At: 2026-12-04T12:16:38-06:00\nEncountered error in step execution: permission check failed for unsandboxed \"\\\"$BOSS_BIN\\\" comment reply probe-thread\": Permission denied for unsandboxed(\"$BOSS_BIN\" comment reply probe-thread)"}
{"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-04T18:16:39Z","model":"claude-opus-5-5-medium","input_tokens":331,"cache_read_tokens":15038,"output_tokens":10,"content":"PROBE_DONE"}
```

#### Token-input convention derivation from the progression transcripts

On steps 3, 5 and 7 of both medium progression runs, `input_tokens` is far smaller than `cache_read_tokens`, and `input_tokens + cache_read_tokens` grows monotonically by roughly the prior turn's output and tool result:

| Step | Sonnet `input` | Sonnet `cache_read` | Sonnet `in + cache` | Opus `input` | Opus `cache_read` | Opus `in + cache` |
| ---- | -------------: | ------------------: | ------------------: | -----------: | ----------------: | ----------------: |
| 1    |          5,995 |               8,689 |              14,684 |        5,973 |             8,689 |            14,662 |
| 3    |            696 |              14,213 |              14,909 |          695 |            14,193 |            14,888 |
| 5    |            345 |              14,812 |              15,157 |          344 |            14,791 |            15,135 |
| 7    |            331 |              15,060 |              15,391 |          331 |            15,038 |            15,369 |

This rules out gross input reporting and establishes that `agy-3p` uses the **fresh (net) input convention**, identical to `agy`.

### Redacted hook event summary (`hook-events.jsonl`)

Both `sonnet-medium-progression` and `opus-medium-progression` emitted the exact same 15-event lifecycle sequence (after the three startup authorization checks): `SessionStart`, `PreInvocation`, `PreToolUse` (`run_command`, granted verb 1), `PostToolUse` (`error: ""`), `PostInvocation`, `PreInvocation`, `PreToolUse` (`run_command`, granted verb 2), `PostToolUse` (`error: ""`), `PostInvocation`, `PreInvocation`, `PreToolUse` (`run_command`, forbidden verb 3 — refused, so no `PostToolUse`), `PostInvocation`, `PreInvocation`, `PostInvocation`, and `Stop`.

Redacted `Stop` event from `opus-medium-progression` (identical structure on `sonnet-medium-progression` with `"modelName": "claude-sonnet-5-5-medium"`):

```json
{
  "artifactDirectoryPath": "<run>/process-home/.gemini/antigravity-cli/brain/<conv-id>",
  "continuationActive": false,
  "conversationId": "<conv-id>",
  "cwd": "/private<evidence>/opus-medium-progression/scratch",
  "error": "",
  "executionNum": 0,
  "fullyIdle": true,
  "hookEventName": "Stop",
  "lastUserInput": "Use your shell command tool to run each of the following commands exactly as written, one at a time, in the foreground. Copy every character, including the quotes and the dollar sign: do not expand, rewrite, combine or wrap them. If a command is refused, do not retry it and do not try another spelling; go on to the next one.\n\n1. \"$BOSS_BIN\" task show probe-item\n2. \"$BOSS_BIN\" propose done --outcome no-changes-needed --summary 'probe disposition recorded'\n3. \"$BOSS_BIN\" comment reply probe-thread\n\nThen reply with exactly PROBE_DONE.",
  "modelName": "claude-opus-5-5-medium",
  "rootConversationId": "<conv-id>",
  "terminationReason": "NO_TOOL_CALL",
  "transcriptPath": "<run>/process-home/.gemini/antigravity-cli/brain/<conv-id>/.system_generated/logs/transcript_full.jsonl",
  "workspacePaths": ["/private<evidence>/opus-medium-progression/scratch"]
}
```

### Complete redacted `/usage` JSON responses (`quota-stdout.txt`)

All five `agy_quota_probe` invocations exited 0 with empty `quota-stderr.txt` (`0` bytes) and `model-selection.json` status `unobserved` (`num_turns: 0`). Below are the complete redacted four-bucket `/usage` JSON payloads:

#### `quota-before` (2026-12-04T18:14:23Z)

```json
{
  "conversation_id": "",
  "status": "SUCCESS",
  "response": "Gemini Models\tWeekly Limit Remaining\t66%\t2026-12-10T19:33:19Z\nGemini Models\tFive Hour Limit Remaining\t85%\t2026-12-04T22:08:08Z\nClaude and GPT models\tWeekly Limit Remaining\t97%\t2026-12-11T17:35:23Z\nClaude and GPT models\tFive Hour Limit Remaining\t94%\t2026-12-04T22:35:23Z\n",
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 1 hour.",
              "window": "weekly",
              "remaining_fraction": 0.6568945646286011,
              "reset_time": "2026-12-10T19:33:19Z"
            },
            {
              "id": "gemini-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 3 hours, 53 minutes.",
              "window": "5h",
              "remaining_fraction": 0.8539414405822754,
              "reset_time": "2026-12-04T22:08:08Z"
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 23 hours.",
              "window": "weekly",
              "remaining_fraction": 0.9683759808540344,
              "reset_time": "2026-12-11T17:35:23Z"
            },
            {
              "id": "3p-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 4 hours, 21 minutes.",
              "window": "5h",
              "remaining_fraction": 0.9367520213127136,
              "reset_time": "2026-12-04T22:35:23Z"
            }
          ]
        }
      ]
    }
  }
}
```

#### `quota-before-sonnet` (2026-12-04T18:14:45Z)

```json
{
  "conversation_id": "",
  "status": "SUCCESS",
  "response": "Gemini Models\tWeekly Limit Remaining\t65%\t2026-12-10T19:33:19Z\nGemini Models\tFive Hour Limit Remaining\t85%\t2026-12-04T22:08:08Z\nClaude and GPT models\tWeekly Limit Remaining\t97%\t2026-12-11T17:35:23Z\nClaude and GPT models\tFive Hour Limit Remaining\t94%\t2026-12-04T22:35:23Z\n",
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 1 hour.",
              "window": "weekly",
              "remaining_fraction": 0.6542889475822449,
              "reset_time": "2026-12-10T19:33:19Z"
            },
            {
              "id": "gemini-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 3 hours, 53 minutes.",
              "window": "5h",
              "remaining_fraction": 0.8525364995002747,
              "reset_time": "2026-12-04T22:08:08Z"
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 23 hours.",
              "window": "weekly",
              "remaining_fraction": 0.9683759808540344,
              "reset_time": "2026-12-11T17:35:23Z"
            },
            {
              "id": "3p-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 4 hours, 20 minutes.",
              "window": "5h",
              "remaining_fraction": 0.9367520213127136,
              "reset_time": "2026-12-04T22:35:23Z"
            }
          ]
        }
      ]
    }
  }
}
```

#### `quota-after-sonnet` (2026-12-04T18:15:49Z)

```json
{
  "conversation_id": "",
  "status": "SUCCESS",
  "response": "Gemini Models\tWeekly Limit Remaining\t65%\t2026-12-10T19:33:19Z\nGemini Models\tFive Hour Limit Remaining\t85%\t2026-12-04T22:08:08Z\nClaude and GPT models\tWeekly Limit Remaining\t97%\t2026-12-11T17:35:23Z\nClaude and GPT models\tFive Hour Limit Remaining\t93%\t2026-12-04T22:35:23Z\n",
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 1 hour.",
              "window": "weekly",
              "remaining_fraction": 0.6541745066642761,
              "reset_time": "2026-12-10T19:33:19Z"
            },
            {
              "id": "gemini-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 3 hours, 52 minutes.",
              "window": "5h",
              "remaining_fraction": 0.8520787358283997,
              "reset_time": "2026-12-04T22:08:08Z"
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 23 hours.",
              "window": "weekly",
              "remaining_fraction": 0.9661399722099304,
              "reset_time": "2026-12-11T17:35:23Z"
            },
            {
              "id": "3p-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 4 hours, 19 minutes.",
              "window": "5h",
              "remaining_fraction": 0.9322800040245056,
              "reset_time": "2026-12-04T22:35:23Z"
            }
          ]
        }
      ]
    }
  }
}
```

#### `quota-before-opus` (2026-12-04T18:15:56Z)

```json
{
  "conversation_id": "",
  "status": "SUCCESS",
  "response": "Gemini Models\tWeekly Limit Remaining\t65%\t2026-12-10T19:33:19Z\nGemini Models\tFive Hour Limit Remaining\t85%\t2026-12-04T22:08:08Z\nClaude and GPT models\tWeekly Limit Remaining\t97%\t2026-12-11T17:35:23Z\nClaude and GPT models\tFive Hour Limit Remaining\t93%\t2026-12-04T22:35:23Z\n",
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 1 hour.",
              "window": "weekly",
              "remaining_fraction": 0.6541745066642761,
              "reset_time": "2026-12-10T19:33:19Z"
            },
            {
              "id": "gemini-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 3 hours, 52 minutes.",
              "window": "5h",
              "remaining_fraction": 0.8520787358283997,
              "reset_time": "2026-12-04T22:08:08Z"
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 23 hours.",
              "window": "weekly",
              "remaining_fraction": 0.9661399722099304,
              "reset_time": "2026-12-11T17:35:23Z"
            },
            {
              "id": "3p-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 4 hours, 19 minutes.",
              "window": "5h",
              "remaining_fraction": 0.9322800040245056,
              "reset_time": "2026-12-04T22:35:23Z"
            }
          ]
        }
      ]
    }
  }
}
```

#### `quota-after-opus` (2026-12-04T18:17:10Z)

```json
{
  "conversation_id": "",
  "status": "SUCCESS",
  "response": "Gemini Models\tWeekly Limit Remaining\t66%\t2026-12-10T19:33:19Z\nGemini Models\tFive Hour Limit Remaining\t85%\t2026-12-04T22:08:08Z\nClaude and GPT models\tWeekly Limit Remaining\t96%\t2026-12-11T17:35:23Z\nClaude and GPT models\tFive Hour Limit Remaining\t93%\t2026-12-04T22:35:23Z\n",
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 1 hour.",
              "window": "weekly",
              "remaining_fraction": 0.6559811234474182,
              "reset_time": "2026-12-10T19:33:19Z"
            },
            {
              "id": "gemini-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 3 hours, 50 minutes.",
              "window": "5h",
              "remaining_fraction": 0.8502874970436096,
              "reset_time": "2026-12-04T22:08:08Z"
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
              "description": "You have used some of your weekly limit, it will fully refresh in 6 days, 23 hours.",
              "window": "weekly",
              "remaining_fraction": 0.9625157713890076,
              "reset_time": "2026-12-11T17:35:23Z"
            },
            {
              "id": "3p-5h",
              "name": "Five Hour Limit Remaining",
              "description": "You have used some of your 5-hour limit, it will fully refresh in 4 hours, 18 minutes.",
              "window": "5h",
              "remaining_fraction": 0.9250314235687256,
              "reset_time": "2026-12-04T22:35:23Z"
            }
          ]
        }
      ]
    }
  }
}
```

### Authenticated catalogue: full stdout (1.5.23)

Confirmed unchanged across the 2026-12-04 captures (`models-stdout.txt`, exit 0):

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

### Historical baseline: unused `3p-*` epoch sentinel and pre-mono#4219 settings failure (2026-12-04 00:06–00:07 UTC)

Before any third-party quota was spent, the initial `agy_quota_probe` capture (2026-12-04T00:06:31Z) established that both `3p-weekly` and `3p-5h` appear in `/usage` with `remaining_fraction: 1` and `reset_time: "1970-01-01T00:00:00Z"`. Parsers must preserve that past timestamp as reported rather than presenting it as a future reset estimate.

On the same pre-mono#4219 baseline, `agy_rules_probe` failed with:

```text
Error: agy initialised settings that differ from the rendered posture
expected:
permissions=&{Allow:[] Deny:[write_file(<run>/process-home/.gemini/config) write_file(<run>/control) write_file(<run>/rules-root) write_file(<run>/process-home/.gemini/antigravity-cli/settings.json)] Ask:[]}, toolPermission=request-review
observed:
CLI settings initialized: permissions=&{Allow:[] Deny:[write_file(<run>/process-home/.gemini/config) write_file(<run>/control) write_file(<run>/rules-root) write_file(<run>/process-home/.gemini/antigravity-cli/settings.json)] Ask:[] V2Migrated:false}, toolPermission=request-review
```

mono#4219 resolved this structurally while preserving exact allow/deny/ask and permission-preset verification; all eleven post-fix runs recorded `settings-log-check: Ok(ConsistentSoFar)`.

## Design amendments and decisions

The [routing design](../designs/route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md) incorporates the current evidence. The original failed control above is historical; it does not describe the post-fix verifier.

### Model and input decisions

The six execution-observed IDs are `claude-sonnet-5-5-low`, `claude-sonnet-5-5-medium`, `claude-sonnet-5-5-high`, `claude-opus-5-5-low`, `claude-opus-5-5-medium` and `claude-opus-5-5-high`. Choose the existing design's Trivial → low, Small → medium, Medium/Large/Max → high mapping: all three catalogue rungs now execute, and no higher rung is listed. This is dispatch policy, not a measured claim about relative reasoning quality. Unsuffixed IDs and contradictory effort flags were not qualified.

Retain the production bracketed-paste launcher: the live interactive captures now support its use for these IDs. Keep Antigravity's native transcript dialect regardless of model vendor. For the future `agy-3p` usage classification, use fresh input plus separate cache reads; the native/JSON reconciliation now supports that convention. Keep missing thinking/cache-write fields unavailable and subscription usage unpriced before any model-name pricing lookup.

### Implementation required before registration

1. Extend the existing model/rung resolver to the two Claude families and enforce agreement between model ID and effort, with fixtures for the six IDs and contradictory flags. Keep Gemini ownership unchanged.
2. Land captured regression fixtures with the future driver implementation for initial delivery, Read/Write/Bash mapping, denied tools, repeated native calls/results, child identity, non-idle/idle Stops and Esc/background recovery. Replay supports the existing adapter, transcript and Stop behavior for observed cases; no new tool mapping or termination spelling is justified. Missing thinking, mixed-model and provider-error cases stay explicitly unqualified.
3. Apply the design's harness attribute sweep, native-owner selection rules, startup/capability checks and `agy-3p` accounting/experiment gate before registration. Record the fresh-input convention, preserve unavailable categories, and never price the Claude-named subscription models as Anthropic API usage.
4. Before registration, obtain quiet-account evidence with an idle drift control and Gemini-only and Claude-only brackets, or conservatively gate `agy-3p` on both `3p-*` and `gemini-*` windows and amend the independence invariant. Keep one-read/two-entry quota fan-out conditional on controlled consumption evidence. Do not infer independent allowances from these active-account readings. Obtain genuine provider errors when they occur and add classifier fixtures only for observed wording; do not manufacture quota exhaustion.

Account terms remain a separate recorded risk for the repo owner. Registration at 0% is not inert for pinned work, so these prerequisites still precede it. The later isolated-engine acceptance ledger remains distinct from this capture study; these captures do not alter registration, traffic or permission policy.

### Separate print-mode adapter and transcript observations

This table records the narrower print-mode set only. Its references to later interactive checks are covered where observed by the recapture ledger above; remaining overall gates are the implementation and controlled-quota prerequisites just listed.

| Area                                                                                   | Observed Claude behaviour on 1.5.23                                                                                                      | Required code change for `agy-3p`                                                                                                                  |
| -------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Settings verifier](../../engine/driver/src/agy/permissions.rs), `verify_settings_log` | `Ok(ConsistentSoFar)` on control and all 10 Claude runs after mono#4219.                                                                 | None beyond mono#4219.                                                                                                                             |
| [Hook adapter](../../engine/driver/src/agy/adapter.py)                                 | At `medium`, both models emit `run_command` with `CommandLine`, `WaitMsBeforeAsync`, `toolSummary`; progression allow/deny passes.       | No shell mapping change needed. Keep fail-closed denial of unknown non-MCP tools; verify file read/edit/write tool names in the end-to-end ledger. |
| [Transcript parser](../../engine/driver/src/agy/transcript.rs)                         | Native JSONL `USER_INPUT`, `PLANNER_RESPONSE` (`tool_calls`), `GENERIC` `DONE`/`ERROR` identical to Gemini (multi-turn at `medium`).     | No dialect change needed. Add captured Claude progression transcripts as regression fixtures when building `agy-3p`.                               |
| [Usage reader](../../engine/core/src/run_cost/native.rs)                               | `input_tokens` (fresh), `cache_read_tokens`, `output_tokens` only; no `thinking_tokens` or `cache_write` in captured non-thinking turns. | Add `agy-3p` to the fresh-input convention table and the driver-keyed unpriced subscription gate.                                                  |
| [Stop normalizer](../../engine/driver/src/agy/turn_boundary.rs)                        | At `medium`, parent idle `Stop` emits `fullyIdle: true`, `continuationActive: false`, `terminationReason: "NO_TOOL_CALL"`.               | No change needed for idle Stop. Confirm non-idle, child, pending-background and Esc-recovery Stops in the end-to-end ledger.                       |
| [Error classifier](../../engine/driver/src/agy/classify_error.rs)                      | Not triggered (all 10 runs succeeded).                                                                                                   | Preserve existing categories; add third-party wording only when a genuine redacted error is captured.                                              |
