# Cube: Design for Parallel Agent Workspaces

## Overview

Cube is a small, opinionated CLI for agents that need to do coding work in
parallel on the same repository without paying the cost of cloning that repo
for every task.

The design assumes a pool of reusable local workspaces per repository. Each
workspace is an independently editable checkout with its own working copy,
build outputs, and source-control state. Agents lease a workspace, create or
update a change stack inside it, and ask Cube to keep the corresponding pull
requests in sync.

Cube is not a full wrapper over `jj` or `git`. It exposes a narrow set of
task-oriented operations:

- lease and release reusable workspaces safely,
- create and mutate stacked changes,
- rebase a stack or subtree onto updated `main`,
- sync commits to GitHub PRs,
- merge stacked PRs without exposing forge-specific branch lifecycle hazards,
- report enough underlying state that an agent can fall back to `jj`, `git`,
  `gh`, `bazel`, or repo-local tools directly when needed.

The initial design is `jj`-first. `git` remains an implementation detail for
remote synchronization and GitHub PR integration.

## Goals

- Allow many agents to work concurrently on the same repo using reusable
  workspaces rather than fresh clones.
- Keep workspace acquisition safe under contention via explicit leases and
  locking.
- Model stacked commits as a first-class concept, including forked stacks.
- Make the common agent operations simple and deterministic.
- Preserve compatibility with GitHub PR workflows.
- Hide forge-specific stacked-PR edge cases such as base-branch retargeting
  during merges.
- Reuse workspaces long enough to benefit incremental build systems such as
  Bazel.

## Non-Goals

- Exposing the full `jj` command surface.
- Hiding the underlying repository state completely.
- Supporting every forge or CI system in v1.
- Solving distributed execution across multiple hosts in v1.
- Guaranteeing conflict-free rebases or merges without agent intervention.

## Assumptions

- A single machine hosts a pool of reusable workspaces for a repo.
- Agents can invoke local CLIs and edit files in the leased workspace.
- GitHub is the initial PR backend.
- `jj` is installed and available. `git` and `gh` are also available.
- The repo has one primary integration branch, referred to as `main`.

## User Model

Cube has three core objects:

### Repo Pool

A repo pool defines:

- the canonical repo identity,
- the path containing reusable workspaces,
- the default integration branch,
- the PR backend configuration,
- optional repo-specific hooks such as fetch, build, test, and workspace setup
  commands.

Example:

```text
repo: mono
origin: git@github.com:spinyfin/mono.git
main_branch: main
workspace_root: ~/.local/share/cube/workspaces
workspace_prefix: mono-agent-
pr_provider: github
setup_steps:
  - id: secrets
    command: ./tools/dev/decode-secrets.sh
  - id: deps
    command: pnpm install --frozen-lockfile
```

When Cube materializes repo pools by convention, it should use Cube-managed
roots rather than an existing human-managed workspace pool. A reasonable
default is:

```text
repos: ~/.local/share/cube/repos
workspaces: ~/.local/share/cube/workspaces
```

### Workspace Lease

A workspace lease is a time-bounded claim on one reusable workspace. It records:

- workspace id and absolute path,
- holder identity (agent id, pid, hostname, optional task id),
- lease start and expiry,
- task summary,
- current repo head at lease time,
- optional heartbeat metadata.

A leased workspace is exclusive. One agent holds it until it releases the
lease, the lease expires, or an operator force-breaks it.

### Change Node

A change node corresponds to one logical commit in a stack. Cube stores:

- a stable local change id,
- underlying `jj` change id and commit id,
- parent change ids,
- branch/bookmark name for Git export,
- preferred review base change and current remote base branch,
- PR number/url if one exists,
- title/body metadata,
- sync status,
- whether the exported branch is pinned because another open PR still targets
  it as a base,
- whether the node is the root of a task, a child, or one branch of a fork.

The change graph is a DAG, not only a linear stack. That allows one parent to
have multiple independent child changes.

## Why `jj`

`jj` is the right primary backend because it already gives Cube most of the
change-graph semantics that agents need:

- immutable commit history with mutable working-copy state,
- explicit change identities,
- natural support for stacked work,
- easier rebasing of a subtree of changes,
- better ergonomics for rewriting local history before export to GitHub.

Cube should treat `git` as the transport layer to the remote forge and `gh` as
the PR control plane. If a future repo cannot use `jj`, Cube could grow a
reduced-capability `git` backend, but that should not drive the initial shape
of the abstraction.

## Core Operations

### 1. Workspace Leasing

```text
cube workspace lease mono --task "write cube design doc"
cube workspace lease mono --task "resume parser work" --prefer mono-agent-007
```

Behavior:

- Acquire a repo-level lock.
- If `--prefer <id>` is provided and that workspace is free in the repo, claim
  it; otherwise fall back to the first free workspace. The flag is best-effort
  and silently falls back when the preferred workspace is leased or unknown,
  so callers should compare the returned workspace id against their preference
  to detect a fallback.
- Otherwise find a free, healthy workspace from the pool, or create one. The
  pool is an optimisation (reuse a known-good checkout), not a hard cap: a
  lease for a registered, reachable repo always succeeds by growing the pool
  on demand. A free workspace with a dirty working copy is never handed out
  either — cube skips it and provisions a fresh one instead, so a dirty tree
  never blocks a lease. The real hard failures are: the repo isn't
  registered, the remote is unreachable, or provisioning the fresh workspace
  fails (e.g. clone error from a full disk). Reclaiming a dirty workspace's
  unpushed work (`cube workspace force-release --reason crash`) is a separate
  GC/recovery concern, decoupled from the lease path.
