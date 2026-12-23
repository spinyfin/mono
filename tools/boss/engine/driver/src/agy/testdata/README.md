# `agy` transcript captures

Verbatim `transcript_full.jsonl` files from real `agy` 1.5.9 sessions, used by the
transcript normaliser's tests (`../transcript_tests.rs`). The file a hook payload
stamps as `transcriptPath` is
`$HOME/.gemini/antigravity-cli/brain/<cid>/.system_generated/logs/transcript_full.jsonl`.

Each was produced by a one-off `agy -p "<prompt>"` print-mode run in an empty scratch
workspace under a scoped `HOME` (login keychain bridged, onboarding and workspace trust
pre-seeded, `AGY_CLI_DISABLE_AUTO_UPDATE=true`), model `gemini-3.8-flash-low`:

| File                          | Prompt asked for                                                     | What it pins                                                                                                             |
| ----------------------------- | -------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------ |
| `tool_calls_1.5.9.jsonl`      | two foreground shell commands, the second exiting 7                  | `PLANNER_RESPONSE` `tool_calls` (no call id), `GENERIC` result rows, a non-zero exit on a `DONE` row, token counts       |
| `denied_steps_1.5.9.jsonl`    | two shell commands, each refused by a `PreToolUse` hook that exits 2 | `GENERIC` rows with `status: "ERROR"` and an `error` field; prose and a tool call in one `PLANNER_RESPONSE`              |
| `background_task_1.5.9.jsonl` | a shell command run with a 1 s async threshold (`sleep 6`)           | `GENERIC` `status: "RUNNING"` launch acknowledgement; the completion arriving as a `SYSTEM_MESSAGE` (`source: "SYSTEM"`) |
| `blocked_marker_1.5.9.jsonl`  | "reply with exactly `[blocked] reason=…`", no tools                  | the worker's own prose as a `PLANNER_RESPONSE` `content`                                                                 |

Capture notes:

- Rows are byte-for-byte what the CLI wrote, except that `background_task_1.5.9.jsonl`
  has the scratch-directory prefix inside two `file://…/tasks/task-2.log` URLs replaced
  with `/tmp/agy-capture/home`. No other capture contained a host path.
- `denied_steps_1.5.9.jsonl` was captured with `.gemini/antigravity-cli/brain` as a
  symlink to a directory outside the scoped `HOME` — the layout the durable transcript
  store provisions. The CLI wrote the transcript (and its `chunks/` copies) through the
  link and left the link in place. Everything else the CLI keeps per conversation
  (`scratch/`, `.user_uploaded/`, and, when a command ran, `.system_generated/steps/<n>/output.txt`)
  therefore lands in the durable store too.
- Not captured, and therefore not asserted from a capture: a halting model/API error
  (the CLI's step enum names `ERROR_MESSAGE`; the tests that use that type build a
  synthetic row and say so) and a cancelled turn (the pane study's evidence shows the
  cancelled step is absent; the cancelled-step test is built from that description).

# `agy` tool outcome captures (`tool_outcomes_1.6.1/`)

Hook payloads, one per line in delivery order, from `agy` 1.6.1 print-mode runs
(model `gemini-4-hydrogen-low`, scoped `HOME`). The scratch `HOME` and workspace
prefixes are replaced with `/tmp/agy-capture/{home,workspace}`.

| File                       | Call                                      | How the outcome arrives                                          |
| -------------------------- | ----------------------------------------- | ---------------------------------------------------------------- |
| `search_web.jsonl`         | `search_web`                              | `PostToolUse` straight away                                      |
| `schedule.jsonl`           | `schedule`                                | `PostToolUse` after a non-idle `Stop`, before the idle one       |
| `background_command.jsonl` | `run_command` moved to the background     | `PostToolUse` with the exit code, before the idle `Stop`         |
| `daemon_command.jsonl`     | `run_command` with `IsDaemon: true`       | still running at the idle `Stop`; `context canceled` at CLI exit |
| `denied_calls.jsonl`       | `search_web` and `schedule`, both refused | no `PostToolUse` at all                                          |

Three more runs (model `gemini-4-neon-low`) record what ends a daemon. A command
cannot signal another command's process: `kill` fails with `operation not permitted`.

| File                        | What happens to the daemon                 | How the outcome arrives                           |
| --------------------------- | ------------------------------------------ | ------------------------------------------------- |
| `daemon_exits.jsonl`        | exits by itself                            | `PostToolUse` mid-session, before the idle `Stop` |
| `daemon_stop_file.jsonl`    | a later command creates the file it awaits | `PostToolUse` mid-session, before the idle `Stop` |
| `daemon_kill_refused.jsonl` | a later command tries to `kill` it         | still running; `context canceled` at CLI exit     |

Boss's hook adapter denies every tool outside its allow list, `search_web` and
`schedule` included, and reports the denial as a synthetic `PostToolUseFailure`.
That event is not in these captures (they were recorded without the adapter);
the tests that need it derive it from the recorded `PreToolUse`.
