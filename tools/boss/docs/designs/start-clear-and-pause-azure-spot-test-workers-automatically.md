# Spot test workers: a hub-side controller starts, clears and pauses them

- Date: 2026-12-24
- Status: proposed; no controller, host or Azure changes implemented
- Provenance: Azure Spot test-worker trial on `horza`, 2026-12-22 to 2026-12-24; every step below has passed when run by hand
- Code baseline inspected: `66efacda` on `main`
- Related guidance: [CI worker runbook](../../../remote-execution/runbooks/ci-worker-runbook.md) (steps E10, J20 to J27, L7 to L10, N9, N10), [fleet release](../../../remote-execution/nativelink/release/README.md) ("Ephemeral elastic Spot workers"), [workload metrics](../../../remote-execution/nativelink/workload-metrics.md), [hub connectivity readiness](../investigations/azure-nativelink-hub-connectivity-readiness-2026-12-22.md), [test-only routing](../investigations/nativelink-linux-spot-test-only-routing.md), [spinyfin/nativelink#6](https://github.com/spinyfin/nativelink/pull/6), `mono#5371`, `mono#5381`, `mono#5550`

Today a person has to notice that Linux CI is queueing, start an Azure Spot VM, walk it through a four-step qualification that takes up to twelve minutes, and remember to stop it afterwards. Nobody does that at the moment a queue forms, so the Spot workers add capacity only during supervised trials, and a VM that someone forgets costs about $0.17 an hour until they remember. This design adds a small controller on the hub machine that does those steps itself: it starts a worker when Linux tests are waiting behind a full local fleet, qualifies it, lets it take tests, drains and deallocates it when CI goes quiet, and repeats the qualification after an eviction or a hub restart. When it is fully in place, Linux CI gets up to 32 extra test slots during busy periods without anyone touching a terminal, the monthly bill has a ceiling the controller enforces from its own records, and every failure leaves the local fleet working exactly as it does now.

## Scope vs. the ask

### 1. What was asked

> Bring the Azure Spot NativeLink test workers online when Linux CI is queueing, qualify them without a person, recover them after eviction or a hub restart, and pause them when quiet, within a monthly spending cap.

### 2. What this design solves

All of it, for both `horza` and `balveda`, with one controller on `headcrash` built from systemd timers and the already reviewed runbook scripts. It also covers the surrounding decisions the goal implies: the off switch, the behaviour when the controller itself fails, alerts, and the rollout from record-only to acting.

### 3. Scope changes

- **Decision S1 (addition): move the qualification helpers out of the runbook and into repository files.** `spot-admin.py`, `spot-requalify.sh`, `spot-probe.sh` and `check-spot-admission.py` exist today only as heredocs inside runbook steps J24 to J26. An unattended path cannot reuse a script that lives in a markdown file, and a second copy would drift. The first PR moves them to files that both the runbook and the controller use. Rejecting this means the controller carries its own copies.
- **Decision S2 (narrowing): the exact "tests are queued" number is deferred.** The hub does not export how many queued actions are Spot-eligible tests. Version 1 starts on a proxy built from series that exist today, and measures how often the proxy is wrong before it is allowed to act. The exact gauge needs a change to the NativeLink fork and an approved hub release; It is left out of the task breakdown, because it spans two repositories and is worth planning only on evidence. Its outline and the trigger for taking it up are under [Signal](#signal).
- **Decision S3 (addition outside the controller): an Azure-side daily auto-shutdown per VM.** Nothing on `headcrash` can stop a VM when `headcrash` itself is down, and the VM may hold no Azure credentials. A daily Azure schedule, created once by the owner, is the only backstop that survives the loss of the hub machine. It is an owner action, not a PR.
- **Decision S4 (size): ten PRs, about 10,000 estimated changed lines over about 95 file edits.** That is at the upper end of what one project should carry, and more than "a timer plus existing scripts" suggests. A smaller first version would not meet the goal: without clearing or pausing a person stays in the loop, and without the cap, the off switch, the watchdog and the alerts the result is not safe to leave unattended, which is the point of the project. Roughly half the lines are tests against a fake hub, a fake `az` and a fake `ssh`, because no step may meet a real VM for the first time while unattended, and about 600 are existing scripts being moved. The one PR that could wait is version catch-up (about 800 lines), at the cost of a person running J20 after each worker release.

### 4. Not delivered

- Creating `balveda`, the Azure identity, or any other Azure resource. These are owner actions, listed under [Owner-only actions](#owner-only-actions).
- Shaping or rate-limiting traffic on the home upload link. The design spaces starts so the link stays inside its budget; it does not throttle.
- Sending compiles, macOS work or anything other than Linux tests to Spot.
- A second region or a fallback VM size when East US has no Spot capacity.
- The hub change that would give an exact queued-tests number and a readable spillover switch (Decision S2).

## Verdict

Run a timer-driven controller on `headcrash` as the `bduff` user: a one-minute `tick` that reads Prometheus, the hub's loopback admin API and the Azure power state, decides with one pure function, and hands long steps (start and clear, re-clear, drain and pause) to one systemd job per VM. Start on "Linux work has been queued for three minutes while the local Linux workers are full and tests are running", pause after thirty quiet minutes, never stop a worker the hub still counts as running an action. Run the pinned test probe on every new connection and the five-minute compile refusal only when the routing fingerprint changed or a week has passed. Enforce one monthly cap for both VMs from the controller's own hours ledger; recommend $75. Three independent layers stop a forgotten VM: the tick, a separate watchdog timer that deallocates on a stale lease, and an Azure daily auto-shutdown. Roll out record-only first, then `horza`, then `balveda`.

## Goals

- A Spot worker is taking Linux tests within about seven minutes of a queue forming (about twelve after a hub or version change), with no person involved.
- A worker is deallocated after about thirty quiet minutes, and never while the hub counts a test as running on it.
- After an eviction, a hub restart, a hub release or a worker release, each VM returns to service by itself or stays deallocated and says why.
- Total monthly spend for all Spot VMs, disks included, stays under one configured cap that the controller enforces without Azure cost data, once the VMs are in `act` mode. A VM that a person runs by hand in `off` or `record` mode is counted and alerted on, not stopped.
- Controller death, a hang, loss of the hub, or loss of `headcrash` cannot leave a VM running and charging for longer than a stated bound.
- `horza` and `balveda` have independent state. The controller works with only `horza` present, and a third VM needs configuration and Azure quota, not code.
- The runbook keeps working by hand at every stage.

## Non-goals

- Replacing the runbook. First creation of a VM, first qualification (J20 to J27) and the soak gate (L10) stay manual.
- Changing what Spot is allowed to run. Routing policy stays in the hub (`spot_spillover` in `hub.json5`, [spinyfin/nativelink#6](https://github.com/spinyfin/nativelink/pull/6)).
- Any change to the existing exclusions: Spot VMs stay out of the static `hosts` list in `release/hosts.json`, `prometheus/prometheus.yml`, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, `NL_HEALTH_EXPECTED_WORKERS` and `CI_LINUX_SANDBOX_STATUS_URLS`; they get no Buildkite agent, no push keys and no Azure identity; the hub admin API stays on loopback.
- A general autoscaler. Two named VMs, a fixed size, one region.

## Alternatives considered

### Azure-native autoscaling (rejected as the controller; kept for two backstops)

A VM scale set with autoscale rules, or an Azure Automation or Logic App schedule that starts and deallocates the VMs.

- **It cannot see the signal.** The queue and the worker list are on `headcrash` loopback only (`127.0.0.1:50071` admin, `127.0.0.1:9090` Prometheus), and repository policy forbids rebinding the admin API. Azure autoscale reads VM metrics such as CPU, which are zero on a deallocated VM, or custom metrics that something on `headcrash` would have to push. That something is a controller on `headcrash`.
- **It cannot clear a worker.** Every new connection starts quarantined. Clearing needs the loopback admin API and SSH to the worker. A VM that Azure started is running, charging and taking no tests until a hub-side process clears it.
- **Scale sets create and delete instances with generated names.** The hub admits only the names listed in `spot_spillover.spot_hosts` and `ephemeral_hosts`, and each new name needs an approved hub release. The identity is required to be unable to create, resize or delete anything.
- **Its spending control is late.** Azure cost data arrives 8 to 24 hours late (runbook A17), and a budget alert does not stop anything.

Azure keeps the two jobs it is good at: the per-VM budget emails that already exist, and the daily auto-shutdown in Decision S3.

### Start on Buildkite queue depth (rejected as the trigger; logged for comparison)

`buildkite-agent-metrics` and `buildkite_oldest_waiting_job_age_seconds` are already scraped on `headcrash`.

- They count jobs waiting for a Buildkite **agent**. Spot VMs run no agent and must not; they add remote-execution slots. A job waiting for an agent has not started Bazel and has queued no action a Spot worker could take.
- The condition Spot relieves is the opposite one: agents are busy, their builds are running, and the hub's Linux slots are full. In that state the Buildkite queue can be empty.
- Developer and agent builds that use the same hub never appear in Buildkite at all.

Buildkite depth could lead the hub queue by a few minutes, because jobs are scheduled before their actions queue. The record-only log stores `buildkite_oldest_waiting_job_age_seconds` beside every decision so that lead can be measured. It is not used to act until that measurement exists.

### Leave the VMs running

About $250 a month for two VMs against a suggested cap of $50, and it removes nothing: clearing after eviction and after every hub restart still needs to be unattended.

### One long-running daemon

A single service holding state in memory. Rejected for a timer and per-VM jobs: a hang in one VM's step would stall the other VM and the spending check unless the daemon grew its own supervision, while systemd already bounds a oneshot with `TimeoutStartSec` and restarts nothing that should not be restarted. Timers are also the existing pattern on `headcrash` (`nativelink-macos-hub-health.timer`).

### Extend the release controller or the hub health check

`release/controller.py` runs from Buildkite jobs as `nativelink-publisher` under `fleet.lock` and has no loop. `hub-health.sh` "only reports, never restarts the hub". Giving either one Azure credentials and the power to start machines changes what they are; a separate program with a separate credential keeps each one's blast radius as it is.

### Let the VM stop itself when idle

A VM can only shut down its operating system, which leaves it "stopped" and still billed. Deallocating needs an Azure identity on the VM, which is forbidden.

## Chosen approach

### Shape

```mermaid
flowchart LR
  timer[tick timer, 60 s] --> tick[tick: observe, decide, record]
  tick -->|reads| prom[Prometheus 127.0.0.1:9090]
  tick -->|reads| admin[hub admin 127.0.0.1:50071]
  tick -->|reads| az[Azure power state]
  tick -->|starts| job[job per VM: start, clear, drain, pause]
  job -->|start, deallocate| az
  job -->|quarantine, drain, spillover| admin
  job -->|ssh over Tailscale| vm[Spot VM]
  wd[watchdog timer, 5 min] -->|deallocate on stale lease| az
  tick --> state[state file, ledger, decision log]
  state --> exporter[worker-slots-exporter] --> alerts[Grafana rules]
```

- **`tick`** is a oneshot user unit fired every 60 seconds with a 45-second limit. It gathers observations, calls `decide(config, observations, state)`, writes the decision and the reason to an append-only log, updates the state file and the hours ledger, and starts a per-VM job when one is needed. It never waits for a long step.
- **`decide`** is a pure function with no I/O. The same function runs in the replay tool, in record-only mode and in acting mode, so what was validated is what acts.
- **Per-VM job** (`nativelink-spot-job@<host>.service`) performs one sequence for one VM and exits. A hang is bounded by the unit's time limit and cannot block the tick or the other VM.
- **Watchdog** is a separate timer with its own short program. It shares only the state file and the Azure credential with the controller.
- **`spotctl`** is the one command-line tool: `status`, `off`, `on --hours N`, `auto`, `replay`, `readiness`, and `run <start|clear|pause> --host H`, which runs one job in the foreground for supervised use by hand.
- Everything is Python 3 standard library plus the `az` CLI, like the release controller and the exporter. Azure calls use `az vm start`, `az vm deallocate` and `az vm get-instance-view`, the same commands the runbook uses, with a private `AZURE_CONFIG_DIR` so the restricted login is never anyone's default.

Every action is idempotent and derived from what is observed now (Azure power state, the hub's worker list, the state file), so a tick or job that dies is simply continued by the next one.

### Per-VM state

```mermaid
stateDiagram-v2
  [*] --> absent
  absent --> paused: VM exists in Azure
  paused --> starting: wanted
  starting --> clearing: worker connected, quarantined
  starting --> backoff: no capacity
  clearing --> released: checks pass
  clearing --> held: checks failed twice
  released --> clearing: new connection or hub restart
  released --> draining: quiet, cap, or off
  draining --> released: demand returns
  draining --> paused: zero actions, stopped, deallocated
  released --> backoff: evicted
  backoff --> starting: delay passed, still wanted
  backoff --> held: repeated eviction
  held --> paused: operator runs auto
```

Two more states sit outside the diagram. `manual` means the VM is running and the controller did not start it: the controller counts its hours and shows it in `status`. The start signal, the quiet period and the eviction rules do not apply to it, and it stays `manual` until it is next seen deallocated. Two safety rules take priority over that; see [Manual VMs: which rule wins](#manual-vms-which-rule-wins). `needs_upgrade` means the worker's version is behind; see [Hub restarts and releases](#hub-restarts-and-releases).

Each VM has its own state record, its own job unit, its own backoff timers and its own failure counters. Four things are deliberately shared: the spillover switch (it is global in the hub), the clearing lane, the spending cap and the upload link.

Each VM has a configured mode: `off`, `record` or `act`. `balveda` stays `off` until it exists. A VM that Azure reports as not found is `absent`, which is a normal state and not an error.

**Act mode is gated.** A VM configured `act` is treated as `record` until every safeguard exists, and `spotctl status` names what is missing. The gate passes only when all three hold:

- The installed controller contains clearing, drain and pause, the cap, the off switch and the watchdog. Each of those PRs adds its name to one list in the code and the gate checks that list, so a checkout part-way through the task breakdown cannot start a VM by itself.
- A cap is configured.
- The watchdog has completed a pass in the last ten minutes.

`spotctl on` is refused under the same conditions. `spotctl run`, which a person runs in the foreground, is not gated: it is how each job is exercised as its PR lands. A VM started with `spotctl run start` gets a lease like any other controller start. The gate ships in the PR that adds starting, which is the first one able to change a VM.

#### Manual VMs: which rule wins

| Situation                                                             | What happens to a `manual` VM                                                  | Why                                                                                                                                                                                                             |
| --------------------------------------------------------------------- | ------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Start signal, quiet period, eviction and backoff rules                | Nothing.                                                                       | It belongs to the person who started it.                                                                                                                                                                        |
| `spotctl off`                                                         | Spillover goes off, so it gets no new tests. It is not drained or deallocated. | Off stops the controller's work; it does not undo a person's. `status` and the "running without work" alert still show the VM.                                                                                  |
| Cap reached, VM mode `act`                                            | Drained and paused like any other VM. The alert names it.                      | The cap wins. Manual hours count toward it, and it is the one promise with no exception.                                                                                                                        |
| Cap reached, VM mode `off` or `record`                                | Nothing. The "cap reached" alert fires.                                        | In these modes the controller changes nothing. This is manual operation as it is today, with the Azure budget emails behind it.                                                                                 |
| Watchdog, state file readable                                         | Nothing.                                                                       | A `manual` VM has no lease to expire.                                                                                                                                                                           |
| Watchdog, state file missing or unreadable, VM mode `act`             | Deallocated.                                                                   | Failing safe wins. The watchdog cannot tell a manual VM from one the controller started, and in `act` mode an unknown running VM is assumed to be the controller's. The cost is one interrupted manual session. |
| Watchdog, state file missing or unreadable, VM mode `off` or `record` | Nothing.                                                                       | The controller starts nothing unattended in these modes, and a supervised `spotctl run` has a person watching.                                                                                                  |

A person who wants no interference at all sets the VM's mode to `record` before starting it by hand. The runbook's N9 step says so.

### Signal

**What is used.** The first VM is wanted when all three of these hold for three consecutive minutes:

1. The local Linux workers are full: local-tier running actions divided by local-tier slots is at least 0.90 (`nativelink_pool_worker_running_actions_by_tier` and `nativelink_pool_worker_slots_by_tier` with `os="linux"`, `tier="local"`).
2. Linux work is waiting at the hub: `nativelink_workload_queue_oldest_age_seconds{platform="linux"}` is at least 60.
3. Tests are part of the current load: at least one Linux test finished executing in the last ten minutes (`nativelink_workload_action_actions_total{platform="linux",group="test",outcome="executed"}`).

Condition 2 is the real trigger. One CI build at `--jobs=64` fills 64 of the 65 local slots without queueing anything at the hub, because Bazel holds the rest back itself, so "local is full" alone is true for much of every build. A hub queue older than a minute means two or more builds overlap. Queue age is used instead of queue depth because the depth gauge is a snapshot of the last matching pass and can include actions that pass just dispatched.

**What is missing.** Three things, all in the hub:

- A count and oldest age of queued actions **by Spot eligibility**. The hub decides `spot_eligible` for every action at admission but exports the queue only per platform. The proxy cannot tell a queue of compiles from a queue of tests.
- Any queue series by action type. The per-type series (`group="test"`) are charged when a slot is released, so they describe what just finished, not what is waiting.
- A way to **read** the live spillover switch. It can only be set.

**What the gap costs.** A start during a compile-only queue is a false start. It is bounded by the minimum run: about 35 minutes of one VM, roughly $0.10. In a normal Bazel build tests follow compiles, and a VM needs about four minutes to become useful, so starting during the compile phase often lands the worker just as tests begin. Record-only mode measures the false-start rate (see [Rollout](#rollout)); the hub change below is taken up only if that rate is too high.

**The hub change that would close the gap, and when to plan it.** It is not in the task breakdown. It is three pieces of work in two repositories: in the NativeLink fork, export the count and oldest age of queued actions by Spot eligibility, add a read endpoint for the spillover switch, and label the action counters by worker tier; in this repository, bump the fork pin and ship an approved hub release; then switch `decide` and the replay tool from the proxy to the exact gauge. Plan it if record-only mode shows that fewer than two thirds of would-be starts were useful, or if a hand-set spillover switch being overwritten causes trouble in practice.

**Once a VM is released, exact signals exist.** The hub's worker list gives `running_actions` per worker. Decisions to pause, and to add the second VM, use that exact number from the admin API, not Prometheus.

If Prometheus cannot be read, or a series is absent, nothing is started. Running VMs carry on under the pause rules, which do not depend on Prometheus.

### Start and stop rules

Defaults, all in one configuration file:

| Setting           | Default                  | Purpose                                    |
| ----------------- | ------------------------ | ------------------------------------------ |
| Start hold        | 3 minutes                | The signal must hold this long.            |
| Minimum run       | 30 minutes after release | A started VM is not paused sooner.         |
| Quiet period      | 30 minutes               | Idle time before a pause.                  |
| Pause spacing     | 10 minutes               | At most one pause decision in this window. |
| Restart cooldown  | 10 minutes after a pause | No immediate restart of the same VM.       |
| Daily start limit | 8 per VM in 24 hours     | A hard stop on flapping.                   |

A VM is **quiet** when the hub reports zero running actions on it. Because the hub prefers local workers and uses Spot only when they are full, a Spot worker with no actions for thirty minutes means the local fleet was not full for thirty minutes.

A quiet-period pause can be cancelled. If the start signal returns while a VM is still draining and its worker service has not been stopped, the controller removes the drain mark and the VM is back in service with a warm cache.

**How the thresholds are checked before they act.** `spotctl replay` runs `decide` over the Prometheus data already recorded on `headcrash`, one step per minute, and prints: starts per day, VM-hours and dollars per month, the share of queued minutes that would have had a released worker, false starts, restarts within thirty minutes of a pause, and how often the second VM would have run. Replay stands in for "the VM is idle" with "the local Linux tier is not full", since Spot receives work only when it is. It cannot model the queue shrinking because Spot helped, so it overstates running hours slightly, which errs on the side of spending.

This is a study that **validates** the defaults, not one that chooses between designs. The thresholds are accepted when a replay over at least 14 days, of which at least 10 are working days, shows projected spend inside the cap, at least two thirds of starts followed by a Linux queue with tests still running five minutes later, and no more than one restart-after-pause per week. If it fails any of these, the configuration values change and the replay is run again; the code does not. How much history `headcrash` Prometheus keeps is not recorded in the repository. The tool prints the span it found and gives no verdict on less than 14 days, in which case record-only mode supplies the data instead.

Replay also prints how long queue episodes last. A worker is useful about seven minutes after a queue forms. If most episodes are shorter than that, the start hold should come down, and replay is where that shows.

### Clearing without a person

One job, `clear`, built from the reviewed scripts in the order the runbook uses:

1. Check the worker's version against the hub; go to `needs_upgrade` if it is behind.
2. Make the routing attestation on `headcrash` from the clean `main` checkout (`spot_routing_attestation.py`, read-only). If it differs from the one on the VM, install it and restart the worker service so the admission check runs against it.
3. Wait for the worker to appear in the hub's list, quarantined, and note its worker ID.
4. Set spillover on (J26). The call is idempotent.
5. Run the pinned test probe (`spot-probe.sh probe`, 15 tests, about 55 seconds).
6. If a full check is due, run the pinned compile and require its refusal (`spot-probe.sh refuse-compile`, about 5 minutes).
7. Release the quarantine, only if the worker ID is still the one probed.
8. If a full check is due, run the compile refusal again after release (J27). On failure, quarantine the worker again at once.

A failed clearing is retried once after five minutes. A second failure puts the VM in `held`: it stays quarantined, is deallocated so it does not charge, and raises the "clearing failed" alert with the step that failed.

**When the compile refusal runs.** The pinned test probe runs on every new connection, always. The compile refusal runs when the **routing fingerprint** differs from the one this VM last passed, or when seven days have passed since its last full check. The fingerprint is: hub binary version, hub configuration hash, hub process start time, worker configuration hash, worker binary version and the attestation producer hash. All but the start time are fields the attestation already records.

- This matches reviewed practice. The runbook's own reconnect helper, `spot-requalify.sh`, used after every restart, eviction and hub restart (L7, L8, L9, N9), runs the test probe and the release and not the compile refusal. The compile refusal appears only in first qualification (J25, J27). The design is stricter than the runbook, since it repeats the refusal after every hub restart and weekly.
- **Gained:** a plain start or eviction recovery is useful in about four minutes instead of nine, and frees the clearing lane in one minute instead of eleven. With a thirty-minute minimum run, five minutes is a sixth of the shortest useful run.
- **Lost:** a change that makes the hub hand compiles to Spot while the hub binary, hub configuration, hub process, worker configuration and worker binary are all unchanged would be found up to seven days later instead of at the next connection. No such path is known: the refusal is decided by the binary from its configuration, and the two live switches gate only Spot-eligible tests.

**The clearing lane.** One clearing runs at a time, enforced by a lock. Each probe is pinned to one worker, so two trials would not take each other's actions, but a compile refusal parks an unschedulable action in the hub queue for five minutes and overlapping two of them makes a failure harder to read. After a hub restart with both VMs running, the first is back in service after about seven minutes and the second about twelve minutes later. The second VM waits quarantined in that time, which costs about three cents.

### Draining

**Invariant: the worker service is stopped only when the hub reports zero running actions for that worker on two consecutive reads, or when the hub's own execution limit has passed.**

The pause job follows runbook L7 with `RESUME=0`: mark the worker draining through the admin API so it receives nothing new, poll the worker list until `running_actions` is zero, stop the worker's user service over SSH, confirm the worker has left the hub's list, deallocate, and confirm Azure reports `VM deallocated`. The wait is bounded at 2,700 seconds, which is the hub's `max_action_executing_timeout_s`: an action older than that has already been abandoned by the hub, so stopping then kills nothing the hub still counts.

Because the worker service is stopped cleanly first, a controller pause never appears to the hub as a silent worker and never counts toward the hub health check's forced-eviction limit.

One exception is stated plainly: the watchdog and the Azure auto-shutdown do not drain. They are failure paths. To the hub they look like an eviction, and the hub retries the affected tests on local workers.

### Eviction

An eviction is detected when a VM the controller believes is running reports `VM deallocated` with no pause issued, or when its worker leaves the hub's list and the VM cannot be reached. An owner deallocating by hand looks the same; an owner who wants it to stay down runs `spotctl off --host <host>`.

- **Recovery.** If the VM is still wanted, start it again after a delay and clear it. The local data disk is empty after any deallocation, so this is always a cold start.
- **Backoff.** Delays of 10, 20 and 40 minutes. The ten-minute floor keeps each VM to one eviction per ten-minute window, so both together stay at the two silent-worker evictions per 600 seconds that the hub health check tolerates (`NL_HEALTH_MAX_FORCED_EVICTIONS=2`). If two Spot evictions have already happened in the last ten minutes across both VMs, no VM restarts until the window clears.
- **Retry limit.** Three evictions of one VM within two hours put it in `held` for six hours and raise the "repeated eviction" alert. This is the runbook's rule ("leave the VM deallocated until capacity stabilizes") with numbers.
- **No capacity.** When `az vm start` is refused for lack of Spot capacity, the VM goes to `backoff` with the same delays, then retries hourly while it is still wanted. No alert is raised, because there is nothing for a person to do; `status` shows `no capacity since <time>`. The local fleet carries the load as it does today. A failed start is not charged to the ledger.
- **Independence.** One VM's backoff never delays the other. If the preferred VM is in `backoff` or `held`, the other one starts first.

### Hub restarts and releases

**Detecting a restart.** Each tick reads the hub's worker list. A VM whose worker ID is not the one that was cleared, or whose worker is quarantined, needs clearing. That single rule covers a hub restart, a worker restart and a reconnect after a network break. A changed `nativelink_hub_start_time_seconds` also changes the routing fingerprint, so the clearing that follows a hub restart is a full one.

**Who turns spillover back on.** The controller does, as step 4 of every clearing, when at least one VM is in `act` mode and `off` is not set. A hub restart resets the switch to off; the next clearing sets it on again. With spillover on and no worker released, nothing is routed to Spot, because quarantine still blocks every worker that has not been cleared.

**A known conflict with manual use.** Because the hub cannot report the switch, the controller cannot tell that a person turned spillover off by hand (the runbook's quick off, N9). It would turn it on again at the next clearing. The rule is therefore: **the off switch is `spotctl off`**, which sets spillover off and stops the controller from setting it on. The runbook's N9 text changes to say so in the same PR that adds the command. The deferred read endpoint removes this conflict.

**Staying out of a hub rollout.** A gated hub rollout records a pending release in `~/nativelink-macos-hub/hub-release-state.json`, which the `bduff` user can read, and then watches the hub for 300 seconds. While a release is pending, and for 300 seconds after any hub start, the controller starts nothing, clears nothing and pauses nothing. It does not read `~nativelink-publisher/nativelink-release/`, which belongs to another account. A worker rollout does not involve the Spot VMs and needs no fence; if it briefly reduces local capacity and tests queue, starting a Spot worker is the right response.

**Catching up a paused VM.** The automatic worker rollout skips Spot VMs because they are not static hosts, and the admission check refuses a worker whose binary version differs from the hub version in its attestation. So the first clearing after a hub release that changes the NativeLink version finds the VM in `needs_upgrade`. The catch-up step installs the worker binary from the release the running hub was installed from. That release is already verified and staged on `headcrash` under `~/nativelink-macos-hub/releases/<version>` by the hub rollout, so nothing is downloaded and no new credential is needed. It verifies the bundle manifest on the VM, checks that `nativelink --version` matches the hub, writes `release-state.json`, and restarts the worker. It is the same script as runbook J20, moved into the repository, with the bundle source changed from a laptop download to the staged copy.

Until that step is built, a VM in `needs_upgrade` is not started automatically; it raises one alert naming J20 as the fix. That is the behaviour the catch-up PR replaces.

### Where it runs, and its credentials

**On `headcrash`, as the `bduff` user**, as systemd user units. Lingering is already enabled for that account and the hub health timer already runs this way. The controller needs the loopback admin API, Prometheus, the hub's release state and the clean `main` checkout the attestation requires; all of them are on that machine and readable by that account.

- **Install** is a manual `install.py` in the pattern of `buildkite-metrics`: it copies the programs and unit files, and does not start, stop or enable anything. Updating the controller is a pull of the checkout and a rerun of the installer by the owner. It is not coupled to hub releases.
- **Azure identity.** A service principal with a custom role that has exactly four actions: `Microsoft.Compute/virtualMachines/read`, `.../instanceView/read`, `.../start/action` and `.../deallocate/action`. It is assigned on each VM's own resource group (`ci-spot-<host>`), which holds only that VM and its disk, network interface and address. With no write or delete action, the wider scope adds no power, and it survives a rebuild of the VM. The controller uses `az vm get-instance-view` because `az vm show --show-details` also reads network resources, which the role does not allow.
- **Where the secret lives.** In a mode `0600` file inside a mode `0700` directory outside the checkout, as the Buildkite metrics token already does. The Azure VMs hold no credentials of any kind.
- **SSH.** The `bduff` account on `headcrash` needs SSH to each VM over Tailscale, which today only the laptop uses.
- **If the secret expires**, starts fail, nothing runs, and the "controller cannot act" alert fires after an hour. The watchdog shares the credential, which is why the Azure auto-shutdown exists as a layer that does not.

### Spending cap

**One cap for all VMs, disks included, enforced from the controller's own ledger.**

- **Ledger.** Each tick adds the elapsed time to every VM that Azure reports in any state other than deallocated, including `manual` VMs, VMs that are "stopped" but not deallocated, and VMs whose state cannot be read after last being seen running. A gap in ticks is charged in full if the VM was running at both ends. The ledger errs toward overcounting.
- **Where it is enforced.** On VMs in `act` mode. A VM in `off` or `record` mode is run only by a person: its hours are counted and the alert fires, but the controller changes nothing. The cap is therefore a ceiling on total Spot spend once every existing VM is in `act` mode, which is the steady state. Before that it is a ceiling on what the controller itself can spend, plus a count and an alert for the rest.
- **Month to date** = hours × hourly rate + a fixed monthly amount per existing VM (about $13 for the disk and address), charged in full from the first day of the calendar month.
- **At the cap.** No VM is started if the remainder is less than one minimum run plus one drain. When month to date reaches the cap minus a $0.30 reserve, every running VM in `act` mode is drained and paused, `manual` ones included, the "cap reached" alert fires once, and nothing starts until the month ends or the owner raises the cap. The reserve covers the worst case of both VMs draining for the full 45 minutes. `spotctl on` does not override the cap.
- **The Azure budget emails stay** as a second line. They do not stop anything.

**What a cap buys.** At $0.17 an hour, with both disks costing $26 a month:

| Monthly cap  | Left for running | VM-hours | Per working day (22 a month)             |
| ------------ | ---------------- | -------- | ---------------------------------------- |
| $50          | $24              | 141      | 6.4 VM-hours, or both VMs for 3.2 hours  |
| $75          | $49              | 288      | 13.1 VM-hours, or both VMs for 6.5 hours |
| $100         | $74              | 435      | 19.8 VM-hours, or both VMs for 9.9 hours |
| Never paused |                  | 1,460    | about $250                               |

With `horza` alone the fixed cost is $13: $50 buys 218 hours and $75 buys 365.

**Recommendation: $75.** $50 was sized for one VM, where it bought 218 running hours. A second disk takes $13 of that before anything runs, so the same $50 buys 141 hours across twice the capacity. $75 buys 288 VM-hours, enough for both VMs through a six-hour busy stretch every working day. Replay and record-only mode report the hours the rules would actually have used; the number should be revisited once against that, before `balveda` joins.

**The rate is only as true as the price.** Both VMs are created with `--max-price -1`, which lets the Spot price rise to the on-demand price, several times $0.17. The ledger cannot see the price. For the cap to be a real ceiling, the VMs need a fixed maximum price and the ledger must charge at it. See question 3 below.

### Off switch and override

All on `headcrash`, one command each:

- **`spotctl off [--host H]`** sets spillover off at once so no new test goes to Spot, then drains and pauses the VMs the controller runs. A `manual` VM gets no new tests but is not drained or deallocated. Nothing starts again until `spotctl auto`. Tests already running on Spot finish.
- **`spotctl on --hours N [--host H]`** starts and clears regardless of the signal and holds the VM running until the time is up, then returns to automatic. It overrides the signal, the quiet period and any `held` state. It does not override clearing or the cap, and it is refused until the [act gate](#per-vm-state) passes.
- **`spotctl auto [--host H]`** returns to automatic and clears `off`, `on` and `held`.
- **`spotctl status`** prints, per VM and in total: state, the reason for the last decision, the time in that state, hours and dollars this month, the cap and what remains, the last full check, and any override with its expiry.

For an emergency the Azure portal and `az vm deallocate` still work; the controller sees the result as an eviction and, if `off` is set, leaves it down.

### Failing safely

Three layers, each independent of the one before:

1. **The tick** is a oneshot with a time limit, fired by a timer, with all state on disk. A crash or a hang costs one minute.
2. **The run lease and the watchdog.** Every running VM has a lease in the state file, 15 minutes long, which the tick renews only when it has completed a full pass and can reach the hub's admin API. A separate timer runs every five minutes with its own short program. For any VM that Azure reports running and whose lease has expired, it deallocates the VM and records why. It also records each completed pass, which the [act gate](#per-vm-state) requires. This covers a dead controller, a hung controller, a broken timer and a hub that has been unreachable for 15 minutes, in which case a Spot worker can take no tests anyway. `manual` VMs have no lease and are left alone while the state file can be read. If it is missing or unreadable, the watchdog deallocates every running VM whose configured mode is `act`, manual or not, and leaves VMs in `off` or `record` mode alone. If the configuration cannot be read either, the watchdog knows no VM names: it fails without deallocating, the "controller cannot act" alert fires, and layer 3 is what stops the VM. Worst case: about 20 minutes of running per VM.
3. **Azure daily auto-shutdown** (Decision S3). If `headcrash` is powered off or off the network, neither layer above runs, and the VM cannot stop itself. A per-VM Azure schedule deallocates it once a day at a quiet hour. Worst case: 24 hours × 2 VMs × $0.17, about $8. When the controller is healthy and the VM is busy at that hour, the shutdown looks like an eviction and is recovered as one. The owner verifies once that the schedule deallocates the VM and does not merely stop it.

Behind all three, the existing Azure budget emails at 50, 80 and 100 percent.

Two rules keep a degraded controller from spending: missing or unreadable data can never start a VM, and a hub that cannot be reached is a reason to stop one.

### Alerts

Only conditions where a person must act:

| Alert                 | Fires when                                                                                                                                                     |
| --------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Clearing failed       | A VM is `held` after two failed clearings. Names the step.                                                                                                     |
| Repeated eviction     | A VM is `held` after three evictions in two hours.                                                                                                             |
| Cap reached           | Month to date reached the cap and the VMs were paused. Once a month.                                                                                           |
| Running without work  | A VM has been running for 20 minutes without being released, or is released and idle while the local Linux tier has been full with work queued for 10 minutes. |
| Needs upgrade         | A VM is wanted but its worker version is behind and catch-up is unavailable or failed.                                                                         |
| Controller cannot act | No completed tick for 5 minutes, Azure unreadable for an hour, the watchdog deallocated something, or it has not completed a pass for 15 minutes.              |

No alert for a normal start or pause, a single eviction, or missing Spot capacity.

**How they are raised.** The controller writes its state file; `worker-slots-exporter.py` reads it and exports `nativelink_spot_controller_*` series, as it already does for the release state files written by the hub rollout. Grafana rules `nl-spot-*` sit beside the existing `nl-hub-*` rules in `grafana/alerting/nativelink-hub.yaml`. Both the exporter and the rule file ship through an approved hub release, so this part needs one owner approval. Record-only mode does not depend on it; acting mode does.

How a Grafana alert reaches a person is not recorded in the repository: no contact point is defined there. Acting mode is not enabled until a test alert has been seen to arrive. See question 5.

### Both VMs

- **Which goes first.** A configured order, `horza` then `balveda`. Both start with an empty data disk after any stop, so neither is ever the warmer choice while paused. A VM that is `absent`, `off`, `held`, in `backoff` or `needs_upgrade` is skipped and the next one goes first.
- **When the second starts.** All of: the first has been released for at least 20 minutes; it has had at least 14 of its 16 slots busy for five minutes; the Linux queue condition still holds; and the upload link has room (below).
- **Pausing one at a time.** The hub spreads tests across both Spot workers, so neither goes idle while any spillover continues. The rule is on the total: when the two together have had at most 12 running actions for thirty minutes, the VM that started last is drained, and the other takes what remains. The last VM pauses under the ordinary quiet rule. Pause decisions are at least ten minutes apart.
- **Independent state.** As described under [Per-VM state](#per-vm-state). Eviction, quarantine, a failed clearing or a `held` state on one VM changes nothing for the other except start order.
- **Clearing both after a hub restart.** One at a time through the clearing lane, in start order.
- **A third VM** is a configuration entry here, a name in `spot_hosts` and `ephemeral_hosts` through a hub release, a role assignment, and more Azure quota. The second-VM rule generalises to "the VMs already released are nearly full".

**The upload link.** The measured figures in the connectivity investigation are for two workers together taking half the tests: 155 Mbps over a busy twenty minutes with cold caches and 89 Mbps warm, against a link that held 199.9 Mbps with ping rising to about 400 ms. The budget for remote execution is 70 percent of the link (`mono#5371`), about 140 Mbps.

| Case               | Estimated 20-minute mean | Against 140 Mbps |
| ------------------ | ------------------------ | ---------------- |
| One VM, cold       | about 78 Mbps            | fits             |
| One warm, one cold | about 122 Mbps           | fits             |
| Two cold together  | about 155 Mbps           | over             |

The per-VM figures are half of the measured two-worker numbers and are estimates. Shorter peaks run 1.5 to 2.5 times the twenty-minute mean, so two cold caches together would press the whole link, not only the budget, and the rest of the household would feel it.

**Invariant: at most one VM is inside its first 20 minutes after release at any time.** This spaces every pair of cold starts: the second VM on rising load, both after a simultaneous eviction, and both under `spotctl on`. It is the automatic form of the runbook's L10 rule to warm `horza` before bringing `balveda` online. After a hub restart the VMs keep their caches, so re-clearing them is not a cold start and is not spaced.

As a second check, the second VM does not start while `headcrash`'s five-minute Tailscale egress is above 60 Mbps, which leaves room for one cold cache inside the budget. Record-only mode logs that figure at every would-be start so the threshold is checked against real traffic before it acts. The controller does not throttle traffic.

## Rollout

Manual use of the runbook works at every stage. A VM in `off` or `record` mode is never changed by the controller. In `act` mode a VM that a person starts is `manual` and is left alone except by the two safety rules in [Manual VMs: which rule wins](#manual-vms-which-rule-wins); setting the VM to `record` first avoids both.

1. **Replay.** Run `spotctl replay` over recorded data. Adjust thresholds until the acceptance numbers in [Start and stop rules](#start-and-stop-rules) hold, or note that there is too little history.
2. **Record-only, beside manual operation.** `horza` in `record` mode. The tick observes, decides and logs what it would have done; nothing the tick does in this mode can change a VM or the hub. The ledger counts real hours from manual runs.
3. **Supervised drills on `horza`.** As each acting PR lands, the owner can run its job by hand with `spotctl run`. When all of them have landed and the act gate passes, the owner sets `horza` to `act` for a watched session and runs every drill for real: one full cycle (start, full clearing, release, drain, pause); one re-clear after a hub restart; one eviction recovery using the runbook's L8 simulation; one watchdog drill (stop the tick timer with the VM running and see it deallocated); one cap drill (lower the cap below month to date with the VM released, and see it drained and paused, the next start refused and the alert sent); one off-switch drill (`spotctl off` with the VM released: spillover goes off, the VM is drained and paused, and nothing starts until `spotctl auto`); and one test alert delivered. `horza` then goes back to `record` until the evidence below is complete. Only this end-to-end run against the real hub and the real VM can find integration faults; tests with fake `az` and `ssh` cannot.
4. **Acting on `horza`.** The owner sets `horza` to `act` and leaves it.
5. **`balveda`.** After `horza` has run real tests in `act` mode and the runbook's L10 soak gate has passed, the owner creates `balveda` with the runbook, completes its first qualification by hand, and sets it to `record`, then `act`.

**Evidence that moves `horza` from record-only to acting.** `spotctl readiness` prints each item as pass or fail; the owner flips the mode:

- At least 14 days of record-only data, including at least 10 working days.
- Projected monthly spend from the would-be decisions is inside the cap.
- At least two thirds of would-be starts were useful: Linux work was still queued and tests were still running five minutes after the would-be start.
- No more than one would-be restart within thirty minutes of a would-be pause per week.
- The act gate passes.
- Every drill in step 3 passed, the cap and off-switch drills included. Each job, cap action and watchdog action writes its result to the decision log, and `readiness` reads the drills from there.
- The Azure identity was shown to be refused on a write (for example a tag update on the VM).
- The alert rules are deployed and a test alert arrived.

**Evidence that admits `balveda`.** Two weeks of `horza` in `act` mode with no unexplained `held` state and every post-release compile refusal passing, the L10 gate, and the cap reviewed against `horza`'s real hours.

## How success is measured

None of these is met today, when every Spot hour is started and cleared by a person.

- **Coverage.** Of the minutes in which Linux work was queued for over a minute behind a full local fleet, excluding the first ten minutes of each episode, the share in which at least one Spot worker was released. Target: at least 80 percent in a month where the cap was not reached. Today: zero outside supervised trials.
- **Hands off.** Commands a person ran to start, clear, re-clear or pause a Spot worker in a month. Target: zero.
- **Inside the cap.** Ledger month to date never above the cap, and the ledger within 15 percent of what Azure reports for the Spot resource groups.
- **No unnoticed running.** Zero watchdog or auto-shutdown deallocations that were not a drill.
- **Tests only.** Every post-release compile refusal passes.

Linux queue wait during saturated periods is reported before and after from `nativelink_workload_queue_wait_seconds{platform="linux"}`, but it is not a gate, because it mixes compiles, which Spot cannot help, with tests.

## Risks / open questions

### Risks

- **The proxy starts VMs for compile-only queues.** Bounded at about $0.10 a time, measured in record-only mode, and the hub change described under [Signal](#signal) is the fix.
- **A hand-set spillover switch is overwritten.** Described under [Hub restarts and releases](#hub-restarts-and-releases); the runbook changes to point at `spotctl off`.
- **Series the signal needs may not be live.** The workload metrics document says new `nativelink_workload_*` series are inactive until the hub release carrying them is deployed, and the repository cannot show what `headcrash` runs. Replay reports any missing series by name before anything else is built on them.
- **Queue episodes may be shorter than the lead time.** If most queues clear within seven minutes, Spot rarely helps however the thresholds are set. Replay shows the distribution first; this is the finding most likely to change the project's value.
- **The daily auto-shutdown can interrupt tests** if CI is busy at that hour. The hub retries them locally, as after any eviction.
- **Hub retry budget under eviction.** `hub.json5` notes that `max_worker_loss_retries: 6` should be revisited before Spot takes real load. This design does not change it; the L10 soak is where it is checked.
- **Version catch-up departs from J20 in one respect.** J20 installs the latest approved fleet release and compares the binary with a local Linux worker; catch-up installs the release the running hub came from, because that is what the admission check compares. When workers are ahead of the hub the two differ. The catch-up PR reconciles the runbook text so there is one rule.

### Open questions for the owner

1. **Monthly cap for both VMs.** Recommended: **$75**, revisited once against recorded hours before `balveda` joins.
2. **Compile refusal on every connection, or on change.** Recommended: **on a changed routing fingerprint and at least weekly**, with the test probe on every connection.
3. **Fix the maximum Spot price.** Recommended: **yes, set `--max-price` to $0.20 on both VMs and charge the ledger at $0.20.** The cap then holds whatever the market does; running hours are about 15 percent lower than the table, and the VM is evicted when the price passes $0.20.
4. **Azure daily auto-shutdown as the outside backstop.** Recommended: **yes**, at the quietest hour for CI.
5. **Where alerts go.** Recommended: **the same Grafana route as the `nl-hub-*` rules**, confirmed by a test alert before acting mode. If no route exists yet, setting one up is a prerequisite for acting mode.

### Owner-only actions

These are not PRs.

1. Create the custom role and service principal; assign the role on `ci-spot-horza`; place the secret on `headcrash`; confirm a write is refused.
2. Install the `az` CLI on `headcrash` if it is not there.
3. Give the `bduff` account on `headcrash` SSH access to each Spot VM over Tailscale.
4. If question 3 is yes: set the maximum price on each VM while it is deallocated.
5. If question 4 is yes: create the auto-shutdown schedule per VM and verify it deallocates.
6. Pull the checkout on `headcrash`, run the controller installer, and enable the timers.
7. Approve the hub release that carries the exporter change and the alert rules.
8. Confirm a test alert arrives.
9. Attend the supervised drills and set `horza` to `act`.
10. Create `balveda` with the runbook after the L10 gate; repeat actions 1, 3, 4 and 5 for it; set it to `record`, then `act`.
11. For the first two months, compare the ledger with Azure's cost for the Spot resource groups.

## Proposed implementation task breakdown

Breakdown size: 10 entries (10 in-scope, 0 deferred) — Ten PRs, one capability each, in three areas (the runbook's Spot scripts, a new controller package, and the exporter and alert rules), about 10,000 estimated changed lines in all with roughly half of them tests against fakes; after the record-only PR lands, starting and alerts can proceed side by side, and after starting lands, clearing, pausing and the watchdog can; no VM can be started unattended until clearing, pause, cap, off switch and watchdog are all present; success is measured by the share of queued Linux minutes that had a released Spot worker (target 80 percent, zero today outside supervised trials), by zero human commands a month to start, clear or pause a worker, and by ledger spend staying under the cap.

### Move the Spot qualification helpers from the runbook into repository files

The scripts that quarantine, probe, refuse a compile and release a Spot worker exist only as heredocs inside runbook steps J24 to J26, so nothing unattended can reuse them. Move spot-admin.py, spot-requalify.sh, spot-probe.sh and check-spot-admission.py into files under tools/remote-execution/nativelink/spot/, unchanged in behaviour, and change the runbook steps to install them from the checkout so there is one copy. Add drain and undrain actions to spot-admin.py, taken from the inline curl calls in runbook L7. This is the reuse that lets the controller 'qualify them without a person' with the reviewed scripts instead of a second copy.

Task kind: project_task

Major deliverables:

1. The four helper scripts as repository files with the same outputs and exit codes as the runbook heredocs, plus drain and undrain actions in spot-admin.py
2. Runbook steps J24 to J27, L7 to L9 and N9 install and call the repository files instead of embedding them
3. Runbook snippet tests updated, and tests for the helpers against a fake admin API

Likely changed files:

- `tools/remote-execution/nativelink/spot/spot-admin.py`
- `tools/remote-execution/nativelink/spot/spot-requalify.sh`
- `tools/remote-execution/nativelink/spot/spot-probe.sh`
- `tools/remote-execution/nativelink/spot/check-spot-admission.py`
- `tools/remote-execution/nativelink/spot/BUILD.bazel`
- `tools/remote-execution/nativelink/spot/spot_admin_test.py`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`
- `tools/remote-execution/runbooks/azure_spot_walkthrough_test.py`
- `tools/remote-execution/runbooks/BUILD.bazel`

Estimated size: ~9 files / ~900 changed lines

Reasoning: Delivers the precondition for 'qualify them without a person': the unattended path must run the same reviewed scripts the runbook runs. Independent of every other entry and safe to land first because behaviour does not change.

Scope: in-scope

Effort: medium

Dependencies: none

### Spot controller decision rules and replay over recorded queue data

Create the controller package with its configuration (VM list, modes, thresholds, cap, hourly rate), the pure decide(config, observations, state) function covering the start signal, start hold, minimum run, quiet period, pause spacing, the second-VM rule, the one-cold-VM-at-a-time rule and the per-VM state machine, and spotctl replay, which runs that function over Prometheus range queries and prints starts per day, VM-hours and dollars per month, coverage of queued minutes, false starts, flapping and queue episode lengths. It names any series it needs that Prometheus does not have. Nothing here touches a VM or the hub. This is how 'online when Linux CI is queueing' and 'pause them when quiet' are checked against recorded data before they act.

Task kind: project_task

Major deliverables:

1. Configuration schema and the pure decision function with table-driven tests over scripted observation sequences, including one VM absent, both VMs, eviction and hub restart
2. spotctl replay over Prometheus query_range with the acceptance report and a missing-series report
3. Package README stating the rules and defaults

Likely changed files:

- `tools/remote-execution/spot-controller/BUILD.bazel`
- `tools/remote-execution/spot-controller/README.md`
- `tools/remote-execution/spot-controller/config.json`
- `tools/remote-execution/spot-controller/spot_config.py`
- `tools/remote-execution/spot-controller/decide.py`
- `tools/remote-execution/spot-controller/decide_test.py`
- `tools/remote-execution/spot-controller/replay.py`
- `tools/remote-execution/spot-controller/replay_test.py`
- `tools/remote-execution/spot-controller/spotctl.py`

Estimated size: ~9 files / ~1400 changed lines

Reasoning: Delivers the rules for 'online when Linux CI is queueing' and 'pause them when quiet', and the evidence that the thresholds are right. It answers the two unknowns that most affect the project's value (history available, queue episode length) before anything else is built on them.

Scope: in-scope

Effort: medium

Dependencies: none

### Record-only Spot controller on the hub: tick, state, hours ledger and status

Add the one-minute tick as a systemd user timer and oneshot service for the hub: it gathers observations, calls the decision function, appends the decision and its reason to a log, and maintains the per-VM state file and the running-hours ledger. This PR creates the two read-only clients that later PRs extend: the hub admin client (worker list on the loopback admin API) and the Azure client (power state, when a credential is present). Add spotctl status and spotctl readiness, and a manual install.py that copies programs and units without starting or enabling anything. Only record mode exists in this PR: no call that changes a VM or the hub is reachable. A VM that Azure does not know is absent, not an error, so the controller is correct with only horza present. This is the 'mode that only records what it would have done' and the source of the hours behind 'within a monthly spending cap'.

Task kind: project_task

Major deliverables:

1. Tick service and timer, observation gathering through the read-only hub admin and Azure clients, per-VM state file, decision log and hours ledger, with tests using a fake admin API, a fake Prometheus and a fake az
2. spotctl status (state, reason, hours and dollars this month per VM and in total) and spotctl readiness (the record-to-act evidence list as pass or fail, with drill results read from the decision log)
3. install.py and a runbook step for installing the controller on the hub in record mode

Likely changed files:

- `tools/remote-execution/spot-controller/tick.py`
- `tools/remote-execution/spot-controller/observe.py`
- `tools/remote-execution/spot-controller/hub_admin.py`
- `tools/remote-execution/spot-controller/azure_vm.py`
- `tools/remote-execution/spot-controller/azure_vm_test.py`
- `tools/remote-execution/spot-controller/state.py`
- `tools/remote-execution/spot-controller/ledger.py`
- `tools/remote-execution/spot-controller/spotctl.py`
- `tools/remote-execution/spot-controller/install.py`
- `tools/remote-execution/spot-controller/nativelink-spot-controller.service`
- `tools/remote-execution/spot-controller/nativelink-spot-controller.timer`
- `tools/remote-execution/spot-controller/tick_test.py`
- `tools/remote-execution/spot-controller/ledger_test.py`
- `tools/remote-execution/spot-controller/BUILD.bazel`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`

Estimated size: ~15 files / ~1500 changed lines

Reasoning: Delivers the record-only stage that runs beside manual operation, and the ledger that 'within a monthly spending cap' is enforced from. Depends on the decision function. Every acting entry builds on its state file and tick.

Scope: in-scope

Effort: medium

Dependencies: Spot controller decision rules and replay over recorded queue data

### Start a Spot VM and recover it after eviction

The first PR able to change a VM. Extend the Azure client with az vm start and az vm deallocate under a private AZURE_CONFIG_DIR, with a service principal read from a mode 0600 file. Add the job runner and the per-VM job unit that every later job (clear, pause) runs in, the start job with its post-allocation checks from runbook L8 (ephemeral mount present, ready marker, units active), and spotctl run start for supervised use by hand. Add act mode behind a gate: a VM configured act is treated as record, and spotctl on is refused, until the controller contains clearing, pause, the cap, the off switch and the watchdog (each of those PRs adds its name to one list the gate checks), a cap is configured, and the watchdog has completed a pass in the last ten minutes. Detect an eviction as an unexpected deallocation, restart with delays of 10, 20 and 40 minutes, hold a VM for six hours after three evictions in two hours, stop all restarts while two Spot evictions sit inside the hub health check's ten-minute window, and treat an Azure capacity refusal as backoff with hourly retries and no alert. One VM's backoff never delays the other. Delivers 'bring the Azure Spot NativeLink test workers online' and the eviction half of 'recover them after eviction or a hub restart'.

Task kind: project_task

Major deliverables:

1. Azure start and deallocate, the job runner and per-VM job unit, and the start job with spotctl run start, tested against a fake az including not-found, capacity refusal and stopped-but-not-deallocated
2. Eviction detection, backoff, retry limit and the two-evictions-in-ten-minutes rule in the decision function and tick
3. The act gate, with a test for each missing safeguard showing the VM is treated as record and nothing starts, and the runbook step for the custom role (read, instance view, start, deallocate only), its assignment per VM resource group, the secret file, and the refused-write check

Likely changed files:

- `tools/remote-execution/spot-controller/azure_vm.py`
- `tools/remote-execution/spot-controller/azure_vm_test.py`
- `tools/remote-execution/spot-controller/job.py`
- `tools/remote-execution/spot-controller/nativelink-spot-job@.service`
- `tools/remote-execution/spot-controller/start.py`
- `tools/remote-execution/spot-controller/start_test.py`
- `tools/remote-execution/spot-controller/act_gate.py`
- `tools/remote-execution/spot-controller/act_gate_test.py`
- `tools/remote-execution/spot-controller/decide.py`
- `tools/remote-execution/spot-controller/decide_test.py`
- `tools/remote-execution/spot-controller/tick.py`
- `tools/remote-execution/spot-controller/spotctl.py`
- `tools/remote-execution/spot-controller/BUILD.bazel`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`

Estimated size: ~14 files / ~1400 changed lines

Reasoning: Delivers 'bring ... online when Linux CI is queueing' and 'recover them after eviction'. It owns the three things the other acting PRs share (Azure start and deallocate, the job runner, the per-VM unit) and the act gate, so that no VM can be started unattended until pause, cap, off switch and watchdog exist. Depends on the tick, state file and read-only clients.

Scope: in-scope

Effort: medium

Dependencies: Record-only Spot controller on the hub: tick, state, hours ledger and status

### Clear a Spot worker without a person

Add the clear job, run by the job runner from the start PR: make and install the routing attestation, wait for the quarantined worker, set spillover on, run the pinned test probe, run the compile refusal before and after release when a full check is due, and release only the worker ID that was probed. A full check is due when the routing fingerprint (hub version, hub config hash, hub start time, worker config hash, worker version, attestation producer hash) changed or seven days have passed. One clearing runs at a time across all VMs. A new worker ID or a quarantined worker, which is what a hub restart, a worker restart and a reconnect all look like, sends the VM back to clearing. Nothing is cleared while a hub release is pending or within 300 seconds of a hub start. Two failures hold the VM and deallocate it through the Azure client the start PR extended. Runnable by hand as spotctl run clear. Adds clearing to the act gate's list. Delivers 'qualify them without a person' and the hub-restart half of 'recover them after eviction or a hub restart'.

Task kind: project_task

Major deliverables:

1. The clear job with the fingerprint-gated compile refusal, the clearing lane lock, re-quarantine on a failed post-release check, and hold-and-deallocate after two failures
2. Reconnect and hub-restart detection in the tick, the controller's ownership of the spillover switch, and the hub-rollout fence
3. Tests with a fake admin API and fake ssh for: plain reconnect, hub restart with both VMs, worker ID change mid-probe, failed probe, failed refusal after release

Likely changed files:

- `tools/remote-execution/spot-controller/clearing.py`
- `tools/remote-execution/spot-controller/fingerprint.py`
- `tools/remote-execution/spot-controller/hub_admin.py`
- `tools/remote-execution/spot-controller/job.py`
- `tools/remote-execution/spot-controller/act_gate.py`
- `tools/remote-execution/spot-controller/tick.py`
- `tools/remote-execution/spot-controller/state.py`
- `tools/remote-execution/spot-controller/spotctl.py`
- `tools/remote-execution/spot-controller/clearing_test.py`
- `tools/remote-execution/spot-controller/BUILD.bazel`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`

Estimated size: ~11 files / ~1400 changed lines

Reasoning: Delivers 'qualify them without a person' and recovery 'after ... a hub restart'. Depends on the repository helper scripts and on the start PR, which owns the job runner, the per-VM unit and deallocation. It is the largest single entry because the sequence, the fingerprint and the hub-restart detection are one capability and cannot be reviewed apart.

Scope: in-scope

Effort: large

Dependencies: Move the Spot qualification helpers from the runbook into repository files, Start a Spot VM and recover it after eviction

### Drain and pause a Spot VM without killing a test

Add the pause job, run by the job runner from the start PR and following runbook L7 with RESUME=0: mark the worker draining, poll the hub until it reports zero running actions on two consecutive reads or the hub's 2,700-second execution limit passes, stop the worker service, confirm the worker left the hub's list, deallocate, and confirm Azure reports the VM deallocated. A drain is cancelled, and the VM returned to service, if the start signal comes back before the worker service is stopped. With two VMs the one started last drains first and pause decisions are at least ten minutes apart. Runnable by hand as spotctl run pause. Adds pause to the act gate's list. Delivers 'pause them when quiet'.

Task kind: project_task

Major deliverables:

1. The pause job with the zero-running-actions invariant and the bounded wait, tested against a fake admin API whose action count falls over time
2. Drain cancellation and one-at-a-time pausing wired through the tick
3. A test that the worker service is never stopped while the fake hub reports a running action inside the execution limit

Likely changed files:

- `tools/remote-execution/spot-controller/pause.py`
- `tools/remote-execution/spot-controller/pause_test.py`
- `tools/remote-execution/spot-controller/job.py`
- `tools/remote-execution/spot-controller/hub_admin.py`
- `tools/remote-execution/spot-controller/act_gate.py`
- `tools/remote-execution/spot-controller/tick.py`
- `tools/remote-execution/spot-controller/spotctl.py`
- `tools/remote-execution/spot-controller/BUILD.bazel`

Estimated size: ~8 files / ~750 changed lines

Reasoning: Delivers 'pause them when quiet' with the property that a pause never kills a running test. Depends on the start PR (job runner, deallocation, and through it the hub admin client) and on the drain actions added to the helper scripts.

Scope: in-scope

Effort: medium

Dependencies: Move the Spot qualification helpers from the runbook into repository files, Start a Spot VM and recover it after eviction

### Enforce the monthly cap, the off switch and force-on

Enforce one cap for all VMs from the ledger: fixed monthly cost per existing VM plus hours at the configured rate. Refuse a start when less than one minimum run plus one drain remains, and drain and pause every running VM in act mode when month to date reaches the cap less a small reserve. Hours of a VM a person started by hand count toward the cap; at the cap such a VM is drained and paused too when its mode is act, and only alerted on when its mode is off or record, where the controller changes nothing. Add spotctl off (spillover off at once, then drain and pause the VMs the controller runs, per VM or all; a VM started by hand gets no new tests but is not drained or deallocated), spotctl on --hours N (start and clear regardless of the signal, never past the cap or around clearing) and spotctl auto. Update runbook N9 so the quick off is spotctl off, because the hub cannot report a hand-set spillover switch, and so it states these rules for a VM started by hand. Adds the cap and the off switch to the act gate's list. Delivers 'within a monthly spending cap'.

Task kind: project_task

Major deliverables:

1. Cap enforcement in the decision function with tests for the start refusal, the pause at the cap, the month boundary, one or two existing VMs, and a hand-started VM at the cap in act mode (paused) and in record mode (alert only)
2. spotctl off, on --hours and auto, with the override shown in status, and a test that off leaves a hand-started VM running with spillover off
3. Runbook N9 and E10 text pointing at spotctl off and stating which rule wins for a VM started by hand

Likely changed files:

- `tools/remote-execution/spot-controller/decide.py`
- `tools/remote-execution/spot-controller/decide_test.py`
- `tools/remote-execution/spot-controller/ledger.py`
- `tools/remote-execution/spot-controller/act_gate.py`
- `tools/remote-execution/spot-controller/spotctl.py`
- `tools/remote-execution/spot-controller/spotctl_test.py`
- `tools/remote-execution/spot-controller/state.py`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`

Estimated size: ~8 files / ~700 changed lines

Reasoning: Delivers 'within a monthly spending cap' and the one-command off and override. Depends on pause (reaching the cap must drain, not kill) and on clearing (force-on must still clear).

Scope: in-scope

Effort: small

Dependencies: Clear a Spot worker without a person, Drain and pause a Spot VM without killing a test

### Deallocate a Spot VM when the controller stops renewing its lease

Give every VM the controller starts a 15-minute lease in the state file that the tick renews only after a complete pass with the hub's admin API reachable. Add a separate five-minute timer and a short program of its own that deallocates any VM Azure reports running with an expired lease, and records why and each completed pass. A VM a person started by hand has no lease and is left alone while the state file can be read. If the state file is missing or unreadable, the watchdog cannot tell the two apart: it deallocates every running VM whose configured mode is act, hand-started or not, and leaves VMs in off or record mode alone. If the configuration cannot be read either, it fails without deallocating and the alert fires. Add the runbook step for the Azure daily auto-shutdown, the only layer that works when the hub machine itself is down, and the watchdog drill. Adds the watchdog to the act gate's list. This is what keeps a dead or hung controller from leaving a VM charging, so that spending stays 'within a monthly spending cap' even when the controller fails.

Task kind: project_task

Major deliverables:

1. Lease renewal in the tick and the independent watchdog program with its own service and timer, recording each completed pass for the act gate
2. Tests: stale lease deallocates; fresh lease does not; hand-started VM untouched when state is readable; unreadable state deallocates act-mode VMs including a hand-started one and leaves record-mode VMs; unreadable configuration fails without deallocating
3. Runbook steps for the Azure daily auto-shutdown and the watchdog drill, stating the rule for a VM started by hand

Likely changed files:

- `tools/remote-execution/spot-controller/watchdog.py`
- `tools/remote-execution/spot-controller/watchdog_test.py`
- `tools/remote-execution/spot-controller/nativelink-spot-watchdog.service`
- `tools/remote-execution/spot-controller/nativelink-spot-watchdog.timer`
- `tools/remote-execution/spot-controller/act_gate.py`
- `tools/remote-execution/spot-controller/tick.py`
- `tools/remote-execution/spot-controller/install.py`
- `tools/remote-execution/spot-controller/BUILD.bazel`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`

Estimated size: ~9 files / ~600 changed lines

Reasoning: Delivers the failure bound behind 'within a monthly spending cap': about 20 minutes of unnoticed running if the controller dies, about a day if the hub machine does. Depends on the Azure adapter. Kept apart from the controller's own code path so one bug cannot disable both.

Scope: in-scope

Effort: small

Dependencies: Start a Spot VM and recover it after eviction

### Export Spot controller state and alert only when a person must act

Have worker-slots-exporter.py read the controller's state file, as it already reads the release state files, and export per-VM state, month-to-date dollars, cap, last completed tick, last watchdog pass and hold reasons. Add Grafana rules beside the existing hub rules for exactly six conditions: clearing failed, repeated eviction, cap reached, running without work, needs upgrade, controller cannot act. Both files ship through an approved hub release. Operating the workers 'without a person' is only safe if the few cases that need one reach them.

Task kind: project_task

Major deliverables:

1. Exporter series for controller state with tests, absent and unreadable state file included
2. Six Grafana alert rules and their test coverage in the existing alert-rule checks
3. Release README note that this change rides a hub release

Likely changed files:

- `tools/remote-execution/nativelink/worker-slots-exporter.py`
- `tools/remote-execution/tests/ephemeral_workers_test.py`
- `tools/remote-execution/grafana/alerting/nativelink-hub.yaml`
- `tools/remote-execution/nativelink/release/README.md`
- `tools/remote-execution/spot-controller/README.md`

Estimated size: ~5 files / ~500 changed lines

Reasoning: Delivers the alerts that make unattended operation ('qualify them without a person', 'recover them') safe to leave alone. Depends only on the state file format, so it can proceed beside the acting entries. It must be deployed before any VM is set to act.

Scope: in-scope

Effort: small

Dependencies: Record-only Spot controller on the hub: tick, state, hours ledger and status

### Bring a paused Spot VM up to the hub's worker version before clearing

Move the runbook J20 install into a repository script and let the clear job run it when the worker's version is behind the hub's: install the worker binary from the release the running hub was installed from, which the hub rollout has already verified and staged on the hub machine, verify the bundle manifest on the VM, confirm the reported version matches the hub, write release-state.json and restart the worker. Reconcile the J20 text so the runbook and the controller state one rule for which release a Spot worker runs. Until this lands, a VM that is behind is not started and raises the needs-upgrade alert. Delivers the hub-release half of 'recover them after eviction or a hub restart': a release no longer leaves the Spot workers waiting for a person.

Task kind: project_task

Major deliverables:

1. The worker install script as a repository file used by both runbook J20 and the controller
2. The catch-up step in the clear job, with tests for behind, equal, staged release missing and version mismatch after install
3. Runbook J20 and N9 reconciled to the one rule

Likely changed files:

- `tools/remote-execution/nativelink/spot/install-worker-release.py`
- `tools/remote-execution/nativelink/spot/install_worker_release_test.py`
- `tools/remote-execution/nativelink/spot/BUILD.bazel`
- `tools/remote-execution/spot-controller/catchup.py`
- `tools/remote-execution/spot-controller/catchup_test.py`
- `tools/remote-execution/spot-controller/clearing.py`
- `tools/remote-execution/spot-controller/BUILD.bazel`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`

Estimated size: ~8 files / ~800 changed lines

Reasoning: Delivers recovery after a hub release, part of 'recover them after eviction or a hub restart', without a manual J20. Depends on clearing, which detects the mismatch, and on the helper-script move, which sets the pattern for runbook scripts as repository files.

Scope: in-scope

Effort: medium

Dependencies: Clear a Spot worker without a person, Move the Spot qualification helpers from the runbook into repository files

Non-blocking merge-order hints:

- Move the Spot qualification helpers from the runbook into repository files / Record-only Spot controller on the hub: tick, state, hours ledger and status: Both add steps to ci-worker-runbook.md; land the helper move first so later runbook edits build on the script-file layout.
- Start a Spot VM and recover it after eviction / Export Spot controller state and alert only when a person must act: No shared files; alerts can proceed beside the acting PRs once the state file format exists.
- Clear a Spot worker without a person / Drain and pause a Spot VM without killing a test: Both extend job.py, hub_admin.py, tick.py and the act gate's list, all created before them; they do not depend on each other, so land whichever is ready first and rebase the other.
- Drain and pause a Spot VM without killing a test / Deallocate a Spot VM when the controller stops renewing its lease: Both edit tick.py and the act gate's list after the start PR; land in either order and rebase.
- Enforce the monthly cap, the off switch and force-on / Deallocate a Spot VM when the controller stops renewing its lease: Both add a name to the act gate's list and text to the runbook about VMs started by hand; land in either order and rebase.
- Enforce the monthly cap, the off switch and force-on / Bring a paused Spot VM up to the hub's worker version before clearing: Both edit ci-worker-runbook.md step N9; land the cap PR first so the catch-up reconciliation sees the final off-switch text.