- Treat free disk as an input. If the volume holding the pool is below its
  free-space floor, the lease first compacts build-artifact trees out of that
  repo's free workspaces and re-measures, then carries on. Reusing an existing
  workspace is never refused for this. Only _growing_ the pool is, and only
  when compaction could not recover the shortfall — a fact about the host, not
  about the pool, reported as its own exit code (8) with the volume, the floor
  and the shortfall in the message. See [Disk Reclamation](#disk-reclamation).
- Self-heal degraded pool entries on lease. A free workspace whose directory
  has neither `.jj/` nor `.git/` (a "broken-empty" husk, e.g. from a clone
  interrupted before this guarantee landed) holds no recoverable work, so cube
  deletes the husk, forgets its registry row, and provisions a fresh workspace
  instead of surfacing the husk as a lease failure.
- Mark the workspace leased with holder metadata.
- Run the repo-specific reset sequence before returning it.
- If the workspace is newly created, or its recorded setup state is stale, run
  repo-specific setup steps before returning it.
- Return machine-readable output including workspace path and lease id.

Recommended reset sequence for `jj` repos:

1. `jj git fetch`
2. `jj new main`
3. Optional cleanup hooks for untracked/generated files if configured.

Recommended setup model:

1. Declare setup steps in repo configuration.
2. Give each step a stable id plus an invalidation key.
3. Record the last successful setup fingerprint per workspace.
4. Re-run only the steps whose invalidation key changed, or all steps for a
   newly created workspace.

Examples of setup steps:

- decoding local secrets,
- `pnpm install`,
- generating code or language toolchains,
- authenticating to internal package registries,
- writing repo-local config files that should not be committed.

Lease release:

```text
cube workspace release --lease <lease-id>
```

Behavior:

- Optionally snapshot current state for debugging.
- Clear the lease and task metadata.
- Leave build outputs intact for reuse.
- Optionally run a lightweight reset hook so the next agent starts from a known
  clean working copy.

### 2. Change Creation

```text
cube change create --workspace <path> --title "Add parser"
cube change create --workspace <path> --parent <change-id> --title "Wire CLI"
```

Behavior:

- Create a new `jj` change on the selected parent.
- Record metadata locally.
- Return the new change id plus underlying `jj` identifiers.

Forked children are created by naming the same parent twice:

```text
cube change create --parent parser-root --title "Rust parser"
cube change create --parent parser-root --title "Python parser"
```

### 3. Change Navigation

```text
cube change checkout --change <change-id>
cube change info --change <change-id>
cube graph --workspace <path>
```

Agents need a cheap way to:

- move the working copy to a specific change,
- inspect parent/child relationships,
- find which PR belongs to which node,
- discover whether a node is dirty, conflicted, or behind `main`.

### 4. Rebase and Restack

```text
cube stack rebase --root <change-id> --onto main
cube stack rebase --subtree <change-id> --onto <new-parent-change-id>
```

Behavior:

- Rebase either one linear stack or an entire subtree.
- Preserve fork structure where possible.
- Update local change metadata after rewrite.
- Report conflicts at the change-node granularity.

Cube does not need to invent new semantics here. It can delegate to `jj`
operations that already understand rewriting descendant commits.

### 5. PR Sync

```text
cube pr sync --root <change-id>
cube pr sync --change <change-id>
```

Behavior:

- Export each change node to a deterministic Git branch/bookmark name.
- Push the branch to origin.
- Create the PR if one does not exist.
- Update an existing PR if the branch already maps to one.
- Recompute parent/child PR relationships for stacks.
- Refresh existing PR state from GitHub before changing bases or deleting
  branches.

For a linear stack, Cube should prefer the previous exported change as the
review base. For a fork, each child PR should prefer its direct parent change.
This keeps the review graph close to the local change graph, but the local
graph remains the source of truth. GitHub base branches are transport state
that Cube may retarget as ancestors merge.

That distinction matters for stacked merges. If PR `#35` merges and its branch
is deleted while descendant PR `#37` still targets that branch, GitHub may
auto-close `#37` even though the descendant change is still valid. Cube should
prevent that class of failure by enforcing these invariants:

- never delete an exported branch while an open descendant PR still targets it
  as a base,
- retarget descendants onto the nearest surviving ancestor branch or `main`
  before branch cleanup,
- keep branch-retention state in local metadata so recovery does not depend on
  branch names alone,
- treat reopened or retargeted PRs as a normal sync outcome, not a manual
  repair path.

Cube should emit structured output such as:

```json
{
  "root_change": "chg_123",
  "synced": [
    {
      "change": "chg_123",
      "branch": "cube/mono/chg_123-add-parser",
      "pr": 101
    }
  ]
}
```

### 6. PR Merge

```text
cube pr merge --change <change-id>
cube pr merge --stack <root-change-id>
```

Behavior:

- Merge one PR or a whole ready sub-stack in dependency order.
- After each merge, refresh GitHub state before touching descendant PRs.
- Retarget open descendants off the merged branch before deleting or unpinning
  that branch.
- Re-export or reopen descendants automatically if an external branch deletion
  closed them unexpectedly.
- Rebase or restack remaining local descendants when the merge advances
  `main`.

This command exists to hide GitHub's stacked-PR lifecycle quirks from agents.
The safe merge sequence should be owned by Cube rather than hand-written into
agent prompts.

### 7. Status and Recovery

```text
cube workspace status --workspace <path>
cube doctor --workspace <path>
```

Agents need a recovery path for common failures:

- stale lease,
- workspace drift from manual commands,
- missing PR metadata,
- exported branch diverged from local change,
- rebase conflicts,
- failed push or CI sync.

`cube doctor` should identify the mismatch and suggest the next safe operation
rather than trying to auto-heal every case.

## CLI Shape

The CLI should stay small and noun-oriented:

```text
cube repo ...
cube workspace ...
cube change ...
cube stack ...
cube pr ...
cube graph ...
cube doctor ...
```

Every command should support:

- `--json` for structured agent consumption,
- stable exit codes,
- concise human-readable defaults,
- enough raw ids in output that an agent can drop down to `jj`, `git`, or `gh`.

## Metadata Storage

Cube needs small, durable metadata outside the repo working tree so that it
survives resets and does not pollute commits.

Suggested layout:

```text
~/.local/share/cube/
  repos/<repo-id>/config.toml
  repos/<repo-id>/workspaces/<workspace-id>.toml
  repos/<repo-id>/changes/<change-id>.toml
  locks/<repo-id>.lock
```

Workspace metadata tracks leases, health, and setup state. Change metadata
tracks the mapping between logical change ids, `jj` ids, branches, and PRs.

The local metadata is a cache of durable intent, not the source of truth for
repo contents. Cube must be able to reconcile metadata against the actual `jj`
state inside a workspace.

## Locking Model

Workspace reuse is only safe if lease acquisition is atomic.

Required locks:

- repo-pool lock: protects allocation, creation, and release of workspaces,
- workspace lock: protects reset and destructive maintenance operations within
  one workspace,
- optional change-sync lock: prevents two agents from syncing the same stack to
  GitHub at the same time.

Implementation options:

- `flock` on lockfiles for local-only operation,
- SQLite with transactional row locking if Cube needs richer queries,
- both: SQLite for metadata plus `flock` to guard process-level critical
  sections.

For v1, SQLite plus `flock` is the safest local design:

- SQLite handles indexed lookup and stale lease inspection.
- `flock` gives simple mutual exclusion around lease acquisition and reset.

### Fetch coalescing

Every workspace of a repo shares one jj repo and Git store, so a `jj git fetch`
from any of them updates the remote-tracking refs all of them see. Lease,
release, goto, reset, local-rebase, workspace health checks and bookmark GC
each fetch, and an engine driving several workspaces runs many of them at
once: every one paid for its own `git fetch`, pack negotiation and
connectivity check (`git rev-list`), and the losers of the race for the
remote-tracking ref lock failed outright.

Cube now runs those fetches through a cross-process single flight
(`lib/rust/process_single_flight`), keyed by the shared store and the exact
fetch command, resolved executables, inherited fetch environment and effective
jj/Git configuration. Remote, refspec and pruning choices never share a run;
if configuration cannot be inspected, Cube fetches independently. Each caller takes a ticket. Whoever holds the key's
leadership lock fetches on behalf of every ticket issued before its fetch
started; a waiter returns once a run that started after it asked has
succeeded, then reads the refs that run wrote. So:

- a caller never reuses a fetch that started before it asked, and there is no
  freshness TTL;
- a failed fetch serves nobody: the next waiter fetches itself;
- a leader that dies releases its lock with its process, and a waiter takes
  over;
- a waiter that outlives the network bound of a wedged leader fetches on its
  own, and coordination files that cannot be used mean fetching on its own.

The coordination files live under `<store>/cube-fetch-coalesce/`. Set
`CUBE_FETCH_COALESCING=0` (or `false`, `off`, `no`) to turn coalescing off.
The Boss engine sets it from its `cube_fetch_coalescing` flag (default on)
for the cube commands it runs. Local worker panes receive the path to the
engine's atomically updated flag file, which Cube rereads on each fetch, so
changing the flag also affects subsequent commands in running panes. An
unreadable or malformed flag file conservatively disables sharing.

## Workspace Lifecycle

### Acquire

1. Lock repo pool.
2. Inspect known workspaces.
3. Reclaim any expired lease only if policy allows it.
4. Select the best candidate.
5. Reset it to a clean `main`-based working copy.
6. Run any required setup/provisioning steps.
7. Record lease metadata plus setup fingerprint.
8. Return path and lease id.

### Select Best Candidate

Selection should prefer:

1. already-existing free workspaces,
2. workspaces recently used for the same repo branch,
3. workspaces whose build outputs are likely still warm,
4. creating a new workspace whenever no free one exists — routine, not an
   error.

Cube does not need perfect cache prediction in v1. "Prefer a free existing
workspace over creating a new one" is already a meaningful win.

In practice a lease walks these doors in order and takes the first that
opens. Shared-store bookmark conflicts do not make a workspace unhealthy;
only conflicts in its working-copy tree do:

1. a free workspace whose cached health is clean or unknown (probed, bounded
   by a probe cap and a time budget);
2. a quarantined workspace the reuse guard can verify holds nothing unpushed;
3. a free workspace cached `dirty` or `conflicted` that the lease can
   **salvage and reset**: any unpushed work is written to a salvage record
   first (manifest plus per-commit patches, outside the workspace and the jj
   store), and the non-empty `@` stays a visible head in the shared store —
   in practice pinned by the Boss engine's `boss-recovery/exec_*` bookmark.
   This is the retention GC's reclaim, run on demand instead of a day later;
   a workspace that cannot be salvaged is left exactly as it was. Only rows
   unhealthy for at least 15 minutes qualify (so an orphaned worker's
   workspace survives long enough for the engine's resume-in-place
   redispatch), a row whose lease expired in the same call never does, the
   probes are bounded by a 10s budget and rotate across leases through a
   persisted cursor so rows that always fail cannot starve the rest, and a
   lease that fails after the claim restores the row's cached health and
   discards the salvage record;
4. only then a fresh workspace.

Every mint through door 4 is audited as `workspace.provisioned_no_eligible_free`
with every free workspace the lease did not use and the reason (excluded,
skipped probe, filtered or failed reclaim, not reached because of the probe
cap or deadline, guard refusal), the pool's cached-unhealthy set broken down by health and release reason, and the
reclaim scan's own report. A pool that grows while `cube workspace list` shows
free rows is diagnosed from that event, not reconstructed from creation
timestamps.

### Create

Creating a workspace must be atomic with respect to the pool: a directory that
matches the workspace prefix must never be observable while it is only
partially populated. Cube clones into a hidden staging directory
(`.incoming-<workspace-id>`, which the pool scan ignores because it does not
match the prefix) and only publishes it under its final name via an atomic
rename once the clone and bookmark setup have completed. A clone interrupted
mid-flight therefore leaves only a staging directory, never a "broken-empty"
husk that a later lease would have to step around. The repo-pool lock is held
across the whole operation, so the staging name cannot collide with a
concurrent create for the same repo, and any leftover staging directory from a
previously interrupted run is cleared before the next clone.

### Setup and Provisioning

Some repos need one-time or occasionally refreshed setup after a workspace is
created or reset. Cube should make this explicit rather than forcing every
agent to remember repo-specific bootstrap commands.

Requirements:

- setup steps are defined per repo, in order,
- each step has a stable id and optional timeout,
- each step declares when it should run,
- setup status is recorded per workspace,
- setup can be retried independently of lease acquisition.

Useful run policies:

- `on-create`: only for brand new workspaces,
- `on-first-lease-after-reset`: after Cube performs a deep reset or repair,
- `on-fingerprint-change`: when tracked inputs changed,
- `always`: for cheap checks that must run every time.

Tracked inputs for a setup fingerprint could include:

- lockfiles such as `pnpm-lock.yaml`,
- setup script contents,
- a manual repo-defined setup version string,
- selected environment or secret version markers.

Example:

```text
cube workspace setup --workspace /ws/mono-agent-007
```

This command should:

- evaluate which steps are stale,
- execute only the required steps,
- stream logs for agent consumption,
- record success or failure per step,
- leave a clear diagnostic trail when setup fails.

`cube workspace lease` should call the same setup engine automatically when the
workspace needs provisioning. A separate `workspace setup` command exists so an
agent or operator can repair a workspace without releasing and reacquiring it.

### Release

1. Optionally summarize dirty state or unpushed changes.
2. Reset to a reusable baseline.
3. Mark the lease released.
4. Keep incremental build outputs.

Release should not discard successful setup state unless the reset invalidates
it. For example, a `pnpm install` cache can remain valid across many leases,
while decoded secrets may need a shorter lifetime or explicit rotation policy.

### Nothing outlives the lease

A lease's holder may leave processes running inside the workspace after it is
done: a backgrounded subshell from a tool command that was cut short, a test
binary stranded in a Bazel sandbox. They re-parent to launchd and nothing that
walks down from the holder's shell finds them. cube owns workspace usability,
so before a lease is released (`workspace release`, `force-release`) and before
a directory is removed (`workspace remove --expunge`, the pool trim, broken-empty
husk cleanup during a lease, `repo remove --purge-workspaces`, and the
aged-unhealthy reset) cube sweeps the process table for processes whose working directory is inside the
workspace — under whatever name it currently has, so a staged
`.removing-<id>` directory counts — or inside its Bazel output base, kills them
(`SIGTERM`, a two-second grace, `SIGKILL`), and logs each one with pid, command
and age on stderr and in a `workspace.processes_reaped` audit event. The
workspace's Bazel server is spared on purpose (it exits on its own idle
timeout) and recognised by the `bazel(<workspace>)` name the client gives it;
all other occupants, including tty-attached tools and server action children,
are subject to cleanup. Release proceeds even if processes survive or inspection
fails, and names the survivors and inspection errors. Removal refuses to unlink
the directory if any owned process survives or if the process table, an individual
process, or its working directory cannot be inspected.

