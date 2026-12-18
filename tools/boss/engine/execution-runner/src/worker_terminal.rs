//! Shared completion teaching. Selection is internal until the engine's
//! consumption and terminal-acceptance policy can be activated together.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WorkerTerminalProtocol {
    #[default]
    Legacy,
    Normal,
}

impl WorkerTerminalProtocol {
    /// Identical in full/slim briefs and written Standard worker rules.
    pub fn directive(self, boss: &str) -> String {
        if self == Self::Legacy {
            return String::new();
        }
        format!(
            r#"
## Worker completion protocol

Finish the work and required validation. Publish your commits with `"$CUBE_BIN" pr create` or `"$CUBE_BIN" pr update`, then complete any required post-push validation. Verify that the published PR head matches the commit you intended to ship: `"$CUBE_BIN" pr update` prints the GitHub-confirmed head itself, and after `"$CUBE_BIN" pr create` you check it with `gh pr view <PR URL> --json headRefOid -R owner/repo`.

Only after publishing and verifying that head, submit:

```
{boss} propose pr-created --url <PR URL>
```

Observe acceptance before continuing. A revision must publish its changes with `cube pr update` and verify the new head before reporting the PR; an inherited or already-bound PR is not evidence of publication in this run.

Finish all remaining artifacts and required proposal submissions, then make this your last tool call:

```
{boss} propose done --outcome delivered --summary "<what changed and how it was verified>"
```

For a no-PR outcome, submit only `propose done --outcome no-changes-needed|blocked --summary "<evidence or blocker>"`; do not submit `pr-created`. Use `waiting-prerequisites` only for recorded, unsettled prerequisite edges. A final response, PR URL artifact, or printed URL is not a completion channel.

Every proposal command must run to completion. Inspect its exit code AND printed result; a session or cell handle means it is still running. Keep polling that handle until it exits. Correct recoverable refusals and retry; never declare delivery after a refused PR proposal. If a refusal cannot be resolved, declare `done --outcome blocked` with the failed command and error. An accepted terminal declaration may end the run before its response arrives; if the command remains running, keep observing it. Do not start more work after acceptance.
"#
        )
    }
}
