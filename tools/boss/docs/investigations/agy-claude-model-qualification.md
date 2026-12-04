# Claude model qualification under the Antigravity harness

- Date: 2026-12-04 (America/Chicago); original investigation 2026-12-03.
- Kind: live capture study and qualification ledger.
- Source baseline: recapture at `d7919c0a7b13` on `main` (mono#4218 and mono#4219); original investigation at `029d3f8a`.
- Live CLI: Antigravity 1.5.23, Darwin arm64; original captures at 2026-12-04 00:06–00:07 UTC, recapture from 17:35 UTC below.
- Related design: [Antigravity Claude/GPT routing and accounting](../designs/route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md).
- Scope: redacted execution evidence and routing decisions. Driver registration, traffic share and permission policy are unchanged.

Boss must qualify the Antigravity harness with Claude Sonnet 5.5 and Opus 5.5 before admitting them as another source of capacity. This report separates observations about the existing implementation from evidence of actual Claude execution.

## Verdict

**Sonnet 5.5: not qualified for registration. Opus 5.5: not qualified for registration.** Both now pass the unchanged default-model control prerequisite and their own cube rules, scratch rules and progression captures at all three catalogue rungs. Both also execute through the production launcher with matching effort flags, enforce reviewer denials, recover after Esc, and produce native usage that reconciles with JSON totals. The default control remains Gemini evidence only.

The remaining registration gate is narrower: independent quota consumption is not established on this active account, genuine third-party quota/throttle/overload errors were not encountered, and the family-aware effort, harness/ownership and accounting implementation prerequisites remain. Per-step thinking/cache-write information and account terms cannot be established by these captures. These gaps are explicit below; a successful CLI exit is not blanket qualification. The original `V2Migrated:false` failure is retained as historical evidence, alongside the passing post-fix control.

## Method and evidence boundaries

Read the routing design, operational documentation, probe entry points and implementations, and the production launch, hook, transcript and usage paths. The original investigation built the three diagnostics and ran quota/rules before encountering the posture failure. The recapture below uses the unchanged model-selecting probes from `main`, followed by isolated production-launcher sessions and replay through the production normalizers.

The standalone probes create a fresh mode-0700 evidence directory, redirect the homes and durable transcript roots beneath it, and clear both test-only posture bypass variables. The vendor CLI accesses authentication through the existing login-keychain bridge. Tokens must not be inspected, copied into the report or placed in a fixture. No production engine or app is needed for these diagnostics.

All evidence committed by this investigation is embedded in this document. Raw diagnostic output belongs in the ignored workspace scratch area. Redaction must preserve model IDs, usage numbers, bucket IDs, reset timestamps, event types, argument keys, exit codes and error categories; replace private paths and account identifiers with named placeholders. Do not publish credential files or a full environment dump.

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

The [routing design](../designs/route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md) incorporates the current evidence. The original failed control above is historical; it does not describe the post-fix verifier.

### Model and input decisions

The six execution-observed IDs are `claude-sonnet-5-5-low`, `claude-sonnet-5-5-medium`, `claude-sonnet-5-5-high`, `claude-opus-5-5-low`, `claude-opus-5-5-medium` and `claude-opus-5-5-high`. Choose the existing design's Trivial → low, Small → medium, Medium/Large/Max → high mapping: all three catalogue rungs now execute, and no higher rung is listed. This is dispatch policy, not a measured claim about relative reasoning quality. Unsuffixed IDs and contradictory effort flags were not qualified.

Retain the production bracketed-paste launcher: the live interactive captures now support its use for these IDs. Keep Antigravity's native transcript dialect regardless of model vendor. For the future `agy-3p` usage classification, use fresh input plus separate cache reads; the native/JSON reconciliation now supports that convention. Keep missing thinking/cache-write fields unavailable and subscription usage unpriced before any model-name pricing lookup.

### Implementation required before registration

1. Extend the existing model/rung resolver to the two Claude families and enforce agreement between model ID and effort, with fixtures for the six IDs and contradictory flags. Keep Gemini ownership unchanged.
2. Land captured regression fixtures with the future driver implementation for initial delivery, Read/Write/Bash mapping, denied tools, repeated native calls/results, child identity, non-idle/idle Stops and Esc/background recovery. Replay supports the existing adapter, transcript and Stop behavior for observed cases; no new tool mapping or termination spelling is justified. Missing thinking, mixed-model and provider-error cases stay explicitly unqualified.
3. Apply the design's harness attribute sweep, native-owner selection rules, startup/capability checks and `agy-3p` accounting/experiment gate before registration. Record the fresh-input convention, preserve unavailable categories, and never price the Claude-named subscription models as Anthropic API usage.
4. Keep one-read/two-entry quota fan-out conditional on controlled consumption evidence. Do not infer independent allowances from these active-account readings. Obtain genuine provider errors when they occur and add classifier fixtures only for observed wording; do not manufacture quota exhaustion.

Account terms remain a separate recorded risk for the repo owner. Registration at 0% is not inert for pinned work, so these prerequisites still precede it. The later isolated-engine acceptance ledger remains distinct from this capture study; these captures do not alter registration, traffic or permission policy.