The same sweeps also cover the workspace's Claude Code scratch tree,
`/tmp/claude-<uid>/<slug>/` (`/private/tmp/…` on macOS), where `<slug>` is the
workspace path with every character outside `[A-Za-z0-9]` replaced by `-`. A
session started in the workspace keeps its scratchpad and background-task files
there, and a job it starts from that directory (a `nohup` script, a private tmux
server) has no working directory in the workspace at all. The tree is keyed by
the workspace path, not by lease, so it is only swept where the workspace is:
on release and removal. The read-only expiry and claim checks below do not look
at it, because a process there is not writing the checkout.

Lease expiry does not prove that a holder has finished. Expiry and claim-time
checks scan without sending signals, reading the process table once per lease
and classifying every free workspace against that one listing. Workspaces with
live occupants are durably quarantined with a process audit (a workspace that is
already quarantined is not re-inspected or re-audited); ordinary lease selection
continues to another workspace or provisions a new one, without resetting the
prior holder’s working copy. A process table that cannot be read is a fact about
the host, not about any one workspace: the lease reports it on stderr and goes
on without process gating rather than quarantining the pool. The aged-unhealthy
reset reaps whatever the long-expired holder left behind first, and keeps the
workspace quarantined if anything survives or cannot be verified. Setup-failure release sweeps use the `setup_failed` phase. A warm
Bazel server alone is audited on removal, but does not create release audit noise.
The scan itself lives in `lib/rust/workspace_procs`, shared with the engine; see
`tools/boss/docs/run-process-teardown.md`.

