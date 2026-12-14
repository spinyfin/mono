# Run process teardown

What the engine and cube do about processes a worker run leaves behind, why the mechanism is working-directory ownership rather than process groups, and how the one deliberate exception (a workspace's Bazel server) is told apart.

## The leak

A finished run's tmux session was torn down, its pane shell's process group was signalled, its cube lease was released and the pool trim later removed the workspace directory. Four shell loops from one of the run's tool commands kept running for four days with their working directory in `.removing-<workspace>`, creating hundreds of processes per second. A second orphan from the same run was an `engine_lib_test` binary stranded in a Bazel sandbox directory. Both had re-parented to launchd.

The loops came from a tool command that backgrounded busy subshells as a CPU load generator for a test run and was meant to kill them at the end. The command was cut short before its final `kill`, and nothing else ever looked for them.

## Why process groups are not enough

Observed on a live worker (pids from one session):

| process                                                          | pgid            | controlling tty |
| ---------------------------------------------------------------- | --------------- | --------------- |
| pane shell (`zsh`, started by `tmux new-session -c <workspace>`) | 30509           | `ttys017`       |
| agent (`claude`)                                                 | 31286           | `ttys017`       |
| the agent's tool shell (`zsh -c …`)                              | 35428 (its own) | none            |
| `( sleep 30 ) &` from that tool shell                            | 35428           | none            |

The agent's tool runner spawns each tool shell detached into its own process group and session, so signalling the pane shell's group (`kill(-30509, …)`) reaches neither the agent nor any tool shell. A backgrounded subshell inherits the tool shell's group, and when the tool shell exits it re-parents to launchd. Walking down from the pane finds nothing; signalling the pane's group finds nothing. Cleanup therefore follows verified process identities rather than numeric process groups.

## Ownership

The rules live in `lib/rust/workspace_procs` and are shared by the engine and cube. A process belongs to a run when either holds:

- **Descendant**: its parent chain still reaches the run's pane shell, whatever its process group. This catches everything still attached.
- **Working directory**: its current directory is inside the run's workspace, or inside that workspace's Bazel output base. The kernel reports a process's working directory by the directory's _current_ path, so this survives re-parenting and follows a rename: a loop started in `mono-agent-549` is found inside `.removing-mono-agent-549` once cube has staged the directory for removal. Staged removal retains the original workspace identity for Bazel server discovery while the original path is unoccupied. Once the original path has been reused by a new workspace, a leftover sweep covers only the staged tree and never follows its `bazel-out` link, because that output base now belongs to the new checkout. The output base is found from the workspace's `bazel-out` symlink and from the `--output_base=` argument of a live Bazel server whose `--workspace_directory=` is the workspace; that is what reaches a test binary stranded in a Bazel sandbox.

The engine's background orphan reaper (`tools/boss/engine/core/src/orphan_reaper.rs`) adds a third directory to the working-directory rule for non-reused staged `.removing-*` workspaces, as well as a separate directory-deletion pass: the removed workspace's Claude Code scratch tree, `/tmp/claude-<uid>/<slug>/` (`/private/tmp/…` on macOS), where `<slug>` is the workspace path with every character outside `[A-Za-z0-9]` replaced by `-` (`lib/rust/workspace_procs/src/scratchpad.rs`). A session keeps its scratchpad there, and a job it backgrounds from the scratchpad never has a working directory in the workspace. Because the tree is keyed by workspace path and shared by every session ever started there, it is only swept once Cube has staged the workspace as `.removing-<id>` and `<id>` has not been re-minted. Registered free workspaces are never cwd-signalled or scratch-deleted without positive run ownership (`BOSS_RUN_ID`, birth-pinned registry record, or recorded descendant); unattributed cwd-only matches in registered free workspaces are logged without signalling. A session that sets its own temp directory is outside this rule.

The process running the sweep and its own ancestors are never candidates, so `cube workspace release` typed from a shell inside the workspace cannot kill that shell. Direct children of the sweeper’s parent are also protected as sibling helpers (for example a concurrent `jj` operation), unless they belong to an explicitly recorded pane tree. This protection does not apply when the parent is pid 1: unrelated re-parented jobs remain cleanup candidates.

Only the workspace's Bazel server is spared and reported. It is recognised by the renamed argv[0] form `bazel(<workspace>)`, or the `A-server.jar` and `--output_base=` pair, never by the executable name alone. Server action children and processes holding a controlling terminal are subject to the same ownership rules as other tools.

## Run identity

Working directory is the wrong signal for a job that was started somewhere else and then lost its parent. On 2026-11-12 a worker's tool shell started a private tmux server (`tmux -S s start-server`) from its scratchpad and ran `nohup python3 …` inside it, which launched 22 long-running sessions. The server daemonized to pid 1, nothing in that tree had a working directory in the workspace, and when the worker's pane was later found absent everything kept running for about three hours.

The engine therefore owns a process by the run identity it inherited, not by where it sits (`tools/boss/worker-processes`, added in mono#3536). Every worker process is started with `BOSS_RUN_ID=<execution id>` in its environment; cleanup reads each same-user process's environment (`KERN_PROCARGS2` on macOS, `/proc/<pid>/environ` on Linux) and signals exactly the ones carrying the run's id, wherever they run and whoever their parent now is. A tmux server a worker starts inherits the variable and passes it to every pane, so the server and its pane jobs are owned too. `nohup` and `setsid` change the signal disposition, the session and eventually the parent, none of which the rule looks at.

macOS does not return the environment of platform binaries (`/bin/sh`, `/bin/sleep`, the system shells). Three things cover them: each worker shell registers its own pid and start time with its identity as it starts; cleanup extends ownership to live children of an owned process and records them before signalling; and anything left in the workspace or its Bazel output base falls to cube's working-directory sweep above (while a removed workspace's `.removing-<id>` directory and non-reused scratch tree fall to the engine's orphan reaper). What remains unattributable is a platform binary that was re-parented before any cleanup pass saw it under an owned parent and whose working directory is outside the swept workspace, its Bazel output base, and any non-reused `.removing-<id>` tree. It is not killed: a process is never signalled on a guess.

Where the run-identity cleanup runs:

- **Lease release** (`HostOccupancy::cleanup`, behind `apply_release`): every local release that follows a worker having run, including the dead-pid and pane-death reconciles, the stale-worker reap, forced release and normal completion. It runs before preservation and before cube is called. A survivor keeps the lease and files `workspace_lease_unreleased` naming the pids; the leftover-lease sweep retries every minute.
- **Runs with no lease and background orphan/scratch sweep** (`orphan_reaper` and `reap_leaseless_run_processes`): a `progression` run, an escaped process from an earlier run inside a workspace that has since been released and re-leased to a newer run, or a re-parented tool in `.removing-<workspace>` (and its non-reused scratch tree) is handled by `tools/boss/engine/core/src/orphan_reaper.rs`, delegating run-identity lookup, descendant propagation, resident-Bazel sparing, and `SIGTERM`/`SIGKILL` escalation to `tools/boss/worker-processes`. Both the inferred-death leaseless path and the periodic 120-second pass reload `WorkDb` and Cube's workspace inventory so non-terminal runs, live workers awaiting or completing post-restart re-adoption, active lease holders, warm Bazel servers, Boss's own tmux server, the active background coordinator, unattributed processes in registered free workspaces, and unknown `BOSS_RUN_ID`s from other engine instances are spared. When enforcement is enabled (the default), a leaseless-run survivor files `run_processes_survived_cleanup` naming the pids.
- **Session teardown** (`kill_session_verified`, and the session-already-gone branch of `reap_tmux_worker`): the same cleanup keyed on the session's `BOSS_SPAWN_TOKEN`.
- **Remote hosts**: the owning host runs the same script through its adapter (`cleanup_execution_processes`).

Two paths deliberately do not clean up: a pane that is still present, and a pane-death reconcile whose run the live registry still tracks. In both the worker may be alive, and the lease is kept instead.

## Engine orphan-reaper modes and reading the audit log

The engine's orphan-process reaper and staged-removal scratch-tree sweeper have separate three-mode controls (`off`, `log-only`, `enforce`), defaulting to `enforce`:

| Control               | Live feature flags (`feature-flags.toml` / debug pane)                             | Environment override                  | Default   |
| --------------------- | ---------------------------------------------------------------------------------- | ------------------------------------- | --------- |
| Orphan-process reaper | `orphan_process_reaper` (`true`), `orphan_process_reaper_enforce` (`true`)         | `BOSS_ORPHAN_PROCESS_REAPER_MODE`     | `enforce` |
| Scratch-tree sweeper  | `orphan_scratch_tree_sweep` (`true`), `orphan_scratch_tree_sweep_enforce` (`true`) | `BOSS_ORPHAN_SCRATCH_TREE_SWEEP_MODE` | `enforce` |

To downgrade either control to dry-run auditing without disabling scanning, set `orphan_process_reaper_enforce = false` or `orphan_scratch_tree_sweep_enforce = false` in the debug pane (or in `~/Library/Application Support/Boss/feature-flags.toml`, or start the engine with `BOSS_ORPHAN_PROCESS_REAPER_MODE=log-only` / `BOSS_ORPHAN_SCRATCH_TREE_SWEEP_MODE=log-only`). Setting `orphan_process_reaper = false` or `orphan_scratch_tree_sweep = false` (or `=off` in the environment variable) disables the corresponding pass completely.

In `log-only` mode the engine neither signals processes nor deletes directories; instead it emits structured events under target `boss_engine::orphan_reaper` in `~/Library/Application Support/Boss/engine-trace.jsonl` with `kind` (`process` or `scratch_tree`), `mode` (`log_only` or `enforce`), `action` (`would_kill`, `killed`, `survived`, `observed_unattributed`, `would_delete`, `deleted`, or `skipped_occupied`), `pid`, `command`, `argv`, `age_secs`, `cwd`/`path`, `run`, `workspace`, and `reason`. Review recent candidates with `jq`:

```sh
jq -c 'select(.target == "boss_engine::orphan_reaper") | {timestamp, level, fields}' \
  "$HOME/Library/Application Support/Boss/engine-trace.jsonl"
```

## Killing and logging

The ladder sends `SIGTERM` to owned processes and retains their (pid, start-time) identities through the grace period. Escalation scans those identities and descendants of targets still alive with the same start time; it never discovers new targets by workspace path. This keeps re-parented TERM-resistant tools in scope without touching a later lease's occupants or a recycled root pid. The KILL pass uses that identity fence. Final verification also reports new directory occupants without signalling them, so a newly orphaned process blocks removal. Process-list and individual process inspection failures retain the partial signal report and make verification inconclusive.

Every process killed is logged with pid, command, age, which signal, why it was owned and its argument vector:

- engine: `boss_engine::orphan_reaper` logs `would_kill` / `killed` / `survived` (and `would_delete` / `deleted` / `skipped_occupied` for scratch trees) in `engine-trace.jsonl`; lease-gated workspace releases still flow through Cube below.
- cube: `cube release: <workspace>: killed leftover process pid … (…) age …s SIGTERM [working directory inside …]: …` on stderr, plus a `workspace.processes_reaped` audit event (`phase` is `release`, `force-release`, `setup_failed`, `retention`, `remove`, `remove-leftover` or `remove-staged`; a refused removal audits its partial signals with `refused: true`) carrying the killed, surviving, spared and unknown-cwd lists, and a `processes` object in the `--json` output of `workspace release`.

Read-only expiry and candidate checks emit `workspace.processes_quarantined` with phase `expire` or `lease` when occupants or inspection failures are found. The post-claim check emits `workspace.processes_inspected` with phase `lease` for the same conditions. All phases gate their audit on a noteworthy report.

## Where it runs

- **Pane release** (`tmux_teardown.rs`): tmux verifies the spawn token and awaits cleanup of registered and token-inheriting process identities before destroying the session. It never adopts the recorded numeric pane pid at teardown; retained dead panes cannot confer ownership on a replacement process.
- **Engine completion** (`finish_worker_teardown`): releases through Cube, which verifies that the lease still exists before its workspace sweep. A stale completion with only a recorded workspace path does not sweep that path.
- **cube `workspace release` and `force-release`**: sweep and kill before the reset; the release proceeds whatever happened, with survivors in the message, stderr and audit log. Every engine termination path releases its lease through this command, so it is the net under the engine-side passes.
- **cube removal** (`workspace remove --expunge`, pool trim, broken-empty husk cleanup during a lease, `repo remove --purge-workspaces`): sweep and kill before unlinking, including under the staged `.removing-<id>` name and before a leftover staged directory is cleared. Pool trim reserves the row and stages the directory under the repo lock before signalling, then reaps the staged path outside the lock. A survivor fails the removal with `refusing to remove workspace directory …: processes are still running inside it after SIGTERM and SIGKILL: <pid (command)>`; an inconclusive process scan with no named survivor fails it with `could not verify that no process is running inside it: <error>`. Before staging, trim skips occupied or unverifiable candidates without signalling, forgetting or renaming them. Each subsequent trim pass independently enumerates staged leftovers, including when the free pool is at or below its mark, and retries verification, unlinking and output-base cleanup using the original workspace identity. It skips a leftover if the original path has been reused. Husk cleanup keeps the husk and provisions a fresh workspace; a purge keeps the refused directory and the repo registration, listing it in `refused_dirs`.
- **cube aged-unhealthy reset**: the 24-hour recycler reserves a free row with a lease-exclusion cleanup mark under the repo lock, then releases that lock before reaping, fetching, salvaging or resetting; bounded passes skip a contended repo lock. A per-workspace retention lock prevents overlapping recycling attempts, and every return clears its own reservation with a compare-and-set. It reaps leftovers (`retention` phase) before it resets a workspace's working copy, and leaves a workspace retained and quarantined if anything survives or cannot be verified.

- **Expired leases and claims**: read-only scans (one process-table listing per lease) quarantine occupied workspaces without signals or resets, with an audit listing the processes. An unreadable process table is reported but is not occupancy: it never quarantines a workspace. Selection continues to another workspace or provisions a new one.
- **Setup failures**: Cube sweeps before release, logging and auditing the `setup_failed` phase.
- **Removal audit**: a spared Bazel server is noteworthy even when no signals were sent; its pid remains in the removal audit.

## Verifying

`bazel test //lib/rust/workspace_procs/...` includes an integration test that starts a worker-like `sh` which backgrounds an infinite `sleep` loop and exits, leaving the loop re-parented to pid 1 with its working directory in a temporary "workspace", alongside a `sleep` renamed to `bazel(…)`. The reap kills the loop with `SIGTERM` alone and leaves the look-alike server running. A second test renames the workspace to `.removing-<id>` first and finds the loop under its new name. `bazel test //tools/cube/...` covers scan failures at removal, lease-time quarantine against an injected process table (including an unreadable one), identity fencing across workspace reuse and re-parenting, and the `phase: remove` audits of husk cleanup and repo purge.

The incident shapes have their own tests. `//tools/boss/engine/core:engine_lib_test` drives the observed-death reap (`reap_observed_worker_death`) against real jobs started with `nohup` and in a new session from a directory outside the workspace, re-parented and carrying the run's `BOSS_RUN_ID`; it asserts both are gone before the lease is returned and that a job carrying another run's identity, and one carrying none, are untouched. The same file covers a run with no lease, as well as the background orphan reaper (including `.removing-<id>` scratch-tree cleanup and sparing unattributed processes in registered free workspaces). `//tools/boss/engine/core:tmux_recovery_integration_test` (tagged `manual` because it needs the host's tmux) does the same for a tmux server the worker started itself with `tmux -S <socket> new-session` and the job in its pane.
