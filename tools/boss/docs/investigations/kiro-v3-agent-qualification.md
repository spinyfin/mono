# Kiro V3 agent qualification for the Boss Kiro driver

- Date: 2026-12-11 UTC.
- Kiro CLI: `kiro-cli 3.8.2` at `/Users/brianduff/.local/bin/kiro-cli`, SHA-256 `0b0e049ba806d02b7e9f40aa97db5eb14774c1b52aaccc34cf02a6ea22fa9bb7`, user agent `KiroCLI/3.8.2 KAS/0.66.145`. This is also the driver's admitted CLI floor since [mono#4674](https://github.com/spinyfin/mono/pull/4674).
- Repository baseline: `fe61d401`.
- Update (2026-12-11, after this report): the credit probe now launches V3's local `/usage` panel in a private PTY (`KiroQuotaProbe`). V3 headless `/usage` is not used, and KAS's ACP `initialize` on 3.10.2 advertises no account-usage extension method (its `_meta.kiro.extensionMethods` list was inspected with `--auth-method client`). The V2 evidence below is the baseline that motivated the replacement.
- Verdict: Boss's Kiro workers already run the V3 agent and are unaffected by the owner's V2 choice. V2's removal would have broken only the Kiro credit probe; the V3 replacement above removes that dependency.
- Related: [Kiro driver design](../designs/add-kiro-kiro-cli-as-a-worker-driver.md), [3.8.1 qualification](kiro-driver-qualification.md), [hook and accounting follow-up](kiro-hook-and-accounting-followup.md), [acceptance ledger](../designs/kiro-driver-acceptance-ledger.md).

`kiro-cli` 3.8.2 shows an interactive chooser between its V2 engine and the V3 agent when nothing on the command line or in settings picks one. The repo owner chose V2 for their own terminal on 2026-12-11. V2 "will be removed in January". This report checks what that choice and that removal mean for Boss's Kiro driver.

## Credit-probe replacement measurements

These measurements were taken on the repo owner's signed-in Mac on 2026-12-11. Boss workers cannot read the Mac's Kiro login store, so the signed-in-only paths were measured on the host and recorded here rather than in a worker.

- V2 `kiro-cli chat --v2 --no-interactive --trust-tools= /usage` still exited 0 on 3.8.2 and printed the plan report.
- V3 headless `kiro-cli chat --v3 --no-interactive --trust-tools= /usage` sent `/usage` to the model, spent credits, and returned prose saying it is a Kiro CLI slash command. It is not a usage source.
- `kiro-cli whoami --format json` returned only login information, and `kiro-cli --help` has no usage or account subcommand.
- V3 interactive `kiro-cli chat --v3 --trust-workspace --trust-tools=` rendered the local `/usage` panel in a private tmux pane, with no model turn and no credits spent. Its relevant lines were:

  ```text
  Estimated Usage | resets on 2027-01-01 | KIRO POWER
  Credits (2597.52 of 9326 covered in plan)
  ███…███ 27.9%
  Additional credits
  Add-on credits available for purchase
  Bonus credits
  Trial credits: 0/500 credits used, expires in 356 days
  ```

- On 3.10.2, `kiro-cli acp --agent-engine v3 --auth-method client --workspace-trust untrusted` with a private `KIRO_HOME` answered `initialize`. Its `_meta.kiro.extensionMethods` list contains no account or usage method; the related `_kiro/auth/getAccessToken` only asks the ACP client for a token. KAS does not expose the usage report without the TUI.

The replacement therefore uses the V3 TUI. `KiroQuotaProbe` starts `kiro-cli chat --v3 --trust-workspace --trust-tools=` in a private PTY with a private `KIRO_HOME`, waits for the composer, submits `/usage`, and reads the rendered panel. The parser accepts both the V2 layout and the V3 layout, whose percentage is on the bar line. The interaction has a deadline and kills its private process group. An unreadable, malformed, or model-generated report remains `Unavailable`, never zero.

## Verdict

