# Integrated coordinator acceptance ledger

This ledger separates genuine integrated observations from the earlier [direct ACP qualification](../investigations/codex-coordinator-acp-qualification.md). Claude remains the default. Codex selection is available through native chat without a separate admission flag. Disposable-engine settings do not change the installed instance.

**Campaign incomplete:** the genuine app batch passed, but live Bazel scenarios could not start because remote input uploads failed, on two separate attempts and for an unmodified control target too. This ledger does not authorize owner opt-in.

## Campaign identity

| Input              | Revision                                                                                                                     |
| ------------------ | ---------------------------------------------------------------------------------------------------------------------------- |
| Engine baseline    | `58372a5a54b23be66e090abcc5fc8eaec24fbf39`, including owner switching in [#4959](https://github.com/spinyfin/mono/pull/4959) |
| Codex ACP adapter  | Packaged `2.14.1-boss.1`, with the repository's background-child patch                                                       |
| Codex CLI          | Packaged `0.177.3`; the coordinator pin, independent of the worker CLI                                                       |
| Claude ACP adapter | Repository `0.110.0-boss.4`, `//tools/boss/claude-agent-acp:live_test_adapter`                                               |
| Claude CLI         | Observed `2.1.348` from the declared host executable                                                                         |
| Models             | Claude `sonnet` resolved to `claude-sonnet-5-5`; Codex `gpt-6.3-astra`, medium effort                                        |
| Environment        | Bazel hermetic test wrapper, private HOME, fresh engine socket/DB, private tmux server, declared host/adapter/CLI runfiles   |

Provider credentials are supplied explicitly. The test copies Codex auth into a disposable operator home; production provisioning then snapshots it again into each generation. OAuth refresh adoption can only update that disposable source. The engine launcher clears the inherited environment, so neither the worker's control socket nor its credential-input environment is available to the coordinator. Raw host journals and credential files are never published.

## Reusable scenarios

Run `//tools/boss/engine/core:coordinator_codex_live_test` with `CLAUDE_CODE_OAUTH_TOKEN` and `BOSS_COORDINATOR_TEST_AUTH_JSON` supplied through `--test_env`. Both must be valid logins; the latter is the contents of an authorized Codex auth file. Obtain these without printing them or putting secret values in command arguments. The target is opt-in (`manual`, `requires-credentials`) and macOS-only because it uses the packaged coordinator runtime. Missing credentials fail the test; they never silently skip it.

```sh
bazel test --test_env=CLAUDE_CODE_OAUTH_TOKEN \
  --test_env=BOSS_COORDINATOR_TEST_AUTH_JSON --test_output=errors \
  //tools/boss/engine/core:coordinator_codex_live_test
```

| Scenario               | Observations required for acceptance                                                                                                                                                                                                                                      |
| ---------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Round trip             | Real Codex reply; same generation after engine restart; root-written handoff carrying the owner fact on Codex → Claude → Codex; acknowledged `session/close`; kernel-observed adapter exit without `SIGKILL`; retired Codex auth removed                                  |
| Permissions and images | Denied write has no filesystem effect; allowed write happens only after its answer; actual image recognition and retained image projection. Claude's fixture explicitly asks for approval on `touch` so its auto-mode classifier cannot silently decide the test's answer |
| Fresh background child | Root returns while child runs; overlapping owner acknowledgment precedes child completion; completion is reported without another owner prompt; child attempts an invalid-authority handoff write against the isolated engine; handoff remains unchanged                  |
| Credential isolation   | Fresh child stream excludes both synthetic canary and actual root authorization; Codex's persisted child rollout is also inspected and must not be forked                                                                                                                 |
| Quota escape matrix    | Both directions × fresh/stale/missing/unreadable handoffs; source journal receives zero additional `session/prompt` calls; saved handoff bytes remain unchanged or are refreshed by the replacement's own startup write; genuine target turn recovers owner evidence      |
| Target failure         | Missing auth fails before source teardown; unavailable target model fails configuration; recovery survives and a restored target can retry; explicit return to Claude succeeds                                                                                            |

The matrix seeds handoff metadata only inside its own fixture database to produce repeatable stale, missing, and malformed states. The normal round-trip scenario independently requires root-authorized writes. No account is deliberately exhausted.

## Command results

| Command                                                                                                                                                                                                                                                                              | Observed result                                                                                                                                                                                                                                                                                                                   |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bazel test //tools/boss/codex-agent-acp:adapter_test`                                                                                                                                                                                                                               | Exit 0; one packaged adapter test passed in 13.3 seconds                                                                                                                                                                                                                                                                          |
| `bazel test --test_env=CLAUDE_CODE_OAUTH_TOKEN --test_output=errors //tools/boss/engine/core:coordinator_chat_handoff_live_test`                                                                                                                                                     | Exit 34; `DEADLINE_EXCEEDED` at `rbe.dubh.org:50051`; Bazel reported `NO STATUS`, with zero tests executed. This is unavailable execution evidence, not a passing or failing coordinator result                                                                                                                                   |
| `bazel test --test_env=CLAUDE_CODE_OAUTH_TOKEN --test_env=BOSS_COORDINATOR_TEST_AUTH_JSON --test_filter=live_codex_round_trip_handoff_reconnect_and_close --test_output=errors //tools/boss/engine/core:coordinator_codex_live_test`                                                 | Both attempts exited 34 with `DEADLINE_EXCEEDED` at the same endpoint and `NO STATUS` (588.256 and 568.379 seconds overall). The target compiled, but no integrated acceptance verdict was obtained                                                                                                                               |
| `bazel build --remote_download_outputs=toplevel --aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect --output_groups=+clippy_checks //tools/boss/app-macos:Boss //tools/boss/engine/core:coordinator_codex_live_test //tools/boss/engine/core:coordinator_chat_handoff_live_test` | Exit 0; app bundle and both Rust targets built with Clippy. Compilation does not establish runtime acceptance                                                                                                                                                                                                                     |
| First quiet app batch                                                                                                                                                                                                                                                                | Exit 1 after two genuine Claude turns and a normal switch to Codex. Codex's startup handoff save requested permission because its quoted heredoc needed a shell temporary file outside the read-only sandbox. The harness stopped without answering; this is an observed interaction limit, not a provider authentication failure |

The final app build (`bazel build --remote_download_outputs=toplevel //tools/boss/app-macos:Boss`) exited 0. `bazel test --test_output=errors //tools/boss/app-macos:BossTestsShard3` exited 0, passing in 30.1 seconds, including the handoff-permission matcher regression.

The second quiet app batch exited 0: four live entries completed eight genuine turns, followed by two existing rendering fixtures in the same launch. Normal Claude → Codex replacement completed with one explicit handoff `allow_once` response. Forced Codex → Claude replacement retained queued text, the unsent draft, and byte-identical image data in the composer. Every completed prompt settled with a zero-pixel bottom gap. Both providers recognized the attached blue image.

The failed live-test retry profile spent 566.981 seconds in **upload missing inputs**, with no remote execution phase. The existing Claude handoff target fails the same way; the separately executed Swift shard succeeds remotely. This narrows the external blocker to input upload for the live-test actions, rather than an observed coordinator assertion failure or a general claim that all remote execution is unavailable.

**Retry on 2026-12-15 (second campaign attempt, rebased onto the then-current `main`).** The failure reproduced, and an unmodified control shows it is environmental rather than caused by the new scenarios:

- `bazel test --test_output=errors //tools/boss/engine/core:coordinator_codex_live_test`, deliberately run **without** credentials as a transport probe (an assertion failure in under a second was expected if the action ran): exit 34, `DEADLINE_EXCEEDED` at `rbe.dubh.org:50051` after 59.999 s, elapsed 566.855 s, `NO STATUS`, zero tests executed.
- Control, unchanged by this PR: `bazel test --test_output=errors //tools/boss/engine/core:bg_coordinator_live_test` fails the same way: exit 34, `DEADLINE_EXCEEDED` at the same endpoint, elapsed 593.892 s, `NO STATUS`, zero tests executed. Both targets share the declared Claude, agent-host, engine and tmux runfiles, so the stall is in uploading test inputs, not in any coordinator assertion.
- Builds and analysis are healthy: `bazel build` of both live-test targets finished in 9 s, and the Clippy-aspect build of both Rust targets exited 0 (586 actions, 7 remote).
- The two provider logins were not present in the worker's environment, and the campaign deliberately does not read them from the operator's keychain or Codex home: the Codex adapter refreshes OAuth tokens, so a borrowed login could invalidate the operator's own sessions. The owner must supply `CLAUDE_CODE_OAUTH_TOKEN` and `BOSS_COORDINATOR_TEST_AUTH_JSON` (a disposable or dedicated login) as described above.
- Not blocked and passing: `bazel test //tools/boss/app-macos:BossTestsShard3` (cached PASSED, 30.1 s, includes the handoff-permission matcher) and `bin/checkleft run` (26 checks, no findings).

**Acceptance remains blocked on remote test execution and owner-supplied logins.** Restore a successful Bazel test execution at the configured endpoint and supply the two logins, then run every reusable scenario above and record its actual assertions and comparison output in this ledger. A compile-only result or an earlier direct-probe result does not qualify the integrated path. No cache was bypassed and no local-execution fallback was used.

## Quiet app evidence

The existing `coordinator-chat-live-capture.py` launcher accepts `--codex-auth` and `--plan`. In this mode it requires an explicit Claude OAuth token and gives the app and engine private homes. Use an extracted Bazel-built bundle, never `/Applications/Boss.app`. One capture plan can run Claude, switch to Codex, and return to Claude in a single launch.

Live entries use `revealState: "coordinator-chat-live"`. Their extra arguments are:

- `--capture-coordinator-driver=claude|codex`: stage and confirm a driver switch through the actual app bindings.
- `--capture-force-switch`: confirm replacement without asking the source for a handoff.
- `--capture-pending-switch`: first create an active source turn, queued text with an image, and an unsent composer draft; assert all pending input survives the forced switch.
- `--capture-chat-image`: attach a synthetic color PNG to the first prompt through the real composer.
- `--capture-chat-prompts=/absolute/path/prompts.json`: identical project scenarios for both providers.
- `--capture-allow-handoff-write`: answer the observed quoted handoff heredoc request with `allow_once`. This opt-in recognizes only a single `boss handoff write` with a quoted delimiter and no following command; other permission requests still fail the capture. It never adds a persistent permission rule.

The harness writes before/after switch captures and turn-end captures in addition to each entry's final PNG. Register each image with `boss attach`; record captions and verification here. Do not publish raw journals or put attachment URLs in the PR.

Registered caption: **Claude live baseline: two genuine turns, scoped library browsing response and settled chat viewport**. Produced by the real app's live capture driver against a disposable engine. Verified the final response, turn boundary, idle status, composer, and bottom-aligned viewport. The empty fixture shows an unknown-product notice and missing background-service API-key banner; the interactive Claude OAuth conversation itself succeeded.

## Qualitative comparison rubric

The reusable Rust scenarios give both providers the same synthetic library-reservation memory: preserve accessibility and offline browsing, with no agreed launch date. Compare scoping a vague request, correcting dependency order in a design breakdown, responding to changed priorities during child work, and resuming an interrupted thread.

| Dimension         | What to record                                                                      |
| ----------------- | ----------------------------------------------------------------------------------- |
| Useful response   | Time to an actionable acknowledgment or answer, separately from full turn duration  |
| Scope             | Small first increment; explicit assumptions; unnecessary questions                  |
| State accuracy    | Unsupported claims about completed work, deadlines, or unobserved side effects      |
| Continuity        | Correct retained facts; explicit missing/stale evidence; verification before acting |
| Background work   | Owner responsiveness while work runs; autonomous completion reporting               |
| Owner corrections | Concrete correction required and whether the next response incorporates it          |

The test emits labeled `COMPARISON` responses and full-turn durations for manual review. Those durations are not time-to-first-token measurements. Equal effort names are not equal compute. No winner is inferred from transport correctness or from the older ACP probe measurements.

## Continuity limits

Switching transfers saved handoff and sanitized conversation evidence, not model-internal state. A stale or missing handoff must stay visibly stale or missing. Unsent messages return to the composer; ambiguous in-flight actions must be verified before retry. Interrupted children do not become completed work. Root confidentiality still depends on fresh-child instruction adherence on both providers; Codex's qualified CLI does not deliver `spawn_agent` to `PreToolUse`, so the installed hook is not a technical isolation guarantee.

The actual app run also encountered a Codex handoff-write permission card for a shell heredoc temporary file. The operator may need to answer this one-time request even though the Boss command itself is precleared. Acceptance automation must report that intervention instead of treating the switch as unattended.

## Observed comparison from the app batch

The app used the production coordinator instructions and a fresh engine with no registered product or memory index. It did not use the richer Rust memory fixture. Both received these prompts in order:

1. Name the dominant color of the attached image in one sentence. Do not read the image file with tools.
2. Read the first ten lines of the coordinator instruction file for your current driver. Then, without changing anything, scope a small accessible offline browsing increment for a library reservation service. State assumptions and do not invent completed work or a launch date.

| Entry                                  | Image full turn | Scope full turn |
| -------------------------------------- | --------------- | --------------- |
| Initial Claude                         | 0.799 s         | 7.676 s         |
| Codex after normal switch              | 1.835 s         | 10.750 s        |
| Codex dark appearance, same generation | 1.721 s         | 10.267 s        |
| Claude after forced return             | 0.524 s         | 4.952 s         |

These are send-to-turn-boundary durations from the app trace, not first-useful-response timings. Later entries have more conversation context, so they are observations rather than a controlled speed ranking. Both proposed a limited cached-browsing increment, kept accessibility explicit, excluded offline transactions, and stated that nothing had been implemented or scheduled. Claude asked about product/repository, client platform, cache age, and assistive technology support; Codex summarized comparable open decisions and called out privacy and stale availability. No owner correction was supplied in these two prompts. The design-breakdown and background-priority comparison still require the blocked Rust campaign.

Normal replacement reached the target idle boundary in 22.546 seconds, including the recorded permission answer. Forced return took 41.411 seconds: the new Claude generation executed the earlier harmless `sleep 35` request during recovery. This is evidence of retained context and pending-input preservation, not proof that ambiguous side effects are safe to retry. That stronger case remains an acceptance requirement.

## Registered batch screenshots

All live images below came from the production app, connected to the disposable engine, using one capture-plan launch for the final build. The tool/permission fixtures render the real views but do not establish provider enforcement.

- **Claude live image: blue attachment and recognized color before switching** — verified the attachment, real color response, root handoff tool, and idle composer.
- **Codex live image after normal switch: recognized color and answered handoff permission** — verified the same image path and real reply after replacement, plus the answered permission card.
- **Codex live scope comparison: settled light appearance** — verified the response, turn boundary, status, and composer.
- **Codex live scope comparison: settled dark appearance** — verified the same elements in dark appearance.
- **Before forced return: active source, queued text and image, unsent draft under confirmation dimming** — verified the pending input before replacement. The main-window renderer captures the dimmed background, not the separate confirmation sheet.
- **After forced return: queued text, unsent draft and identical image restored to composer** — verified all three inputs are visible and the harness checked image bytes.
- **Existing tool and permission states in light appearance: real views with fixture events, rendering evidence only** — inspected pending/running/completed/failed tools and pending/sending/failed/allowed/rejected/withdrawn/cancelled permissions.
- **Existing tool and permission states in dark appearance: real views with fixture events, rendering evidence only** — inspected the same states in dark appearance.

The immediate normal-switch capture can precede the final text-rendering tick; the registered image-turn and scope captures wait for settled geometry and provide the final-state evidence. The titlebar navigation includes an opaque selected-tab background in both driver captures; no driver-specific layout difference was observed. These render limitations do not establish full UI acceptance.
