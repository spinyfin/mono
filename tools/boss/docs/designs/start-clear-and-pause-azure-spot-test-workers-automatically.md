# Spot test workers: a small three-PR controller on the hub

- Date: 2026-12-24
- Status: revised after the owner declined the ten-PR, ~10,000-line plan; no controller, host or Azure changes implemented
- Code baseline inspected: `5789acecda4d` on `main` (`mono#5554` approved `horza` in `release/hosts.json`)
- Related guidance: [CI worker runbook](../../../remote-execution/runbooks/ci-worker-runbook.md) (steps E10, J20, J24 to J27, L7 to L10, N9, N10, A15 to A17), [fleet release](../../../remote-execution/nativelink/release/README.md) ("Ephemeral elastic Spot workers"), [workload metrics](../../../remote-execution/nativelink/workload-metrics.md), [hub connectivity readiness](../investigations/azure-nativelink-hub-connectivity-readiness-2026-12-22.md), [spinyfin/nativelink#6](https://github.com/spinyfin/nativelink/pull/6), `mono#5371`, `mono#5381`, `mono#5554`

Both Azure Spot VMs together cost at most about $250/month if left running 24/7 at the 2026-12-23 Spot list price, and `horza` has not yet run real tests. This design keeps the automation proportionate to that cost: three PRs that move the existing runbook helper scripts into the repository, add simple `spotctl` commands, run one 60-second systemd user timer on `headcrash`, and later add `balveda` as configuration plus one small start/pause rule.

## Scope vs. the ask

### 1. What was asked

> Bring the Azure Spot NativeLink test workers online when Linux CI is queueing, qualify them without a person, recover them after eviction or a hub restart, and pause them when quiet, within a monthly spending cap.

### 2. What this design solves

All of it, in three small PRs:

1. **Commands:** move the reviewed Spot helper scripts into `tools/remote-execution/nativelink/spot/` and add `spotctl` commands to start and clear a VM, drain and pause it, and show status.
2. **Timer:** run one 60-second timer on `headcrash` using signals the hub exports today, with one monthly spending cap counting disks, an off switch, a rollout fence for hub and worker rollouts, re-clearing after a hub restart, and one fixed retry delay after an eviction.
3. **`balveda`:** add configuration and the second-VM start/pause rule once `horza` has proved useful on real tests and passed runbook L10.

### 3. Scope changes

- **Decision S1 (approved addition): move the Spot helper scripts out of the runbook and into repository files.** `spot-admin.py` (49 lines), `spot-requalify.sh` (10 lines), `spot-probe.sh` (71 lines) and `check-spot-admission.py` (101 lines) live today only as heredocs in runbook steps J24 to J26. Moving them into `tools/remote-execution/nativelink/spot/` keeps one reviewed copy shared by the runbook and `spotctl`.
- **Decision S2 (approved narrowing): leave out the exact queued-tests gauge.** The hub exports queue age per platform only, not by Spot eligibility. The timer uses signals the hub exports today; adding an exact gauge spans the NativeLink fork and an approved hub release and is left out.
- **Decision S3 (approved outside backstop): an owner-created Azure daily auto-shutdown per VM.** With no custom watchdog or lease on `headcrash`, an Azure schedule created once by the owner is the backstop that deallocates a forgotten VM if `headcrash` itself goes down. It is an owner action, not a PR.
- **Decision S4 (size cut, replacing the ten-PR plan):** three PRs, ~32 file edits and ~3,230 changed lines (~2,770 lines net of the 231-line verbatim script-body move), replacing the declined ten-PR, ~10,000-line plan. Removed rather than deferred: the custom watchdog and lease, staged `off`/`record`/`act` modes, the replay tool, the per-VM job runner framework, routing fingerprints, elaborate backoff and recovery states, Grafana/exporter alerts, and automatic version catch-up.

### 4. Not delivered

- Creating `balveda`, the Azure identity, SSH access, or the daily auto-shutdown (owner actions below).
- The removed machinery listed in Decision S4 (see [When to add more later](#when-to-add-more-later) for what evidence would justify any of it).
- Exact queued-tests metrics or a readable spillover switch in the hub (Decision S2).
- Automatic worker binary updates after a hub release (runbook J20 stays manual).
- Traffic shaping, non-test workloads on Spot, or a second Azure region / fallback VM size.

## Summary and PR sizing

Three PRs are achievable for this scope without growing the plan:

| PR        | Scope                                                                                                             | Est. files | Est. changed lines | Breakdown                                                                                                                                               |
| --------- | ----------------------------------------------------------------------------------------------------------------- | ---------: | -----------------: | ------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1         | Move 4 runbook scripts into `tools/remote-execution/nativelink/spot/`, add `drain`/`undrain` and `spotctl`        |        ~12 |             ~1,500 | ~462 move churn (231 removed from runbook, 231 added as files), ~45 `spot-admin.py` additions, ~340 `spotctl.py`, ~380 tests, ~273 runbook/BUILD/config |
| 2         | Hub timer (`tick.py`, systemd timer/service, `install.py`), cap ledger, off switch, rollout fence, eviction retry |         ~9 |             ~1,150 | ~470 code/config/units, ~430 tests, ~250 edits to `spotctl.py`, `BUILD.bazel` and runbook                                                               |
| 3         | `balveda` in `release/hosts.json` (plus fleet tests, mirroring `mono#5554`), `config.json`, second-VM rule        |        ~11 |               ~580 | ~320 fleet registration matching `mono#5554`, ~260 controller config, rule and tests                                                                    |
| **Total** |                                                                                                                   |    **~32** |         **~3,230** | **~2,770 lines net of the verbatim script move (down from 10 PRs, ~95 files, ~10,000 lines)**                                                           |

PR 1's ~1,500 diff lines are largely driven by moving 231 lines of existing script bodies out of the runbook (counted once as deletions and once as additions). If a smaller first review diff is preferred, moving the scripts can land on its own (~660 changed lines) ahead of `spotctl` (~840 lines), making four PRs total.

## Shape

Everything lives in one focused package, `tools/remote-execution/nativelink/spot/`, running as `bduff` on `headcrash` (matching `nativelink-macos-hub-health.timer` and `buildkite-metrics/install.py`), using Python 3 standard library plus the `az` CLI.

```mermaid
flowchart LR
  timer["systemd timer (60 s)"] --> tick["tick.py (oneshot, flock)"]
  tick --> prom["Prometheus 127.0.0.1:9090"]
  tick --> spotctl["spotctl.py + spot-admin.py"]
  spotctl --> admin["hub admin 127.0.0.1:50071"]
  spotctl --> az["az CLI (4-action role)"]
  spotctl --> ssh["ssh over Tailscale"]
  tick --> state["state.json + off marker"]
```

- **No daemon, no per-VM job runner, no watchdog, no lease, no staged modes, no replay tool.** One `Type=oneshot` unit (`TimeoutStartSec=3600`) calls `tick.py`, which holds a lock and calls `spotctl.py` directly in the foreground. Systemd will not start a second overlapping tick while a drain or clear is in progress.
- **Install** uses a copy-only `install.py` in the pattern of `tools/remote-execution/buildkite-metrics/install.py`: it copies scripts and systemd user units without starting or enabling anything.

## Commands

PR 1 moves the four runbook scripts verbatim into `tools/remote-execution/nativelink/spot/`:

- `check-spot-admission.py` (101 lines)
- `spot-admin.py` (49 lines, plus `drain` and `undrain` from runbook L7 and a JSON `workers` read helper)
- `spot-requalify.sh` (10 lines, kept as the laptop runbook wrapper pointing at `spot-admin.py`)
- `spot-probe.sh` (71 lines)

Runbook steps J24 to J27, L7 to L9, and N9 install and invoke these repository files instead of embedding heredocs, and `tools/remote-execution/runbooks/azure_spot_walkthrough_test.py` tests the files directly. `spot_routing_attestation.py` is already in `tools/remote-execution/nativelink/`.

`spotctl.py` provides one command per operation (PR 1 adds the first four; PR 2 adds `off` and `auto` and extends `status`):

- **`spotctl start <host>`** — runs `az vm start` under a private `AZURE_CONFIG_DIR`, waits for Tailscale SSH, runs runbook L8's ephemeral mount, `.ready` marker and active-unit checks, clears any `failed_reason` for `<host>` (from PR 2), then runs the `clear` sequence below. On an Azure capacity refusal, exits with a distinct status so the timer retries after its fixed delay rather than marking a failed check.
- **`spotctl clear <host>`** — if the `off` marker file exists (from PR 2), prints that `off` is set and exits without enabling spillover, starting the probe, or pausing the VM (`spot-requalify.sh` remains available for manual qualification). Otherwise generates the routing attestation on `headcrash` with `spot_routing_attestation.py`, copies it to the VM and restarts `nativelink-worker.service` if it changed (the VM's `check-spot-admission.py` refuses exit 78 if anything is wrong), waits for the worker to appear quarantined in `/workers` and records its worker ID, sets spillover on, runs `spot-probe.sh probe` (~55 s) and `spot-probe.sh refuse-compile` (~5 min), verifies the worker ID is unchanged and releases quarantine, then runs `spot-probe.sh refuse-compile` once more (J27). **On any failed check**, it ensures the worker is quarantined (`set_spot_quarantine/<host>/1` when registered) and runs `pause` so the VM stays quarantined and deallocated.
- **`spotctl pause <host>`** — follows runbook L7 with `RESUME=0`: marks the worker draining, polls `/workers` until `running_actions == 0` on two consecutive reads (bounded by `max_action_executing_timeout_s = 2700` s from `hub.json5`), stops `nativelink-worker.service` over SSH, confirms the worker left `/workers`, runs `az vm deallocate`, and confirms `az vm get-instance-view` reports `VM deallocated`. If the worker was never registered (for example, admission failed on the VM), it stops `nativelink-worker.service` best-effort and deallocates directly. **Pausing never kills a running test.**
- **`spotctl status`** — prints each configured VM's Azure power state, hub registration/quarantine/`running_actions`, and (from PR 2) month-to-date hours and dollars vs the cap, the `off` switch state, any `retry_after` or `failed_reason`, and the last tick's time and reason.
- **`spotctl off`** (PR 2) — creates an atomic `off` marker file (so a running tick cannot overwrite it), immediately calls `POST /set_spot_spillover/0`, and drains/pauses any running VM started by the timer. A VM started by hand gets no new tests (spillover is off) and is left running unless the spending cap is reached.
- **`spotctl auto`** (PR 2) — removes the `off` marker file and clears any per-VM `failed_reason`.

Because every `clear` runs `probe` and `refuse-compile` before and after release (no routing fingerprints), a cold start takes roughly 12 to 14 minutes before taking ordinary tests (about 2–3 min boot + ~1 min probe + ~5 min pre-release refusal + ~5 min post-release refusal). That directly reuses J25 and J27, which already passed by hand.

## Timer

PR 2 adds `tick.py`, `nativelink-spot-timer.service` and `nativelink-spot-timer.timer` (every 60 s). State lives in a small JSON file (`state.json`) plus the separate `off` marker file. On each tick:

1. **Observe.** Read Azure power state (`az vm get-instance-view`), `/admin/scheduler/MAIN_SCHEDULER/workers`, Prometheus (`127.0.0.1:9090`), and `~/nativelink-macos-hub/hub-release-state.json`.
2. **Update the ledger.** Add elapsed wall time since the previous tick to every VM whose Azure power state is anything other than `VM deallocated` (charging the full interval across a gap if non-deallocated at either end, erring toward overcounting).
3. **Check `off` and rollouts.** If the `off` marker exists, do nothing beyond updating the ledger. If a rollout is in progress, do nothing beyond updating the ledger:
   - **Hub rollout:** `~/nativelink-macos-hub/hub-release-state.json` has `pending` set, or `nativelink_hub_start_time_seconds` is less than 300 s ago (matching `hub_install.py`'s 300 s watch).
   - **Worker rollout:** `controller.py`'s `pending.json` sits under `~nativelink-publisher/nativelink-release/`, which `bduff` cannot read. Using what `bduff` already reads, the timer treats a worker rollout as in progress if any static worker in `/workers` is `is_draining` or `is_paused`, or if `nativelink_hub_connected_workers < nativelink_hub_expected_workers` within 30 minutes of `~/nativelink-macos-hub/release-latest-approved.json` being updated. That catches draining and brief per-host restart gaps without disabling Spot if a local Mac is offline for days.
4. **Enforce the cap.** If month-to-date spend reaches `cap - $0.30`, drain and pause every running Spot VM (including hand-started ones) and refuse any start.
5. **Re-clear after a hub restart or reconnect.** If Azure reports a running VM whose worker is missing, quarantined, or registered with a different `worker_id` than the last cleared one, run `spotctl clear <host>`. (This also turns spillover back on if the hub restarted, unless `off` is set.)
6. **Handle eviction.** If a VM the timer started is now reported `VM deallocated` without the timer having paused it, record `retry_after = now + 15 min` (one fixed delay). No multi-step backoff or six-hour hold state. An `az vm start` no-capacity error sets the same 15-minute `retry_after`.
7. **Handle failed checks.** If `clear` fails a safety check, `clear` leaves the VM quarantined and paused, and `tick.py` stores `failed_reason` so it does **not** loop and burn money on a broken VM until a person inspects it and runs `spotctl start <host>` or `spotctl auto`.
8. **Start when queued.** Start `horza` (when not already running, not in `retry_after`, no `failed_reason`, and budget remains) if all three existing Prometheus checks hold for 3 consecutive minutes:
   - Local Linux tier is at least 90% full: `nativelink_pool_worker_running_actions_by_tier{os="linux",tier="local"} / nativelink_pool_worker_slots_by_tier{os="linux",tier="local"} >= 0.90`.
   - Linux queue is older than 60 s: `nativelink_workload_queue_oldest_age_seconds{platform="linux"} >= 60`.
   - At least one Linux test finished executing in the last 10 minutes: `increase(nativelink_workload_action_actions_total{platform="linux",group="test",outcome="executed"}[10m]) >= 1`.
   - If Prometheus cannot be read or any series is absent, **do nothing** (never start).
   - **Trade-off (Decision S2):** the hub does not export queue age by Spot eligibility, so a compile-only queue behind a full local fleet can trigger a start. That false start is bounded by one quiet pause window (~30 min, roughly $0.09 at list price).
9. **Pause when quiet.** If a timer-managed VM has reported `running_actions == 0` on `/workers` for 30 consecutive minutes, run `spotctl pause <host>`. (Because the hub prefers local workers and spills to Spot only when they are full, 30 idle minutes means no spillover demand for 30 minutes.)

`spotctl off` is the one off switch: because the hub cannot report a hand-set spillover switch, a manual `set_spot_spillover/0` alone would be turned back on by the next `clear`. PR 2 updates runbook N9 to say so.

## Spending cap

One monthly cap covers all Spot VMs together, disks included, computed from `state.json`:

- **Month to date** = `(fixed monthly cost per existing VM)` + `(running hours × hourly rate)`.
- Fixed cost is ~$13/month per existing VM (128 GiB OS disk at ~$9.60/month plus static public IP at ~$0.005/hour, charged from day 1 of the month only for VMs Azure reports exist — `horza` alone is $13, both VMs are $26).
- **Reserve:** `$0.30` covers the worst case of both VMs draining for the full 45-minute execution timeout (`max_action_executing_timeout_s: 2700`). At `month_to_date >= cap - $0.30`, every running Spot VM is drained and paused and no VM starts until next month or a cap increase.

At the 2026-12-23 Spot list price of ~$0.17/hour with both disks ($26/month):

| Monthly cap  | Left for running | VM-hours | Per working day (22/month)                 |
| ------------ | ---------------- | -------- | ------------------------------------------ |
| $50          | $24              | 141      | 6.4 VM-hours (both VMs for 3.2 hours)      |
| **$75**      | **$49**          | **288**  | **13.1 VM-hours (both VMs for 6.5 hours)** |
| $100         | $74              | 435      | 19.8 VM-hours (both VMs for 9.9 hours)     |
| Never paused | —                | 1,460    | about $250 compute (~$274 with disks)      |

With `horza` alone ($13 fixed), $75 buys 365 VM-hours. **Recommendation: $75**, revisited once against `horza`'s real ledger hours before enabling `balveda`.

**Spot price ceiling caveat:** both VMs are created with `--max-price -1` (runbook A16–A20), which allows the price to rise to the on-demand rate (~$0.82/hour). The ledger cannot read live billing prices. Setting `--max-price 0.20` on each VM and counting at `$0.20/hour` makes the cap a true ceiling (at ~15% fewer hours than the table, and eviction if Spot exceeds $0.20). See open question 2.

## Safety that stays

- **Quarantine and full checks before any real test:** `hub.json5` keeps `quarantine_on_connect: true`; every start and every reconnect runs `check-spot-admission.py`, `spot-probe.sh probe`, `spot-probe.sh refuse-compile` before release, worker-ID-checked release, and `spot-probe.sh refuse-compile` after release. Any failed check leaves the VM quarantined and pauses it.
- **Limited Azure role:** one service principal with a custom role allowing exactly four actions on each VM's resource group (`ci-spot-<host>`): `Microsoft.Compute/virtualMachines/read`, `.../instanceView/read`, `.../start/action`, and `.../deallocate/action`. Uses `az vm get-instance-view` (not `az vm show --show-details`, which reads network resources). Credentials live in a mode `0600` file inside a mode `0700` directory with a private `AZURE_CONFIG_DIR`. Spot VMs hold no Azure credentials, push keys, or Buildkite tokens.
- **Spending cap:** enforced on every tick from wall time, counting disks and stopped-not-deallocated VMs; pauses all running Spot VMs at `cap - $0.30`.
- **Off switch:** `spotctl off` writes an atomic marker file, turns spillover off at once, and drains/pauses timer-managed VMs.
- **Never affecting local workers:** Spot VMs stay out of static `hosts`, `prometheus/prometheus.yml`, `NATIVELINK_DEPLOY_KNOWN_HOSTS`, `NL_HEALTH_EXPECTED_WORKERS`, and `CI_LINUX_SANDBOX_STATUS_URLS`. `spot-admin.py` refuses to act on any worker without `worker_tier == "spot"`, `OSFamily == "linux"`, and no `local_only`. The timer never touches static workers and pauses nothing/starts nothing during hub or worker rollouts.
- **Backstop if `headcrash` goes down (Decision S3):** an owner-created Azure daily auto-shutdown schedule per VM (limits unnoticed running to at most ~24 hours, ~$8 for both VMs), plus the existing Azure budget emails at 50, 80, and 100%.

## Support for `balveda`

PR 3 waits until `horza` has run real tests and passed runbook L10. `hub.json5` already lists `balveda` in `spot_hosts: ["horza", "balveda"]`. PR 3 adds `balveda` to `release/hosts.json`'s `ephemeral_hosts` (and updates the existing fleet tests, mirroring `mono#5554`), adds `balveda` to `spot/config.json` with `enabled: false` until the owner creates the VM and finishes manual qualification, and adds one small rule in `tick.py`:

- **Start order:** configured order (`horza`, then `balveda`), skipping any VM that is disabled, not found in Azure, in `retry_after`, or holding a `failed_reason`.
- **When the second starts:** the first has been released for at least 20 minutes (so two cold caches do not burst at once), has had at least 14 of its 16 slots busy for 5 minutes, and the queue condition still holds.
- **Pausing:** when both are running and combined `running_actions <= 12` for 30 minutes, pause the second VM first; the lone remaining VM pauses under the normal 30-minute quiet rule.

Note on home upload capacity: the 2026-12-23 hub-site measurement recorded 260 Mbps on 1 connection, ~520 Mbps on 4 connections, and ~340 Mbps on 8 connections (3 of 45 timed out) at ~49 ms RTT to Ashburn, against the simulation's 20-minute 50% offload burst of 155.19 Mbps cold / 88.55 Mbps warm for two workers (~222 Mbps raw needed for cold under a 70% budget). Actual Tailscale path capacity is checked per VM by runbook E9 before admission, and the 20-minute warm-up spacing prevents simultaneous cold bursts.

## How success is measured

None of these is met today, when every Spot hour is started and cleared by hand:

- **Coverage:** share of saturated queued Linux minutes (after the first 10 minutes of each episode) with at least one Spot worker released. Target: >= 80% in months where the cap was not hit (today: 0% outside supervised trials).
- **Hands off:** manual commands to start, clear, re-clear, or pause a Spot worker in a steady month. Target: 0.
- **Spending:** ledger month-to-date never exceeds the cap and stays within 15% of Azure billing for the Spot resource groups.
- **Safety:** every post-release compile refusal passes, and zero running tests are killed by a `pause`.

## When to add more later

None of the items below is in the task breakdown. Add one only if real operation produces the trigger:

| Removed feature                           | Evidence that would justify adding it later                                                                |
| ----------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| Custom watchdog and lease                 | Azure daily auto-shutdown proves too coarse (for example, repeated hung-timer runs charging many hours).   |
| Staged `off`/`record`/`act` modes         | Watching `horza` live in normal use shows the simple `off` switch is not enough to vet rule changes.       |
| Replay tool                               | Threshold tuning needs backtesting over weeks of Prometheus history before changing defaults.              |
| Per-VM job runner framework               | Running `start`/`clear`/`pause` sequentially in one oneshot stalls the other VM or delays cap enforcement. |
| Routing fingerprints / skip compile check | The ~12–14 min cold clear time visibly misses real queues that already cleared.                            |
| Elaborate backoff and recovery states     | Repeated rapid eviction flapping wastes budget or trips `hub-health.sh` despite the 15-minute fixed delay. |
| Grafana alerts / exporter metrics         | Problems sit unnoticed in `spotctl status` and Azure budget emails between checks.                         |
| Automatic version catch-up                | Running runbook J20 by hand after hub releases becomes frequent enough to be annoying.                     |
| Exact queued-tests gauge & switch read    | More than a third of starts are wasted on compile-only queues, or overwriting a manual switch causes harm. |
| Readable worker-rollout marker            | Starting a Spot VM during a worker rollout's preflight (before any static worker drains) causes a failure. |

## Open questions for the owner

1. **Monthly spending cap for both Spot VMs together, disks included?** Choices: `$50`, `$75`, `$100`. Recommended: **`$75`** (288 VM-hours with both disks, 365 with `horza` alone), revisited once against `horza`'s actual hours before enabling `balveda`.
2. **Set a fixed maximum Spot price of `$0.20`/hour on both VMs and count spending at `$0.20`/hour?** Recommended: **yes**, so the cap is a true ceiling rather than trusting the ~$0.17/hour list price while `--max-price -1` allows up to ~$0.82/hour.

## Owner-only actions

1. Create the four-action custom Azure role and service principal; assign it on `ci-spot-horza`; place the secret in a `0600` file on `headcrash`; confirm a write (for example, a VM tag update) is refused.
2. Install the `az` CLI on `headcrash` if not already present, and grant `bduff@headcrash` SSH access to `horza` over Tailscale.
3. If question 2 is yes, set `--max-price 0.20` on `horza` while deallocated.
4. Create an Azure daily auto-shutdown schedule for `horza` at the quietest hour for CI, and verify once that it deallocates (not merely stops) the VM.
5. After PR 1 lands, run one watched `spotctl start horza`, `spotctl status`, and `spotctl pause horza` cycle.
6. After PR 2 lands, confirm the `nativelink_workload_*` series are live in Prometheus on `headcrash`, run `install.py`, and enable `nativelink-spot-timer.timer`.
7. Compare the ledger total with Azure billing for the Spot resource groups for the first two months.
8. Only after `horza` proves useful on real tests and passes runbook L10: create `balveda` via the runbook, repeat steps 1–4 for it, and flip `balveda` to `enabled: true` in `spot/config.json` after PR 3 deploys the updated `hosts.json`.

## Proposed implementation task breakdown

Breakdown size: 3 entries (3 in-scope, 0 deferred) — Three in-scope PRs (~32 file edits, ~3,230 changed lines including ~231 lines of helper script bodies moved verbatim out of the runbook and into repository files, so ~2,770 lines net of the move), cut down from the declined ten-PR, ~10,000-line plan. That is proportionate to two VMs costing at most ~$250/month if left on continuously and horza not yet having run real tests. Removed (not deferred): custom watchdog and lease, staged off/record/act modes, replay tool, per-VM job runner framework, routing fingerprints, elaborate backoff and recovery states, Grafana/exporter alerts, and automatic version catch-up. Success is measured against the goal with targets not met today: at least 80% of saturated queued Linux minutes (after the first 10 minutes of an episode) covered by a released Spot worker in months under the cap (0% outside trials today), zero manual start/clear/pause commands in a steady month, ledger spend within the cap and within 15% of Azure billing, every compile refusal passing, and zero running tests killed by a pause. PR 1's ~1,500 diff lines include ~462 lines of move churn (231 deleted from the runbook, 231 added as files); if a smaller first review diff is preferred, moving the scripts can land separately (~660 lines), making four PRs.

### Move Spot helper scripts into the repo and add spotctl commands

Delivers 'qualify them without a person' and the manual command layer beneath 'online', 'recover' and 'pause'. Move spot-admin.py (49 lines), spot-requalify.sh (10 lines), spot-probe.sh (71 lines) and check-spot-admission.py (101 lines) out of runbook steps J24 to J26 into tools/remote-execution/nativelink/spot/ unchanged in behavior, add drain and undrain actions to spot-admin.py (from runbook L7), and update the runbook and walkthrough test to use the repository files as the single copy. Add spotctl.py with four commands: start <host> (az vm start under a private AZURE_CONFIG_DIR, Tailscale SSH and L8 ephemeral mount/unit checks, then clear), clear <host> (generate/install routing attestation via existing spot_routing_attestation.py, wait for quarantined registration, enable spillover unless the off marker exists, run spot-probe.sh probe and refuse-compile, release only the probed worker ID, and run refuse-compile again; on any failed check leave the worker quarantined and pause/deallocate it), pause <host> (drain via spot-admin.py, poll running_actions == 0 twice bounded by 2,700 s, stop nativelink-worker.service, confirm removal from /workers, az vm deallocate, and confirm VM deallocated), and status (live Azure power state via get-instance-view and hub worker state). Uses the limited four-action Azure role (read, instanceView/read, start/action, deallocate/action) and keeps no credentials on the VMs.

Task kind: project_task

Major deliverables:

1. Four existing helper scripts moved from ci-worker-runbook.md into tools/remote-execution/nativelink/spot/ plus drain/undrain in spot-admin.py, with runbook J24-J27, L7-L9, N9, azure_spot_walkthrough_test.py, and runbook steps for the limited Azure role, mode 0600 secret file, refused-write check, bduff@headcrash SSH access, and spotctl commands updated to use the repository files
2. spotctl.py implementing start, clear, pause and status with a private AZURE_CONFIG_DIR using az vm get-instance-view, config.json for horza, and quarantine-then-pause on any failed check
3. Unit tests against a fake admin API, fake az and fake ssh covering start+clear, clear-only, worker ID mismatch, failed probe/compile refusal leaving the worker quarantined then deallocated, and pause never stopping while running_actions > 0

Likely changed files:

- `tools/remote-execution/nativelink/spot/spot-admin.py`
- `tools/remote-execution/nativelink/spot/spot-requalify.sh`
- `tools/remote-execution/nativelink/spot/spot-probe.sh`
- `tools/remote-execution/nativelink/spot/check-spot-admission.py`
- `tools/remote-execution/nativelink/spot/spotctl.py`
- `tools/remote-execution/nativelink/spot/config.json`
- `tools/remote-execution/nativelink/spot/BUILD.bazel`
- `tools/remote-execution/nativelink/spot/spot_admin_test.py`
- `tools/remote-execution/nativelink/spot/spotctl_test.py`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`
- `tools/remote-execution/runbooks/azure_spot_walkthrough_test.py`
- `tools/remote-execution/runbooks/BUILD.bazel`

Estimated size: ~12 files / ~1500 changed lines

Reasoning: Covers 'qualify them without a person' and provides the exact start/clear, pause and status commands that PR 2's timer calls, reusing the 231 lines of helper script bodies that already passed by hand. Diff size is ~1,500 lines because moving 240 lines out of the runbook counts as ~462 diff lines (~231 removed, ~231 added); net new code, tests and runbook instructions are ~1,038 lines.

Scope: in-scope

Effort: medium

Dependencies: none

### Add the hub timer for automatic start, quiet pause, cap, off switch and recovery

Delivers 'online when Linux CI is queueing', 'recover them after eviction or a hub restart', 'pause them when quiet' and 'within a monthly spending cap' using one simple systemd user timer (60 s, Type=oneshot, TimeoutStartSec=3600) and tick.py calling spotctl.py directly. Start horza when existing hub Prometheus series hold for 3 minutes (local Linux tier >= 90% full, Linux queue oldest age >= 60 s, and increase(nativelink_workload_action_actions_total{platform="linux",group="test",outcome="executed"}[10m]) >= 1; missing Prometheus or series fails closed). Pause after 30 quiet minutes (running_actions == 0 from /workers). Maintain a JSON state file with a monthly ledger counting fixed disk/IP cost (~$13/month per existing VM) plus elapsed wall time for every non-deallocated Azure state; refuse starts near the cap and drain/pause all running Spot VMs (even hand-started) at cap minus $0.30 reserve. Add an atomic off marker file: spotctl off writes it, disables spillover immediately and pauses timer-managed VMs; spotctl auto removes it and clears any failed_reason. Do nothing (still recording hours) while a hub rollout (pending in hub-release-state.json or hub started < 300 s ago) or worker rollout (any static worker draining/paused, or static count below expected within 30 min of release-latest-approved.json) is in progress. After a hub restart or reconnect (quarantined or changed worker_id), run the same spotctl clear command again. After an eviction or Azure no-capacity error, retry after one fixed 15-minute delay; after a failed check, leave quarantined and paused with failed_reason until cleared by a person running spotctl start <host> or spotctl auto. Add install.py (copy-only, like buildkite-metrics) and extend spotctl status with ledger, cap, off switch, retry_after, failed_reason and last tick. Update runbook N9 to point at spotctl off and add the owner-approved Azure daily auto-shutdown setup step.

Task kind: project_task

Major deliverables:

1. tick.py, nativelink-spot-timer.service, nativelink-spot-timer.timer and copy-only install.py calling spotctl.py without any per-VM job runner, watchdog, lease or staged mode machinery
2. Monthly spending ledger (counting disks and non-deallocated VMs), cap enforcement, atomic off marker (spotctl off / spotctl auto), extended spotctl status, rollout fence (hub and worker), hub-restart re-clear, fixed 15-minute eviction/capacity retry, and no-loop hold on failed checks (cleared by spotctl start <host> or spotctl auto)
3. tick_test.py with fake Prometheus, admin API, az and spotctl actions covering all rules and failure boundaries, plus runbook steps for install/enable, spotctl off and the Azure daily auto-shutdown backstop

Likely changed files:

- `tools/remote-execution/nativelink/spot/tick.py`
- `tools/remote-execution/nativelink/spot/tick_test.py`
- `tools/remote-execution/nativelink/spot/spotctl.py`
- `tools/remote-execution/nativelink/spot/config.json`
- `tools/remote-execution/nativelink/spot/install.py`
- `tools/remote-execution/nativelink/spot/nativelink-spot-timer.service`
- `tools/remote-execution/nativelink/spot/nativelink-spot-timer.timer`
- `tools/remote-execution/nativelink/spot/BUILD.bazel`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`

Estimated size: ~9 files / ~1150 changed lines

Reasoning: Delivers the full unattended loop for horza: 'online when Linux CI is queueing', 'recover them after eviction or a hub restart', 'pause them when quiet' and 'within a monthly spending cap', with no hub release required (uses existing metrics and admin endpoints). Depends on PR 1's start, clear and pause commands.

Scope: in-scope

Effort: medium

Dependencies: Move Spot helper scripts into the repo and add spotctl commands

### Add balveda configuration and second-VM start and pause rule

Extends the controller to both VMs ('Bring the Azure Spot NativeLink test workers online') only after horza has proved useful on real tests and passed runbook L10. Register balveda in release/hosts.json ephemeral_hosts (hub.json5 already lists it in spot_hosts) and update the existing fleet tests, mirroring mono#5554. Add balveda (initially enabled: false until the owner creates the VM and completes its manual qualification) to spot/config.json, and add the small second-VM rule in tick.py: start in configured order (skipping absent, disabled, failed or retrying VMs); start the second VM only when the first has been released for at least 20 minutes (so two cold caches never burst together), has at least 14 of 16 slots busy for 5 minutes, and the queue condition still holds; pause the second VM first when combined running actions are at most 12 for 30 minutes (or use the normal 30-minute quiet rule when only one VM runs); and charge the second VM's fixed disk/IP cost in the ledger once Azure reports it exists.

Task kind: project_task

Major deliverables:

1. balveda added to release/hosts.json ephemeral_hosts and existing fleet/runbook tests updated, matching mono#5554
2. balveda entry in spot/config.json (enabled: false until created) and sequential second-VM start/pause rule in tick.py with two-disk cap accounting once present in Azure
3. tick_test.py cases covering warm-up spacing, busy-slot gate, stand-in when the first VM is absent or retrying, pause-second-first and two-disk ledger accounting

Likely changed files:

- `tools/remote-execution/nativelink/release/hosts.json`
- `tools/remote-execution/tests/config_test.sh`
- `tools/remote-execution/tests/ephemeral_workers_test.py`
- `tools/remote-execution/tests/hub_health_test.sh`
- `tools/remote-execution/tests/hub_metrics_exporter_test.sh`
- `tools/remote-execution/tests/hub_release_test.py`
- `tools/remote-execution/runbooks/azure_spot_walkthrough_test.py`
- `tools/remote-execution/runbooks/ci-worker-runbook.md`
- `tools/remote-execution/nativelink/spot/config.json`
- `tools/remote-execution/nativelink/spot/tick.py`
- `tools/remote-execution/nativelink/spot/tick_test.py`

Estimated size: ~11 files / ~580 changed lines

Reasoning: Completes 'Bring the Azure Spot NativeLink test workers online' for the second VM as configuration plus one small rule, gated on horza proving useful on real tests (runbook L10). About 320 of the 580 lines mirror mono#5554's fleet registration for horza; the remaining ~260 lines are the controller config, rule and tests.

Scope: in-scope

Effort: small

Dependencies: Add the hub timer for automatic start, quiet pause, cap, off switch and recovery
