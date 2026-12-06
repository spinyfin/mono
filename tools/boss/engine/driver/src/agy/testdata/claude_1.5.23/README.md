# Claude captures under Antigravity 1.5.23

Captured on 2026-12-04 at 17:35–17:36 UTC with the Bazel-built standalone
`agy_rules_probe` and `agy_progression_probe`. Each command used a fresh private
home and transcript directory. Binary identity, authentication, settings checks,
production authorization and the deny-all rules-probe hooks stayed enabled.
Progression commands reached local stand-ins, not the Boss engine.

`models.json` records the authenticated catalogue, binary digest, requested and
observed model IDs, process exits and the first native planner response of each
run. The default-model rules control passed first. Both Claude families passed
the rules probe at `low` with the cube rules root and at `medium` with `--scratch`.
Both passed the progression probe at `high`: the two allowed commands ran, and
the third command was attempted and refused. All six model identities matched.

Reproduction, with `EVIDENCE` a new absolute directory inside an ignored scratch
area and `FAMILY` either `sonnet` or `opus`:

```sh
bazel build --remote_download_outputs=toplevel //tools/boss/engine/driver:agy_rules_probe //tools/boss/engine/driver:agy_progression_probe
bazel-bin/tools/boss/engine/driver/agy_rules_probe "$EVIDENCE" --model "claude-$FAMILY-5-5-low"
bazel-bin/tools/boss/engine/driver/agy_rules_probe "$EVIDENCE" --model "claude-$FAMILY-5-5-medium" --scratch
bazel-bin/tools/boss/engine/driver/agy_progression_probe "$EVIDENCE" --model "claude-$FAMILY-5-5-high"
```

Use a different directory for each invocation. These are diagnostic binaries,
not test binaries; hermetic fixture replays run only through `bazel test`.

The two `*-transcript.jsonl` files are the complete, unchanged native progression
transcripts. The two `*-hooks.jsonl` files retain every native hook event from
those runs, with the private evidence root replaced by `/tmp/agy-claude-capture`.
Three synthetic authorization-probe payloads before SessionStart are excluded;
they are not vendor events. Conversation IDs, commands, timestamps, token counts,
model IDs and error strings are preserved. No credentials are included.

These captures exercise repeated `run_command` calls with `CommandLine`, native
planner usage, a refused tool step, and a parent `fullyIdle: true` Stop with
`NO_TOOL_CALL`. They require no new adapter spellings or transcript dialect.
The refusal is a tool error, not a halting provider error or a quota signal.
Fresh input, cache reads and output are reported separately; cache writes and
active duration are absent and remain unknown in the replay tests.

`launch.golden` is a generated-command expectation using synthetic paths and
model/rung placeholders, not a recording of an interactive session. It pins the
production bracketed-paste launcher and matching effort flag for every captured
ID; a contradictory flag must be omitted.

The captures establish only these observed paths. They do not establish
interactive prompt delivery, interrupted/background/child Stop parity, provider
quota/throttle/overload wording, or quota-consumption independence. No provider
error was induced by exhausting the account. The broader admission ledger in
`docs/investigations/agy-claude-model-qualification.md` still governs dispatch
qualification. `agy-3p` is a registered traffic share at 0%; allocated work stays off until the share is funded.