1. **Worker panes have always launched V3.** `build_kiro_pane_command` in `engine/driver/src/kiro/pane_command.rs` passes `chat --v3` explicitly, as it has since the launcher landed in [mono#4240](https://github.com/spinyfin/mono/pull/4240). The driver was designed and qualified against V3: the design says "Target explicit V3 on a local Mac", and the 3.8.1 stream envelope reported `engine=v3`. There is no V2 worker launch to keep or to move.
2. **The owner's V2 choice does not reach workers.** An explicit `--v3` wins over settings, each worker reads a private `KIRO_HOME` whose settings file may contain only `app.disableAutoupdates`, the environment variables that select an engine are stripped, and the pre-brief gate requires evidence that only the V3 agent writes. Details are [below](#why-the-owners-choice-does-not-reach-workers).
3. **At the time of this report, the only V2 launch was the credit probe.** `KiroQuotaProbe` (`engine/driver/src/kiro/quota.rs`, [mono#4491](https://github.com/spinyfin/mono/pull/4491)) ran `kiro-cli chat --v2 --no-interactive --trust-tools= /usage`. Without a replacement, removing V2 would have stopped Kiro plan-credit readings. Dispatch does not change, because the reading is display-only (`applies_to_dispatch: false`). The probe reports `Unavailable`, never a zero reading. Routing designs that plan to use the plan-credit reading would have lost that input; the V3 replacement in the update above preserves it.
4. **No per-launch V2/V3 setting was added.** A V2 default would move every live worker onto an engine the driver does not support, and at the time of this report the one V2 launch had no measured V3 replacement for a setting to select. Once the V3 TUI probe was measured, that launch moved to V3 instead of gaining a setting. See [why there is no engine setting](#why-there-is-no-engine-setting).
5. **One V3 tool gap was observed.** `execute_bash` with a `cwd` argument is always denied, without a prompt. See [findings](#findings).

## Engine selection in kiro-cli 3.8.2

`kiro-cli chat --help` documents the rule:

> `--agent-engine <ENGINE>` Agent engine to use: "v1", "v2", or "v3". Classic (v1) no longer runs: … A v2 or v3 chat.agentEngine setting takes their place, except that "v1" ignores one from a KIRO_DEFAULT_SETTINGS file. When nothing selects an engine: v3 interactively, where a 2.0 user is asked to choose first and stays on v2 while that prompt cannot be shown; v2 with --no-interactive or piped stdin (v3 with --trust-all-tools); v2 for a --resume-id of a v1 or v2 session and on systems that cannot run v3

`--v3` ("Launch the next generation Kiro agent") and `--v2` ("Use the V2 agent engine") are shorthands. `--trust-workspace`, which every Boss worker passes, is documented as "V3 only".

The chooser lives in `crates/chat-cli/src/launch/v3_launch_prompt.rs` (source path embedded in the binary). Its text matches the owner's screen ("Kiro CLI 3.0 is here. The new V3 agent brings workflows, simplified permissions, cloud sessions, sandbox, specs, and more. … V2 no longer receives new features and will be removed in January."). Its choices are `Switch to V3`, `Stay on V2, remind me later`, `Stay on V2, don't ask again` and `Keep V2`. Hints elsewhere in the binary name `kiro-cli settings chat.agentEngine v2|v3` as the persistent switch and `kiro-cli --v2` as the one-session override. The owner's settings were not read.

## Why the owner's choice does not reach workers

| Mechanism                                      | Where                                                                        | Effect                                                                                                                                                                                                                                                                                                                                                                                                                       |
| ---------------------------------------------- | ---------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Explicit `--v3` on every worker launch         | `kiro/pane_command.rs`; pinned by driver tests and conformance goldens       | Something always selects the engine, so the chooser condition ("when nothing selects an engine") is never met                                                                                                                                                                                                                                                                                                                |
| Private `KIRO_HOME` with a fixed settings file | `kiro/home.rs`, `kiro/profile.rs` (`CLI_SETTINGS_JSON`), `kiro/integrity.rs` | The owner's `~/.kiro/settings` is not read. `validate_cli_settings_json` refuses any key other than `app.disableAutoupdates`, so a `chat.agentEngine` key in a worker home fails the integrity gate. Administration-managed settings and macOS managed preferences are refused by the machine-scope check                                                                                                                    |
| Engine-selecting environment removed           | `kiro/environment.rs` (`FORBIDDEN_KIRO_ENV_VARS`, `kiro-exec.py`)            | `KIRO_AGENT_ENGINE`, `KIRO_DEFAULT_SETTINGS` and the other injection variables are unset, and `kiro-exec.py` passes only an allow-list to `execve`                                                                                                                                                                                                                                                                           |
| Pre-brief gate needs V3 evidence               | `verify_runtime_state` and the gate script in `kiro/integrity.rs`            | The brief is released only after `kiro.log` has a `userAgent.gate.decided` line with one `KAS/` token at or above 0.66.145, KAS session persistence under the private `KIRO_HOME`, and a matching `session.json`. A pane that came up on V2, or sat on the chooser, never passes the gate: the launcher raises `driver did not become ready for pre-brief gate` or an integrity error and exits 64 without sending the brief |

The credential bridge symlinks the host's `Library/Application Support/kiro-cli` directory into each worker `HOME`, so workers share whatever per-user state Kiro keeps there. If any chooser state is stored there, the explicit `--v3` still overrides it. Workers cannot read that store, so its contents were not inspected.

## Live observations on this Mac

All observations are read-only: process listings, the environment of this report's own worker shell, and the worker-facing `boss` reporting commands.

### Process tree, 2026-12-11 20:02 UTC

- **Boss workers:** five Kiro workers, every one launched as `kiro-exec.py … kiro-cli chat --v3 --trust-workspace --agent boss-worker --trust-tools= --model <amazon-ergo|claude-opus-5.5>`. A worker's `kiro-cli` runs its per-run `runtime/3.8.2-…/bun … tui.js chat --v3 …`, which starts the KAS server `runtime/3.8.2-…/node … kas/node_modules/@kiro/agent/dist/server/acp-server.js --transport=stdio`. Four KAS servers were up at the moment of the listing. No Boss `kiro-cli chat` process lacked `--v3`.
- **Owner's terminal:** `-/bin/zsh` → `kiro-cli` → `~/Library/Application Support/kiro-cli/bun … tui.js` → `kiro-cli acp --agent-engine=v2`. This is the only V2 process on the host. It started at 19:49 UTC. A Boss worker started at 19:56 UTC still came up on V3.
- **Inside a worker shell**, the V3 launcher exports `KIRO_AGENT_ENGINE=kas`, `KIRO_CLI_V2_BLOCKED=0`, `KIRO_TRUST_CLASSIFIER_MODE=enforce` and `KIRO_CUSTOM_USER_AGENT=… KiroCLI/3.8.2 KAS/0.66.145 …`.

### Run history and credits

`boss runs list --driver kiro --since 7d --json` returned 355 Kiro executions, 343 of them started on 2026-12-11. The host binary has been 3.8.2 since 2026-12-06. Outcomes:

| Execution status | Count |
| ---------------- | ----- |
| completed        | 41    |
| failed           | 92    |
| orphaned         | 214   |
| cancelled        | 4     |
| running          | 4     |

The completed executions include PR reviews, merge-conflict revisions and chores on both `amazon-ergo` and `claude-opus-5.5`. The failure and orphan causes were not investigated here. There is no V2 baseline to compare them with, because the driver has never launched V2. Spawn readiness when several Kiro workers start at once is a separate open problem.

`boss cost window --since 24h --json`, Kiro rows:

| Scope           | Runs | Runs with credits | Main credits | Auxiliary | Delegated |
| --------------- | ---- | ----------------- | ------------ | --------- | --------- |
| Driver `kiro`   | 343  | 235               | 2184.60      | 1.16      | 0         |
| amazon-ergo     | —    | 226               | 1509.82      | 1.11      | 0         |
| claude-opus-5.5 | —    | 9                 | 674.78       | 0.05      | 0         |

All 343 runs are counted in `runs_excluded_credit_billed` and contribute no tokens, which matches the design's rule that credits are never mixed into token totals.

The V2 credit probe (`boss cost quota --since 24h --json`) read `Plan credits (20.28 of 9326)` at 01:23 UTC and `Plan credits (2011.43 of 9326)`, 21.6%, at 18:24 UTC. The rise of 1991.15 credits is the same order as the 2184.60 main credits recorded per run over the 24-hour window, which also includes runs after 18:24. That is a consistency check, not a reconciliation: the windows differ and the plan figure covers every client on the account.

Run-row finish times are not session durations, so none are reported here. This report's own execution shows a run row that `completed` 20 seconds after start while the execution was still `running`. Claude run rows in the same window close after a median of 3 seconds, so early run-row closure is not specific to Kiro or V3.

## Check matrix

"Observed" means seen on this Mac's production workers on 3.8.2. "Covered by tests" means an existing hermetic or opt-in regression, not a new measurement.

| Area                           | Requirement                                                    | Status                                  | Evidence                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| ------------------------------ | -------------------------------------------------------------- | --------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Spawn and readiness            | Composer/pane readiness, spawn confirmation                    | Observed                                | Live workers passed the pre-brief gate (KAS version line, `session.json`, configuration dump, held check line, first-turn `SessionStart`) and received briefs, this report's worker among them                                                                                                                                                                                                                                                        |
| Startup menu                   | No interactive startup menu or prompt in worker panes          | Observed; fail-closed by design         | Explicit `--v3`, so the chooser condition is never met. If a chooser did appear, the launcher would paste nothing into it: every gate phase, including the first, requires the KAS log line and `session.json`, so the gate would time out and the launcher would exit 64 without the brief                                                                                                                                                           |
| Initial brief                  | Brief delivered after prompt normalisation and the submit hook | Observed                                | Every completed execution above. The `UserPromptSubmit` check line is part of the gate                                                                                                                                                                                                                                                                                                                                                                |
| Later-turn messages            | Probes and later prompts with digest admission                 | Covered by tests; live run on 3.8.2     | `shell_approval_test` sends later prompts through `--authorize-input-file` on 3.8.2 and passed on 2026-12-11 ([mono#4643](https://github.com/spinyfin/mono/pull/4643), [mono#4674](https://github.com/spinyfin/mono/pull/4674), [artifacts README](kiro-driver-artifacts/README.md)). Not exercised in this report                                                                                                                                    |
| Boss decides every tool call   | Boss's permission hook must not be bypassed                    | Observed                                | This report's own worker had shell calls refused by Boss's adapter and guards, for example `Blocked (fail-closed): tool 'execute_bash' reported capability 'fs_read', expected 'shell'` and `command accesses protected Kiro or Boss state`. Allowed calls ran                                                                                                                                                                                        |
| No native approval prompts     | V3's simplified permissions must not ask a headless worker     | Observed; shell ask path fixed          | No approval prompt in this session. Under the earlier native-ask shell profile V3 could ask a human. [mono#4643](https://github.com/spinyfin/mono/pull/4643) moved shell to native allow behind Boss's mandatory `PreToolUse` guard. [mono#4674](https://github.com/spinyfin/mono/pull/4674) showed that KAS 0.66.145 returns that allow before its shell parser runs, and its live 3.8.2 regression sent eight parser probes with no native approval |
| Native event stream            | `messages.jsonl` ingestion, turn boundaries                    | Observed (credits); others not measured | Per-run credits come from the native records. Turn-boundary, cancellation and resume parsing are covered by driver tests on 3.8.1 captures                                                                                                                                                                                                                                                                                                            |
| Credit metering                | `credit_split` main/auxiliary/delegated                        | Observed                                | Cost window above                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| Context usage                  | Context estimate reporting                                     | Not measured                            | No new capture                                                                                                                                                                                                                                                                                                                                                                                                                                        |
| Transcripts and session end    | Durable transcript, session end semantics                      | Covered by tests                        | `recorded_transcript_survives_reclaim_and_home_removal`, and `measured_lifecycle_has_five_boundaries_and_cancel_has_no_stop` on a 3.8.1 capture. Not measured on 3.8.2                                                                                                                                                                                                                                                                                |
| Models                         | `amazon-ergo` and `claude-opus-5.5` selection                  | Observed                                | Live processes with each `--model`. Credit rows per model                                                                                                                                                                                                                                                                                                                                                                                             |
| Rate limit                     | HTTP 429 with retry-after                                      | Not measured; no Kiro test              | `extract_kiro_provider_limit` matches `429`, `ThrottlingException` and "too many requests", and the shared `signal_from_text` parses retry-after. No Kiro-specific test and no captured V3 rate-limit record exist. Not provoked live                                                                                                                                                                                                                 |
| Auth expiry                    | Expired login mid-run                                          | Covered by tests                        | `runtime_auth_expiry_is_permanent_and_diagnostic_has_login_remedy`. Not provoked live                                                                                                                                                                                                                                                                                                                                                                 |
| Real chores, V3 compared to V2 | Isolated engine, a few small chores per engine                 | V3 in production; V2 not applicable     | 41 completed V3 executions above. A V2 run would need a V2 driver, which does not exist                                                                                                                                                                                                                                                                                                                                                               |

## Why there is no engine setting

- **A V2 default would move live workers.** Every Kiro worker runs V3 today. A setting that defaults to V2 would switch them to an engine the driver was never built for. `--trust-workspace` is V3-only. The gate, the permission adapter, the transcript normaliser and credit capture all read V3 records: `kiro.log`'s `userAgent.gate.decided`, `session.json`, `messages.jsonl` and V3 `PermissionRequest` payloads. With the gate as written, a V2 pane would never receive its brief.
- **A V3 default with a V2 option** would add an unqualified path that stops working in January.
- **At the time of this report, the credit probe had nothing to select.** V3 headless `/usage` was measured on 3.8.1 as an ordinary model prompt: it charges credits and returns prose ([qualification trial matrix](kiro-driver-qualification.md#trial-matrix)). A V3 option for the probe was unmeasured then; the update above records the later TUI and ACP measurements.

Moving the credit probe off V2 was the work the January removal required. It is recorded below as completed.

## Findings

### Credit probe depended on V2 (historical)

`kiro-cli chat --v2 --no-interactive --trust-tools= /usage` was the only V2 invocation in Boss. The formatter that prints `Estimated Usage | resets on …` and `Credits (… covered in plan), …` is in the Rust CLI, which also carries the `GetUsageLimits` service client. Both were still present in 3.8.2 and in the staged 3.10.2 binary described below. Without the replacement, removing V2 would have made `KiroQuotaProbe` fail as `ProbeFailed` or `Unparseable`, and the snapshot would have shown Kiro credits as unavailable. The probe now reads V3's local `/usage` panel in a private PTY, as described in the update at the top.

### `execute_bash` with `cwd` is denied

When this report's worker called `execute_bash` with a `cwd` argument (the workspace root), KAS raised a separate permission request for the working directory with capability `fs_read`. The adapter's `canonicalise_permission_request` expects `shell` for `execute_bash` and failed closed. KAS reported `Working directory access denied: Blocked (fail-closed): tool 'execute_bash' reported capability 'fs_read', expected 'shell'`. The same command without `cwd` ran. The denial is safe (no prompt, no execution), but it makes the tool's `cwd` parameter unusable in workers. Accepting this request would mean evaluating it as a read of the resolved working directory through the shared path policy. The exact payload was not captured, because workers cannot see the adapter's input, so a fix needs a capture first.

### A newer CLI is staged on the host

`/Users/brianduff/.local/bin/.kiro-cli.update-5gELC0MDHgKFmLnH` (438,224,672 bytes, written 2026-12-11 19:49 UTC, at the same minute the owner's V2 session started) embeds `KiroCLI/3.10.2`. The staged file shows that the owner's own `kiro-cli` downloads updates, while Boss's private homes disable them, so V2's removal is likely to reach this Mac through such an update. When the installed binary changes, the next spawn or resume of a run provisioned before the change is refused with `kiro-cli binary … changed since preflight`. New runs re-qualify under the same-major version rule, so 3.10.2 will be admitted without new measurements. String inspection of 3.10.2 finds the same `--v3`, `--v2` and `--trust-workspace` help text, the V2 usage formatter, and the same chooser. It was not executed.

## Remaining work

1. **Replace the V2 credit probe before January.** Done. The V3 TUI `/usage` panel is the source, using the measurements and the ACP check above. `KiroQuotaProbe`, the `SOURCE` string in `engine/driver-quota/src/kiro.rs`, and the macOS app's quota capture fixture and test now name the private-PTY V3 probe. The parser keeps the V2 layout as a regression fixture so both layouts are covered, and an unreadable probe remains `Unavailable`, never zero.
2. **Accept the working-directory request for `execute_bash` with `cwd`.** Capture the adapter's input for one such call, then extend `canonicalise_permission_request` to evaluate it as a directory read through the shared path policy, with a live regression in `shell_approval_test`.
3. **Re-run the opt-in live regressions on the next CLI.** Before or right after 3.10.2 is installed, run `shell_approval_test` and the [terminal probes](kiro-driver-artifacts/README.md) against it. This needs the Mac's Kiro login, which workers cannot read.
4. **Measure what this report could not:** context usage, transcripts and session end on 3.8.2, and the rate-limit and auth-expiry paths. A captured V3 rate-limit record would also give `extract_kiro_provider_limit` its first Kiro-specific regression.

## Method and limits

Commands run from this report's worker shell:

- `kiro-cli --version`, `kiro-cli --help`, `kiro-cli chat --help`, `kiro-cli acp --help`, and two guessed hidden subcommands that the CLI rejected.
- `shasum -a 256` on the installed binary. `strings -n 6` on the installed and staged binaries, then literal searches.
- `ps -axo pid,ppid,lstart,command`, filtered to `kiro-cli`, `tui.js` and `acp-server.js`.
- `env`, filtered to non-secret `KIRO_*` names.
- `boss runs list --driver kiro --since 7d --json`, `boss runs list --driver claude --since 24h --json`, `boss cost window --since 24h --json` and `boss cost quota --since 24h --json`, summarised with `jq`.

What this worker could not do:

- It could not read `~/Library/Application Support/kiro-cli`, because the worker guard refuses access to that path. No signed-in isolated probe, `shell_approval_test` run or isolated-engine Kiro dispatch could start from here.
- It could not set `HOME`, `KIRO_HOME` or `TMPDIR` for a child process, because the guard refuses reassigning those variables. No unauthenticated isolated launch ran either.
- It could not lease cube workspaces, so no chores went through an isolated engine.

What this report did not do: change any Kiro setting, answer the chooser, send keys to any Kiro process, run a Kiro model turn, or execute the staged 3.10.2 binary.