## Disk Reclamation

The pool grows on demand and has no cap on total workspaces — that is a design
decision, not an oversight. What bounds its disk is reclamation, applied by GC
after the fact rather than by refusing anyone at lease time. Both passes run
automatically inside the bounded pool-GC pass, and both refuse categorically to
touch a leased workspace or the shared `repos/` object stores.

**Compaction is the primary mechanism.** Free workspaces have their
regenerable build-artifact trees removed (`target/`, `.build` by default) and
keep their checkout, so they stay immediately reusable. This is where nearly
all the disk is: a pristine workspace is ~600 MB because the jj object store is
shared, while uncleaned Cargo `target/` trees have been measured at 82% of the
entire workspaces tree. Four gates precede any deletion — the configured name
must be a plain child directory (never `.jj`/`.git`), the entry must exist, it
must not be a **symlink** (bazel's outputs point into one shared output base),
and jj must not be tracking anything inside it. A routine pass leaves
workspaces used within `compact-idle-hours` alone so an active rotation keeps
its build cache; the disk-pressure pass ignores that window.

**Removal is secondary**, and bounded by a per-repo high-water mark on _free_
workspaces (`max-free-workspaces`, default 20, overridable per repo). Above the
mark, the most-idle surplus is removed down to it — never below. Each removal
is gated on the same reuse probe the dirty-reclaim guard uses, so a workspace
holding anything no remote has is skipped and left to the retention pass, which
salvages before it resets. A repo whose surplus is entirely unpushed work will
therefore not reach its mark, which is correct.

**Repo-declared cleanup is the relief valve for state cube cannot see.** Some
of a workspace's build state lives outside its checkout (a build tool's output
tree under a shared cache directory), where compaction never looks and nothing
else gives it back. Cube does not know what any of that is. A repo declares a
`cleanup:` command in `.cube/setup.yaml`, next to its setup steps:

```yaml
version: 1
cleanup:
  command: bash "$CUBE_CLEANUP_ROOT/.cube/cleanup-bazel-output-base.sh"
```

Cube decides **when** and **whether** a workspace may be cleaned; the command
decides **what cleaning means**. It runs through `sh -c` with cwd and
`CUBE_WORKSPACE` set to the workspace (`CUBE_BASE_REPO` too, when the repo has a
canonical source). Exit 0 is cleaned, exit 75 is "busy, nothing done", anything
else (including 126/127) is a failure that stays withheld and is retried.
The command must be idempotent.

