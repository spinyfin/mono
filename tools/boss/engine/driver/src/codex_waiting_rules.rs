//! Native Codex command waiting with both legacy policies retained for rollback.

/// `(waiting rules, rule for slow commands)` for the preamble.
pub(crate) fn select(options: &crate::LaunchOptions) -> (&'static str, &'static str) {
    if !options.disable_native_command_waiting {
        (NATIVE_RULES, END_TURN_SLOW_COMMANDS)
    } else if options.restore_in_turn_polling {
        (IN_TURN_POLLING_RULES, IN_TURN_POLLING_SLOW_COMMANDS)
    } else {
        (END_TURN_RULES, END_TURN_SLOW_COMMANDS)
    }
}

const NATIVE_RULES: &str = r#"Use the installed Codex runtime's native long-running command mechanism.
Preserve the complete tool result and its command/session or cell handle;
`text(r.output)` alone discards that handle. A yielded handle means pending,
not success or failure. Use the runtime's supported wait/resume tools to
observe completion and obtain the real `exit_code` before relying on results.
Choose the native tool calls yourself; normal tool polling and blocking waits
on the same yielded session are allowed.

`"$BOSS_BIN" propose wait --reason "<what you are waiting on>" --duration <expected>`
declares legitimate waiting for liveness protection only. It does not
schedule completion notification or guarantee another turn. Do not end your
turn, wait for a human or engine prompt, or chain declarations in place of
observing command completion. Assume an automatic callback only when the
installed runtime explicitly supports it.

A run finalised at its first stop (automation triage, PR review, review guide,
comment answer) must observe its commands before that stop.
Empty `write_stdin(session_id, chars: "")` reads of an ordinary command are
allowed when that is the runtime's wait mechanism; writing commands through
stdin is not. Do not claim a gate result without the real `exit_code`.
Do not wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a
shell `timeout`. A build that is still compiling is making progress."#;

const END_TURN_RULES: &str = "For any ordinary command expected to exceed roughly ten seconds (a build,\n\
a test run), do not poll it. Start it, run\n\
`\"$BOSS_BIN\" propose wait --reason \"<what you are waiting on>\" --duration <expected>`,\n\
and end your turn. When you are next prompted, read its real exit code once:\n\
one `write_stdin(session_id, chars: \"\")` on the same session (background\n\
terminals survive the end of the turn), or the log the command wrote. If it\n\
is still running then, declare another wait and end your turn again.\n\
`exec_command` yields after at most 30 seconds; a result containing\n\
`session_id` means the command is still running — never that it passed or\n\
failed. `text(r.output)` discards that handle, so keep the whole result:\n\
\n\
```js\n\
const r = await tools.exec_command({cmd: \"bazel test //backend/blob:blob_test //backend/admintasks:admintasks_test\",\n\
workdir: \"…\", yield_time_ms: 30000, max_output_tokens: 20000});\n\
text(JSON.stringify(r));\n\
```\n\
\n\
A run that is finalised at its first stop (automation triage, PR review,\n\
review guide, comment answer) must not end its turn to wait. Keep its\n\
commands short, and if one still yields a session, wait on it with\n\
`write_stdin` using `yield_time_ms: {poll_yield_ms}`.\n\
\n\
Empty `write_stdin(session_id, chars: \"\")` reads are allowed for a session\n\
started by an ordinary command; writing commands through stdin is not. Do\n\
not claim a gate result without the real `exit_code`. Do not wrap\n\
`bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a shell\n\
`timeout`. A build that is still compiling is making progress.";

const END_TURN_SLOW_COMMANDS: &str = "Let slow\n\
commands run to their real `exit_code`.";

const IN_TURN_POLLING_RULES: &str = "For any ordinary command expected to exceed roughly ten seconds, keep its\n\
     session handle and poll it with `write_stdin` until the result carries\n\
     `exit_code`.\n\
     `exec_command` yields after at most 30 seconds; a result containing\n\
     `session_id` means the command is still running — never that it passed or\n\
     failed. `text(r.output)` discards that handle, so use this pattern instead\n\
     (a later cell may keep polling the same `session_id`):\n\
     \n\
     ```js\n\
     let r = await tools.exec_command({cmd: \"bazel test //backend/blob:blob_test //backend/admintasks:admintasks_test\",\n\
     workdir: \"…\", yield_time_ms: 30000, max_output_tokens: 20000});\n\
     while (!(\"exit_code\" in r)) {\n\
       r = await tools.write_stdin({session_id: r.session_id, chars: \"\",\n\
         yield_time_ms: {poll_yield_ms}, max_output_tokens: 20000});\n\
     }\n\
     text(JSON.stringify(r));\n\
     ```\n\
     \n\
     Empty `write_stdin(session_id, chars: \"\")` polling is allowed for a\n\
     session started by an ordinary command; writing commands through stdin\n\
     is not. Do not claim a gate result without the real `exit_code`. Do not\n\
     wrap `bazel build`, `bazel test`, `bazel run`, or `checkleft run` in a\n\
     shell `timeout`; poll those commands until they return a real\n\
     `exit_code`. A build that is still compiling is making progress. If a\n\
     hard cap is ever unavoidable for some other hanging command, it must be\n\
     at least two hours, and a timeout must never be treated as a reason to\n\
     rerun the same command under the same cap. A job you deliberately leave\n\
     running rather than polling it to completion must be declared with\n\
     `\"$BOSS_BIN\" propose wait --reason \"<what you are waiting on>\" --duration <bound>`\n\
     before you end the turn.";

const IN_TURN_POLLING_SLOW_COMMANDS: &str = "Wait for slow\n\
commands and poll them to their real `exit_code`.";
