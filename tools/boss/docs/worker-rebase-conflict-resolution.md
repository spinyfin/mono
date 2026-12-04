# Deterministic conflict resolution on a worker's own rebase

The engine runs deterministic conflict resolvers (`tools/boss/engine/deterministic-resolvers/`) when it notices a PR conflicts with its base. A worker hits the same conflicts earlier, when it rebases its own change before pushing. This document covers that second path: what runs, when, what it guarantees, and where the result is recorded.

## What runs

`boss engine conflicts resolve-rebase --destination <revset>` applies the same resolver registry the engine uses to the conflicted commits between `<revset>` and the working copy:

- `MODULE.bazel.lock`, `Cargo.lock` and the other package-manager lockfiles are regenerated with their own tool, starting from the destination's copy. They are never merged.
- Rust files where both sides inserted whole items or imports at the same spot keep both insertions.

It fetches configured recipes and keep-both rules through the authorized engine API and adds them to the built-in registry. Workers do not read Boss state files. If rules cannot be fetched or validated, the command prints a warning and uses the built-ins.

## When it runs

- `cube workspace local-rebase` runs it by itself when the rebase leaves conflicts and the command is running inside a Boss worker session (`BOSS_RUN_ID` and `BOSS_BIN` are set). This is the command every pre-push and revision rebase uses, so no rule has to be remembered for the common case. Its JSON output gains a `mechanical_resolution` field, and `commits` reflects what is left afterwards.
- A worker runs it directly after any other rebase that reported conflicts: a raw `jj rebase`, or `cube workspace rebase` reporting `REBASED_WITH_CONFLICTS`.
- Outside a worker session `cube workspace local-rebase` is unchanged. The engine's own `cube workspace rebase` calls carry no `BOSS_RUN_ID` and never reach this path; the engine applies the resolvers itself.

cube does not link the resolvers. It runs the session's `boss`, which keeps one implementation of the resolvers and keeps engine crates out of cube.

## How a stack is resolved

Every commit is checked from the destination upward, including initially clean descendants that can become conflicted when an ancestor is resolved. Each conflicted commit is resolved in place, because `jj git push` refuses a branch that has a conflicted commit anywhere in it. The command lets jj rebase the descendants and scans the entire branch for remaining conflicts before reporting success. A lockfile changed by two commits of the branch is regenerated once in each. The working copy ends on the commit it started on.

All paths are relative to the workspace root, including when invoked from a subdirectory. Change lookups are scoped to the branch ancestry so a divergent variant in another workspace cannot interfere with resolution or rollback.

## Outcomes

| Result                         | What happens                                                                                                              |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------- |
| Every conflicted file resolves | Status `resolved`. No commit is conflicted; the worker has nothing to resolve.                                            |
| Some files have no resolver    | Status `conflicts`. The resolved files stay resolved; the rest are listed under `remaining` and left as jj recorded them. |
| A resolver declines a file     | Same as no resolver: the file stays conflicted, with the resolver's reason.                                               |
| A resolver's command fails     | Non-zero exit. Every commit touched in the run gets its pre-resolution tree back.                                         |
| A resolution removes a file    | Non-zero exit, rolled back the same way (deletion tripwire).                                                              |

A lockfile whose manifest (`MODULE.bazel`, `Cargo.toml`) is itself conflicted is declined, not regenerated. The worker resolves the manifest and runs the command again.

Two rules hold in every case:

- Only files a resolver reported resolved differ from the rebase's result. A resolver that touched a file and then declined has its change undone.
- Nothing is rolled back through the jj operation log. Workspaces share one operation log, so `jj undo` or `jj op restore` would revert other workspaces' work. The rollback restores trees by commit id.

The engine's deletion tripwire compares a pushed head with both merge parents through GitHub. An unpushed rebase has nothing to compare there, so this path checks the same thing locally: the rebased commit already holds every file either parent contributed, and a resolution that removes one is refused.

## Where it is recorded

When every conflict resolves mechanically, resolved files are recorded as one `conflict_resolutions` row per run, the same table the engine path writes:

- `event_source = producer_rebase`, `status = succeeded`
- `resolved_by_rung = 0`, the deterministic rung
- a `deterministic` / `retired` ladder decision whose reason names the resolver for each file, counted in `conflict_ladder.deterministic.retired`

`boss engine conflicts list` and `boss engine conflicts show <id>` show these rows next to the engine's own rung-0 resolutions. Mixed results are not recorded as deterministic retirements. After resolving the remaining files by hand, the worker records all conflicted paths, including the mechanical subset printed by the command, in a single `boss engine conflicts record-producer` call as rung 3. Recording is telemetry: if the engine cannot be reached the resolution stands and the command says it was not recorded.
