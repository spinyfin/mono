# cube

`cube` is a standalone CLI that manages a growing set of reusable agent
workspaces — pre-cloned `jj`/git checkouts of one or more repos — and
hands them out under short-lived leases, provisioning a brand-new one
on demand whenever none is free. It owns the lifecycle of those
checkouts: provisioning them, leasing exactly one to a caller for the
duration of a single task, resetting them back to a clean state on
release, and reclaiming abandoned leases. Boss is its primary consumer
(it leases a throwaway workspace per worker session), but `cube` knows
nothing about Boss and is usable on its own.

## Architecture

A central SQLite registry is the source of truth for the whole pool.
It records the repos `cube` knows about, the workspaces that exist for
each repo and their lease state, locally-tracked stacked changes, and
per-workspace setup bookkeeping. The database lives under the platform
data directory (`~/.local/share/cube/state.db` by default, overridable
via `CUBE_DATA_DIR`/`XDG_DATA_HOME`) and is created and migrated lazily
on first use. Because several workers may hit the same pool at once,
mutating operations take a per-repo advisory file lock so leasing and
releasing are serialized; an append-only, retention-bounded audit log
records each significant lease/release event for forensics. It keeps 12
weekly files, dropping the oldest early if they exceed 512 MiB together.
The logs of the detached passes (`periodic-cleanup.log`,
`periodic-catchup.log`, `release-bookmark-gc.log`) rotate at 5 MiB and keep four older files.

