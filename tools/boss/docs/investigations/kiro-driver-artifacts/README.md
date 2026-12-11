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

Thus Kiro's shell evaluator can turn an allow into a human-required ask after the PermissionRequest hook has allowed the call. The test's `echo parse-error-probe )` scenario takes the parse-failed branch: under the previous native `ask` profile it reaches the interactive approval prompt after PermissionRequest allows, while the quoted `rg` search alone could succeed under that profile and did not reproduce the incident. Under the current profile the command reaches `boss-PreToolUse-shell`, completes as a shell syntax error (or is denied), and produces neither `requires approval` text nor a `tool_approval` pending interaction.

### `timeout: 0` and the adapter-owned deadline

The rendered shell hook object sets `timeout: 0`; the Rust validator and the standalone integrity verifier both require zero for this hook. The live stall case replaces a shared policy guard with a script that records its start, sleeps 45 seconds, then records completion. The shell command would create a marker file if it ran. With Kiro CLI 3.8.2 the guard started, the adapter killed the supervised process group at its 30-second deadline (33.3–33.7 seconds end-to-end across the 2026-12-11 runs), neither the completion marker nor the shell-command marker appeared, and no approval prompt or pending interaction occurred. A zero timeout therefore does not let Kiro execute the command while the hook is stalled, and the adapter—not Kiro's hook timer—is what bounds the guard chain. `timeout: 0` must not be replaced with a positive value: a Kiro-enforced timeout is informational for a natively allowed tool, so the outer timer cannot be the enforcement boundary.

Each private capture has `launch.json`, `controller.json`, `terminal.raw` and `terminal.txt`; its profile contains native session records and hook stdin. `terminal.raw` retains terminal control sequences; `terminal.txt` removes ANSI sequences but retains redraws, so it is not a reconstructed screen grid. The projection includes selected observed terminal lines, controller times in seconds relative to each launch, and native UTC timestamps. It preserves native file order; timestamps need not be sorted. Identity aliases are scoped to a case and remain consistent across lifecycle resume. The hook-stdin projection lists field names to demonstrate the absence of a turn ID without disclosing full payloads.

Do not publish the raw captures: they can include account identity, system context and reasoning. The projection exports only selected event fields, public fixture markers and UI lines; it aliases session/turn/tool IDs and fixture paths. Raw capture SHA-256 values identify the private source files but do not make them publicly available. Earlier headless projections remain embedded in the investigation reports rather than duplicated here; the exact numeric accounting table is the source for the interval calculation.

The published lifecycle capture was completed at 17:26 UTC; the final timeout and missing-executable captures were completed at 17:30 and 17:31 UTC on 2026-12-03. Preliminary apparatus failures are described in the report and are excluded from the final counts. Controller actions and actual terminal text are preserved together with native results.