`CUBE_CLEANUP_ROOT` names a temporary snapshot of fetched trunk's `.cube/`
assets. Cube reads the registered repo's `<main_branch>@origin` revision in
the shared store, independently of the source working copy. A missing trunk
declaration never falls back to an unmerged branch; only repos without a
registered source use the workspace declaration. Use it to find
the script while keeping `CUBE_WORKSPACE` as the cleanup target. Cleanup alone
runs in its own process group; its timeout covers output draining and kills
the group. Both stdout and stderr are logged and audited on success or failure.

- _When_: free space only. Below the low-water mark — the same floor the lease
  path uses (`min-free-bytes` / `min-free-percent`) — cube cleans free
  workspaces **least recently leased first**, one at a time, re-reading free
  space after each, and stops as soon as free space is back above the
  high-water mark (the floor plus `cleanup-headroom-bytes`, default 16 GiB —
  about one fully built workspace). Above the floor nothing is cleaned, however
  idle: warm workspaces are what the pool is for, so there is no retention
  clock. A workspace is not cleaned again until it has been leased again.
- _Safety_: only free workspaces. The cleaning workspace is marked in the
  registry, and every lease claim query skips marked rows, so a lease that
  arrives mid-cleanup takes a different workspace (or mints one) and never
  sees a half-cleaned tree. Dirty, conflicted and quarantined workspaces are
  skipped, because a recovery lease (`--allow-dirty`) must be able to claim
  them. A busy workspace (exit 75) is released and skipped only if it had no
  earlier cleanup failure. Retries that report busy or no longer have a declared
  cleanup step remain failed and withheld until a successful cleanup or explicit
  `--clear-failed-cleanup`. A failed cleanup,
  or one whose process died, leaves the mark in place — the workspace is not
  leased in a broken state — and is retried (at most every ten minutes, without
  waiting for disk pressure) until it succeeds. Marked workspaces appear as
  withheld in `cube workspace list`. Use `cube workspace gc --clear-failed-cleanup`
  (optionally with `--workspace`) to return failed workspaces to the pool as
  they are; `--dry-run` does not clear marks.
- _Where it runs_: in an independent process launched by periodic pool GC after compaction, and
  from `cube workspace gc` (`--dry-run` lists the workspaces it would clean, in
  order, and why). Low free space also shortens the GC throttle from a day to
  five minutes, but only while the previous pass managed to clean something.
  A separate cleanup-pass lock serializes cleanup: manual gc waits for it,
  while the periodic pass yields if another pass holds it. Detached pass output,
  including startup failures and summaries, is appended to `periodic-cleanup.log`
  beside the cube database.
