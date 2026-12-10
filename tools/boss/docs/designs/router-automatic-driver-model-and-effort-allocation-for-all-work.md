# Router: one recorded, capacity-aware decision for the driver, model and effort of every launch

- Date: 2026-12-09 (local).
- Status: design only. This document changes no implementation, no allocation and no stored setting.
- Baseline: code read at `main` `1f420ad8` (mono#4535). The 25 commits that merged before this document was pushed (up to `a5ed6454`, mono#3723) were checked for overlap. Three bear on the design and are cited by number: mono#4538 (per-window quota history), mono#4483 (dispatch routes around a driver whose CLI cannot launch) and mono#4531 (flag tests moved beside flag definitions). `ci_as_build` was adopted as the default in the same interval; its readout is cited as history.
- Evidence: code reading at the baseline; `boss cost quota`, `boss execution list` and `boss cost --help` run against the live engine on 2026-12-09 between 23:05 and 23:31 CST; execution, token and outcome figures gathered from the engine's reports the same evening at about 22:40 CST and not re-derived here; [token experiment outcomes](../token-experiments-outcomes.md); the pricing table in `tools/boss/engine/core/src/cost_pricing_table.rs` (as of 2026-12-06), compared with published list prices on 2026-12-09. `bossctl` cannot be run from a worker session, so the conditions shape is taken from `tools/boss/protocol/src/health_wire.rs` and mono#4421.
- Builds on: mono#3857 (a 0% share is off), mono#4184 (provider quota windows), mono#4282 and mono#4396 (review dispatch under quota notices and holds), mono#4359 (credential holds), mono#4421 (conditions feed), mono#4483 and mono#4500 (driver CLI admission), mono#4479 (driver recorded before workspace provisioning), mono#4538 (per-window quota history).
- Related designs: [token consumption experiments](token-consumption-reduction-experiments.md), [Antigravity's Claude and GPT models](route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md), [effort and model estimation](effort-and-model-estimation.md), [Kiro workers](add-kiro-kiro-cli-as-a-worker-driver.md), [Token Usage window](token-usage-window.md).
- Related operational docs: [driver traffic settings](../driver-traffic-and-api-key-settings.md), [dispatch wait reasons](../dispatch-wait-reasons.md), [token experiments](../token-experiments.md), [auto-merge policy calibration](../auto-merge-policy-calibration.md), [worker slot identities](../worker-slot-identities.md), [Antigravity driver quota](../agy-driver-quota.md).

The contested property is **who decides which driver, model and effort a launch runs on, and what that decision is allowed to know**. Today it is spread over a hand-set traffic split, fixed pool pins and per-driver model menus. None of them reads remaining quota, and a driver is taken out only for a failure Boss can name, so the repo owner corrects the rest by hand. This design gives the decision to one engine component, the router, which decides every launch from the work's needs and each driver's live capacity and health, and records why.

## Verdict

- Build a deterministic, programmatic router. No model call sits in the dispatch path. The effort and reasoning classification a model already makes when a row is created stays an input.
- One pure policy crate, `tools/boss/engine/router/`, makes the decision. The engine hands it a snapshot of the fleet and stores the result.
- Capacity and health change **where** work runs. They never change **which model tier** a kind of work gets. A tier changes only after a measured trial or experiment, with one disclosed exception (section 3).
- Work falls into three bands: finishing open pull requests, starting new work, and background work. When a driver runs short, background work stops first and finishing work stops last.
- A broken driver is drained and probed automatically. A driver near its limit is paced automatically. The owner keeps an on/off switch per driver and per-row pins, and no percentages.
- A new driver or model enters through a trial, declared and switched like an experiment flag, measured against comparable work routed normally, and paused automatically on failure.
- The router lands in shadow mode. Every pacing and health parameter is chosen from at least seven days of recorded traffic before anything is enforced. Each enforced scope has its own default-off flag; with the flags off, today's path runs unchanged.
- Four invariants (section 8) rule out the failure of 2026-12-04, when one driver's quota notice stalled every pull request review.

## Terms

- **Driver.** The worker harness and account a launch runs under: `claude`, `codex`, `agy`, `agy-3p`, `grok`, `kiro`.
- **Launch.** One worker start for one execution. Every launch has exactly one driver, model and provider effort setting.
- **Effort.** Two things carry this name. The row's _effort level_ (`trivial` to `max`) is set when the row is created. The _provider effort_ is the reasoning setting passed to the harness (for Claude: `low` to `max`), derived from the effort level by the driver's menu. The router chooses the provider effort; it does not re-estimate the effort level.
- **Tier.** A capability level that each driver's menu maps to one of its models (for Claude today: Sonnet for standard work, Opus for investigation-grade work, Fable for large designs and investigations).
- **Work class.** What a launch is for: implementation, a CI-fix revision, a review member and so on (section 2).
- **Band.** How urgent a class is when capacity is short: `finish`, `start` or `background` (section 2).
- **Allowance.** One quota a provider meters, with one or more windows (five-hour, weekly, billing period). A driver can be bound by more than one allowance: `agy-3p` is held by `agy`'s as well as its own.
- **Candidate.** A driver, model and provider effort that could run a given launch.
- **Route decision.** The stored record of one decision: inputs, candidates, the verdict on each, and the choice.
- **Pin.** A driver or model fixed for a row. An _owner pin_ is set by a person (`--driver`, `--model`, a product default). A _pool pin_ is fixed in engine code (reviews on `claude`, the review guide on `codex`).

## Goals

1. Every launch of in-scope work gets its driver, model and provider effort from one decision function and leaves one record.
2. The repo owner no longer sets or adjusts per-driver percentages. Quota pressure and driver breakage are handled without a person.
3. No driver's allowance is exhausted days before it resets while other drivers have room.
4. When capacity is short, work that finishes an open pull request is the last to lose it.
5. One driver's failure does not stop a kind of finishing work unless a capability requires that driver, and every class that still depends on one driver is listed and visible.
6. Every decision can be explained afterwards from stored data, in the macOS app as well as the CLI.
7. Experiment arms stay comparable, and a new driver or model can be evaluated on a fixed share of comparable work.
8. The router can be turned off at runtime, falling back to today's behaviour. No caller surfaces a routing refusal as an error.

## Non-goals

- **Coordinator sessions.** The owner starts them, picks their model in Settings, and they are never queued or dispatched. No reason was found to include them.
- **The background coordinator session and utility-model calls.** The background coordinator (`tools/boss/engine/core/src/bg_coordinator.rs`) is one long-lived session behind a default-off flag with its model set in Settings. Utility-model calls (merge-intent review, finding decisions, comment classification, pane summaries, completion checks, planner, review-guide single-call) go straight to one provider's API through `tools/boss/engine/utility-model/`. Neither is a dispatched launch. Routing those calls is an intentional exclusion of this design: they keep one supplier each, they have no driver/model/effort candidate set, and this document does not give them a capacity-aware resolution seam. Both are listed as single-supplier work under invariant I2, and their quota use reaches the router through the allowance readings.
- **An allocation interface.** No per-driver percentage controls, for normal routing or for trials.
- **A dollar ceiling or a quality-versus-cost dial.** No driver in the candidate set is billed per token at the baseline; the cost figures in `boss cost` are estimates at API list prices. The binding limit is the allowance, and the router paces to it. A dial would move tiers without measurement, which this design does not allow.
- **Learning fit from outcomes automatically.** Rejected as alternative D.
- **Re-estimating a row's effort level.** That belongs to [effort and model estimation](effort-and-model-estimation.md).
- **Deleting the traffic split.** It stays stored as the configuration of the fallback path.

## Current state at the baseline

### What decides a launch today

| Mechanism                                                                                          | Decides                                                                                                                                                                                                                                                          | Does not know                                                                                                                                                                                                                                          |
| -------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Driver traffic split (`engine/work-db/src/driver_allocation.rs`)                                   | The driver of unpinned main-pool work: six owner-set shares, picked by a hash of the work item id. A 0% share is off (mono#3857).                                                                                                                                | Quota, health, model, effort. It is skipped for review members and pool-pinned kinds, which return earlier in `decide_execution_driver`, and for an execution with no task row (an answer agent bound to a comment), which runs on the default driver. |
| Pool pins (`engine/storage-values/src/pool_policy.rs`, `engine/work-db/src/review_batches.rs`)     | Review members' drivers from the owner's review pair (default `claude` and `codex`; eligible `agy`, `claude`, `codex`); supervisor, solo and post-merge reviewers on `claude`; automation triage on `claude`; the review guide on `codex` with `gpt-6-astra`.    | Whether the pinned driver can launch. A pinned launch waits.                                                                                                                                                                                           |
| Per-driver menus and the spawn resolver (`engine/effort/src/lib.rs`, `engine/driver/src/`)         | Model and provider effort from execution kind, task kind, reasoning mode and effort level.                                                                                                                                                                       | Anything outside the chosen driver. The rule that chose the model is not stored.                                                                                                                                                                       |
| Owner pins (`tasks.driver`, `tasks.model_override`, product defaults)                              | Driver or model for one row or one product.                                                                                                                                                                                                                      | —                                                                                                                                                                                                                                                      |
| Quota holds (`engine/work-db/src/driver_exhaustion.rs`)                                            | Whether a driver may launch at all. A hold covers the whole driver.                                                                                                                                                                                              | Pace. Nothing slows a driver before the hold. A reading of 90% or more raises an advisory condition only.                                                                                                                                              |
| Credential holds (`engine/work-db/src/driver_credentials.rs`, mono#4359)                           | Whether a driver may launch after its host login failed. The hold lasts until a fresh probe succeeds and covers every driver that shares the login (`agy-3p` with `agy`).                                                                                        | Any failure that is not a credential failure.                                                                                                                                                                                                          |
| CLI admission (`engine/work-db/src/driver_cli_admission.rs`, mono#4483, merged after the baseline) | Whether a driver's installed CLI can launch at all: installation, version and sign-in for `kiro`, `agy`, `agy-3p` and `grok`, checked every 60 seconds and again after a pre-start failure. A refused driver is left out of the split and its pinned work waits. | Failures the check cannot classify (a timeout, a network error, a launcher fault). Those leave the last state unchanged.                                                                                                                               |
| Pre-start failure streaks (`engine/execution-contracts/src/pre_start_streak.rs`)                   | Nothing by itself. Two consecutive failures raise an alert; the code states it is visibility only. Since mono#4483 each pre-start failure also triggers a CLI admission recheck.                                                                                 | —                                                                                                                                                                                                                                                      |
| Spawn breaker (`engine/core/src/spawn_health.rs`)                                                  | Pauses all launches after three distinct items fail within 300 seconds.                                                                                                                                                                                          | Which driver failed.                                                                                                                                                                                                                                   |
| Slot pools (`worker-slot-identities.md`)                                                           | How many launches of each kind run at once: main 1–16 and 45–60, automation 17–24, review 25–40, progression 41–44.                                                                                                                                              | Drivers.                                                                                                                                                                                                                                               |

Only unpinned split work moves to another driver when its driver is held or refused. Everything pinned waits.

### What the data shows

These figures are perishable. They describe one week and one evening.

- Executions created in the seven days to 2026-12-09: 4,959 in total. By driver: `codex` 2,019, `claude` 1,894, `agy` 551, `grok` 263, unset 218, `agy-3p` 7, `kiro` 7. By effort level: medium 2,638, small 1,732, unset 396, trivial 100, large 93. By reasoning: standard 4,102, investigation 841.
- Token totals for the same week are a floor, because 738 runs recorded no tokens: `codex` 6.52 billion, `agy` 4.48 billion, `claude` 3.74 billion (638 of its runs unmeasured), `grok` 1.69 billion. Implementation (5.63 billion over 434 runs) and revisions (5.49 billion over 946 runs) dominate.
- Outcomes of pull request families by the driver of their first launch (all time, estimated at list price): `agy` 192 families, 89.1% merged, $15.60 per merged family, first CI pass 86.6%, median 9 h 46 min to merge; `claude` 108, 97.2%, $17.63, 80.8%, 7 h 17 min; `codex` 251, 91.6%, $24.21, 90.9%, 5 h 45 min; `grok` 105, 95.2%, $17.56, 84.2%, 7 h 06 min. These are **not** like-for-like: the driver follows from effort and reasoning today, so each driver saw a different mix of work.
- The quota samples taken at about 23:07 CST on 2026-12-09 (`boss cost quota`) read: `agy` weekly 95.1% used, with about 67 hours to its reset; `grok` 95.0%; `codex` 78.0%; `claude` 37.0%; `agy-3p` 21.3%. At the same minute `boss execution list --status running --group-by driver` showed `agy` 7, `claude` 10, `codex` 5, `grok` 1. `agy` was running seven workers on the last 5% of a window with nearly three days left.
- Over the 62 minutes from 22:22 to 23:24 CST, `agy`'s weekly reading rose from 94.4% to 96.4% and `claude`'s from 33% to 39%. One hour is no basis for a parameter. It does show the size of the problem: at that hour's rate `agy` would exhaust its window in under two hours, and `claude` would use its remaining 61% in about ten.
- Merges arrive in bursts: 82 on one day and 14 the day before, clustered between 09:00 and 02:00 local.

### Findings

Each of these is a gap in the record or in the mechanism. A missing record is a finding, not a neutral absence.

1. **The 2026-12-04 review stall has no postmortem.** None of `tools/boss/docs/postmortems/incident-001` to `incident-010` covers it. mono#4282 records what changed and not why a manual override was rewritten within seconds. This design therefore relies on a structural property (owner settings and machine state are separate, section 8) and not on a reconstruction of that cause.
2. **Pacing work is open and unmerged.** mono#4214 paces per-driver concurrency for split-allocated work. Its constants were not set from recorded traffic. See Risks.
3. **No pacing parameter can be set today.** Per-window quota history began on the evening of 2026-12-09 (mono#4538). `boss cost quota --since 30d`, run at 23:31 CST, returned history starting at 22:22 CST that evening: five intervals per window.
4. **Token records are too incomplete to pace on.** 738 of 4,959 runs recorded no tokens in the week. In the sampled intervals `grok` recorded none across 13 to 14 runs. Quota readings are coarse: `claude`, `codex` and `grok` report whole percents, and `agy`'s reading is not monotonic (94.4%, 93.6%, then 95.1% in consecutive samples).
5. **The rule that chose a model is not stored.** The resolver computes a source for the model and for the driver, and neither is persisted.
6. **An automation-produced task's driver and model depend on which slot it wins.** `compose_worker_spawn` applies the pool policy to any launch on an automation slot, so there the task runs on `claude` at the pool's strong tier whatever driver it was allocated. On a main slot it runs on its allocated driver at the tier of its kind.
7. **The review pool's pin to `claude` is a model choice, not a capability.** The comment on `REVIEWER_POOL_DRIVER` records the reason: reviews stay on Opus, Opus is a Claude model, and who authored a change must not determine who reviews it. No requirement in `KindRequirements::for_kind` restricts a review role to one driver. At the baseline only pre-merge member roles can be placed on another driver.
8. **Investigations of medium effort or below run on Opus by a menu rule that was never measured.** The experiment that would have measured it, `investigation_routing`, was never enabled.
9. **The `ci_as_build` arm imbalance is unexplained.** Families first launched on `codex` split 26 treatment to 57 control (p = 0.0009). The outcomes doc records that the cause was not determined. This design does not assert one. `ci_as_build` has since been adopted as the default and its split retired; the readout remains as history.
10. **Kiro's cost cannot be compared.** It is billed in credits and no credits are recorded, so cost per merged family cannot be computed for it. Its quota reading is display-only.
11. **No launcher named a background reviewer exists at the baseline.** The nearest things are the background coordinator session and the utility-model calls (see Non-goals).
12. **`boss execution list` cannot group by kind.** Kind is a filter only, so per-kind demand needs one query per kind until route decisions add work class as a dimension.
13. **Remote-host selection ignores the traffic split.** `requested_host_driver` in `engine/dispatch/src/coordinator/execution.rs` uses the older resolver.
14. **No owner command clears a driver hold.** A search of `tools/boss/bossctl/src/` found none.
15. **A driver is taken out automatically only for a cause Boss can name.** Quota exhaustion, a failed login (mono#4359) and a CLI that definitely cannot launch (mono#4483) each remove a driver without a person. A launch that fails before the brief for any other reason only raises an alert at two in a row. Whether Kiro's two failures on 2026-12-09 were of a kind the CLI admission check names was not determined here.

## Alternatives considered

### A. Keep the traffic split and automate its numbers

A poller would rewrite the six shares from quota readings and failure counts.

Rejected, for four checkable reasons.

- **Coverage.** `decide_execution_driver` returns for review members and pool-pinned kinds before it reads the split. Pull request reviews were about 48% of spend in the week of 2026-11-29 (an earlier spend analysis, not re-derived here) and were the work that stalled on 2026-12-04. They would stay unmanaged.
- **It repeats the 2026-12-04 shape.** That day a poller re-wrote an owner-set value within seconds. A machine that writes the owner's split does the same by design.
- **It breaks mono#3857 or cannot recover.** A 0% share means off. An automatic writer either never raises a share from 0, so it cannot bring back a driver it drained, or it raises it, and 0% stops meaning off.
- **It carries too little.** A share has no model, no effort, and no per-decision explanation.

The split itself survives. What is rejected is making it the automatic mechanism.

### B. A model decides each launch

Rejected.

- **Volume and latency.** 4,959 executions were created in seven days. The driver must be known before a workspace is provisioned (mono#4479), so each launch would wait on a model call.
- **A dependency loop.** The routing model runs on some provider. When that provider is out of quota or down, nothing dispatches. That is the 2026-12-04 shape with one more hop.
- **It cannot be replayed.** A stored decision could not be recomputed from its inputs, so neither a frozen-fixture test nor an after-the-fact explanation is possible.

Existing practice survives this rejection: a model already classifies effort and reasoning when a row is created. That happens once per row, off the dispatch path, and its stored output is an input to the router.

### C. Programmatic capacity with a model classifying fit per item

Rejected for the first version. Nothing at the baseline shows that the right driver or tier for an item can be predicted from its text beyond what the stored kind, effort level and reasoning mode already carry. The per-driver outcome table is confounded by routing, and the outcomes report has no breakdown by item feature. A classifier would add an input nobody has measured. If one is proposed later, its output is a stored attribute on the row, like effort, and it enters through a trial (section 11) with no change to this architecture.

### D. Learn routing from outcomes automatically

A bandit or self-tuning weights would shift traffic toward drivers with better merge rates or lower cost.

Rejected.

- **Outcomes arrive late and thin.** A family takes a median of 5 h 45 min to 9 h 46 min to merge, and the planning figure is 324 families a week across every class and driver.
- **Observed outcomes are confounded.** Each driver's results reflect the work it was given.
- **It dissolves experiment populations.** The experiments design requires a new key when the basis of an experiment changes. A policy that drifts continuously changes every experiment's population with no boundary to version.

Precedent: [auto-merge policy calibration](../auto-merge-policy-calibration.md) sets parameters from frozen fixtures, behind a policy identity digest, and changes them by pull request.

### E. Adopt per-driver concurrency caps alone (mono#4214)

Rejected as the whole answer. By its own description it paces split-allocated main-pool work and exempts the review pool, so it neither protects nor moves reviews. It has no drain for a broken driver, no model or effort, and no decision record. Its unit, the share of a window one worker burns per hour, is the right one and this design uses the same unit.

## Chosen approach

### 1. One decision function, called at two points

The router is a pure function in a new crate:

```
route(request, fleet, policy) -> route | wait
```

- `request` describes the launch: work class, band, tier, effort level, reasoning mode, pins, product, pull request family and its history counts, and any trial or experiment arm that declares a route effect.
- `fleet` is a snapshot: per driver its switch, health state, allowances and their windows, holds, launches running by band, and burn estimate; plus queued demand by class.
- `policy` is the fit table and the parameters, identified by a version digest.

The result is either a route (driver, model, provider effort, and the basis for the choice) or a wait (reason and the next time the launch could become routable). It never returns an error. The same inputs always give the same result.

The crate has no storage, clock or network access. Dependencies run one way: router → effort → driver and protocol. A work-db adapter builds the snapshot from state the engine already holds and stores the result. The router makes no probes of its own.

The engine calls it at the two points where a driver is decided today:

- **At insert**, provisionally, so a queued row shows where it is expected to run.
- **At launch admission**, finally, before a slot or workspace is claimed. This is where `refresh_execution_driver_decision` runs today, ahead of workspace provisioning (mono#4479).

A queued row is re-decided on each admission pass. A new record is written only when the outcome changes.

### 2. Work classes and bands

A work class is derived from fields fixed before routing: execution kind, task kind, revision provenance and review role.

| Work class          | Derived from                                   | Band       |
| ------------------- | ---------------------------------------------- | ---------- |
| `implementation`    | `TaskImplementation`, `ChoreImplementation`    | start      |
| `investigation`     | `InvestigationImplementation`                  | start      |
| `design`            | `ProductDesign`, `ProjectDesign`               | start      |
| `revision_conflict` | merge-conflict revisions; `ConflictResolution` | finish     |
| `revision_ci`       | CI-fix revisions; `CiRemediation`              | finish     |
| `revision_review`   | revisions from review findings                 | finish     |
| `revision_other`    | other revisions                                | finish     |
| `review_member`     | `PrReview`, pre-merge member or solo reviewer  | finish     |
| `review_supervisor` | `PrReview`, supervisor role                    | finish     |
| `review_guide`      | `PrReviewGuide`                                | finish     |
| `answer_agent`      | `AnswerAgent`                                  | finish     |
| `review_post_merge` | `PrReview`, post-merge role                    | background |
| `automation_triage` | `AutomationTriage`                             | background |
| `progression`       | `Progression`                                  | background |

The bands mean:

- **finish**: completes spend already committed to an open pull request, or answers a person who is waiting. A row marked critical is always treated as finish.
- **start**: opens a new pull request family, or produces a design or investigation. Starting commits future review and revision spend.
- **background**: nothing is waiting on it.

The review guide is in the finish band because a person reads it before approving. By its own design it never blocks a merge or a revision, so a waiting guide delays a reader and nothing else.

Finish-before-start is existing practice extended from queue order to capacity. The dispatch queue already ranks merge-conflict revisions first, then CI fixes, review revisions and other revisions, and everything else last. Which classes are background is a guess. The queue ranks them with new work today, and the owner may value post-merge review more highly. It is listed under Risks as an owner decision.

### 3. Candidates and fit

**Enumerating candidates.**

1. Start from every driver whose routing switch is on.
2. Remove drivers that lack a required capability. Design and investigation need structured output and tool-use interception. The `ConflictResolution` and `CiRemediation` kinds need command-outcome observation, which only `claude` has. `grok` and `agy-3p` have no design or investigation tier.
3. For each remaining driver, the existing spawn resolver supplies the model and provider effort for the class's tier and the row's effort level. The resolver is reused, not rewritten, and the rule that chose the model is stored with the decision (finding 5). A driver whose menu cannot supply the tier is removed.
4. An owner pin reduces the candidates to the pinned driver or model.

**The fit table.** For each class the policy holds a tier and an ordered list of preference groups. Each group is a set of drivers treated as interchangeable at that tier. The router picks within the first group that has an admissible candidate (section 4) and moves to the next group only when the earlier ones have none.

- For work the traffic split spreads today, the first group is every capable, switched-on driver. This is the assumption the split already makes: it sends the same work to four drivers.
- For pre-merge review members, the first group is the owner's review pair and the second is the remaining review-eligible driver. All three already have member roles.
- For a role whose driver is fixed in code today (supervisor, post-merge reviewer, review guide, automation triage, and the answer agent, which runs on the default driver), the first group is the incumbent driver and there is no second group. Running such a role on another driver is a combination nobody has observed, so an alternate is added only when a trial of that role on that driver graduates (section 11). Until then the role waits for its driver, holding nothing, and section 5 says what replaces it.

A review launch's route never reads the driver that authored the change under review. That keeps the reason recorded for today's pin (finding 7).

The first version of the fit table reproduces today's tiers. A parity test asserts that, for every class, driver, effort level and reasoning mode, the router's model and provider effort equal what the existing resolver returns. Turning the router on therefore changes no model and no effort by itself. There is one exception, stated here because it is a tier change made without a trial: an automation-produced task is routed by its class, so it stops receiving the automation pool's strong tier when it happens to win an automation slot (finding 6). The route is decided before a slot is claimed and cannot depend on it, and the class tier is what the same task already gets whenever it runs on a main slot.

**Tier movement.** Work moves laterally to another driver at the same tier, or it waits. Capacity never moves work to another tier, down or up. A lower tier is a change of fit, and fit changes only through measurement. Moving finishing work up a tier when its own tier has no room was considered and left out: a stronger model burns a scarce allowance faster, and on most drivers the tiers share one allowance.

**How fit changes.** Only by a pull request that edits the fit table after a trial or experiment readout. The policy digest changes with it. Fit never changes because quota is tight, and never from the observational per-driver outcome table.

**Heuristics and their standing.** The table lists every signal considered. "Recorded" means the value is stored in each route decision so it can be analysed later, even when it does not affect routing. A row marked **hypothesis** is a published or in-force claim that has not been measured on this repository's work; it does not become a routing rule until a trial or experiment readout.

| Signal or heuristic                                                                                                                              | Standing                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | Use in the first version                                          |
| ------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------- |
| Capability requirements per kind                                                                                                                 | Evidence: `KindRequirements::for_kind` in engine code. Design and investigation need structured output and tool-use interception. `ConflictResolution` and `CiRemediation` need command-outcome observation, which only `claude` has.                                                                                                                                                                                                                                                                                                                                                                                                                                                           | Hard constraint                                                   |
| Supervisor at the standard tier                                                                                                                  | Evidence: adopted experiment `supervisor_standard_tier`, 2026-12-08, [outcomes register](../token-experiments-outcomes.md#supervisor_standard_tier). Final split-window (Nov 28–Dec 3): median $0.21 against $0.30 per run, first CI pass 91.2% against 78.2%. From R9 of [the 2026-11-19 investigation](../investigations/token-consumption-reduction-2026-11-19.md).                                                                                                                                                                                                                                                                                                                          | In the fit table                                                  |
| Reviews and large investigations are where spend concentrates (about 48% and 29% in the week of 2026-11-29)                                      | Evidence: spend analysis for the week of 2026-11-29, not re-derived here. Same concentration in the 2026-11-11 to 2026-11-18 audit: review pipeline (finding revisions, pre-merge batches, post-merge, guides, follow-ups) 56.4% of tokens; Fable 12.6% ([token-consumption investigation](../investigations/token-consumption-reduction-2026-11-19.md), "By pipeline stage" and "By driver and model").                                                                                                                                                                                                                                                                                        | Directs which tiers to trial first; no routing rule               |
| Long prompts cost more on some models (`gpt-6-astra` above 272k input tokens; `grok-4.6` doubles from 200k, applied to the whole prompt)         | Evidence: engine pricing table retrieved 2026-12-06 from [OpenAI API pricing](https://developers.openai.com/api/docs/pricing.md) (`gpt-6-astra` / `gpt-6.1-sol` long-context step at 272,001 input tokens) and [Grok 4.6](https://docs.grok.com/developers/models/grok-4.6.md) (double from 200k, whole prompt). Claude list prices on the same date have no equivalent step ([Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing)).                                                                                                                                                                                                                                      | Recorded; no rule, because prompt size is not known before launch |
| Model and provider effort must be chosen together (a cheaper model at maximum effort can cost more per task than a stronger one at lower effort) | **Hypothesis.** [Bigger Isn't Always Better](https://arxiv.org/abs/2606.15689) (2026): on 150 review samples a cheaper model matched a larger one (F1 0.365 against 0.343) at 3.2× lower cost. Anthropic's API guidance, cited in that investigation's [Model routing](../investigations/token-consumption-reduction-2026-11-19.md) section, is to try the strongest model at lower effort before building a cascade, because caches are per model. Unverified for this repository's work.                                                                                                                                                                                                      | Hypothesis; any effort change goes through an experiment          |
| Investigations at medium effort or below on Opus, not Fable                                                                                      | In force, never measured (finding 8). The experiment that would measure it, `investigation_routing`, was never enabled ([outcomes register](../token-experiments-outcomes.md)). The 2026-11-19 investigation's R9 recommended this split from spend, not from quality.                                                                                                                                                                                                                                                                                                                                                                                                                          | Kept in the menu; marked unmeasured                               |
| `gpt-6.1-sol` for standard implementation on `codex`                                                                                             | In force. **Price (evidence):** [OpenAI API pricing](https://developers.openai.com/api/docs/pricing.md) retrieved 2026-12-06, and the engine table: `gpt-6.1-sol` $2 / $10 per million against `gpt-6-astra` $10 / $50, one fifth. **Published quality (hypothesis for this repository):** OpenAI, [Introducing GPT-6.1 Sol](https://openai.com/index/introducing-gpt-6-1-sol/) (2026-09-29), reports DeepSWE v1.1 matching Astra at roughly one fifth of the cost. **This repository:** R9 of the 2026-11-19 investigation measured finding revisions at 6.4M tokens on Sol (864M / 135) against 2.2M on Claude (523M / 233); quality on this work is unmeasured. `boss cost sol` can compare. | Kept; marked unmeasured for this repository                       |
| Post-merge review on Sonnet                                                                                                                      | Under test (`post_merge_review_sonnet`). No readout yet ([outcomes register](../token-experiments-outcomes.md)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Honoured as an experiment route effect                            |
| CI-fix revisions at the standard tier                                                                                                            | Under test (`ci_fix_standard_tier_v2`). The first `ci_fix_standard_tier` window recorded zero qualifying runs and was replaced ([outcomes register](../token-experiments-outcomes.md)). From R9 of the 2026-11-19 investigation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Honoured as an experiment route effect                            |
| One driver is faster or merges more often than another                                                                                           | **Hypothesis, not used.** The all-time family table in Current state is confounded by routing (finding: each driver saw a different mix). No like-for-like per-driver quality comparison exists.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Not used                                                          |
| Raise the tier after repeated CI-fix loops in a family                                                                                           | **Hypothesis.** No source.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | Loop and revision counts recorded                                 |
| Keep a revision on the driver that opened the family                                                                                             | **Hypothesis.** Revisions are re-allocated by their own id today. No source that same-driver revisions finish faster or merge more often.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | First-launch driver recorded                                      |
| Product or repository                                                                                                                            | No evidence. Gap: the outcomes report has no breakdown by product or repository that could justify a fit rule.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | Recorded                                                          |
| Language, stack, change size                                                                                                                     | No evidence, and no value is known before the work starts. Gap: nothing at the baseline predicts the right driver from item text beyond kind, effort level and reasoning mode (alternative C).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | Not recorded                                                      |
| Two different drivers for the two pre-merge reviewers                                                                                            | Existing practice; value unmeasured. Gap: the 2026-11-19 investigation's automated-review sources found mixed evidence on one reviewer against several, and no study comparing two different models.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | Soft preference (section 5)                                       |

**Per-driver strengths and limits** (first version of the fit table). These are what the menus, capability rules and investigations currently support. They are not routing scores.

| Driver   | Strengths for Boss work                                                                                                                                                                                                                        | Limits                                                                                                                                                                                                       |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `claude` | Only driver with command-outcome observation, so `ConflictResolution` and `CiRemediation` stay here. Design and investigation tiers (Opus, Fable). Review-eligible. Lowest sampled weekly use of the four split drivers (37.0% on 2026-12-09). | Opus and Fable share the weekly allowance with Sonnet. 638 of 1,894 runs in the measured week recorded no tokens.                                                                                            |
| `codex`  | Review-eligible. Fastest median time to merge in the all-time family table (5 h 45 min) on the largest sample (251 families), mix confounded. Sol at one fifth of Astra list price for standard implementation.                                | No command-outcome observation. Menu has no design/investigation split: both reasoning modes resolve to `gpt-6-astra`. 78.0% weekly used on 2026-12-09.                                                      |
| `agy`    | Review-eligible. Native Gemini menu (`gemini-4-neon` standard, `gemini-4-carbon` strong).                                                                                                                                                      | Highest sampled quota pressure (95.1% weekly, about 0.2 sustainable workers with 7 running). Merge rate 89.1% is confounded.                                                                                 |
| `grok`   | In the split for implementation and revisions.                                                                                                                                                                                                 | No design or investigation tier. 95.0% weekly used on 2026-12-09. Token records incomplete (finding 4).                                                                                                      |
| `agy-3p` | Claude and GPT models through Antigravity, a second allowance.                                                                                                                                                                                 | Routing switch off. No design or investigation tier. Independent quota consumption is not established ([Antigravity Claude qualification](../investigations/agy-claude-model-qualification.md), 2026-12-04). |
| `kiro`   | Conditionally qualified on a local Mac ([Kiro qualification](../investigations/kiro-driver-qualification.md), 2026-12-03).                                                                                                                     | Routing switch off. Credits are the usage unit and are not recorded, so no sustainable figure (finding 10). Local Mac only.                                                                                  |

**Per-model strengths and limits.** List prices are the engine table retrieved 2026-12-06 from the vendor pages named above. Quality claims about this repository's work are hypotheses except where an adopted experiment is cited.

| Model                  | Role today                                           | Strengths                                                                               | Limits                                                                                                    |
| ---------------------- | ---------------------------------------------------- | --------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------- |
| Claude Sonnet 5.5      | Standard work; supervisor (adopted); review Balanced | Adopted supervisor readout above. $2 / $10 per million.                                 | Not measured as a pre-merge leaf against Opus on this repository.                                         |
| Claude Opus 5.5        | Investigation (medium and below); review Strong      | In-force investigation menu. $4 / $20 per million.                                      | Medium-and-below investigation routing is unmeasured (finding 8).                                         |
| Claude Fable 5.2       | Large designs and investigations                     | Strongest Claude tier in the menu. $8 / $40 per million.                                | Shares the Claude weekly allowance. No trial against Opus on this repository.                             |
| `gpt-6-astra`          | Codex investigation and strong review                | OpenAI flagship for this driver. $10 / $50 per million; long-context step at 272k.      | Five times Sol list price. Prompt size is unknown before launch, so the step is recorded only.            |
| `gpt-6.1-sol`          | Codex standard implementation                        | One fifth of Astra list price. OpenAI reports DeepSWE v1.1 matching Astra (2026-09-29). | Quality on this repository unmeasured. R9 found finding revisions used more tokens on Sol than on Claude. |
| `grok-4.6`             | Every Grok launch                                    | $2 / $6 per million.                                                                    | Doubles from 200k on the whole prompt. No design/investigation split.                                     |
| Gemini 4 Neon / Carbon | `agy` standard / strong                              | Native Antigravity families. Neon $3 / $15, Carbon $4 / $20 per million.                | `agy` weekly pressure is the binding limit, not the list price.                                           |
| Amazon Ergo            | Kiro standard                                        | Qualified Kiro default; no effort picker.                                               | Credits unrecorded. Routing switch off.                                                                   |

**Evidence gaps.** No like-for-like per-driver quality comparison exists, because today's split and pool pins send different mixes to each driver. `investigation_routing` was never enabled. Sol quality on this repository's work is unmeasured. Published DeepSWE, review-F1 and cost-per-task figures are not evidence about this repository (see Risks). `agy-3p` quota independence is unestablished. Kiro credits are unrecorded. Grok token records are incomplete. Nothing at the baseline predicts the right driver from language, stack or change size.

### 4. Capacity: allowances, burn and bands

**What the router reads.** Quota readings come from the existing probes in `engine/driver-quota`, cached for 15 minutes and sampled into history every 15 minutes. Each window carries a used percentage, a reset time, its kind, a model group where the provider distinguishes one, and whether it governs dispatch. Holds come from the existing exhaustion record. The same data is visible through `boss cost quota`, `boss execution list --status running --group-by driver` and the conditions feed.

**The unit of spend is worker time.** For each allowance the router estimates _burn_: the share of a window that one running worker consumes per hour, from the change in used percentage over an interval divided by the worker-hours running on that allowance. Tokens are not used, because token records are incomplete (finding 4). Because most readings move in whole-percent steps and one can step down, the estimator updates only over intervals long enough to span several steps.

**Sustainable workers.** For a window:

```
spendable   = 100 − used − reserve
sustainable = spendable / (burn × active hours until reset)
```

An allowance's figure is the smallest across its dispatch-governing windows. "Active hours" weights the remaining time by a measured hour-of-week activity profile, so capacity is not held back for hours in which nothing runs. The figure is recomputed on every pass. Capacity left unused overnight raises it the next day, and it grows as a reset approaches, so an allowance is used up before it resets and not stranded.

An illustration from the one hour of readings above, not a parameter: `agy` rose 2.0 points in 62 minutes with seven workers running, about 0.28% of the weekly window per worker-hour. With 3.6% left and about 66 hours to reset, that sustains about 0.2 workers before any reserve. Seven were running.

**Reserve.** The part of the window kept for finish work that has no other driver: the recorded worker-hours of that work, at a high percentile, expected between now and the reset, times burn, plus a stated margin. It shrinks to zero at reset.

**Bands.** Each allowance is in one band, set by its worst window:

| Band       | Condition                                                                                  | Admits                                                                                                           |
| ---------- | ------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------- |
| `open`     | One more worker keeps the running count within the sustainable figure                      | Everything. Background work only when free capacity exceeds the finish and start work queued for this allowance. |
| `paced`    | One more worker would exceed the sustainable figure; some of the window is still spendable | Finish work only                                                                                                 |
| `reserved` | Nothing is spendable: what remains is the reserve                                          | Finish work with no other admissible candidate                                                                   |
| `held`     | The provider refused, or a dispatch-governing window is exhausted (the existing hold)      | Nothing                                                                                                          |

A sustainable figure below one makes the allowance paced, not open: its remainder is kept for finishing work until the reset is near enough for one worker to fit. In the illustration above, `agy` would have been paced.

A quota _notice_ is a reading. It can move an allowance between bands and it never creates a hold.

**Choosing among admissible candidates.** Within a preference group, each admissible candidate's weight is its free sustainable workers, clamped at zero. The pick is deterministic: a hash of the work item id, distinct from the experiment hash, selects a point on the cumulative weights. The weights and the selected point are stored.

This pick is used for start, background and finish work, including when `router_pacing` is off and every non-held allowance still admits everything. When the clamped weights sum to zero — every admissible candidate is at or above its sustainable figure, the normal quota-pressure case — the same pick runs over remaining spendable, also clamped at zero. When that total is also zero, every admissible candidate takes weight 1 (uniform). A zero-total pick is a defined distribution: it is never a router fault and never records basis `fallback`. For finish work with no open candidate, the same pick runs over paced candidates, then reserved ones, using remaining spendable first and the uniform fallback if that total is zero.

**Why this paces a burst.** Start work is admitted only up to the sustainable figure, so spend runs roughly level to the reset whatever the shape of arrivals. A burst beyond that queues, with a named wait reason. Finish work is exempt until the reserve, and it is spread toward whichever driver has room. If finish work alone exceeds every candidate's capacity, the fleet is oversubscribed and no routing fixes that. The router raises a condition that says so before it happens (section 8).

**Rate limits and concurrency slots.** A provider rate-limit response already requeues the launch without charging its retry budget. Under the router, the allowance is treated as held until the provider's stated retry time and the requeued launch may go to another candidate. Slot pools are unchanged. The router decides before a slot is claimed and does not move work between pools.

**Credit-billed drivers.** Kiro's reading does not govern dispatch, so no sustainable figure can be computed for it. Such a driver is reachable only by an owner pin or through a trial, whose fixed share bounds its spend.

### 5. Degradation: what moves, what waits, what never moves

| Work                                        | First group                                                                         | When that driver is paced                                      | When it is reserved, held or draining                                                                                           |
| ------------------------------------------- | ----------------------------------------------------------------------------------- | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- |
| Implementation                              | every capable switched-on driver                                                    | goes to an open driver; waits if none                          | same                                                                                                                            |
| Design, investigation                       | every driver with the design capabilities and tier (not `grok`, `agy-3p` or `kiro`) | same                                                           | same                                                                                                                            |
| Revisions                                   | as implementation                                                                   | keeps running                                                  | moves to another driver; a reserved driver takes it only when no other can                                                      |
| Pre-merge review members                    | the owner's review pair                                                             | keeps running                                                  | the unavailable member moves to the third review driver                                                                         |
| Supervisor                                  | `claude`                                                                            | keeps running                                                  | keeps running while reserved (the reserve is sized for it); when held or draining, the review runs in the single-reviewer shape |
| Review guide                                | `codex`                                                                             | keeps running                                                  | keeps running while reserved; waits when held or draining. A guide never blocks a merge or a revision.                          |
| Answer agent                                | the default driver                                                                  | keeps running                                                  | keeps running while reserved; waits when held or draining                                                                       |
| Post-merge review, automation triage        | `claude`                                                                            | waits                                                          | waits                                                                                                                           |
| Progression                                 | every capable switched-on driver                                                    | runs only on an open driver with spare capacity; waits if none | same                                                                                                                            |
| `ConflictResolution`, `CiRemediation` kinds | `claude` only (capability)                                                          | keeps running                                                  | keeps running while reserved; waits when held or draining                                                                       |
| Owner-pinned rows                           | the pinned driver                                                                   | follows the row's band                                         | waits, holding no slot, workspace or reservation                                                                                |

**What never moves.** A tier; an owner pin; work only one driver has the capability for; a role whose driver is fixed in code, until a trial graduates an alternate for it.

**Essential and discretionary.** Finish work is essential: it is the last to be refused and the reserve exists for the part of it that has one supplier. Background work is discretionary: it runs only on spare capacity. Start work is between the two: it is paced, never dropped.

**Reviews.** A pre-merge review has three shapes, tried in order:

1. Two members on two different drivers, with a supervisor. When one driver of the owner's pair cannot launch, that member moves to the third review-eligible driver.
2. One reviewer with no supervisor, on any review driver that can launch. This is used when the supervisor's driver cannot launch, or when only one review driver can. It generalises the single-reviewer batch that repeat review rounds already run on `claude` to the other two review drivers: a new combination of two existing parts, with its own tests. Each member's route decision records the reduced shape.
3. Wait, holding nothing.

A flag, `router_single_reviewer`, removes the second shape. Whether it should be on by default is an owner decision (Risks). A review batch reserves review-pool capacity only after its launches have routes. A batch that cannot be routed parks and releases its reservation, as mono#4282 introduced for hard refusals.

**Answering the Antigravity design.** That design rejected automatic spill-over to `agy-3p` for three reasons. Each is met:

- _A 0% share would stop meaning off._ The per-driver switch is the off control. `agy-3p` and `kiro` default to off for routing and are reachable only by a pin or a trial.
- _Load would move to the least-observed harness exactly when Claude Code is unavailable._ Work spills only among drivers already in a class's preference groups. A driver enters those groups by graduating from a trial.
- _Enrolment would correlate with Claude's quota state._ Trial and experiment assignment is a pure hash of the family id and never reads quota. Spill is recorded as its own basis, so a readout can separate it.

### 6. Health: automatic drain and recovery

**What already takes a driver out, and stays.** Two mechanisms remove a driver without a person, each for a cause it can name. The router reads both and replaces neither.

- **Credential holds** (mono#4359). A launch that fails because the host login is bad holds the driver, and every driver that shares the login, until a fresh probe succeeds.
- **CLI admission** (mono#4483). A check of installation, version and sign-in runs every 60 seconds, and after each pre-start failure, for `kiro`, `agy`, `agy-3p` and `grok`. A definite refusal excludes the driver. An inconclusive result leaves the last state unchanged.

A driver stopped by either is **unavailable** to the router. The decision record carries that mechanism's reason, and the driver returns when that mechanism clears it. Each keeps its own flag (`driver_credential_availability`, `driver_cli_admission`).

**What is missing** is the failure neither can name: a launch that fails before the worker reads its brief because of a launcher fault, a hung start or a crash. Today two in a row raise an alert and nothing else. For that case each driver has a health state, held by the engine and separate from every owner setting.

- **healthy → draining.** After K consecutive launches on the driver fail before the worker reads its brief, counted over distinct work items with no success between. A failure that a credential hold or a CLI refusal accounts for does not count, because that mechanism has already taken the driver out. The starting hypothesis is K = 2, the threshold the existing alert uses; calibration chooses the value.
- **draining.** The driver is not a candidate for any new launch. Workers already running on it continue. Launches that failed before start are requeued without a retry-budget charge and routed again. A pinned row waits with the reason shown.
- **draining → probing.** After a cool-down, one ordinary launch that has another candidate available is sent to the driver as a canary. The starting hypothesis is 15 minutes, the existing re-probe interval.
- **probing → healthy** when the canary's worker starts and reads its brief. **probing → draining** when it fails, with the cool-down doubled up to a cap.

Everywhere else in this design, an unavailable driver is treated as a draining one: it is not a candidate, its pinned rows wait, and a trial of it pauses.

The fleet-wide spawn breaker stays. While it is open, failures are not attributed to a driver.

The owner sees a condition in the conditions feed and in the app, such as "`kiro` draining since 14:02: two launches failed before start; next probe 14:17", and need do nothing. Turning the driver's switch off and on forces a probe.

This is the case Kiro presented on 2026-12-09: two launches failed before the brief, for launcher reasons, and its share was set to 0% by hand. Whether the CLI admission check would have named those failures was not determined (finding 15). The drain covers them either way.

### 7. The route decision record

One record is stored per decision, in a new table (`route_decisions`). An illustrative record, with invented values:

```json
{
  "decided_at": "2026-12-09T23:07:14-06:00",
  "mode": "shadow",
  "policy": "v1:3f9c2a71",
  "work_class": "revision_ci",
  "band": "finish",
  "tier": "standard",
  "signals": {
    "effort_level": "small",
    "reasoning": "standard",
    "product": "boss",
    "family_ci_fix_loops": 2,
    "family_revisions": 3,
    "family_first_driver": "codex"
  },
  "pins": [],
  "overlays": [],
  "candidates": [
    {
      "driver": "claude",
      "model": "sonnet",
      "effort": "medium",
      "model_source": "reasoning",
      "band": "open",
      "sustainable": 14.2,
      "running": 10,
      "weight": 4.2,
      "verdict": "admissible"
    },
    {
      "driver": "codex",
      "model": "gpt-6.1-sol",
      "effort": "medium",
      "model_source": "driver_default",
      "band": "open",
      "sustainable": 7.5,
      "running": 5,
      "weight": 2.5,
      "verdict": "chosen"
    },
    {
      "driver": "agy",
      "band": "reserved",
      "verdict": "rejected",
      "reason": "reserved: an open candidate exists"
    },
    {
      "driver": "grok",
      "band": "held",
      "verdict": "rejected",
      "reason": "held until 2026-12-11T17:00"
    },
    { "driver": "kiro", "verdict": "rejected", "reason": "switched off" }
  ],
  "pick": { "point": 0.71, "group": 1 },
  "basis": "weighted",
  "legacy_driver": "codex"
}
```

`basis` is one of:

- `pin`: an owner pin or product default fixed it.
- `only_candidate`: one driver could run it, by capability or because the role's driver is fixed in code.
- `weighted`: chosen by capacity weight within the first preference group.
- `spill`: the first group had no admissible candidate.
- `trial`: the family is in a trial's treatment arm.
- `fallback`: the legacy decision was used, because the scope's flag is off or the router faulted.
- `wait`: nothing was admissible; the record carries the reason and the next eligible time.

Summary columns are kept as long as the execution. Besides the choice and its basis they hold the launch outcome (started, or failed before the brief), which the health calibration reads, and the trial key and arm of an enrolled family, which the trial readout reads. The input snapshot and candidate list are cleared after 30 days, matching quota history retention.

**Where it is visible.**

- **App, Token Usage window, Routing tab.** Decisions with filters for driver, class, basis and mode; a row expands to its inputs, candidates and verdicts in plain language.
- **App, Token Usage window, Capacity tab.** Per driver: each window's used percentage and reset time, burn, sustainable and running workers, band, health state and switch.
- **App, work item.** A route section beside the cost section, one line per execution.
- **App, Settings.** A Routing section (section 12).
- **CLI.** `boss route decisions`, `boss route explain <execution>`, `boss route state`. These are `boss` commands, not `bossctl`, so a worker can read them. Nothing outside the engine reads its database.

### 8. Safety: invariants, flags and fallback

**Invariants.** Each is stated as the property that must hold, and each is tested where it is enforced.

- **I1. Nothing is held without a route.** No slot, workspace lease or review reservation is claimed for a launch until the router has returned a route for it.
- **I2. One driver's failure does not stop a kind of finishing work, unless a capability requires that driver.** For each finish class either another driver can run it or a recorded reduced shape replaces it (the single-reviewer review). The classes that still depend on one driver are listed in the fit table and shown in the Capacity tab: the `ConflictResolution` and `CiRemediation` kinds (capability); the supervisor, post-merge reviewer, review guide, automation triage and answer agent roles until a trial graduates an alternate; and, outside the router, the utility-model calls and the background coordinator.
- **I3. Owner settings and machine state are separate layers.** The engine never writes an owner flag, switch or pin. Machine state (bands, drain state, trial pauses) lives in its own engine record, under a key of the existing `metadata` table that nothing else writes. An owner setting is read at every decision and wins. Every automatic stop has its own boolean kill switch, read live.
- **I4. A refusal is a wait, never an error.** The router's only negative result is a wait with a reason and a next eligible time. If the router itself faults, that launch uses the legacy decision, the record says `fallback`, and a condition is raised.

**The 2026-12-04 failure, part by part.**

| What happened                                          | What prevents it                                                                                                         |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------ |
| Review members pinned to `claude` could not dispatch   | I2: a member moves to another review driver; if the supervisor's driver cannot launch, the review runs with one reviewer |
| They held review-pool capacity while unable to run     | I1: a batch reserves capacity only after its launches have routes                                                        |
| A quota notice was enforced as a stop                  | A notice is a reading, never a hold (section 4)                                                                          |
| The poller re-wrote the manual override within seconds | I3: the engine never writes an owner setting                                                                             |
| The only remedy was a code fix                         | Every scope is behind a live flag; off restores the legacy path at the next decision                                     |

**Flags.** All are booleans in `engine/feature-flags`, read live, set with `bossctl flags set` or the app's flag viewer. None needs a code change or database edit.

| Flag                                                                    | Default                                                           | Effect when on                                                                                                                                                                                                                                             |
| ----------------------------------------------------------------------- | ----------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `router_shadow`                                                         | on (kill switch)                                                  | Records a shadow decision beside every legacy decision. Changes no launch.                                                                                                                                                                                 |
| `router`                                                                | off                                                               | Work the traffic split allocates today (implementation, revisions, designs, investigations, progression) takes driver, model and effort from the router.                                                                                                   |
| `router_pacing`                                                         | off                                                               | The `paced` and `reserved` bands are enforced. Off: an allowance that is not held admits everything, and the pick is still weighted toward drivers with more room, with remaining-spendable then uniform fallback when every free-capacity weight is zero. |
| `router_drain`                                                          | off                                                               | A draining driver is not a candidate; canary probing runs.                                                                                                                                                                                                 |
| `router_reviews`                                                        | off                                                               | Pre-merge review members are routed. A batch reserves capacity only after its launches have routes, and takes the single-reviewer shape when the supervisor's driver is held or draining.                                                                  |
| `router_single_reviewer`                                                | on, subject to the owner decision                                 | A pre-merge review may run in the single-reviewer shape. Off: it waits. Effective only with `router_reviews`.                                                                                                                                              |
| `router_pool_roles`                                                     | off                                                               | Roles whose driver is fixed in code (supervisor, post-merge reviewer, review guide, automation triage, answer agent) are routed, so they obey bands and can be trialled. Automation-produced tasks are routed by class, not by slot.                       |
| `route_driver_<driver>` (six flags; `route_driver_agy_3p` for `agy-3p`) | on for `claude`, `codex`, `grok`, `agy`; off for `agy-3p`, `kiro` | The driver is a routed candidate. Off: never routed; a pin or a trial still reaches it.                                                                                                                                                                    |
| one per trial                                                           | off                                                               | The trial assigns its share (section 11).                                                                                                                                                                                                                  |

The scope flags have effect only while `router` is on. Nothing this project ships changes a launch until the owner turns `router` on.

**Fallback.** With `router` off, or a scope flag off for that scope, the legacy path decides exactly as at the baseline: the traffic split, pool pins and the resolver. The legacy code is kept, not replaced.

**How each caller handles a wait.**

| Caller                                                                      | On a wait                                                                                                               |
| --------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| Insert of an execution (`insert_execution`, automations, review guide jobs) | The row is stored ready with dispatch wait reason `route_wait`.                                                         |
| Launch admission                                                            | The row is skipped this pass and re-decided on the next, or at its next eligible time. No slot or workspace is claimed. |
| Review batch admission                                                      | The batch does not reserve capacity. A batch that already started re-routes the member, or parks and releases.          |
| Resume of an interrupted execution                                          | The execution keeps its driver, because its session lives there, and waits as a pinned row does.                        |
| Remote-host selection                                                       | A host is chosen after the route, for the routed driver.                                                                |

`route_wait` joins the existing wait reasons, shown on the work card as "waiting for a driver with capacity" with the next eligible time. It raises no attention item and charges no retry budget. It covers what is new: a paced or reserved allowance and a draining driver. A wait whose whole cause is an existing mechanism keeps that mechanism's reason (`driver_quota` for a hold, `driver_cli_admission` for a refused CLI), so the code that releases those waits is not rewritten (mono#4500). When a class has waited longer than a calibrated age, or is projected to have no admissible candidate before the next reset, one aggregate condition is raised.

**Parameters.** No limit, threshold or pacing parameter is enforced until calibration has set it from recorded traffic with a stated margin (section 9). Shadow mode runs on starting hypotheses, which change no launch.

### 9. Feedback and calibration

Outcomes reach routing through three loops with different speeds and different authority.

- **Fast, automatic: capacity and health.** Quota readings, holds and launch failures change bands and drain state within minutes. This loop can move work between drivers. It cannot change a tier.
- **Medium, by pull request: calibration.** Parameters are recomputed from recorded traffic: burn priors and estimator constants, the reserve percentile and margin, the activity profile, the drain threshold and cool-down, the wait-age alert, and the trial hard-stop run length. The method follows [auto-merge policy calibration](../auto-merge-policy-calibration.md): frozen fixtures beside the crate, a replay test, a policy digest, observe before enforce.
- **Slow, by pull request: fit.** Merge rate, first CI pass, revisions and review findings per family, time to ready, and cost per merged family are read through the existing outcomes report for a trial or an experiment. A readout that passes its guardrails leads to a fit-table change.

Observational per-driver outcomes are displayed and never used as a routing input.

**The first calibration chooses; it does not validate.** It needs at least seven days of shadow decisions, covering one full weekly window, because per-window quota history began on 2026-12-09. It produces the parameter values, each with the measurement behind it and the margin applied. The replay then asserts the invariants on the frozen traffic. The replay is model-based: it shows how the mechanism behaves against recorded arrivals and recorded burn, and it cannot show how a provider behaves under a different load. Calibration is a dependency of every enforcing entry in the breakdown, so the gate sits before the phase it governs.

| Parameter                                        | Starting hypothesis (shadow only)                                  | Chosen from                                                                              |
| ------------------------------------------------ | ------------------------------------------------------------------ | ---------------------------------------------------------------------------------------- |
| Burn per worker-hour, per allowance              | The prior in mono#4214, which is not derived from recorded traffic | Recorded change in used percentage over worker-hours                                     |
| Minimum interval and smoothing for the estimator | Enough to span several whole-percent steps                         | Replay error against later readings                                                      |
| Activity profile                                 | Every hour equally active                                          | Recorded launches by hour of week                                                        |
| Reserve percentile and margin                    | 95th percentile of demand, plus 25%                                | Recorded demand of single-driver and no-alternative finish work                          |
| Drain threshold K                                | 2                                                                  | Recorded pre-start failure streaks: the smallest K with no false drain                   |
| Cool-down and its cap                            | 15 minutes, doubling                                               | Recorded recovery times                                                                  |
| Wait-age alert, per class                        | None                                                               | Recorded ready-wait at a high percentile                                                 |
| Trial hard-stop run length                       | None                                                               | The smallest n for which the recorded baseline failure rate to the power n is below 0.01 |

### 10. Experiments stay comparable

The `ci_as_build` readout showed a time-to-merge difference that came from driver mix, and an arm imbalance by first driver whose cause was never found. Routing makes driver mix move with capacity, so the framework needs these rules.

1. **Arm assignment never depends on routing.** It stays a pure hash of the experiment key and the family root id.
2. **Routing never depends on an arm, except a declared route effect.** The router reads an arm only when the experiment declares that its treatment changes a tier or model. The existing `investigation_routing`, `post_merge_review_sonnet` and `ci_fix_standard_tier_v2` are honoured this way, with their keys unchanged, and appear in the decision's `overlays`. For every other experiment both arms meet the same routing policy and the same capacity states.
3. **The router's pick uses a different hash input from the experiment bucket**, so the two are independent by construction.
4. **The readout checks balance as a standing matter.** For each experiment: arm by first-launch driver, and arm by product, with a warning below 0.01, the threshold the sample-ratio check already uses. This would have flagged `ci_as_build` without a hand analysis.
5. **The readout shows per-driver stratified deltas beside the pooled delta**, so a driver-mix effect is visible as such.
6. **Turning the router on is a basis change for driver-scoped experiments.** Experiments that enrol by first-launch driver will see that population shift with capacity. Both arms cross the change together, so the comparison inside the experiment stays valid. The pooled figure may mix two populations, which the strata expose. The date each routing flag is turned on is recorded in the outcomes doc.

One interaction remains and is listed under Risks: a treatment that changes consumption changes quota state, which changes the routing of later families in both arms.

### 11. Trials: bringing up a new driver or model

A trial gives a candidate driver or model a fixed share of eligible work and measures it against comparable work routed normally. It is declared and switched like an experiment flag. This was requested by the repo owner on 2026-12-09, to replace what is being done by hand with Kiro.

**Declaration.** One file per trial in `engine/feature-flags/src/flags/`, beside the experiment flags. It exports a `TRIAL` constant that the build collects the way it collects `EXPERIMENT` today. A sketch, with field names for the implementer to settle:

```rust
pub const TRIAL: RouteTrialSpec = RouteTrialSpec {
    key: "route_trial_kiro_v1",
    candidate: TrialCandidate::Driver("kiro"),
    eligibility: Eligibility {
        classes: &["implementation"],
        effort_levels: &["trivial", "small", "medium"],
        reasoning: &["standard"],
        products: Products::All,
        repos: Repos::All,
    },
    treatment_buckets: 10, // of 100
    guardrails: TrialGuardrails::DEFAULT,
};
```

**Eligibility** is expressed over work classes, review roles, effort levels, reasoning modes, products and repositories. A repository is the one the root row's execution resolved to, which can differ from its product's default (a design sent to a docs repository, a per-row override). The effort, reasoning, product and repository conditions are evaluated once, on the family's root row, using attributes fixed before routing. The class and role conditions select which launches of an enrolled family the trial covers. Eligibility may not read a driver, a quota state, a time, or anything the router computes. Classes, levels and drivers are named by string, as experiment flags name drivers today, so the flags crate keeps no engine dependency. An engine test fails if a trial names an unknown class or driver, or a class its candidate lacks a capability for.

**Assignment.** The unit is the pull request family. A family is in the treatment arm when `experiment_bucket(family_root_id, key)` falls below the trial's share. Every other eligible family is the control and is routed normally. In treatment families, each launch of an eligible class goes to the candidate, with basis `trial`. Launches of other classes, such as the family's reviews, are routed normally.

**Keeping arms comparable.** These rules address what went wrong with `ci_as_build`:

- Eligibility is evaluated identically for both arms before routing, and the attributes are stored at enrolment for both arms. Nothing after assignment can make a family ineligible in one arm only.
- The readout is intention-to-treat. A treatment family stays in the treatment arm when the candidate was paused or could not launch. The readout reports what share of treatment launches the candidate actually ran.
- The standing balance checks of section 10 apply, with arm by effort level and arm by class added. The sample-ratio check runs against the declared share.
- The control is reported both pooled and by the driver that ran it.

**The share is compiled into the key.** Flags are booleans, and the experiments design already rejected a configurable share: changing a share changes the population, which calls for a new key. The owner's control is on or off. The cost is stated: at a 10% share, the existing 15-family comparability gate needs about 150 eligible families, and the 40-family guardrail read needs about 400, against a planning figure of 324 families a week across all work.

**Reusing the experiment framework.** A trial reuses keys (never reused; a new suffix when the basis changes), the bucketing function, the enrolment record, the readout in `boss cost experiment` and the Experiments tab, the guardrail and sample-ratio machinery, and lanes. It adds a `Routing` lane, a per-key share, a route effect, and automatic pause. One trial splits in the `Routing` lane at a time, by the existing lane rule. A unit test fails when a fit-table change touches a class with an active trial without a new trial key.

Assignment by a running counter, to force exact balance, was rejected: it depends on arrival order, cannot be recomputed from ids, and would not correct an imbalance that arises after assignment.

**Automatic pause.** A paused trial routes its treatment families normally. Families keep their arm. The pause is machine state (invariant I3): the trial's flag stays on and the app shows "on, paused" with the reason.

| Signal                                                                                          | Pause       | Resume                                                                    |
| ----------------------------------------------------------------------------------------------- | ----------- | ------------------------------------------------------------------------- |
| The candidate driver is draining or unavailable (section 6)                                     | Immediate   | When the canary succeeds, or the mechanism that stopped the driver clears |
| The candidate's allowance is held                                                               | Immediate   | When the hold ends                                                        |
| A run of treatment launches end without usable output, longer than the calibrated run length    | Immediate   | When the owner turns the flag off and on                                  |
| A guardrail is breached at the 40-family read (merge rate, first CI pass, revisions per family) | At the read | When the owner turns the flag off and on                                  |

The first two would have covered Kiro's launcher failures without a person.

**Graduation.** A trial that passes its comparability gate with guardrails intact graduates by one pull request that adds the candidate to the fit table under a new policy digest, turns the driver's routing switch on by default if it is a new driver, retires the key, and records the readout in the outcomes doc. A driver can join a weighted group only if its quota reading governs dispatch, because the router cannot pace it otherwise. A trial that fails has its key retired and its readout recorded.

**Trials of a fixed role.** The same mechanism is how a role whose driver is fixed in code gains an alternate driver. A trial whose eligibility is, say, the supervisor role and whose candidate is `codex` routes its share of supervisor launches there in normal conditions, so the combination is observed and measured before anything depends on it.

**Limits.** Launches on remote hosts run without a flags store at the baseline and are not enrolled. Kiro's readout cannot include cost while its credits are unrecorded (finding 10). A family whose first launch ran on a trial candidate counts in another experiment only if that experiment lists the candidate's driver as applicable. The loss is at most the trial's share and falls on both arms of the other experiment alike.

### 12. What the router replaces, and the migration

| Mechanism                                                  | With the router on                                                                                                                                                                                       | Remains                                                                            |
| ---------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| Global traffic split                                       | Not read.                                                                                                                                                                                                | Stored as the fallback's configuration. Settings labels it "fallback, not in use". |
| Model from effort level and reasoning (menus, resolver)    | Called by the router for each candidate; its source is stored.                                                                                                                                           | The menus stay the single place a tier maps to a model.                            |
| Per-row `--driver` and `--model`, product defaults         | Highest precedence, as today. A pinned launch waits and holds nothing.                                                                                                                                   | Unchanged for the owner.                                                           |
| Review pool choices                                        | Members move among the three review drivers under `router_reviews`. Roles whose driver is fixed in code are routed under `router_pool_roles` and keep their driver until a trial graduates an alternate. | The owner's review pair setting stays as the members' first group.                 |
| Pool policy by slot (`pool_dispatch_policy_for_worker_id`) | Not applied to routed launches: the route is decided before a slot exists.                                                                                                                               | Used by the fallback path.                                                         |
| Investigation routing (the Opus rule)                      | Unchanged tier rule in the menu, marked unmeasured.                                                                                                                                                      | Changes only through an experiment.                                                |
| `gpt-6.1-sol` selection on `codex`                         | The menu's choice; recorded as the model source.                                                                                                                                                         | Unchanged.                                                                         |
| Quota holds                                                | The source of the `held` band.                                                                                                                                                                           | Unchanged mechanism. A notice no longer stops anything.                            |
| Credential holds and CLI admission (mono#4359, mono#4483)  | Read as inputs: a driver that either has stopped is not a candidate.                                                                                                                                     | Unchanged mechanisms, each with its own flag.                                      |
| Pre-start failure alert                                    | Feeds the drain state machine.                                                                                                                                                                           | The alert remains.                                                                 |

**The owner's remaining controls.** The router flags; one on/off switch per driver; per-row and per-product pins; each trial's on/off. There are no percentages, no dollar ceiling and no preference dial (see Non-goals).

**Order of migration.**

1. Shadow mode lands, on by default. Nothing changes. The Routing and Capacity tabs show what the router would do, and how often it differs from the legacy decision.
2. After at least seven days, calibration sets the parameters.
3. `router` lands, off. The owner turns it on. Work the split allocates is routed by capacity, and the split stops being read.
4. `router_pacing`, `router_drain`, `router_reviews` and `router_pool_roles` land, each off, and are turned on one at a time.
5. Trials land beside step 4, since they need only step 3. The Kiro trial is declared, off, once automatic pause exists.

Turning a flag on is the owner's action, through `bossctl flags set` or the app. No breakdown entry performs it.

## Risks / open questions

Owner decisions:

- **What to do with mono#4214.** It is open, with about 3,900 added lines, and overlaps section 4. The recommendation is to close it and lift its burn estimator into the router crate. Its caps would enforce constants not set from recorded traffic, and its per-driver override menu is the kind of hand control this project removes. The alternative is to merge it first for relief during the shadow period; the router would then reuse its estimator and replace its caps under `router_pacing`. Either way one estimator must remain.
- **Tiers under pressure.** When every candidate for a piece of new work is paced, the work waits at its tier. The alternative, running it a tier lower, is a fit change without measurement. The recommendation is to wait.
- **One reviewer when only one review driver can launch.** The recommendation is to proceed with one reviewer, because a full stop of reviews blocks all finishing work, and the reduced review is recorded and visible. The alternative is to wait for a second driver.
- **The Kiro trial's share and eligibility.** The recommendation is 10% of implementation families at trivial, small and medium effort with standard reasoning.
- **Which work is background.** Post-merge review, automation triage and progression are the proposal. The queue treats them like new work today.

Risks:

- **Lateral equivalence is assumed.** Treating drivers as interchangeable at a tier is what the split already does for the work it allocates, and the router keeps that assumption without having measured it. It is not extended to roles whose driver is fixed in code, which gain an alternate only through a trial.
- **Roles whose driver is fixed in code stay on one driver for now.** The supervisor, post-merge reviewer, review guide, automation triage and answer agent wait when their driver is held or draining. Reviews are covered by the single-reviewer shape. Triage, post-merge review and answers simply stop until the driver returns or a trial graduates an alternate, and the Routing lane runs one trial at a time.
- **One tier changes without a trial.** Under `router_pool_roles`, an automation-produced task no longer gets the strong tier by winning an automation slot. How much work that is was not measured here; `boss execution list --created-via` can count it. The alternative is to keep the slot rule, which the router cannot honour because it decides before a slot is claimed.
- **The single-reviewer shape on `codex` or `agy` is a new combination.** Both parts run daily (member roles on those drivers; single-reviewer batches on `claude`). Their combination has not.
- **Three mechanisms can stop a driver.** Credential holds, CLI admission and the drain state overlap in purpose. The router reads the first two and owns the third, and a failure is attributed to one of them in that order, so a streak is never counted twice. If a later change makes the CLI admission check name more failures, the drain sees fewer, and K must be recalibrated.
- **Burn estimates are coarse.** Most readings are whole percents, sampled every 15 minutes, and one is not monotonic. Use of the same accounts outside Boss burns the same allowance unobserved, which inflates the per-worker estimate and makes the router more conservative. Whether a window resets at a moment or rolls continuously differs by provider and is not documented for all of them; the allowance model takes the provider's stated reset time when the reading carries one.
- **Enforcement waits on data.** At least seven days of shadow traffic must exist before calibration, and nothing is enforced before calibration. The owner keeps managing the split by hand until then.
- **One trial at a time.** The single `Routing` lane makes trials sequential. With about 324 families a week, two concurrent trials would also share one control population.
- **Arms interfere through shared quota.** A treatment that saves or spends more quota shifts routing for later families in both arms. The per-driver strata make the effect visible and do not remove it.
- **An oversubscribed fleet still stalls.** If finishing work alone exceeds every candidate's capacity before reset, routing cannot help. The router says so in advance; the remedies are a measured tier change or more capacity.
- **Record volume.** About 5,000 executions a week produce at least that many decisions. Change-only recording for repeated waits and the 30-day clearing of snapshots bound it.
- **Unrouted model use.** The background coordinator session and utility-model calls stay outside the router and depend on one provider each. That exclusion is intentional (Non-goals): this design does not give those calls a capacity-aware resolution seam.
- **Published capability figures are not evidence about this repository's work.** The DeepSWE v1.1 near-parity claim for `gpt-6.1-sol` (OpenAI, 2026-09-29) and the review cost-per-task figures from Bigger Isn't Always Better (2026) cited in section 3 are hypotheses to test through trials.

## Proposed implementation task breakdown

Breakdown size: 25 entries (25 in-scope, 0 deferred) — one entry per seam: the pure policy crate in two steps, decision storage, the engine adapter, shadow recording, the protocol verbs and each consumer of them, calibration in two steps, one enforcing flag per scope, the experiment readout, and trials from declaration to the first declared trial.

Estimates include tests and build plumbing and stay within 25 files and 1,500 changed lines per entry, under the repository's 30-file limit.

Order and parallelism:

- Four entries can start at once: the router crate, route decision storage, the balance checks in the experiment readout, and trial declarations.
- Storage adapter chain (shared `route_view.rs`, `route_enforce.rs` and `worker_spawn.rs`): fleet snapshot, shadow routing, per-driver switches, the router flag, launch from the stored route, pacing bands, drain, review members, fixed roles. These land in that order.
- Trial assignment needs only the stored route and the trial declarations, so it runs beside pacing and drain and the Kiro trial does not wait for review routing. It shares `route_enforce.rs` with that chain, where it adds a branch ahead of the weighted pick and leaves admission alone.
- App chain (shared `TokenUsageWindow.swift` and `TokenUsageWindowStore.swift`): the Routing tab, then the Capacity tab.
- Readout chain (shared `outcomes.rs` and the experiment views): balance checks, trial readout, trial guardrails.
- The two calibration entries precede every enforcing entry. They need at least seven days of shadow decisions, so shadow routing should land early.
- Turning a flag on is the owner's action and is not an entry.

### Router crate with work classes and candidates

Create the pure policy crate `tools/boss/engine/router/`. It holds the request, fleet and policy types, the derivation of work class and band (section 2), candidate enumeration over the existing resolver and capability rules (section 3), the first fit table, and the route decision type with a verdict for every candidate (section 7). In this entry every candidate that is not held is admissible and all weights are equal. Nothing calls the crate yet.

Major deliverables:

1. The crate builds with minimal visibility and one-way edges to the `effort`, `driver` and `protocol` crates, and has no storage, clock or network access.
2. `route()` returns a route or a wait and never an error; the same inputs always give the same decision, and the decision serialises to the stored shape.
3. A parity test proves that for every class, driver, effort level and reasoning mode the router's model and provider effort equal the existing resolver's.

Likely changed files:

- `tools/boss/engine/router/BUILD.bazel` (new)
- `tools/boss/engine/router/Cargo.toml` (new)
- `tools/boss/engine/router/src/*.rs` (~7 new files)
- `tools/boss/engine/router/tests/*.rs` (~2 new files)
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/effort/BUILD.bazel` (visibility)
- `tools/boss/engine/driver/BUILD.bazel` (visibility)

Estimated size: ~16 files / ~1,400 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Router capacity model and bands

Add the capacity half of the policy (section 4): allowances and their windows, the burn estimator, the sustainable figure, the reserve, the four bands with what each admits, and weights from free sustainable workers clamped at zero, with remaining-spendable then uniform fallback when the total is zero. All parameters sit in one policy struct with a version digest. Their values are the starting hypotheses of section 9 and are marked uncalibrated.

Major deliverables:

1. Band and admission logic, with table-driven tests that include a driver bound by two allowances, a sustainable figure below one, and a pick among candidates whose free sustainable workers are all zero or negative, which uses remaining spendable then uniform and never returns a fault.
2. A burn estimator that tolerates whole-percent steps and a reading that steps down.
3. A policy digest that changes whenever a parameter or the fit table changes.

Likely changed files:

- `tools/boss/engine/router/src/*.rs` (~6 files)
- `tools/boss/engine/router/tests/*.rs` (~2 new files)
- `tools/boss/engine/router/BUILD.bazel`

Estimated size: ~9 files / ~1,300 changed lines

Effort hint: large

Dependencies: Router crate with work classes and candidates

Scope: in-scope

### Route decision storage

Add the `route_decisions` table and its access functions to the work database (section 7). Summary columns cover the execution, time, mode, policy digest, class, band, tier, chosen driver, model and effort, basis, legacy driver, wait reason, next eligible time, launch outcome, and trial key and arm. The input snapshot and candidate list are one JSON column. A new row is written only when the outcome for an execution changes. The functions take plain column values and a JSON string, so this entry does not depend on the router crate.

Major deliverables:

1. A migration with a UTC id in the registry, covered by the upgrade tests the migrations doc requires.
2. Insert with change-only recording, a launch-outcome update, a filtered list query and a per-execution query, each tested.
3. A function that clears snapshots older than 30 days and keeps the summary columns.

Likely changed files:

- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_baseline.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/route_decisions.rs` (new)
- `tools/boss/engine/work-db/src/route_decisions_tests.rs` (new)

Estimated size: ~7 files / ~900 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Fleet snapshot from engine state

Add the work-database adapter that builds the router's fleet snapshot from state the engine already stores (section 4): the latest quota windows for each allowance, quota holds, credential holds and CLI admission refusals, launches running by driver and band, ready demand by class, and burn inputs from quota history. It makes no provider probe. Nothing outside tests calls it until shadow routing lands.

Major deliverables:

1. A snapshot builder that reads inside one transaction and maps each driver to its allowances, including a driver bound by two.
2. Tests over seeded quota history and executions, including a driver with no reading, a reading that does not govern dispatch, and a driver stopped by a credential hold or a CLI refusal.
3. The work database crate depends on the router crate, with visibility granted to it alone.

Likely changed files:

- `tools/boss/engine/work-db/src/route_view.rs` (new)
- `tools/boss/engine/work-db/src/route_view_tests.rs` (new)
- `tools/boss/engine/work-db/src/driver_quota_history.rs`
- `tools/boss/engine/work-db/src/driver_exhaustion.rs`
- `tools/boss/engine/work-db/src/driver_credentials.rs`
- `tools/boss/engine/work-db/src/driver_cli_admission.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/work-db/Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/router/BUILD.bazel` (visibility)

Estimated size: ~12 files / ~1,300 changed lines

Effort hint: medium

Dependencies: Router capacity model and bands

Scope: in-scope

### Shadow routing for every launch

Add the `router_shadow` flag, on by default as a kill switch. While it is on, each of the two decision points (insert and launch admission) also calls the router and stores the result with mode `shadow` beside the legacy decision, including the legacy driver for comparison. When the worker starts or fails before its brief, that outcome is written to the decision. No launch changes. This entry also adds the single router-flags snapshot that the engine app pushes into storage, matched by name prefix so later router flags need no new plumbing, and calls snapshot clearing from the existing quota-history pruning pass.

Major deliverables:

1. A shadow decision and launch outcome for every execution kind, including the kinds that skip the traffic split, with tests that the legacy decision is identical with the flag on and off.
2. A router fault is caught and logged and never alters or delays the legacy decision.
3. A new operational doc, `tools/boss/docs/router.md`, linked from the operational docs index.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router_shadow.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/work-db/src/route_flags.rs` (new)
- `tools/boss/engine/work-db/src/route_shadow.rs` (new)
- `tools/boss/engine/work-db/src/route_shadow_tests.rs` (new)
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/dispatch.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/pre_start_streak.rs`
- `tools/boss/docs/router.md` (new)
- `tools/boss/docs/operational-docs.md`

Estimated size: ~14 files / ~1,300 changed lines

Effort hint: medium

Dependencies: Route decision storage; Fleet snapshot from engine state

Scope: in-scope

### Protocol and engine verbs for routing

Add three read-only request verbs and their result events: list route decisions (filters for driver, class, basis, mode and time range), the decisions of one execution, and router state (per driver its switch, health, allowances and windows, burn, sustainable and running workers and band, plus the classes that depend on one driver). The engine answers them from its own storage, so no consumer reads the database.

Major deliverables:

1. The three verbs, their result types and request-contract entries, with wire tests.
2. Engine handlers with tests over seeded decisions and a seeded fleet.
3. The verbs are available to `boss` in a worker session, as the cost reports are.

Likely changed files:

- `tools/boss/protocol/src/types/route.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/wire/requests_tail.rs`
- `tools/boss/protocol/src/wire/events.rs`
- `tools/boss/protocol/src/wire/frontend_event_wire_tests.rs`
- `tools/boss/protocol/src/wire/frontend_event_field_tests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/dispatch.rs`
- `tools/boss/engine/app/src/app/route.rs` (new)
- `tools/boss/engine/app/src/app/tests.rs`
- `tools/boss/engine/app/src/app/tests/route.rs` (new)
- `tools/boss/engine/app/src/app/frontend_event_kind.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/work-db/src/route_decisions.rs`
- `tools/boss/engine/work-db/src/route_view.rs`

Estimated size: ~19 files / ~1,400 changed lines

Effort hint: large

Dependencies: Shadow routing for every launch

Scope: in-scope

### CLI route commands

Add `boss route decisions`, `boss route explain <execution>` and `boss route state`, each with text output and `--json`. `explain` prints in plain language the inputs, each candidate, and why it was chosen or rejected. `decisions` can group counts by class, driver, basis or mode, which also answers the per-kind demand question `boss execution list` cannot (finding 12).

Major deliverables:

1. The three subcommands, with formatter tests for text and JSON.
2. Filters matching the verb, a `--since` range and `--group-by` on `decisions`.
3. The router doc lists the commands and shows how to read one decision.

Likely changed files:

- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/lib.rs`
- `tools/boss/cli/src/route_cmds.rs` (new)
- `tools/boss/cli/src/route_format.rs` (new)
- `tools/boss/cli/src/route_cmds_tests.rs` (new)
- `tools/boss/cli/src/tests.rs`
- `tools/boss/docs/router.md`

Estimated size: ~8 files / ~900 changed lines

Effort hint: medium

Dependencies: Protocol and engine verbs for routing

Scope: in-scope

### App Routing tab and work-item route section

Add a Routing tab to the Token Usage window and a route section to the work item detail (section 7). The tab lists decisions with filters for driver, class, basis and mode, shows how often the shadow decision differs from the legacy driver, and expands a row to its inputs, candidates and verdicts in plain language. The work item shows one line per execution beside its cost section.

Major deliverables:

1. The Routing tab, backed by the list verb, with model and formatting tests.
2. The work-item route section in the card popover and the navigator history.
3. Screenshots of both, captured with the isolated capture recipe and registered as evidence.

Likely changed files:

- `tools/boss/app-macos/Sources/TokenUsageWindow.swift`
- `tools/boss/app-macos/Sources/TokenUsageWindowStore.swift`
- `tools/boss/app-macos/Sources/TokenUsageRoutingView.swift` (new)
- `tools/boss/app-macos/Sources/RouteModels.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel+Routing.swift` (new)
- `tools/boss/app-macos/Sources/WorkItemRouteSection.swift` (new)
- `tools/boss/app-macos/Sources/ChatViewModel.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Sources/EngineClient.swift`
- `tools/boss/app-macos/Sources/EngineEvent.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+EventHandling.swift`
- `tools/boss/app-macos/Sources/WorkCardPopover.swift`
- `tools/boss/app-macos/Sources/WorkNavigatorHistory.swift`
- `tools/boss/app-macos/Tests/BossTests/RouteModelsTests.swift` (new)
- `tools/boss/app-macos/Tests/BossTests/TokenUsageRoutingTests.swift` (new)

Estimated size: ~16 files / ~1,400 changed lines

Effort hint: large

Dependencies: Protocol and engine verbs for routing

Scope: in-scope

### App Capacity tab

Add a Capacity tab to the Token Usage window, backed by the router state verb. For each driver it shows each window's used percentage and reset time, burn, sustainable and running workers, band, health state and switch. Below that it lists the classes that depend on one driver (invariant I2).

Major deliverables:

1. The Capacity tab, with model and formatting tests.
2. The list of single-driver classes, taken from router state and not hard-coded in the app.
3. A screenshot captured with the isolated capture recipe and registered as evidence.

Likely changed files:

- `tools/boss/app-macos/Sources/TokenUsageWindow.swift`
- `tools/boss/app-macos/Sources/TokenUsageWindowStore.swift`
- `tools/boss/app-macos/Sources/TokenUsageCapacityView.swift` (new)
- `tools/boss/app-macos/Sources/RouteModels.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+Routing.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageCapacityTests.swift` (new)

Estimated size: ~7 files / ~800 changed lines

Effort hint: medium

Dependencies: App Routing tab and work-item route section

Scope: in-scope

### Per-driver routing switches

Add six boolean flags named `route_driver_<driver>`, on for `claude`, `codex`, `grok` and `agy` and off for `agy-3p` and `kiro` (section 8). A driver whose switch is off is never a routed candidate; an owner pin or a trial still reaches it. The switches reach the adapter through the router-flags snapshot and appear in router state. Until enforcement lands they affect shadow decisions only.

Major deliverables:

1. The six flags with their defaults, covered by the flag tests.
2. Candidate enumeration honours the switch, and a switched-off candidate is recorded as rejected with that reason.
3. The router doc describes the switch as the owner's off control for a driver.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/route_driver_*.rs` (~6 new files)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/work-db/src/route_view.rs`
- `tools/boss/engine/work-db/src/route_view_tests.rs`
- `tools/boss/engine/work-db/src/route_flags.rs`
- `tools/boss/docs/router.md`

Estimated size: ~12 files / ~500 changed lines

Effort hint: small

Dependencies: Shadow routing for every launch

Scope: in-scope

### Calibration fixtures and replay harness

Freeze at least seven days of recorded traffic as fixtures beside the router crate and add the harness that replays them through the router (section 9). The entry begins by checking, with `boss route decisions`, that shadow decisions span at least seven days and one reset of each dispatch-governing weekly window. If they do not, it stops and reports the first date on which they will. The fixtures are compact aggregates extracted with `boss route decisions --json`, `boss cost quota --json` and `boss execution list --json`, never from the database. They hold arrivals by hour, class and band; quota readings per window; running workers per driver per interval; sequences of launch outcomes per driver; and ready-wait by class.

Major deliverables:

1. Fixture files, with the commands and date range that produced them recorded in `tools/boss/docs/router-calibration.md`.
2. A replay harness, run by `bazel test`, that reports burn per allowance, demand percentiles, failure streaks and waits for a given policy.
3. The measurements at the starting hypotheses, recorded in the doc with no parameter changed.

Likely changed files:

- `tools/boss/engine/router/fixtures/*.json` (~4 new files)
- `tools/boss/engine/router/tests/calibration.rs` (new)
- `tools/boss/engine/router/src/replay.rs` (new)
- `tools/boss/engine/router/src/lib.rs`
- `tools/boss/engine/router/BUILD.bazel`
- `tools/boss/docs/router-calibration.md` (new)
- `tools/boss/docs/operational-docs.md`

Estimated size: ~10 files / ~1,400 changed lines

Effort hint: medium

Dependencies: CLI route commands

Scope: in-scope

### Calibrated pacing and health parameters

Choose every parameter in the table of section 9 from the frozen fixtures, and record each value with the measurement behind it and the margin applied. This study chooses the parameters; it does not validate an earlier choice. The replay test then asserts the invariants of section 8 on the frozen traffic at the chosen values.

Major deliverables:

1. Parameter values in the policy under a new digest, each traced in `router-calibration.md` to a measurement and a stated margin.
2. Replay assertions at the chosen values: no dispatch-governing window is exhausted before its reset, and no finish class waits while a candidate has room.
3. The doc states what the replay cannot show and lists any parameter the data could not support, which then stays unenforced.

Likely changed files:

- `tools/boss/engine/router/src/policy.rs`
- `tools/boss/engine/router/tests/calibration.rs`
- `tools/boss/docs/router-calibration.md`
- `tools/boss/docs/router.md`

Estimated size: ~5 files / ~600 changed lines

Effort hint: medium

Dependencies: Calibration fixtures and replay harness

Scope: in-scope

### Router flag with fallback and route wait

The first entry that changes a launch. Add the `router` flag, off by default and read live. With it on, work the traffic split allocates today (implementation, revisions, designs, investigations, progression) takes its driver from the router at insert and at launch admission. At this stage an allowance that is not held admits everything and the pick is weighted toward drivers with more room, with remaining-spendable then uniform fallback when every free-capacity weight is zero (section 4). With the flag off, the legacy path decides exactly as before. A router fault uses the legacy decision for that launch and records basis `fallback`. A wait the router originates is stored as the new dispatch wait reason `route_wait`; a wait whose whole cause is a quota hold or a refused CLI keeps its existing reason. Either claims no slot or workspace, raises no attention item and charges no retry budget. A resumed execution keeps its driver.

Major deliverables:

1. The flag and the fallback, with tests that flag-off decisions equal the legacy path's, that a toggle takes effect at the next decision without a restart, and that with the router on and pacing off a pick among non-held candidates all at or above sustainable capacity succeeds (non-negative weights, remaining-spendable then uniform fallback) and does not record basis `fallback`.
2. `route_wait` in the engine, the merge popover text, the work card ("waiting for a driver with capacity", with the next eligible time) and the wait-reasons doc.
3. Tests for invariants I1 and I4: nothing is claimed without a route, and no caller surfaces a wait as an error.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/dispatch.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs` (new)
- `tools/boss/engine/work-db/src/route_enforce_tests.rs` (new)
- `tools/boss/engine/work-db/src/route_shadow.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/executions_runs.rs`
- `tools/boss/engine/storage-values/src/dispatch_wait.rs`
- `tools/boss/engine/work-db/src/merge_popover.rs`
- `tools/boss/engine/work-db/src/merge_popover_tests.rs`
- `tools/boss/engine/work-db/src/cli_admission_wait_tests.rs`
- `tools/boss/app-macos/Sources/WorkCardStatus.swift`
- `tools/boss/app-macos/Tests/BossTests/WorkCardStatusTests.swift`
- `tools/boss/docs/dispatch-wait-reasons.md`
- `tools/boss/docs/router.md`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~19 files / ~1,400 changed lines

Effort hint: large

Dependencies: Per-driver routing switches; Calibrated pacing and health parameters

Scope: in-scope

### Launch from the stored route

Make the stored route the single source for what a routed launch runs on. The spawn path takes model and provider effort from the enforced route decision instead of resolving them again, and remote-host selection runs after the route, for the routed driver (finding 13). With `router` off nothing changes.

Major deliverables:

1. Spawn uses the routed model and provider effort, with a test that the launched values equal the stored decision's.
2. Remote-host selection uses the routed driver for a routed launch.
3. Flag-off tests show the spawn configuration and host choice are unchanged from the baseline.

Likely changed files:

- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/traffic_split_tests.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs`
- `tools/boss/engine/work-db/src/route_enforce_tests.rs`
- `tools/boss/engine/work-db/src/route_decisions.rs`

Estimated size: ~8 files / ~700 changed lines

Effort hint: medium

Dependencies: Router flag with fallback and route wait

Scope: in-scope

### Pacing bands

Add the `router_pacing` flag, off by default. With it on, the `paced` and `reserved` bands are enforced (sections 4 and 5): start work is admitted up to the sustainable figure, background work runs only on spare capacity, and finish work is exempt until the reserve. Add two aggregate conditions to the conditions feed: a class that has waited longer than its calibrated age, and a projection that finish work alone will exceed capacity before a reset.

Major deliverables:

1. Band enforcement behind the flag, with tests for each allowance band against each work band, and flag-off tests equal to the prior behaviour.
2. The two conditions, visible in the conditions feed and the app.
3. A replay assertion on the frozen traffic that no dispatch-governing window is exhausted before its reset with pacing on.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router_pacing.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs`
- `tools/boss/engine/work-db/src/route_enforce_tests.rs`
- `tools/boss/engine/work-db/src/route_view.rs`
- `tools/boss/engine/work-db/src/route_view_tests.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/engine/router/tests/calibration.rs`
- `tools/boss/docs/router.md`

Estimated size: ~12 files / ~1,100 changed lines

Effort hint: medium

Dependencies: Launch from the stored route

Scope: in-scope

### Automatic drain and canary recovery

Add the `router_drain` flag, off by default, and the health state machine of section 6. The pure transitions live in the router crate. The engine holds the state under its own key in the `metadata` table, separate from every owner setting (invariant I3), and feeds it from the existing pre-start failure observer. A failure that a credential hold or a CLI admission refusal accounts for does not count toward the streak. A draining driver is not a candidate, launches that failed before start are requeued without a retry-budget charge, and one canary launch probes after the cool-down. A condition names the driver, the reason and the next probe.

Major deliverables:

1. The state machine with a test for each transition, including the canary and the doubling cool-down, and a replay of the recorded launch outcomes showing no drain on a streak that cleared by itself.
2. Drain enforced behind the flag; turning the driver's switch off and on forces a probe; the engine never writes an owner flag.
3. A draining-driver condition in the conditions feed and the app, and health state in router state.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router_drain.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/router/src/health.rs` (new)
- `tools/boss/engine/router/src/lib.rs`
- `tools/boss/engine/router/tests/health.rs` (new)
- `tools/boss/engine/router/tests/calibration.rs`
- `tools/boss/engine/work-db/src/route_health.rs` (new)
- `tools/boss/engine/work-db/src/route_health_tests.rs` (new)
- `tools/boss/engine/work-db/src/route_view.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/pre_start_streak.rs`
- `tools/boss/engine/execution-contracts/src/pre_start_streak.rs`
- `tools/boss/engine/dispatch/src/coordinator/run.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/docs/router.md`

Estimated size: ~19 files / ~1,400 changed lines

Effort hint: large

Dependencies: Pacing bands

Scope: in-scope

### Routed pre-merge review members

Add the `router_reviews` and `router_single_reviewer` flags (section 5). With `router_reviews` on, pre-merge review members are routed among the three review-eligible drivers, with the owner's review pair as the first group, and a batch reserves review-pool capacity only after its launches have routes. When the supervisor's driver is held or draining, or only one review driver can launch, the batch takes the existing single-reviewer shape on a review driver that can launch. With `router_single_reviewer` off it waits instead and holds nothing. A review route never reads the driver that authored the change.

Major deliverables:

1. Member routing and reserve-after-route behind `router_reviews`, with a test that reproduces the 2026-12-04 conditions (a quota notice and then a hold on `claude`) and shows that reviews continue and no batch holds capacity it cannot use.
2. The single-reviewer shape on each of the three review drivers, with verdict-application tests, and the wait path with `router_single_reviewer` off.
3. Flag-off tests equal to the baseline review dispatch.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router_reviews.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/router_single_reviewer.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/work-db/src/review_batches.rs`
- `tools/boss/engine/work-db/src/review_batch_solo.rs`
- `tools/boss/engine/work-db/src/review_drivers.rs`
- `tools/boss/engine/work-db/src/review_batch_quota.rs`
- `tools/boss/engine/work-db/src/review_quota_policy.rs`
- `tools/boss/engine/work-db/src/route_reviews.rs` (new)
- `tools/boss/engine/work-db/src/route_reviews_tests.rs` (new)
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/router/src/policy.rs`
- `tools/boss/engine/core/src/coordinator_tests/review_batch_dispatch.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/docs/router.md`

Estimated size: ~16 files / ~1,400 changed lines

Effort hint: large

Dependencies: Automatic drain and canary recovery

Scope: in-scope

### Routed fixed roles

Add the `router_pool_roles` flag, off by default. With it on, the roles whose driver is fixed in code (supervisor, post-merge reviewer, review guide, automation triage, answer agent) are routed. Each keeps its driver and tier as its only candidate, obeys its band, waits as `route_wait` holding nothing, and becomes a class a trial can name. Automation-produced tasks are routed by their class and no longer take driver and tier from the slot they win (finding 6). The pull request states that tier change and how many launches it would have affected in the previous seven days, counted with `boss execution list --created-via`.

Major deliverables:

1. The five roles routed behind the flag, with parity tests on driver, model and effort and band tests: background roles wait while their driver is paced, and finish roles run until it is held or draining.
2. Slot-independent routing of automation-produced tasks, with the measured count in the pull request.
3. Router state lists these roles as depending on one driver, and flag-off tests equal the baseline.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router_pool_roles.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/storage-values/src/pool_policy.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/work-db/src/review_batches.rs`
- `tools/boss/engine/work-db/src/review_guide_jobs.rs`
- `tools/boss/engine/work-db/src/automations.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/route_pool_roles.rs` (new)
- `tools/boss/engine/work-db/src/route_pool_roles_tests.rs` (new)
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/router/src/policy.rs`
- `tools/boss/engine/router/tests/fixed_roles.rs` (new)
- `tools/boss/docs/router.md`

Estimated size: ~15 files / ~1,300 changed lines

Effort hint: large

Dependencies: Routed pre-merge review members

Scope: in-scope

### App Routing settings

Add a Routing section to Settings (section 12). It shows whether routing is in shadow or on, the per-driver switches as toggles, and the scope flags, all set through the existing flag verbs. The traffic split controls stay and are labelled "fallback, not in use" while `router` is on. There are no percentage controls for routing.

Major deliverables:

1. The Routing section with per-driver toggles and scope flags, with view-model tests.
2. The fallback label on the traffic split while `router` is on.
3. A screenshot captured with the isolated capture recipe and registered as evidence, and the settings doc updated.

Likely changed files:

- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Sources/Settings/RoutingSettingsSection.swift` (new)
- `tools/boss/app-macos/Sources/DriverTrafficSplit.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+Settings.swift`
- `tools/boss/app-macos/Sources/ChatViewModel+FeatureFlags.swift`
- `tools/boss/app-macos/Tests/BossTests/RoutingSettingsTests.swift` (new)
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~8 files / ~700 changed lines

Effort hint: medium

Dependencies: Router flag with fallback and route wait

Scope: in-scope

### Balance checks in the experiment readout

Add standing balance checks to the experiment readout (section 10): for each experiment, arm by first-launch driver and arm by product, with a warning below 0.01, and per-driver stratified deltas beside the pooled delta. They appear in `boss cost experiment` and in the Experiments tab of the Token Usage window. This entry does not depend on the router.

Major deliverables:

1. The balance statistics and strata in the outcomes report, with tests that include the recorded `ci_as_build` split by first driver (26 against 57).
2. CLI and app rendering, with formatter tests.
3. The token experiments doc explains the checks and what a warning means.

Likely changed files:

- `tools/boss/engine/core/src/cost_report/outcomes/balance.rs` (new)
- `tools/boss/engine/core/src/cost_report/outcomes.rs` (wiring only; the file is near the size limit)
- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/cli/src/cost_experiment_health.rs`
- `tools/boss/cli/src/cost_experiment_format.rs`
- `tools/boss/cli/src/cost_experiment_tests.rs`
- `tools/boss/app-macos/Sources/TokenUsageExperimentHealth.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentComparison.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageExperimentTests.swift`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~12 files / ~1,100 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Trial declarations

Add the declaration half of trials (section 11) to the feature-flags crate. A trial is a flag file in `src/flags/` that also exports a `TRIAL` constant, collected by the Bazel genrule and the Cargo build script as `EXPERIMENT` constants are. The spec names its candidate, eligibility, share and guardrails by string, so the crate keeps no engine dependency. A new `Routing` lane carries trials. Tests specific to one trial live in its flag file, as flag tests do since mono#4531; the shared lane and key tests live in `src/experiments/tests.rs`. This entry declares no trial.

Major deliverables:

1. `RouteTrialSpec` and its collection, with a test fixture trial covered under both collectors (`feature-flags_test` for the genrule, `fallback_feature_flags_test` for the build script).
2. The `Routing` lane, with tests for the one-split-per-lane rule and for key uniqueness against experiment and retired keys.
3. The crate's README describes how to declare a trial and why its share is part of its key.

Likely changed files:

- `tools/boss/engine/feature-flags/BUILD.bazel`
- `tools/boss/engine/feature-flags/build.rs`
- `tools/boss/engine/feature-flags/README.md`
- `tools/boss/engine/feature-flags/src/lib.rs`
- `tools/boss/engine/feature-flags/src/route_trials.rs` (new)
- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/feature-flags/src/experiments/tests.rs`
- `tools/boss/engine/feature-flags/src/ordering_tests.rs`

Estimated size: ~9 files / ~600 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Trial assignment and routing

Add the routing half of trials (section 11). The engine app passes the declared trials and their on/off state into storage with the router-flags snapshot. At a family's first routed launch the adapter evaluates eligibility on the root row, assigns by `experiment_bucket(family_root_id, key)`, and stores the trial key and arm on the decision for both arms. Launches of an eligible class in a treatment family go to the candidate with basis `trial`. A candidate that is a model on an existing driver uses the same path. The arm is also stamped on the execution with its experiment arms, so the existing readout can see it.

Major deliverables:

1. Enrolment and assignment, with tests that assignment is a pure function of family id and key, that both arms are stored alike, and that the router's own pick is independent of the bucket.
2. Trial routing with basis `trial`, behind the trial's flag and `router`; with either off, launches route normally.
3. An engine test that fails when a declared trial names an unknown class or driver, or a class its candidate cannot run.

Likely changed files:

- `tools/boss/engine/router/src/trial.rs` (new)
- `tools/boss/engine/router/src/lib.rs`
- `tools/boss/engine/router/tests/trial.rs` (new)
- `tools/boss/engine/app/src/app.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/work-db/src/route_flags.rs`
- `tools/boss/engine/work-db/src/route_trials.rs` (new)
- `tools/boss/engine/work-db/src/route_trials_tests.rs` (new)
- `tools/boss/engine/work-db/src/route_enforce.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/docs/router.md`

Estimated size: ~15 files / ~1,300 changed lines

Effort hint: large

Dependencies: Launch from the stored route; Trial declarations

Scope: in-scope

### Trial readout

Add trials to the experiment readout. `boss cost experiment` and the Experiments tab show each trial with its arms analysed by intention to treat, the share of treatment launches the candidate actually ran, the control both pooled and by the driver that ran it, the sample-ratio check against the declared share, and the balance checks with arm by effort level and arm by class added.

Major deliverables:

1. Trial arms in the outcomes report from stored enrolment, with tests for a paused trial (families keep their arm) and for a candidate that ran only part of its share.
2. CLI and app rendering, including a plain "cost not available" for a credit-billed candidate.
3. The token experiments doc covers trials: keys, the `Routing` lane, reading a trial, graduation and retirement.

Likely changed files:

- `tools/boss/engine/core/src/cost_report/outcomes/trials.rs` (new)
- `tools/boss/engine/core/src/cost_report/outcomes.rs` (wiring only)
- `tools/boss/engine/core/src/cost_report/outcomes/balance.rs`
- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/engine/work-db/src/family_outcomes.rs`
- `tools/boss/cli/src/cost_experiment_health.rs`
- `tools/boss/cli/src/cost_experiment_format.rs`
- `tools/boss/cli/src/cost_experiment_tests.rs`
- `tools/boss/app-macos/Sources/TokenUsageExperimentsView.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentHealth.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageExperimentTests.swift`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~14 files / ~1,300 changed lines

Effort hint: large

Dependencies: Balance checks in the experiment readout; Trial assignment and routing

Scope: in-scope

### Trial guardrails and automatic pause

Add automatic pause (section 11). A trial pauses at once when its candidate driver is draining or unavailable or its allowance is held, and when a run of treatment launches longer than the calibrated length ends without usable output. It pauses at the 40-family read when a guardrail is breached; the engine evaluates that read in its periodic maintenance pass. A paused trial routes its treatment families normally and families keep their arm. Pause is machine state beside the health state, and the flag stays on. Resume is automatic for the first two signals and by the owner turning the flag off and on for the others.

Major deliverables:

1. Pause and resume logic in the router crate with a test for each signal, and its stored state in the engine.
2. Pause state in router state, `boss route state`, the Experiments tab ("on, paused", with the reason) and a condition.
3. A test replaying two launches that fail before the brief on a trial driver, showing that the trial pauses and its families route normally with no owner action.

Likely changed files:

- `tools/boss/engine/router/src/trial_guard.rs` (new)
- `tools/boss/engine/router/src/lib.rs`
- `tools/boss/engine/router/tests/trial_guard.rs` (new)
- `tools/boss/engine/work-db/src/route_health.rs`
- `tools/boss/engine/work-db/src/route_health_tests.rs`
- `tools/boss/engine/work-db/src/route_trials.rs`
- `tools/boss/engine/work-db/src/route_view.rs`
- `tools/boss/engine/core/src/cost_report/outcomes/trials.rs`
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/protocol/src/types/route.rs`
- `tools/boss/engine/app/src/app/route.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/cli/src/route_format.rs`
- `tools/boss/app-macos/Sources/RouteModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageExperimentsView.swift`
- `tools/boss/docs/router.md`

Estimated size: ~19 files / ~1,400 changed lines

Effort hint: large

Dependencies: Automatic drain and canary recovery; Trial readout

Scope: in-scope

### Kiro trial declaration

Declare the Kiro trial as `route_trial_kiro_v1`, off by default: 10% of implementation families at trivial, small and medium effort with standard reasoning, unless the owner decision recorded on this design says otherwise. The owner turns it on once Kiro launches reliably again. The readout shows no cost for the candidate while its credits are unrecorded (finding 10).

Major deliverables:

1. The trial's flag file with its share, eligibility and guardrails, covered by the flag and trial tests.
2. An entry in the token experiments doc with the key, the basis, and the number of eligible families the comparability gate needs at that share.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/route_trial_kiro_v1.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/docs/token-experiments.md`
- `tools/boss/docs/router.md`

Estimated size: ~4 files / ~200 changed lines

Effort hint: small

Dependencies: Trial guardrails and automatic pause

Scope: in-scope