The command surface is organised into a handful of nouns. `repo`
registers and materializes repo pools: `repo ensure` resolves a bare
`<reponame>` through a chain — an already-registered slug, then the
user's configured `repo-resolvers` (from `~/.config/cube/cube.toml`),
then a GitHub `<org>/<name>` fallback — so `cube` stays ignorant of any
particular hosting setup. `workspace` is the heart of the tool: `lease`
selects a free workspace (or the `--prefer`'d one), or provisions a
brand-new one on demand if none is free, health-checks it, resets it
with `jj git fetch && jj new main`, and marks it leased with
a TTL; `heartbeat` extends that TTL so long-running holders aren't
swept; `release` frees the slot and resets the working copy; and
`force-release`/`remove`/`gc` exist for recovery, registry cleanup, and
reclaiming merged bookmarks. Recovery flags (`--allow-dirty`,
`--keep-dirty`, `--reason`) let a stranded dirty workspace be reclaimed
or quarantined instead of being silently wiped. `pr create` pushes the
current `jj` bookmark and opens a GitHub PR via `gh`; it is safe to call
again for a branch that already has an open PR — it returns that PR's
URL (`action: "already_exists"`) instead of pushing again or erroring (the
text output then ends `nothing pushed`, as for a no-op push), so
a caller killed by its own timeout mid-push can retry without ceremony.
`pr update` pushes new commits to an existing PR (erroring if none does);
both resolve the GitHub remote and verify the push the same way. A single
`jj git push` attempt is itself bounded and retried: it runs with a
generous per-attempt deadline (`CUBE_PUSH_TIMEOUT_SECS`, default 300s)
and periodic stderr progress so a push queued behind a contended shared
store is never mistaken for a hang, and a timed-out attempt is retried
once before surfacing a clear error. (`pr ensure`, the old create-or-reuse
verb, is a deprecated alias kept for one transitional release.) The
`change`, `stack`, and `pr sync`/`pr merge` verbs are scaffolding for
stacked-change management and are only partially implemented today.

### `pr update`: one call to publish, confirm and edit the description

`pr update` is the whole publish step for an existing PR. After the push
it waits a bounded time for GitHub to reflect it, then reports the
GitHub-confirmed head (`github_head`, `head_confirmed`) and the PR's
`mergeable` (`mergeable`, `conflicting` or `unknown`) and `merge_state`
(GitHub's `mergeable_state`), as extra fields in `--json` output and as a
third line of the plain message. If GitHub has not settled by the bound
the state is reported as `unknown` with `confirmation: "timed_out"`
(`"error"` when the read itself failed); it is never guessed, and a stale
head's mergeability is never attributed to the new head. The push has
already landed in those cases, so the command still succeeds.

- `--body-file <path>` sets the PR body in the same call.
- `--body-section <heading> --section-file <path>` replaces (or, when
  absent, appends) one `## <heading>` section without touching the
  others. A section runs to the next heading of level 2 or higher;
  headings inside code fences are ignored; a heading present more than
  once is refused rather than guessed at. Edits are made through the REST
  API, and the push gate sees the new body.
- The push gate already runs `checkleft`, so callers need no separate
  pre-push `checkleft run`.
- Kill switch: `CUBE_PR_CONFIRM=0` (also `false`/`off`/`no`) skips the
  wait and the extra GitHub read and restores the previous output
  (`confirmation: "disabled"`). `CUBE_PR_CONFIRM_TIMEOUT_SECS` overrides
  the 60-second wait bound, which includes GitHub request time as well as
  polling delays. Real-push calibration is recorded in PR #5224.

### `pr create` / `pr update` push to GitHub, not a local mirror

A cube workspace carries **two** git remotes: a local on-disk mirror
(often named `origin`, pointing at the source clone cube provisioned the
workspace from) and the real GitHub upstream (often named `github`).
This is the opposite of the usual convention, and it is a trap: a push
to `origin` updates the local mirror's ref without ever touching GitHub,
and a same-remote check like `git ls-remote origin <branch>` then reports
the new sha — a convincing false confirmation that the work shipped when
the PR head never moved and CI never re-ran.

`pr create` / `pr update` avoid this in two ways. First, they resolve the push target
by **URL, not by name**: they pick the remote whose URL is a `github.com`
URL (skipping the local-path mirror) and push with an explicit
`--remote <name>`, so the push lands on GitHub regardless of which remote
is called `origin`. Second, they **verify against GitHub's own truth**
after pushing — they read the branch head sha via
`gh api repos/<owner>/<repo>/branches/<branch> --jq .commit.sha` and
asserts it equals the local commit, failing loudly on mismatch. A push
that silently went to the mirror is caught here instead of being reported
as success. If you ever push by hand, mirror this: confirm the push by
reading the PR/branch head sha from GitHub, never by checking the remote
you pushed to.

All external work — every `jj` and `gh` invocation — flows through a
single `CommandRunner` abstraction. The production implementation shells
out (suppressing colour when stdout isn't a TTY); tests substitute a
fake runner, which is why the bulk of the lease/reset/recovery logic is
exercised without touching a real repo. Workspace provisioning can also
run a declarative per-workspace setup file (`.cube/setup.yaml`) whose
steps are gated by run policies and input fingerprints recorded in the
registry, so idempotent first-time setup isn't repeated needlessly.
Each step's `command` is executed with two environment variables injected
automatically: `CUBE_WORKSPACE` (absolute path to the leased workspace
directory the command runs in) and `CUBE_BASE_REPO` (absolute path to the
repo pool's source checkout, i.e. the `source` path from `cube repo info`
— present only when the repo has a source path configured). These let
checked-in setup commands reference machine-independent paths. A step may
set `allow_failure: true` when a non-zero exit is tolerable (for example
copying a gitignored local file that a clean clone will not have). Cube
still records the step as failed, prints a warning naming the step and
the command's stderr, and continues the lease; it does **not** persist
setup state for that step, so the next lease retries it. Omitting the
field (or setting it `false`) keeps the existing fatal behaviour.

```yaml
steps:
  - id: copy-config-secrets
    command: cp "$CUBE_BASE_REPO/backend/config-secrets.toml" backend/config-secrets.toml
    run_when: on-create
    allow_failure: true
```

Every command supports a `--json` mode, making `cube` scriptable: Boss
parses the JSON lease result (workspace path, lease id) to place a
worker, then drives `heartbeat` and `release` over the lease's lifetime.
`cube` has no internal crate dependencies and is not depended on as a
library — it is consumed purely as a binary at the process boundary.

## Consumed bookmark sweep

`boss/exec_*` bookmarks are forgotten once their tip is in `main`, or, for squash merges, once no remote holds the branch and GitHub reports its PR merged or closed with every local commit in the PR head. Checked-out tips, unmerged ancestors of working copies, and bookmarks holding unpushed commits are kept. In-main ancestors of a working copy can lose their bookmark names; the commits remain in main. Each shared store is fetched and swept once per pass, with at most 30 GitHub lookups per round and at least five minutes between lookup rounds, including failed rounds and dry runs. Working-copy ancestors and branches still on a remote are filtered before GitHub lookup.

To switch the GitHub-backed half off, set this in `cube.toml` (or export `CUBE_SWEEP_SQUASH_MERGED_BOOKMARKS=0`):

```toml
[bookmark-gc]
sweep-squash-merged = false
```

## Lease health-scan ordering and probe backoff

During `cube workspace lease`, free healthy workspaces are scanned most-recently-released first (`last_activity_at_epoch_s` descending) so workspaces with current working copies and warm Bazel output bases are probed ahead of older ones, with a persisted per-repo rotation cursor (`free_health_cursor:<repo>`) breaking ties. When a lease-time health probe times out or errors (or stale-working-copy recovery fails), cube records the failure and applies exponential backoff (5m initial, doubling up to 6h) so subsequent leases skip the stuck workspace until the backoff expires or background reconciliation (`cube workspace reconcile` / pool GC) clears it. Skip reasons remain recorded in `workspace.health_check_error`, `workspace.health_scan`, and `workspace.provisioned_no_eligible_free`.

Both behaviours are on by default and can be switched off independently in `cube.toml` or via environment variables (`0`/`false`/`off` to disable, `1`/`true`/`on` to enable; env wins over config):

```toml
[pool]
lease-probe-backoff = false # or CUBE_POOL_LEASE_PROBE_BACKOFF=0
lease-mru-ordering = false  # or CUBE_POOL_LEASE_MRU_ORDERING=0
```

## Stale jj workspace registrations

Every pool workspace is registered in its repo's shared jj store, and a registration keeps its working-copy commit visible, so it is never garbage-collected. Cube forgets the registration when it drops a workspace, and the pool GC pass (and `cube workspace gc`) forgets any other registration in the store that no cube workspace accounts for, including jj workspaces added by hand. Unpublished commits are salvaged first. Turn both off with `reconcile-jj-workspaces = false` under `[pool]`, or `CUBE_POOL_RECONCILE_JJ_WORKSPACES=0`.

## Persistently stuck workspaces

A free workspace that stays quarantined, dirty, or conflicted for 48 hours, or whose `jj status` probe keeps failing for 6 hours, is recovered in the background with a 360-second budget (the network layer's total bound — lease-path reclaim is 5–10 seconds and routinely never starts `jj git fetch`). If recovery fails, cube removes the workspace and its Bazel output base. Healthy idle workspaces are never candidates (warm caches are the point of the pool), leased workspaces are never touched, and a workspace marked `unpushed_work_preserved` is left for the retention path. There is no size-based cap.

The pass runs in the detached `periodic-cleanup` process (spawned from pool GC when candidates exist, retried every five minutes while they remain) and from `cube workspace gc`. It is not on the lease path. Turn it off with `prune-stuck-workspaces = false` under `[pool]`, or `CUBE_POOL_PRUNE_STUCK=0` (also `false`/`off`). Thresholds are `stuck-prune-unhealthy-hours` / `CUBE_POOL_STUCK_PRUNE_UNHEALTHY_HOURS` (default 48) and `stuck-prune-probe-fail-hours` / `CUBE_POOL_STUCK_PRUNE_PROBE_FAIL_HOURS` (default 6). Every prune is audited as `workspace.stuck_pruned` with the reason and age.

## Shared-store upkeep

Every workspace of a repo shares one jj store, so its operation log grows with
every command any worker runs. `cube repo gc <repo>` runs jj's own native
cleanup directly on the store: `jj --ignore-working-copy op abandon ..<cut>`
(keeping operations from the last three days) followed by `jj util gc`. The
periodic pool pass starts it in the background once a day per repo, and again
within the hour when the store was busy or had to defer collection.

Before starting, the pass checks the process table for `jj` processes operating
on this store's workspaces (treating uninspectable processes and `jj` processes
with unreadable arguments as busy). Another repo's workers do not block this
store. If the store stays busy during the check, upkeep skips without modifying
the store and retries within the hour on a later Cube invocation. Cube's own
`jj` commands wait briefly on the maintenance gate (or return retryable exit 75) during `op abandon` and proceed normally during `util gc`; stock `jj`
commands run with no wrappers or shims.

After `op abandon` completes and a single operation head is verified, the pass
runs `jj util gc --expire now` once it observes an instant with no `jj` process
on this store (so pre-abandon commands have exited), while keeping Git's
two-week object grace period and loose refs. If the store stays busy after the
abandon, it falls back to jj's default two-week `jj util gc` and retries within
the hour.

Each pass writes a `repo.store_gc` audit row. `collection` is `immediate` when
the store was maintained, `deferred` when collection fell back to jj's two-week
default, and `skipped` or `concurrent` when the store was busy. Setting
`CUBE_STORE_GC_INDEX=0` (or `false`, `off`, `no`) stops new index-cache removals while interrupted-run recovery stays enabled. It defaults on; see [index cleanup](docs/index-cleanup.md) for the on-disk protocol and diagnostics. Index trouble is reported separately from successful operation maintenance and does not schedule another operation abandon.

`CUBE_STORE_GC=0` (or `false`, `off`, `no`) turns off automatic store upkeep:
the pool pass does not start detached `cube repo gc` children, a busy store
does not schedule an hourly retry or make the next lease run a full pool-GC
pass early, and `cube repo gc` itself stamps the daily interval even when the
store was busy. Manual `cube repo gc` still runs. Setting
`CUBE_STORE_GC_PER_STORE_QUIET=0` (or `false`, `off`, `no`) restores the
host-wide `ps` busy probe instead of per-store process inspection.

## Idle workspace op-log catch-up

Idle free workspaces keep their last-seen `jj` operation id in `.jj/working_copy/checkout`. As sibling workspaces append thousands of operations to the shared store (or store upkeep rewrites old operations), an idle workspace's next `jj status` has to walk the operation DAG back to that recorded operation and can exceed the 3-second pre-lease health-probe budget. Cube runs a detached, low-priority background worker (`cube periodic-catchup`, logged to `periodic-catchup.log`) that brings idle free workspaces current in place (`jj status --no-pager`, plus `jj workspace update-stale` when stale or op-diverged, with a 10-minute per-command timeout) without deleting or recreating the checkout or its warm Bazel output base. Workspaces are reserved while catching up, staggered (`catchup-stagger-ms`, default 500 ms), and skipped without spawning `jj` when the shared store's single operation head has not moved. If a pre-lease probe still times out, cube records the existing lease probe exponential backoff (5 minutes doubling to a 6-hour cap) so subsequent leases skip it immediately and wakes an urgent background catch-up pass that clears the backoff once current.

Turn background catch-up off with `catchup-idle-workspaces = false` under `[pool]` in `cube.toml` or `CUBE_POOL_CATCHUP_IDLE_WORKSPACES=0`. Expired reservations left by a dead catch-up worker are still released once their workspace lock is free. `probe-timeout-backoff = false` / `CUBE_POOL_PROBE_TIMEOUT_BACKOFF=0` disables the urgent catch-up marker; the historical name is retained for compatibility. `lease-probe-backoff = false` / `CUBE_POOL_LEASE_PROBE_BACKOFF=0` controls the single lease backoff schedule independently. The redundant `probe-backoff-initial-secs` setting has been removed. Urgent candidates are refreshed between workspaces and processed in repository and workspace id order before the routine backlog. When catch-up holds a preferred workspace, the lease payload reports `preferred_workspace_skipped.reason = "catchup_in_progress"` and the audit log records `workspace.preferred_skipped`.

The 600-second command timeout remains an uncalibrated operational bound. A read-only audit scan on 2026-12-21 covered 12 log files, 1,194,286 valid events from 2026-10-05T01:45:54Z through 2026-12-21T18:32:18Z, and 41,313 acquired leases, but found zero `workspace.idle_catchup` events. Real stale-workspace catch-up duration and frequency measurements are therefore unavailable; this measurement gap is recorded explicitly. Once live catch-up events exist, measure `duration_ms` (including stale recovery and urgent attempts), count attempts and recoveries over the observation interval, and compare the maximum with the timeout. The synthetic fixture timings and op-log throughput estimate do not establish that margin.

## Recovering a damaged store

To recover a damaged shared jj store, run `cube repo reclone <repo>` after
releasing all its workspaces and stopping tools using its source or workspaces.
This keeps the original store in a timestamped sibling directory, purges the
old workspaces, and clones from the recorded origin. Repo settings, the declared
oldest jj version, and setup inputs are retained. See
[store recovery](docs/store-gc-recovery.md#replacing-a-damaged-store) for details.

## Shared-store transport serialization and release reset controls

All workspaces of a repository share one underlying `.git` directory. Cube serializes its remote-transport subprocesses (`jj git fetch`, `git fetch`, `jj git push`, and `git push`) per shared store with `cube-git-transport.lock` so non-coalesced fetches and branch pushes do not race Git's remote-tracking ref compare-and-swap updates, applies bounded retry backoff (`2s`, `6s`) on transient DNS/SSH failures, and lets `cube workspace release` complete a clean reset onto the store's cached `<main>@<upstream>` during a transient network outage when `--force-reset` is set or local store state already proves `@` holds no unpushed work. Any reset step that fails marks the workspace dirty and records structured `reset_failure` details (`step`, `command`, `outcome`, `exit_code`, `timed_out`, `timeout_secs`, `stderr_excerpt`) on the `lease.released` audit event and JSON output.

The lock is held only for the remote-transport subprocess. Workspace-local recovery (`jj workspace update-stale`, `jj git init --colocate`) runs without it. Waiters emit a stderr heartbeat every 15s (the same interval as subprocess heartbeats) and record `workspace.git_transport_lock_wait` with the wait duration only after contention. A lock-wait timeout on release is eligible for the cached-upstream fallback under the same `--force-reset` / locally-proven-reusable guard as a fetch timeout.

Push subprocesses use `CUBE_PUSH_TIMEOUT_SECS` (300s by default); force-with-lease pushes are never retried. Release fetches share a 15s deadline across coalescing, lock waits, attempts, and backoff. The entire reset has 25s, leaving 5s before the shortest engine release timeout for recording state and returning. Lease fetches share a deadline of the lock wait plus one fetch timeout, capped at 60s within the engine’s 90s lease budget. On lock-wait or fetch-deadline expiry, a lease resets onto cached upstream state and records `workspace.lease_reset_cached_upstream`; reclaimed leases still check for unpushed work before resetting.

Runtime switches under `[pool]` in `cube.toml` (and matching environment overrides):

```toml
[pool]
serialize-git-transport = true            # CUBE_SERIALIZE_GIT_TRANSPORT=0 disables
git-transport-lock-wait-secs = 300        # CUBE_GIT_TRANSPORT_LOCK_WAIT_SECS
git-transport-lock-wait-lease-secs = 30   # CUBE_GIT_TRANSPORT_LOCK_WAIT_LEASE_SECS (lease-path fetch)
network-retry-backoff-ms = 2000           # CUBE_NETWORK_RETRY_BACKOFF_MS=0 disables backoff
expanded-network-retry = true             # CUBE_EXPANDED_NETWORK_RETRY=0 selects the narrower transient signature list and StaleRecoveryFailed wrapping
release-cached-upstream-fallback = true   # CUBE_RELEASE_CACHED_UPSTREAM_FALLBACK=0 disables
```