- _Accounting_: bytes freed is the change in the volume's free space across the
  command. Every cleanup is logged and audited (`workspace.cleanup`: workspace,
  outcome, reason, trigger, bytes freed, duration, the command's output).

### Bazel cleanup and orphaned output-base reclamation

Mono's pressure hook discovers bases through workspace symlinks and verifies
`DO_NOT_BUILD_HERE`. It atomically renames each base before removal, retaining
an ownership record beside the renamed tree so an interrupted deletion can be
finished without exposing a partial base to Bazel. Shutdown failure is busy,
not a failed deletion. A legacy partial base without ownership evidence stays
withheld and requires operator inspection.

When a volume falls below its free-space floor, cube also automatically reclaims
**orphaned Bazel output bases** — output bases whose `DO_NOT_BUILD_HERE` (or
`<hash>.cube-removing-owner`) names a workspace directory that no longer exists
on disk — **ahead** of sacrificing warm caches of existing workspaces:

- On the lease path (`relieve_disk_pressure`, audited as `pool.disk_pressure`),
  orphaned Bazel output bases across both macOS (`~/Library/Caches/bazel`) and
  XDG (`$XDG_CACHE_HOME/bazel`, `~/.cache/bazel`) cache roots (plus any
  `startup --output_user_root` in `~/.bazelrc` or `[pool] bazel-output-roots`)
  are reclaimed before in-workspace compaction (`target/`, `.build`). If
  removing orphaned bases restores the volume above the floor, live workspaces'
  in-tree build directories are spared (`recovered_after_orphan_reclaim`).
- In periodic and manual cleanup passes (`run_cleanup_pass`, audited under
  pressure as `pool.cleanup_pass`), orphaned Bazel output bases are reclaimed
  before running repo-declared `cleanup:` commands on live healthy free
  workspaces, so warm output bases of existing healthy workspaces are never the
  first thing sacrificed.
- Every output base or workspace that cleanup declines to touch is counted by
  reason. High-volume benign reasons (`workspace_exists`, `workspace_leased`,
  `leased`, `within_idle_window`, `above_low_water`) are counts only; the
  per-candidate list keeps actionable reasons (`remove_failed`,
  `process_verification_failed`, `bazel_server_running`, `active_process`,
  `budget_exhausted`, ownership-marker failures, `workspace_stat_failed`,
  `cleanup_running`) and is capped. The lease JSON `disk_pressure` field
  carries those counts, not the full skip arrays.
- A live Bazel server or occupant still blocks removal. An unrelated process
  whose cwd cannot be read is recorded and ignored; a Bazel-like unknown-cwd
  process still fails closed. Process-table capture is deferred until a
  candidate survives registry and ownership checks, and a measured
  `ProcessView::capture` on a development host (2026-12-20) took 7 ms for 629
  processes of the same uid (three runs, 6.4–7.1 ms). Removals are skipped when
  remaining lease budget is below 2 s.
- Compaction skips a workspace whose cleanup is `Running` (`cleanup_running`)
  or whose cleanup status cannot be read (`cleanup_status_failed`). A
  `Failed` cleanup mark does not withhold in-tree `target`/`.build`
  compaction.
- Neither path touches `install/`, `cache/`, or any output base whose owning
  checkout still exists on disk (including non-Cube checkouts). An owner path
  that cannot be stated (`EACCES`, `EIO`, a vanished `/Volumes/<disk>` mount)
  is `workspace_stat_failed`, never treated as deleted.
- Set `[pool] reclaim-orphan-bazel-bases = false` in `cube.toml` or
  `CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES=0` (`false`/`off`) to switch automatic
  orphan reclamation off at runtime. Override scanned roots with
  `[pool] bazel-output-roots` or `CUBE_POOL_BAZEL_OUTPUT_ROOTS`.

Cube retains `bazel_output_base.rs` for explicit teardown (`workspace remove
--expunge` and pool trimming). `cube workspace reclaim-bazel-bases` uses the
same marker-based orphan classifier as the lease and cleanup paths, probing
one `bazel info output_base` root and passing it as an explicit scan root.

Configure under `[pool]` in `cube.toml`:

```toml
[pool]
max-free-workspaces = 20
build-artifact-dirs = ["target", ".build"]
compact-idle-hours = 6
min-free-bytes = 21474836480   # 20 GiB
min-free-percent = 2           # floor = max(bytes, percent-of-total)
cleanup-headroom-bytes = 17179869184   # 16 GiB: how far above the floor cleanup stops
# Persistently stuck workspaces (quarantined/dirty 48h, or `jj status`
# failing 6h) are recovered in the background, then removed with their
# Bazel output base if recovery fails. Off with false or CUBE_POOL_PRUNE_STUCK=0.
prune-stuck-workspaces = true
stuck-prune-unhealthy-hours = 48
stuck-prune-probe-fail-hours = 6
reclaim-orphan-bazel-bases = true      # CUBE_POOL_RECLAIM_ORPHAN_BAZEL_BASES=0 to disable
# bazel-output-roots = ["/custom/bazel/root"]  # CUBE_POOL_BAZEL_OUTPUT_ROOTS overrides
catchup-idle-workspaces = true # background op-log catch-up (CUBE_POOL_CATCHUP_IDLE_WORKSPACES=0 disables)
probe-timeout-backoff = true   # skip timed-out lease probes until catch-up (CUBE_POOL_PROBE_TIMEOUT_BACKOFF=0 disables)
catchup-interval-secs = 1800   # routine catch-up cadence (30m)
catchup-min-idle-secs = 1800   # minimum idle age before routine catch-up (30m)
catchup-stagger-ms = 500       # pause between workspaces in a catch-up pass
probe-backoff-initial-secs = 600 # initial backoff after a pre-lease probe timeout (10m, capped at 1h)

[pool.repos.flunge]
max-free-workspaces = 6
```

Idle catch-up (`cube periodic-catchup`) advances free workspaces whose
`.jj/working_copy/checkout` has fallen behind the shared store's operation
head. Dirty, conflicted and quarantined free workspaces are excluded: they
hold recoverable work that a recovery lease (`--allow-dirty`) must still be
able to claim, and `jj workspace update-stale` would rewrite their working
copy. Cached-dirty rows are still probed by the lease scan's rotating
revalidation window; catch-up does not try to make those probes cheaper.

Leases held by a worker that no longer exists are honoured like any other: an
orphan-held workspace is `leased`, so it is invisible to both passes and its
disk stays held. That is deliberate — cube does not adjudicate liveness — and
the `lease.heartbeat` audit event carries `lease_age_secs` so the population is
greppable.

### Persistently stuck workspaces

The lease path's reclaim budgets (5s quarantine, 10s unhealthy, 5s health
scan) routinely expire before `jj git fetch` starts, so a workspace can sit
`free+quarantined` or `free+dirty` forever while the pool keeps minting. A
separate background pass recovers those rows with a 360-second budget (the
network layer's total bound) and, if recovery still fails, removes the
workspace and its Bazel output base.

Thresholds, chosen from the 2026-12-18 pool snapshot with margin:

- **48 hours** quarantined, dirty, or conflicted — twice the 24-hour
  aged-unhealthy reset TTL, so unbounded background recovery has a full day
  after expiry before the checkout goes away.
- **6 hours** of consecutive `jj status` failures — repeat offenders timed
  out 25–58 times in a week; six hours is well above a load spike and well
  inside a working day. The clock starts at the first recorded failure and
  clears on the next successful probe.

The pass never touches a healthy idle workspace, a leased workspace, or a
workspace whose last release reason is `unpushed_work_preserved`. There is
no size-based cap on the pool. It runs in the detached `periodic-cleanup`
process (pool GC spawns that process when candidates exist, and treats them
as backlog so the next attempt is five minutes later rather than a day) and
from `cube workspace gc`. It is not on the lease path.

Kill switch: `prune-stuck-workspaces = false` under `[pool]`, or
`CUBE_POOL_PRUNE_STUCK=0` (`false`/`off`). Override the hours with
`stuck-prune-unhealthy-hours` / `CUBE_POOL_STUCK_PRUNE_UNHEALTHY_HOURS` and
`stuck-prune-probe-fail-hours` / `CUBE_POOL_STUCK_PRUNE_PROBE_FAIL_HOURS`.
Every removal is logged and audited (`workspace.stuck_pruned`: workspace,
reason, age).

### Shared-store upkeep (`cube repo gc`)

The two passes above never touch `repos/<repo>`, but that store has its own
growth: every workspace of a repo is a secondary jj workspace on it, and
every operation any of them records — a `jj new` on lease, a worker's
snapshot, a bookmark set, a fetch — writes one view file listing every
bookmark in the store. jj never removes operations on its own, so the log
grows until old operations are abandoned and their files collected.

`cube repo gc <repo>` is the generic jj recipe, run in the store's primary
checkout and not aware of anything above jj:

1. `jj op abandon ..<cut>`, where the cut is the newest operation that ended
   before the keep window (`--keep-hours`, default 72). Descendant operations
   are reparented; views are content-addressed and untouched. The rewrite
   gives every kept operation a new id, so a jj command that loaded the old
   head and commits afterwards would leave a second operation head that
   shares only the root with the new one, and jj would merge the two views
   against an empty base. The abandon therefore runs only at an instant with
   no `jj` process on the host (poll for up to five minutes outside the
   exclusive gate, then re-probe under it, retrying that sequence within the budget; a persistently busy host
   skips the abandon and collection until the next daily pass), and the pass stops before collecting if the store then holds
   anything but exactly one operation head. Every `jj` command cube itself
   starts holds a host-wide shared gate (`locks/jj-maintenance.lock`) for
   its run, and the pass holds the gate exclusive from before the abandon
   through the immediate head check, so no cube-started command
   can load the pre-rewrite head. The rewrite has a two-minute safety deadline
   to accommodate large kept-operation DAGs. Read-only index warm-up then runs
   under a shared gate with a five-minute deadline. It is pinned to the checked
   operation, so it cannot merge a second head that appears while rebuilding.
   Warm-up failure is audited and non-fatal; the independent fresh-index checks
   still gate collection. A timed-out child is killed and
   reaped, and heads are checked before releasing the gate even on failure.
   A durable, atomically published `locks/jj-maintenance.blocked` marker prevents cube readers
   from resuming after an unverified rewrite. Readers immediately attempt recovery
   under a nonblocking exclusive gate: only a quiet host with exactly one head
   in the named store permits removal, including when that store is no longer
   registered. Busy or unverifiable stores return retryable exit 75 with the
   owning store and guidance to run `cube repo gc <repo>`. Multiple heads require
   repair; an empty or unreadable owner requires explicit operator verification
   before removing the marker. GC also reconciles its own marker at startup and
   under each exclusive acquisition, but refuses another store's marker. Collection does not
   follow a failed rewrite. Post-abandon quiet polling uses a shared gate,
   and heads are checked again before collection. Cube commands wait at most two seconds
   for the gate and return exit 75 with a message to retry if it stays busy.
   Leases reserve the shared gate before taking the registry lock or claiming
   a workspace, avoiding partially prepared leases and a queue behind that lock.
   A `jj` command that does not go through cube cannot take the gate; only the
   process probes and head checks cover those. Gate setup deliberately fails
   closed: an unresolved data directory or an unreadable gate aborts cube
   commands rather than allowing them to race an operation-head rewrite.
2. `jj util gc`. By default jj deletes only unreferenced files older than
   two weeks, and jj 0.26 accepts no other threshold than `--expire now`.
   A command that loaded the store before the abandon still names the old
   id of the head it started from, and deleting that file would leave its
   operation with a missing parent. So the pass collects immediately
   (`--expire now`) only after it has observed an instant with no `jj`
   process on the host _after_ the abandon: every command that loaded the
   store before the rewrite has then finished, and any later command loads
   the rewritten head, whose files the collection keeps. If the host is
   still busy after five minutes of post-abandon polling, the pass falls
   back to the two-week threshold. Collection holds the gate shared, so leases can
   proceed throughout it. Reports and audit events include `exclusive_ms`
   and `collection_ms` to distinguish rewrite contention from collection cost.
   Cube reconstructs a private commit index before abandoning operations and
   again before collection, verifies a fresh rebuild afterward, and runs
   `util gc` against the live store. The private index protects predecessor
   commits required by the active jj version even when an inherited index
   omits them; collecting against the live heads keeps objects a concurrent
   lease published after the collection checkpoint. A verification failure
   returns an error and writes a failed `repo.store_gc` audit row; preflight
   preserves the live cached index on an already-damaged store. See
   [missing-predecessor recovery](store-gc-recovery.md) for the tested recovery
   procedure and shared-client version requirements.
   The pre-collection rebuild is pinned to the checked operation head, and the
   quiet observation and single-head check follow it immediately before
   `util gc`; a second head published during the rebuild stops the pass.
   Pinned parent checks before and after collection accept concurrent merges
   only when every branch reaches the previously checked head. A merge that
   restores abandoned ancestry fails the pass and writes a failed audit row,
   including when it appears during `util gc`. The ancestry walk is bounded
   to 4,096 operations and 60 seconds and refuses unverified history; the
   error says whether the bound was exhausted or the walk reached an operation
   with no parents. A second head seen before any rewrite is ordinary
   concurrency: heads are re-read three times, 250 ms apart. If multiple heads
   persist, the pass records collection `concurrent` on the `repo.store_gc`
   audit row and persists `StoreGcOutcome::Concurrent` ("skipped: a concurrent
   jj operation was in flight"), leaving `store_gc_consecutive_failures`
   unchanged so the next pass can retry. Before a rewrite, heads are checked
   again under the exclusive gate; a second head releases the gate and returns
   the same concurrent outcome before quarantine or `op abandon`. After the
   collection, every head is checked rather than refused, and a failure says
   the collection completed and fresh-index verification was not performed.
   The collector
   must also be the oldest client sharing the store: a newer `jj` omits legacy
   predecessors from its index, prunes them, and still passes its own
   verifications. The `jj` on `PATH` is therefore refused when newer than the
   repo's declared oldest client (0.26 until `cube repo declare-oldest-jj <repo>
<major.minor>` records otherwise once every client is upgraded; the declaration
   is stored with the repo and audited as `repo.oldest_jj_declared`, never read
   from a process environment), and its `jj --version` is recorded on the `repo.store_gc` and
   `repo.store_gc.index_warmup` audit rows. Neither jj 0.26 nor 0.32's `util gc` prunes
   the default index store, so skipping the live `.jj/repo/index` loses no
   reclamation.
   Working-copy health checks can also be expensive after the operation IDs
   change: jj rebuilds its commit index by walking operation ancestry, so
   maintenance warms that index without holding the host-wide exclusive gate.
   Rebuilding an isolated copy of mono's 18 GiB operation store indexed 66,490
   commits in 148 seconds, so the warm-up deadline is five minutes: roughly
   twice that measured time, while
   allowing readers of other stores to proceed. A reader of the same store
   can still need to build its own index before warm-up finishes.
   Lease health probes and stale recovery share a
   two-second per-workspace deadline within the five-second scan budget.
   A timeout never authorizes reuse; cube tries another candidate or provisions
   fresh capacity, preserving the existing dirty-workspace checks.
3. `refs/heads/pr/<n>` git refs whose `pr/<n>` bookmark is gone are deleted;
   jj's next import drops them from the view.

Each workspace's working copy records the id of the operation it last
updated at, and the abandon rewrites that operation under a new id. Verified
on jj 0.26.0 with a second workspace: after its recorded operation was
abandoned and deleted by `--expire now`, and its `@` was rewritten from the
first workspace, its next `jj status` ran normally and landed on the
rewritten `@` without `jj workspace update-stale`. jj 0.46 instead refuses
every command in such a workspace until `jj workspace update-stale` has run,
and takes longer than a lease's probe deadline to say so on a large log, so
the collector refreshes the free workspaces itself after a rewrite (see
[jj compatibility](jj-compatibility.md)).

The periodic pool-GC pass starts this once a day per repo as a detached
`cube repo gc` child, because the collection deletes one file per abandoned
operation and view and cannot fit the lease call's twenty-second budget.
`CUBE_STORE_GC_INDEX=0` (or `false`, `off`, `no`) stops new index-cache removals while interrupted-run recovery stays enabled. It defaults on; see [index cleanup](index-cleanup.md) for the on-disk protocol and diagnostics. Index trouble is reported separately from successful operation maintenance and does not schedule another operation abandon.

`CUBE_STORE_GC=0` (`false`/`off`/`no`) turns that automatic upkeep off,
including the hourly retry when a store was busy; `cube repo gc` still runs. The
child comes from the injected command runner (`CommandRunner::cube_executable`
and `spawn_detached`) and never from `std::env::current_exe()` in the pass
itself: under `cube_lib_test` that executable is the test binary, and a test
binary re-run with `repo gc mono` runs every test those words match as a
name filter, each of which leases and spawns again — the fork bomb that
took down the dev Mac on 2026-10-23. Test doubles record the request and
start nothing, and a regression test proves the lease and gc paths create
no child process of the test binary.

Concurrency: the per-repo stamp (`last_store_gc_at:<repo>`) is written
before the child starts, so repeated leases cannot pile up collections, and
the child holds a dedicated `locks/<repo>.store-gc.lock` for its whole run
(`try_acquire`; a second run is refused). It deliberately does not take the
per-repo lease lock: a collection runs for minutes and every `cube workspace
lease` waits on that lock, while jj itself tolerates the workspaces'
concurrent commands. Listing, independent index verification, and collection
have thirty-minute command deadlines. Completed passes record before/after
operation, view and byte counts in `repo.store_gc`; failures record the error,
source path, dry-run flag, and elapsed time. `repo.store_gc.index_warmup` records
each warm-up's outcome, elapsed time, deadline, and error when it fails, even
if a later head check supplies the terminal collection error.

## PR Model

Each change node owns exactly one exported branch and at most one open PR.

Recommended naming:

```text
cube/<repo>/<change-id>-<slug>
```

PR synchronization rules:

- If no PR exists, create one.
- If the change rewrites, force-push the exported branch.
- If the parent change changes, update the PR base branch when the forge allows
  it.
- If a node is closed or merged, mark its local metadata accordingly.
- If the stack forks, each child PR prefers its direct parent change as the
  review base.
- An exported branch stays pinned while any open descendant PR still targets it
  as its current remote base.
- Branch deletion happens only after descendants are retargeted to a surviving
  base branch.

This model allows a stack to be reviewed incrementally while preserving the
graph structure that agents used locally.

## Agent Workflow Example

```text
cube workspace lease mono --task "implement parser"
cube change create --workspace /ws/mono-agent-007 --title "Add parser model"
cube change create --parent chg_a --title "Add parser CLI"
cube change create --parent chg_a --title "Add parser tests"
...
cube pr sync --root chg_a
```

At any point the agent can still run raw commands in the leased workspace:

- `jj log`
- `jj diff`
- `bazel test ...`
- `gh pr view ...`

Cube is there to remove repetitive coordination work, not to prevent direct
inspection.

## Failure Modes

### Stale Lease

An agent crashes and leaves a workspace leased. Cube should expose:

- lease age,
- last heartbeat,
- owning pid/host if known,
- a `workspace force-release` command for operators.

### Metadata Drift

An agent uses raw `jj` commands that rewrite history behind Cube's back. Cube
should attempt reconciliation by matching stored `jj` change ids and descendant
relationships. If reconciliation fails, it should mark the change as needing
manual repair instead of guessing.

### PR Drift

A PR is retargeted or closed manually on GitHub. The next `cube pr sync` should
refresh remote state and either adopt the change or surface a repair action.

### Deleted Base Branch

An ancestor PR merges, its branch is deleted, and a descendant PR still targets
that deleted branch as its base. GitHub may auto-close the descendant PR even
though the local `jj` change graph is still healthy.

Cube should treat this as a first-class recovery case:

- detect descendants whose current base branch is about to disappear,
- retarget them before branch deletion whenever Cube controls the merge flow,
- if an external actor already deleted the branch, recreate the exported branch
  or reopen the descendant PR as needed,
- restack local descendants onto updated `main` or their new surviving parent
  after the remote repair.

## Implementation Sketch

Suggested phases:

1. Workspace pool and lease management.
2. Setup/provisioning engine and per-workspace setup fingerprints.
3. Local change metadata on top of `jj`.
4. PR sync to GitHub for linear stacks.
5. Safe stacked-PR merge and retarget orchestration.
6. Forked change graphs and subtree rebases.
7. Recovery commands and higher-quality status reporting.

Likely implementation language:

- Rust if Cube is intended to be a durable repo tool with structured CLI and
  local metadata,
- shell scripts are fine for exploration but will become brittle once locking,
  metadata, and PR reconciliation exist.

## Decisions Needed

The following points are still unclear enough that they should be decided
before implementation starts:

1. Should Cube own workspace creation directly, or should it integrate with an
   external workspace registry/index when one already exists?
2. Is GitHub the only PR backend worth designing for in v1, or do we want the
   storage model to anticipate multiple forges immediately?
3. Should lease expiry be time-based only, or should agents be required to
   heartbeat while they hold a workspace?
4. Do we want the change metadata to live purely in Cube's local database, or
   should some mapping also be encoded into `jj` bookmarks/commit metadata for
   easier recovery?
5. For stacked PRs, how much review-base policy should be configurable beyond
   Cube's safety invariant that descendants must be retargeted before their
   current base branch is deleted?
6. Which setup-step inputs should Cube fingerprint automatically, and which
   should the repo configuration declare explicitly?
