# Kiro terminal qualification artifacts

These are local CLI qualification tools and redacted evidence, not a worker driver. The [report](../kiro-hook-and-accounting-followup.md#scripted-terminal-trials) explains the results and admission limits. CLI 3.8.1 / KAS 0.66.145 and the executable/runtime hashes match the report inventory.

- `terminal_probe.py` defines every prompt, key, hook and fixture; `pty_capture.py` directly executes the CLI on a private PTY without an interactive shell or tmux server.
- `terminal-evidence.jsonl` contains 196 allowlisted records: 192 projected rows from one completed lifecycle scenario and one completed `read_file` scenario for each approval fault (with four CLI exits of 0), plus 4 capability-qualification rows (`capabilities_allow_deny`, `capabilities_faults`, `capabilities_isolation`, `capabilities_concurrent`) covering all nine qualified tools across `fs_read`, `fs_write`, and `shell`, missing/timed-out hook faults, Cedar umbrella and denied-leaf isolation, and two simultaneous mediated runs sharing one login and event socket.
- `launcher_probe.py` and `launcher-evidence.jsonl` (6 allowlisted records) measure scoped-`HOME` credential isolation (`Library/Application Support/kiro-cli` symlinked, `KIRO_HOME` free of secrets), two concurrent sessions sharing one host login, `KIRO_DUMP_CONFIGURATION` clean and planted scopes (including same-name workspace agent shadows and permission-file workspace keys), auto-update suppression (`app.disableAutoupdates: true`), `/effort low` persistence, the held `UserPromptSubmit` exit-2 check line (zero `turn_start` before brief), and `SessionStart` firing inside the first real turn.
- `ergo-model-evidence.json` is a transcription of approved prior headless observations, not output from the current probe. Its timestamp records those observations; it does not establish the terminal matrix or new measurements.
- `model_probe.py` writes `terminal-model-evidence.json` from a fresh private no-tool PTY case for Ergo without effort and each of the five rungs on Sonnet and Opus. Every case explicitly resumes the same session, confirms `/effort` and persisted effort, correlates the marker-bearing assistant with turn boundaries and credits, and requires the exact CLI/KAS pair in each launch's new log bytes. Ergo's terminal `/effort` response is measured separately from the earlier headless launch warnings. Missing or ambiguous observations fail without writing the evidence file.
- `probe_support.py` shares the credential bridge, auto-update suppression and debug environment across all three probes.
- `project_evidence.py` reproduces the earlier terminal projection; `evidence_test.py` checks the committed evidence without live credentials, and `model_probe_test.py` exercises missing/wrong version logs, cross-turn credits and reused case directories.

Run from the repository using Bazel, with an existing authenticated Mac login. This uses a scoped per-case `HOME` symlinking only `Library/Application Support/kiro-cli` and creates private mutable profile/runtime/session state in the temporary directory. In the baseline `read_file` trials the agent exposes only `read_file`, uses native `fs_read: ask`, disables MCP and Powers, and receives no tool trust; `--case capabilities` extends qualification across `read_file`, `list_directory`, `file_search`, `grep_search`, `fs_write`, `str_replace`, `fs_append`, `delete_file`, and `execute_bash` with zero tool trust (`--trust-tools=`).

```sh
kiro_trial=$(mktemp -d /tmp/kiro-terminal.XXXXXX)
bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:terminal_probe -- --kiro "$(command -v kiro-cli)" --output "$kiro_trial" --case lifecycle
bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:terminal_probe -- --kiro "$(command -v kiro-cli)" --output "$kiro_trial" --case missing
bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:terminal_probe -- --kiro "$(command -v kiro-cli)" --output "$kiro_trial" --case timeout
bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:project_evidence -- --case "$kiro_trial/lifecycle" --case "$kiro_trial/missing" --case "$kiro_trial/timeout" --output "$kiro_trial/projected-evidence.jsonl"
bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:terminal_probe -- --kiro "$(command -v kiro-cli)" --output "$kiro_trial/capabilities" --case capabilities --evidence "$kiro_trial/capability-rows.jsonl"
bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:launcher_probe -- --kiro "$(command -v kiro-cli)" --output "$kiro_trial/launcher" --evidence "$PWD/tools/boss/docs/investigations/kiro-driver-artifacts/launcher-evidence.jsonl"
bazel run //tools/boss/docs/investigations/kiro-driver-artifacts:model_probe -- --kiro "$(command -v kiro-cli)" --output "$kiro_trial/models" --evidence "$PWD/tools/boss/docs/investigations/kiro-driver-artifacts/terminal-model-evidence.json"
bazel test //tools/boss/docs/investigations/kiro-driver-artifacts:evidence_test --test_output=errors
```

The offline test checks the committed evidence, not a fresh authenticated trial. The live probe is an explicitly invoked binary, tagged `requires-credentials`, rather than an unattended CI test. Normal Bazel builds and tests do not run inference or use the account.

The opt-in `shell_approval_test` runs the production provisioner and pane launcher under `bazel test`. It copies the CLI and a read-only SQLite backup of the login into the test's private temporary directory. It requires the quoted `rg -n "live\[" ... -g '*.swift'` search to execute through the Boss `PreToolUse` guard, a parse-error shell command to stay out of native approval, a bare VCS push to be denied by Boss exactly once, a stalled policy guard to be killed by the adapter deadline, and an adapter syntax error to deny the next shell call. It never answers an approval dialog. Hermetic shell-policy, integrity, and deadline tests run in `//tools/boss/engine/driver:driver_test` without credentials.

```sh
bazel test //tools/boss/docs/investigations/kiro-driver-artifacts:shell_approval_test \
  --test_env=BOSS_TEST_KIRO="$(command -v kiro-cli)" \
  --test_env=BOSS_TEST_KIRO_AUTH_DIR="$HOME/Library/Application Support/kiro-cli" \
  --test_env=BOSS_TEST_RG="$(command -v rg)" --test_output=errors
```

The default model is `claude-sonnet-5.5`; `--test_env=BOSS_TEST_KIRO_MODEL=amazon-ergo` exercises Ergo when its quota is available. The test is tagged `manual`, `local`, and `requires-credentials`; normal CI does not invoke it.

### Why shell needs the `PreToolUse` guard (CLI 3.8.2 inspection)

Inspection on 2026-12-11 used `/Users/brianduff/.local/bin/kiro-cli`, version 3.8.2, SHA-256 `0b0e049ba806d02b7e9f40aa97db5eb14774c1b52aaccc34cf02a6ea22fa9bb7` (the executable used by the live regression below). The Mach-O contains the source path `crates/agent/src/agent/shell_permission/mod.rs` and these log messages:

- `shell_permission: parse failed, asking`
- `parser blind spot detected, downgrading Allow to Ask`

These strings belong to the Rust shell evaluator; their presence in the executable alone does not establish that the V3 worker executes either branch. V3 instead evaluates shell permissions in the bundled KAS JavaScript, as detailed below. The test's `echo parse-error-probe )` scenario exercises V3's unparseable-command path: under the previous native `ask` profile it reaches the interactive approval prompt after PermissionRequest allows, while the quoted `rg` search alone could succeed under that profile and did not reproduce the incident. Under the current profile the command reaches `boss-PreToolUse-shell`, completes as a shell syntax error (or is denied), and produces neither `requires approval` text nor a `tool_approval` pending interaction.

### `timeout: 0` and the adapter-owned deadline

The rendered shell hook object sets `timeout: 0`; the Rust validator and the standalone integrity verifier both require zero for this hook. The live stall case replaces a shared policy guard with a script that records its start, sleeps 45 seconds, then records completion. The shell command would create a marker file if it ran. With Kiro CLI 3.8.2 the guard started, the adapter killed the supervised process group at its 30-second deadline (33.3–33.7 seconds end-to-end across the 2026-12-11 runs), neither the completion marker nor the shell-command marker appeared, and no approval prompt or pending interaction occurred. A zero timeout therefore does not let Kiro execute the command while the hook is stalled, and the adapter—not Kiro's hook timer—is what bounds the guard chain. `timeout: 0` must not be replaced with a positive value: a Kiro-enforced timeout is informational for a natively allowed tool, so the outer timer cannot be the enforcement boundary.

Each private capture has `launch.json`, `controller.json`, `terminal.raw` and `terminal.txt`; its profile contains native session records and hook stdin. `terminal.raw` retains terminal control sequences; `terminal.txt` removes ANSI sequences but retains redraws, so it is not a reconstructed screen grid. The projection includes selected observed terminal lines, controller times in seconds relative to each launch, and native UTC timestamps. It preserves native file order; timestamps need not be sorted. Identity aliases are scoped to a case and remain consistent across lifecycle resume. The hook-stdin projection lists field names to demonstrate the absence of a turn ID without disclosing full payloads.

Do not publish the raw captures: they can include account identity, system context and reasoning. The projection exports only selected event fields, public fixture markers and UI lines; it aliases session/turn/tool IDs and fixture paths. Raw capture SHA-256 values identify the private source files but do not make them publicly available. Earlier headless projections remain embedded in the investigation reports rather than duplicated here; the exact numeric accounting table is the source for the interval calculation.

The published lifecycle capture was completed at 17:26 UTC; the final timeout and missing-executable captures were completed at 17:30 and 17:31 UTC on 2026-12-03. Preliminary apparatus failures are described in the report and are excluded from the final counts. Controller actions and actual terminal text are preserved together with native results.

### V3 shell parser ordering (post-merge verification)

The worker launcher explicitly selects `--v3`. Inspection of its extracted KAS `node_modules/@kiro/agent/dist/server/acp-server.js` (SHA-256 `8a5e4cb0a6bb83990580a6a5904ff0fad0dc62ba306baaa97b05760728e51614`, KAS 0.66.145 bundled with CLI 3.8.2) establishes a different path from the Rust `crates/agent/src/agent/shell_permission/mod.rs` strings:

- `PolicyEngine.evaluateShell` first checks `isCapabilityUnconditionallyAllowed("shell")`. When the capability's rule evaluates to allow, it returns `effect: "allow"` with empty analysis **before** calling the shell parser (`jFs` in this bundle).
- Only the other path parses the command, calls `unparseable` for errors, and handles `hasSubstitutions && !substitutionsResolved` with an opaque ask. `isCapabilityUnconditionallyAllowed` rejects any applicable ask or deny rule; the production integrity validator enforces the expected native shell allow and mandatory Boss guard.
- Neither the Rust blind-spot log message nor a `blindSpot` branch exists in that V3 bundle. A private terminal control with the former native-ask profile and a PermissionRequest allow ran `echo $'blind-spot-probe'` successfully without approval; it did not reach the Rust branch. The Rust binary string is therefore not evidence of a second reachable V3 downgrade after the native allow.

The live regression now sends ANSI-C quoting, variable expansion, quoted heredocs, here-strings, arithmetic expansion, command substitution, process substitution, and `eval` through the production launcher. For each exact command it requires a Boss PreToolUse event and a tool result, rejects PermissionRequest events, and checks both terminal approval text and native pending interactions. A Boss policy denial is a completed safe result, not an interactive approval.

The admitted CLI floor is now 3.8.2, because that is the version on which native shell allow ordering, `timeout: 0`, stalled-guard denial, and broken-adapter denial were measured. Historical 3.8.1 file-capability evidence is unchanged. The deadline is rendered from `profile::KIRO_SHELL_GUARD_DEADLINE_SECS` into the adapter; the live test reads that rendered assignment to derive its stall duration and timing bound. The hermetic detached-descendant test additionally verifies that a child which calls `setsid` and retains the output pipes cannot prevent the hook from returning exit 2 after the deadline and bounded drain.

The expanded `shell_approval_test` passed on 2026-12-11 with CLI 3.8.2 in 106.5 seconds: all eight exact parser probes reached Boss and completed without native approval, the quoted search executed, the malformed command returned without prompting, bare publication was denied, the stalled guard denied after 33.4 seconds with no shell side effect, and the broken adapter blocked. The test never answered an approval dialog.

### Explicit working-directory reads

On 2026-12-11, two isolated CLI 3.8.2 captures reproduced the `execute_bash` working-directory denial. Temporary adapter diagnostics recorded the incoming PermissionRequest before rejecting the capability mismatch; those diagnostics were removed after capture. With an explicit workspace-root `cwd`, KAS 0.66.145 requested `fs_read` on resource `.`. With an absolute subdirectory `cwd`, its resource was `tools/boss/app-macos`, relative to the session-level `cwd`. The sanitized subdirectory payload is in `engine/driver/src/kiro/testdata/cwd-permission-3.8.2.json`; only the session ID and workspace root were replaced.

The adapter now accepts this read request only when its resource resolves to the explicit working directory. Protected-path checks, restricted workspace-read rules, shell inspection, shared guards and command grants still apply. The live regression passed in 122.7 seconds after the fix: `pwd` ran at both the workspace root and subdirectory, both read requests reached Boss, no native approval appeared, and a bare publication command with explicit `cwd` remained denied. All eight parser probes and the stalled/broken-adapter checks also passed. Hermetic permission tests cover malformed or mismatched operands, protected directories and symlinks, and restricted-worker shell authorization.
