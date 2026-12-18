# Deterministic conflict resolution on a worker's own rebase

The engine runs deterministic conflict resolvers (`tools/boss/engine/deterministic-resolvers/`) when it notices a PR conflicts with its base. A worker hits the same conflicts earlier, when it rebases its own change before pushing. This document covers that second path: what runs, when, what it guarantees, and where the result is recorded.

## What runs

`boss engine conflicts resolve-rebase --destination <revset>` applies the same resolver registry the engine uses to the conflicted commits between `<revset>` and the working copy:

- `MODULE.bazel.lock`, `Cargo.lock` and the other package-manager lockfiles are regenerated with their own tool, starting from the destination's copy. They are never merged.
- Rust files where both sides inserted whole items or imports at the same spot keep both insertions.

It fetches configured recipes and keep-both rules through the authorized engine API and adds them to the built-in registry. Workers do not read Boss state files. If rules cannot be fetched or validated, the command prints a warning and uses the built-ins with automatic divergence repair disabled. An unavailable live kill switch never enables history rewriting.

## When it runs

- `cube workspace local-rebase` runs it by itself when the rebase leaves conflicts and the command is running inside a Boss worker session (`BOSS_RUN_ID` and `BOSS_BIN` are set). This is the command every pre-push and revision rebase uses, so no rule has to be remembered for the common case. Its JSON output gains a `mechanical_resolution` field, and `commits` reflects what is left afterwards.
- A worker runs it directly after any other rebase that reported conflicts: a raw `jj rebase`, or `cube workspace rebase` reporting `REBASED_WITH_CONFLICTS`.
- Outside a worker session `cube workspace local-rebase` is unchanged. The engine's own `cube workspace rebase` calls carry no `BOSS_RUN_ID` and never reach this path; the engine applies the resolvers itself.

cube does not link the resolvers. It runs the session's `boss`, which keeps one implementation of the resolvers and keeps engine crates out of cube.

### Cube clean-rebase integration gap

Post-merge review of [PR #5187](https://github.com/spinyfin/mono/pull/5187) identified a separate Cube integration gap: `tools/cube/src/app/workspace_local_rebase.rs` invokes Boss only when a commit has file conflicts. A clean rebase can still leave differing copies of one change in the branch ancestry, especially on jj 0.26. Boss-side repair alone does not cover that invocation path.

The Cube follow-up must invoke the Boss resolver whenever it is available in a Boss session, or detect divergent branch ancestry independently of file conflicts. It must honor the live repair switch and refuse success while same-change copies remain in the ancestry. Real-jj integration tests on 0.26 and 0.46 must start with differing divergent copies that rebase without file conflicts, exercise `cube workspace local-rebase`, and verify both patches survive with distinct change identities. This integration belongs to Cube's owning scope and remains outstanding; the recorded deferred-scope proposal is a candidate for reviewer triage, not an implemented fix.

## How a stack is resolved

Every commit is checked from the destination upward, including initially clean descendants that can become conflicted when an ancestor is resolved. Each conflicted commit is resolved in place, because `jj git push` refuses a branch that has a conflicted commit anywhere in it. The command lets jj rebase the descendants and scans the entire branch for remaining conflicts before reporting success. A lockfile changed by two commits of the branch is regenerated once in each. The working copy ends on the commit it started on.

All paths are relative to the workspace root, including when invoked from a subdirectory. Change lookups are scoped to the branch ancestry so a divergent variant in another workspace cannot interfere with resolution or rollback.

## A divergent change on the branch

A change is divergent when two visible commits carry its change id. The walk addresses commits by change id, so before this repair it refused such a branch outright ("change … is divergent"). The usual source was a cut-off run whose amendment of an already-pushed commit was restaged on top of that pushed commit by run recovery; recovery now restages it under a fresh change id instead (see [execution recovery pointers](execution-recovery-pointers.md)), but a branch left in that state by an older engine still reaches this command.

Before the walk, the command repairs each divergent change among the commits it is about to resolve (`<destination>..@`), considering only copies in the branch's own ancestry:

- One copy is kept: the one already pushed (in a remote bookmark's or the destination's history), otherwise the lowest.
- When another copy sits on top of the kept one and its patch is identical (an empty `jj interdiff`) **and its tree equals its single parent's tree**, it is abandoned and its children move to its parent. Removing it therefore preserves the tree. An intervening revert can make an identical patch necessary again; that reapplication is retained under a fresh change id.
- Otherwise the other copy keeps its parents, tree and description under a fresh change id: `jj metaedit --update-change-id` on jj 0.33 and later, or on older jj a new commit with the same parents and tree whose children, bookmarks and working copy are moved over before the original is abandoned. Both patches survive.

Each repair is listed under `repaired_divergence` in the JSON report and printed in the human report. A failed resolution after a repair keeps the repair and names it in the failure reason; the trees are rolled back, the change identity is not. A repair that itself fails partway is reported as having changed the workspace: the failure lists the repairs that completed and the change it stopped on. When an identical copy is abandoned and its description differed, the record quotes the discarded description.

The repair is behind the engine feature flag `conflict_divergence_repair` (default on), which the engine returns with the resolver rules. Turned off, the command refuses a divergent branch as before, without touching it.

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
