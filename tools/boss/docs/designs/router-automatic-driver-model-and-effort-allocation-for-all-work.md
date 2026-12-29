# Router: one recorded, capacity-aware decision for the driver, model and effort of every launch

- Date: 2026-12-09 (local).
- Routing eligibility and credit evidence refreshed on 2026-12-10 against the current driver implementations. The week's counts below remain historical; they precede Kiro's increase to 30% of configured traffic on 2026-12-10, reported by the repo owner.
- Amended on 2026-12-10 (local) with the repo owner's direction of the same day on cost: compare drivers in budget share, model each budget as an included part plus metered use, let resets shape admission, and fix how token experiments read families whose runs span drivers. The amendment is folded into the sections below. Its code baseline is `main` `56ee8561` (mono#4627); the cost-report and enrolment files it cites are unchanged since `569bde62` (mono#4565).
- Status: design with partial implementation. This refresh changes no implementation, allocation or stored setting.
- Baseline refresh: 2026-12-22, checked against fetched `main` `6436fb57417c` (mono#5350). Current mechanisms below supersede the original baseline where noted; the December 9–10 measurements remain historical. Materialisation is checked against the project's implementation rows, not inferred from code existence.
- 2026-12-23: `investigation_routing` was enabled after this design was written, then adopted and made permanent. It is no longer a route effect; mentions of it below record the design at their date. See [token experiment outcomes](../token-experiments-outcomes.md#investigation_routing).
- Baseline: code read at `main` `1f420ad8` (mono#4535). The 25 commits that merged before this document was pushed (up to `a5ed6454`, mono#3723) were checked for overlap. Three bear on the design and are cited by number: mono#4538 (per-window quota history), mono#4483 (dispatch routes around a driver whose CLI cannot launch) and mono#4531 (flag tests moved beside flag definitions). `ci_as_build` was adopted as the default in the same interval; its readout is cited as history.
- Evidence: code reading at the baseline; `boss cost quota`, `boss execution list` and `boss cost --help` run against the live engine on 2026-12-09 between 23:05 and 23:31 CST; execution, token and outcome figures gathered from the engine's reports the same evening at about 22:40 CST and not re-derived here; [token experiment outcomes](../token-experiments-outcomes.md); the pricing table in `tools/boss/engine/core/src/cost_pricing_table.rs` (as of 2026-12-06), compared with published list prices on 2026-12-09. `bossctl` cannot be run from a worker session, so the conditions shape is taken from `tools/boss/protocol/src/health_wire.rs` and mono#4421. For the amendment: `boss cost experiment revision_gate_bar` and `boss cost rows --since 30d --experiment revision_gate_bar` grouped by arm and driver and by arm and stage, run at about 23:50 CST on 2026-12-10; the provider-credit storage in `tools/boss/engine/storage-values/src/provider_credits.rs`; the quota parsers in `tools/boss/engine/driver-quota/src/`; the [Kiro accounting investigation](../investigations/kiro-hook-and-accounting-followup.md) for Kiro's retail credit prices (checked there on 2026-12-03). Claude's extra-usage rate is the repo owner's report and was not checked against a bill.
- Builds on: mono#3857 (a 0% share is off), mono#4184 (provider quota windows), mono#4282 and mono#4396 (review dispatch under quota notices and holds), mono#4359 (credential holds), mono#4421 (conditions feed), mono#4483 and mono#4500 (driver CLI admission), mono#4479 (driver recorded before workspace provisioning), mono#4538 (per-window quota history).
- Related designs: [token consumption experiments](token-consumption-reduction-experiments.md), [Antigravity's Claude and GPT models](route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md), [effort and model estimation](effort-and-model-estimation.md), [Kiro workers](add-kiro-kiro-cli-as-a-worker-driver.md), [Token Usage window](token-usage-window.md).
- Related operational docs: [driver traffic settings](../driver-traffic-and-api-key-settings.md), [dispatch wait reasons](../dispatch-wait-reasons.md), [token experiments](../token-experiments.md), [auto-merge policy calibration](../auto-merge-policy-calibration.md), [worker slot identities](../worker-slot-identities.md), [Antigravity driver quota](../agy-driver-quota.md).

The contested property is **who decides which driver, model and effort a launch runs on, and what that decision is allowed to know**. Today it is spread over a hand-set traffic split, fixed pool pins and per-driver model menus. Legacy dispatch now combines that split with quota and credit admission, short-window pacing, concurrency caps and targeted fallbacks. It still lacks one recorded driver/model/effort decision across all work. This design gives the decision to one engine component, the router, which decides every launch from the work's needs and each driver's live capacity and health, and records why.

## Verdict

- Build a deterministic, programmatic router. No model call sits in the dispatch path. The effort and reasoning classification a model already makes when a row is created stays an input.
- One pure policy crate, `tools/boss/engine/router/`, makes the decision. The engine hands it a snapshot of the fleet and stores the result.
- Capacity and health change **where** work runs. They never change **which model tier** a kind of work gets. A tier changes only after a measured trial or experiment, with one disclosed exception (section 3).
- Work falls into three bands: finishing open pull requests, starting new work, and background work. When a driver runs short, background work stops first and finishing work stops last.
- A broken driver is drained and probed automatically. A driver near its limit is paced automatically. The owner keeps an on/off switch per driver and per-row pins, and no percentages.
- A new driver or model enters through a trial, declared and switched like an experiment flag, measured against comparable work routed normally, and paused automatically on failure.
- The router lands in shadow mode. Every pacing and health parameter is chosen from at least seven days of recorded traffic before anything is enforced. Each enforced scope has its own default-off flag; with the flags off, today's path runs unchanged.
- Cost is reported per driver in **budget share**: what a run used of its own driver's scarce budget, as a share of that budget, summed per merged family with failed and abandoned work included. Kiro's share comes from the credits it records; a percentage window's share comes from an estimate of the window's size. Recorded valuation bases turn per-driver shares into a pooled dollar comparison; without them there is no pooled verdict. API list price stays a measure of how heavy a run is within one driver (section 4).
- Every budget has an included part and, on some accounts, metered use past it (Claude's extra usage, Kiro's overage). Beyond existing funded-credit coverage, new automatic launches in routed scopes cannot enter an exhausted included budget unless the owner enables metered use for that driver, and then only for finishing work with nowhere else to run. This is an admission rule, not an account-wide billing cap.
- Resets change what capacity is worth. Capacity that would go unused at a reset admits deferrable work early; deferrable work waits for a near reset instead of paying for metered use.
- Experiment readouts measure families whose runs span drivers in budget share, and withhold a token verdict when the two arms leave out different shares of their families (section 10).
- Four invariants (section 8) rule out the failure of 2026-12-04, when one driver's quota notice stalled every pull request review. A fifth governs admission onto exhausted budgets in routed scopes.

## Terms

- **Driver.** The worker harness and account a launch runs under: `claude`, `codex`, `agy`, `agy-3p`, `grok`, `kiro`, `bedrock`.
- **Launch.** One worker start for one execution. Every launch has exactly one driver, model and provider effort setting.
- **Effort.** Two things carry this name. The row's _effort level_ (`trivial` to `max`) is set when the row is created. The _provider effort_ is the reasoning setting passed to the harness (for Claude: `low` to `max`), derived from the effort level by the driver's menu. The router chooses the provider effort; it does not re-estimate the effort level.
- **Tier.** A capability level that each driver's menu maps to one of its models (for Claude today: Sonnet for standard work, Opus for investigation-grade work, Fable for large designs and investigations).
- **Work class.** What a launch is for: implementation, a CI-fix revision, a review member and so on (section 2).
- **Band.** How urgent a class is when capacity is short: `finish`, `start` or `background` (section 2).
- **Allowance.** One quota a provider meters, with one or more windows (five-hour, weekly, billing period). A driver can be bound by more than one allowance: `agy-3p` is held by `agy`'s as well as its own.
- **Included budget and metered use.** An allowance's included budget is what the plan pays for in a window. Metered use is consumption past it that the provider bills per use, where the account has it enabled: Claude's extra usage and Kiro's overage credits.
- **Cost window.** The window whose budget the plan price buys: the longest dispatch-governing window of an allowance (weekly for the percentage drivers at the baseline readings, the monthly credit pool for Kiro). Shorter windows constrain pacing only.
- **Per-driver budget share.** What a run consumed of its driver's cost window, as a fraction of that window's included budget. Shares are comparable within each driver; pooled comparisons require valuation bases and dollars (section 4).
- **Heaviness.** A run's API-equivalent list price from the engine pricing table. It ranks runs on the same driver against each other and apportions a window's movement among them. It is not what a subscription run costs the owner.
- **Valuation basis.** A dated, owner-recorded statement of what a plan costs and what it includes (plan, price per month, included budget, metered rate). Dollars are shown only from a valuation basis.
- **Deferrable work.** Work whose launch can wait for included capacity: the background and start bands. Both wait until included capacity is available. Finish work may wait briefly for a reset but is not deferrable (section 4).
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
7. Experiment arms stay comparable, including families whose runs span drivers, and a new driver or model can be evaluated on a fixed share of comparable work.
8. The router can be turned off at runtime, falling back to today's behaviour. No caller surfaces a routing refusal as an error.
9. Cost is reported as budget share per driver, converted to a pooled dollar comparison only with a recorded valuation basis for every contributing driver. No driver is treated as free, no driver's runs are dropped to make a comparison clean, and no dollars are invented.
10. New automatic launches in routed scopes obey I5; running workers, owner pins and unrouted calls can still draw metered use.

## Non-goals

- **Coordinator sessions.** The owner starts them, picks their model in Settings, and they are never queued or dispatched. No reason was found to include them.
- **The background coordinator session and utility-model calls.** The background coordinator (`tools/boss/engine/core/src/bg_coordinator.rs`) is one long-lived session behind a default-off flag with its model set in Settings. Utility-model calls (merge-intent review, finding decisions, comment classification, pane summaries, completion checks, planner, review-guide single-call) go straight to one provider's API through `tools/boss/engine/utility-model/`. Neither is a dispatched launch. Routing those calls is an intentional exclusion of this design: they keep one supplier each, they have no driver/model/effort candidate set, and this document does not give them a capacity-aware resolution seam. Both are listed as single-supplier work under invariant I2, and their quota use reaches the router through the allowance readings.
- **An allocation interface.** No per-driver percentage controls, for normal routing or for trials.
- **A dollar ceiling or a quality-versus-cost dial.** Within the included budget a run costs the owner a share of a flat plan price, not its API list price, so the binding limit is the allowance and the router paces to it. Past it, Claude's extra usage and Kiro's overage are billed per use, and the provider's own spend limit or opt-in bounds that spend. Boss's control over metered use is an on/off switch per driver (section 4), not a dollar budget of its own. A quality-versus-cost dial would move tiers without measurement, which this design does not allow.
- **Learning fit from outcomes automatically.** Rejected as alternative D.
- **Re-estimating a row's effort level.** That belongs to [effort and model estimation](effort-and-model-estimation.md).
- **Deleting the traffic split.** It stays stored as the configuration of the fallback path.

## Current state at the baseline

### What decides a launch today

| Mechanism                                                                                                             | Decides                                                                                                                                                                                                                                                                                                                                                     | Does not know                                                                                                                                                                                                                                                                                                                                       |
| --------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Driver traffic split (`engine/work-db/src/driver/driver_allocation.rs`)                                               | The driver of unpinned main-pool work: seven owner-set shares (including Bedrock), exposed as Off / A little / Normal / A lot levels over stored percentages, picked by a hash of the work item id. A 0% share is normally off; the default-on `zero_share_capability_fallback` permits a capable eligible driver when every capable driver has zero share. | The split itself does not select model or effort; surrounding admission filters quota, credits, host capability and holds. It is skipped for review members and pool-pinned kinds, which return earlier in `decide_execution_driver`, and for an execution with no task row (an answer agent bound to a comment), which runs on the default driver. |
| Pool pins (`engine/storage-values/src/pool_policy.rs`, `engine/work-db/src/review/review_batches.rs`)                 | Review members' drivers from the owner's review pair (default `claude` and `codex`; eligible `agy`, `claude`, `codex`); supervisor, solo and post-merge reviewers on `claude`; automation triage allocated among ordinary drivers; the review guide on `codex` with `gpt-6-astra`.                                                                          | General capacity-aware routing; targeted review fallbacks already re-resolve some unstarted reviews (below).                                                                                                                                                                                                                                        |
| Per-driver menus and the spawn resolver (`engine/effort/src/lib.rs`, `engine/driver/src/`)                            | Model and provider effort from execution kind, task kind, reasoning mode and effort level.                                                                                                                                                                                                                                                                  | Anything outside the chosen driver. The rule that chose the model is not stored.                                                                                                                                                                                                                                                                    |
| Owner pins (`tasks.driver`, `tasks.model_override`, product defaults)                                                 | Driver or model for one row or one product.                                                                                                                                                                                                                                                                                                                 | —                                                                                                                                                                                                                                                                                                                                                   |
| Quota holds (`engine/work-db/src/driver/driver_exhaustion.rs`)                                                        | Whether a driver may launch at all. A hold covers the whole driver.                                                                                                                                                                                                                                                                                         | Long-horizon allocation. Short-window pacing already slows launches before a hold; near-limit readings also raise advisory conditions.                                                                                                                                                                                                              |
| Credential holds (`engine/work-db/src/driver/driver_credentials.rs`, mono#4359)                                       | Whether a driver may launch after its host login failed. The hold lasts until a fresh probe succeeds and covers every driver that shares the login (`agy-3p` with `agy`).                                                                                                                                                                                   | Any failure that is not a credential failure.                                                                                                                                                                                                                                                                                                       |
| CLI admission (`engine/work-db/src/driver/driver_cli_admission.rs`, mono#4483, merged after the baseline)             | Whether a driver's installed CLI can launch at all, including Bedrock's bundled opencode runtime and the existing Kiro, Antigravity and Grok checks, checked every 60 seconds and again after a pre-start failure. A refused driver is left out of the split and its pinned work waits.                                                                     | Failures the check cannot classify (a timeout, a network error, a launcher fault). Those leave the last state unchanged.                                                                                                                                                                                                                            |
| Pre-start failure streaks (`engine/execution-contracts/src/pre_start_streak.rs`)                                      | Nothing by itself. Two consecutive failures raise an alert; the code states it is visibility only. Since mono#4483 each pre-start failure also triggers a CLI admission recheck.                                                                                                                                                                            | —                                                                                                                                                                                                                                                                                                                                                   |
| Spawn breaker (`engine/core/src/spawn_health.rs`)                                                                     | Pauses all launches after three distinct items fail within 300 seconds.                                                                                                                                                                                                                                                                                     | Which driver failed.                                                                                                                                                                                                                                                                                                                                |
| Slot pools (`worker-slot-identities.md`)                                                                              | How many launches of each kind run at once: main 1–16 and 45–60, automation 17–24, review 25–40, progression 41–44.                                                                                                                                                                                                                                         | Drivers.                                                                                                                                                                                                                                                                                                                                            |
| Bedrock (`engine/driver/src/opencode.rs`)                                                                             | opencode ACP with `global.amazon.ergo-1.0`; structured output and command-outcome observation.                                                                                                                                                                                                                                                              | No dedicated design/investigation model or provider effort levels.                                                                                                                                                                                                                                                                                  |
| Short-window pacing (`engine/driver-pacing`, `engine/work-db/src/driver/driver_pacing.rs`)                            | Adaptive concurrency admission before quota exhaustion, with overflow to available drivers.                                                                                                                                                                                                                                                                 | The router's proposed cross-window bands, reserves and fit policy.                                                                                                                                                                                                                                                                                  |
| Adaptive concurrency caps (`engine/router-fleet/src/lib.rs`)                                                          | Kiro and Bedrock occupancy/cooldown projected into `DriverState.concurrency`; reaching a cap holds new admission.                                                                                                                                                                                                                                           | Caps alone do not choose model or effort.                                                                                                                                                                                                                                                                                                           |
| Funded credits (`engine/work-db/src/driver/driver_exhaustion/credits.rs`, `engine/work-db/src/driver/agy_credits.rs`) | Fresh usable Claude usage credits, Codex ChatGPT credits and Antigravity AI credits can cover exhausted plan quota under their credit-aware flags.                                                                                                                                                                                                          | Per-run included-versus-credit attribution and unlimited future credit capacity.                                                                                                                                                                                                                                                                    |
| Legacy route trial (`engine/work-db/src/driver/driver_allocation.rs`)                                                 | `trial_assignment` / `stamp_trial` already assign and record `bedrock_opencode_trial_5pct`.                                                                                                                                                                                                                                                                 | The full router trial readout and guardrail design.                                                                                                                                                                                                                                                                                                 |

Legacy exceptions are part of the migration baseline, not new router features. These flags default on:

- `zero_share_capability_fallback`: when every capable driver has zero share, choose a capable eligible driver instead of refusing.
- `traffic_split_host_capability`: omit drivers no enabled host can run and renormalise funded candidates; explicit pins, pool routing and a sole capable driver retain placement checks.
- `bedrock_traffic_allocation`: admit Bedrock to percentage allocation; off preserves saved shares and explicit pins.
- `bedrock_subscription_overflow`: lets the owner keep Bedrock out of percentage allocation and use it only when subscriptions are exhausted; see the overflow-only rule in section 4.
- `light_review_agy_fallback`: move unstarted light solo pre-merge reviews to Antigravity while Claude quota is exhausted.
- `review_current_pair_fallback`: re-resolve unavailable unstarted pre-merge reviewers against the current pair and funded eligible fallbacks on creation, dispatch and parked rechecks. Running reviews retain their assignment.

The level control is `app-macos/Sources/Settings/DriverTrafficLevelsControl.swift`; percentages remain the stored fallback representation. `bossctl conditions` already exposes infrastructure unreachable, stalled CI/merge detection, CLI admission refusal, quota exhausted/near-limit/probe failure, credential failure, credit state, Kiro concurrency limited, rate limited/throttling storm, spawn/run failure streak, host disk headroom and CI infrastructure failure (`engine/app/src/app/conditions.rs`). Reuse these kinds; the planned router wait, drain and capacity projections add information rather than replacing that feed.

### What the data shows

These figures are perishable. They describe one week and one evening.

- Executions created in the seven days to 2026-12-09: 4,959 in total. By driver: `codex` 2,019, `claude` 1,894, `agy` 551, `grok` 263, unset 218, `agy-3p` 7, `kiro` 7. By effort level: medium 2,638, small 1,732, unset 396, trivial 100, large 93. By reasoning: standard 4,102, investigation 841.
- Token totals for the same week are a floor, because 738 runs recorded no tokens: `codex` 6.52 billion, `agy` 4.48 billion, `claude` 3.74 billion (638 of its runs unmeasured), `grok` 1.69 billion. Implementation (5.63 billion over 434 runs) and revisions (5.49 billion over 946 runs) dominate.
- Outcomes of pull request families by the driver of their first launch (all time, estimated at list price): `agy` 192 families, 89.1% merged, $15.60 per merged family, first CI pass 86.6%, median 9 h 46 min to merge; `claude` 108, 97.2%, $17.63, 80.8%, 7 h 17 min; `codex` 251, 91.6%, $24.21, 90.9%, 5 h 45 min; `grok` 105, 95.2%, $17.56, 84.2%, 7 h 06 min. These are **not** like-for-like: the driver follows from effort and reasoning today, so each driver saw a different mix of work.
- The quota samples taken at about 23:07 CST on 2026-12-09 (`boss cost quota`) read: `agy` weekly 95.1% used, with about 67 hours to its reset; `grok` 95.0%; `codex` 78.0%; `claude` 37.0%; `agy-3p` 21.3%. At the same minute `boss execution list --status running --group-by driver` showed `agy` 7, `claude` 10, `codex` 5, `grok` 1. `agy` was running seven workers on the last 5% of a window with nearly three days left.
- Over the 62 minutes from 22:22 to 23:24 CST, `agy`'s weekly reading rose from 94.4% to 96.4% and `claude`'s from 33% to 39%. One hour is no basis for a parameter. It does show the size of the problem: at that hour's rate `agy` would exhaust its window in under two hours, and `claude` would use its remaining 61% in about ten.
- Merges arrive in bursts: 82 on one day and 14 the day before, clustered between 09:00 and 02:00 local.
- `revision_gate_bar` on 2026-12-10. In the readout quoted in the owner's direction, treatment had 8 of 60 merged families left out of cost (13%) and 10 merged families left out of token means, against 4 in control. Re-run at about 23:50 CST: treatment 62 merged families, 9 left out of cost (15%) and 11 left out of token means; control 63 merged, 1 left out of cost and 4 left out of token means. The cost delta was withheld; the token delta, −6,987,156 tokens per merged family, was printed with no condition attached. Over 30 days the treatment arm ran 11 Kiro runs and control none. All 11 recorded credits (169.1 main-portion credits, 1.8% relative to a 9,326-credit pool total, not current-period usage; billing-period allocation is unknown and conflicts with the 20.28-credit app reading if in the same period) and none recorded tokens. By stage they were 7 conflict revisions, 2 filed-work runs, 1 progression-minted revision and 1 review-finding revision.

### Findings

These findings retain the original December 9–10 evidence and its limits, with landed mechanisms called out where they change the plan. Historical measurements are not new observations of production.

1. **The 2026-12-04 review stall has no postmortem.** None of `tools/boss/docs/postmortems/incident-001` to `incident-010` covers it. mono#4282 records what changed and not why a manual override was rewritten within seconds. This design therefore relies on a structural property (owner settings and machine state are separate, section 8) and not on a reconstruction of that cause.
2. **Short-window pacing and adaptive caps have landed.** Reuse `engine/driver-pacing` and the Kiro/Bedrock cap projection in `engine/router-fleet`. The proposed all-class bands and long-horizon calibration remain separate work; rejecting caps as the whole answer does not remove existing holds.
3. **The original pacing evidence was insufficient.** Per-window quota history began on the evening of 2026-12-09 (mono#4538). `boss cost quota --since 30d`, run at 23:31 CST, returned history starting at 22:22 CST that evening: five intervals per window.
4. **Token records are too incomplete to pace on.** 738 of 4,959 runs recorded no tokens in the week. In the sampled intervals `grok` recorded none across 13 to 14 runs. Quota readings are coarse: `claude`, `codex` and `grok` report whole percents, and `agy`'s reading is not monotonic (94.4%, 93.6%, then 95.1% in consecutive samples).
5. **The rule that chose a model is not stored.** The resolver computes a source for the model and for the driver, and neither is persisted.
6. **An automation-produced task's driver and model depend on which slot it wins.** `compose_worker_spawn` applies the pool policy to any launch on an automation slot, so there the task runs on `claude` at the pool's strong tier whatever driver it was allocated. On a main slot it runs on its allocated driver at the tier of its kind.
7. **The review pool's pin to `claude` is a model choice, not a capability.** The comment on `REVIEWER_POOL_DRIVER` records the reason: reviews stay on Opus, Opus is a Claude model, and who authored a change must not determine who reviews it. No requirement in `KindRequirements::for_kind` restricts a review role to one driver. Current pre-merge fallback paths also move unstarted light solo reviews; preserve those paths when routing is enabled.
8. **Investigations of medium effort or below run on Opus by a menu rule that was never measured.** The experiment that would have measured it, `investigation_routing`, was never enabled.
9. **The `ci_as_build` arm imbalance is unexplained.** Families first launched on `codex` split 26 treatment to 57 control (p = 0.0009). The outcomes doc records that the cause was not determined. This design does not assert one. `ci_as_build` has since been adopted as the default and its split retired; the readout remains as history.
10. **Kiro has a live plan-credit allowance and per-run credits; reconciling them is the gap.** Boss already reads monthly plan credits used/total, percentage used and reset date. The owner reported the app showing 20.28 of 9326 credits, 0.2% used, resetting 2027-01-01 on 2026-12-10; that account value was not independently remeasured. The production probe is [KiroQuotaProbe](../../engine/driver/src/kiro/quota.rs), registered by [production_probes](../../engine/core/src/grok_quota_refresh.rs). Its [parser](../../engine/driver-quota/src/kiro.rs) retains typed `used_amount` / `limit_amount` as well as percentage and reset date, and marks the reading display-only because trial and add-on credits may extend usage. [Quota history](../../engine/work-db/src/driver/driver_quota_history.rs) stores those windows. Each Kiro run also records its own credits in `run_provider_credits`, with the main, auxiliary and delegated portions kept apart ([provider credits](../../engine/storage-values/src/provider_credits.rs)); the main portion was measured to match the provider's cumulative session figure, and how the other two reconcile with billing is not established. So a family's Kiro credits can be summed today. What is unmeasured is whether the runs' main credits add up to the plan pool's movement. This is enough to design plan-credit pacing and Kiro's budget share; it is not a dollar conversion. Typed amounts already exist and the latest plan report feeds quota calibration; per-reading history retention, a conservative date interpretation, credit-burn calibration and the reconciliation check remain implementation work (section 4), not reasons to exclude Kiro.
11. **No launcher named a background reviewer exists at the baseline.** The nearest things are the background coordinator session and the utility-model calls (see Non-goals).
12. **`boss execution list` cannot group by kind.** Kind is a filter only, so per-kind demand needs one query per kind until route decisions add work class as a dimension.
13. **Host capability is now part of legacy allocation.** `traffic_split_host_capability` filters unhosted split candidates before placement. Explicit pins and pool routing retain their placement checks; preserve this distinction in router admission.
14. **No owner command clears a driver hold.** A search of `tools/boss/bossctl/src/` found none.
15. **A driver is taken out automatically only for a cause Boss can name.** Quota exhaustion, a failed login (mono#4359) and a CLI that definitely cannot launch (mono#4483) each remove a driver without a person. A launch that fails before the brief for any other reason only raises an alert at two in a row. Whether Kiro's two failures on 2026-12-09 were of a kind the CLI admission check names was not determined here.
16. **Per-allowance quota-share estimates have landed; pooled valuation remains separate.** `engine/quota-calibration` fits nonnegative token-class weights plus background usage per driver/allowance/window, with identification gates. `engine/cost-report/src/outcomes/quota_share.rs` attributes each run to its actual driver and reports per-allowance shares per merged family, including Kiro main credits divided by its allowance. It never adds allowances or providers together. Reuse this work ([quota-weight calibration](quota-weight-calibration.md)); the durable per-run accounting and valuation design below is not all implemented. `boss cost` prices tokens at API list price (`engine/cost-pricing/src/table.rs`; at the baseline the table was `engine/core/src/cost_pricing_table.rs`). That is not what an included-budget run costs the owner, who pays a flat plan price. Kiro runs are unpriced by design, with cause `credit_billed_unpriced` (`engine/usage-report/src/classify.rs`). The landed quota-share readout stores allowance fits and Kiro's plan allowance, not the owner-recorded plan valuation needed for pooled dollar comparisons.
17. **No percentage probe reports how much a window holds.** Claude, Codex, Grok and both Antigravity groups report used percent, window length and reset time. None reports the window's size, so how much work one point of a window holds is unknown. Claude's five-hour session window also restarts at first use after it ends. Kiro's report is the exception: it gives used and total credits.
18. **Nothing records whether a run drew on included budget or metered use.**
    - Claude: the `/usage` parser keeps only the "Current session" and "Current week (…)" lines and skips any other line (`engine/driver-quota/src/windows.rs`, `claude`). Claude Code reports `isUsingOverage` and `overageStatus` in its rate-limit record, seen in a stream-output fixture (`engine/driver-quota/src/admission/tests.rs:420`) and in the ACP adapter's `usage_update` ([ACP spike](../investigations/coordinator-acp-spike.md), S8). Worker cost capture reads transcript `message.usage` only ([per-run token usage](../run-token-usage.md)); whether a worker's transcript or hooks carry the rate-limit record is not established. An account with extra usage enabled keeps working past its included budget without failing, and fresh funded-credit observations now cover plan holds; this admission evidence does not identify which part funded each run.
    - Kiro: per-run credits and the plan's used/total exist. There is no typed overage amount and no record of whether overage is enabled.
    - Grok: the billing reply's `onDemandCap` is read only to recognise the reply's shape (`engine/driver-quota/src/lib.rs:255`); the sampled value was 0.
    - Codex: the reply's individual spending limit is kept as a window (`windows.rs`, `codex:individual`). Whether it is metered use on this account is not established. Fresh AI-credit observations now extend dispatch capacity for both Antigravity groups under `agy_credit_aware`; per-run attribution remains a separate gap.
19. **Token experiment readouts skew when one arm's families touch Kiro more, and the token verdict has no guard.**
    - At launch, `ApplicableDrivers::includes` returns false for `kiro` in every experiment (`engine/feature-flags/src/experiments.rs:105-109`). At readout, a family first launched on Kiro is `NotApplicable` (`engine/storage-values/src/experiment_enrolment.rs:47-51`).
    - A Kiro run inside a family first launched elsewhere carries the family's arm. The token mean drops that whole family (`engine/cost-report/src/outcomes.rs:780-783`) and reports it only as `merged_families_tokens_unmeasured` (`:847`). Token deltas are emitted whenever both arms have a value, with no gate on how many families each arm left out (`:398-405`, `:496-514`).
    - The API-price cost fold prices the same run `Unpriced` (`outcomes/cost.rs:51-56`), and `arm_cost_shortfall` withholds the cost delta when either arm's unpriced share exceeds `MAX_UNPRICED_SHARE_FOR_COST_DELTA = 0.05` (`:23`). That historical API-price comparison is distinct from the now-landed per-run-driver quota-share readout.
    - Per-driver rows group families by first driver only (`outcomes.rs:672-686`, stated in the note at `:1071`), so a Kiro run at a later stage is invisible in every stratum.
    - The live effect is in What the data shows. Its cause is unverified. One suggested cause, that treatment produces more revisions and Kiro takes revision traffic, is not supported by the readout: treatment had fewer revisions per family (1.24 against 1.44), and one of the 11 Kiro runs was a review-finding revision, the stage the treatment changes, against seven conflict revisions. A second candidate is timing. The experiment now treats every new family (`all`), and in the 12 hours before the readout 21 treatment and 8 control families first launched, so the most recent families, launched around the time Kiro's share rose to 30%, lean toward treatment. Neither is verified. Section 10 makes the exclusion visible and guards the token verdict whatever the cause.

## Alternatives considered

### A. Keep the traffic split and automate its numbers

A poller would rewrite the seven shares from quota readings and failure counts.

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

Rejected as the whole answer, not as an admission input. The original mono#4214 proposal covered split-allocated work; current short-window pacing and Kiro/Bedrock adaptive caps have landed and must be retained. It has no drain for a broken driver, no model or effort, and no decision record. Its unit, the share of a window one worker burns per hour, is the right one and this design uses the same unit.

### F. Other yardsticks for comparing cost across drivers

Four were considered and rejected in favour of budget share (section 4).

- **API-equivalent dollars for every driver.** This prices an included-budget run at list price, while the owner pays a flat plan price whatever the run's list price. The gap varies with how full the window gets. It cannot price Kiro without inventing a rate (finding 10). It remains the right valuation for metered Claude use, which the owner reports is billed at about API rates, and it stays as heaviness within one driver.
- **Included use counted as free.** The plan is paid for and finite. A run that uses included budget displaces later work or pushes the account into metered use. The owner's direction is explicit that Claude is not free.
- **Kiro credits converted to tokens.** No conversion factor exists. The Kiro investigation measured input-padding slopes of 7.98 to 10.22 credits per million context-equivalent units, and no single factor fit even those controlled runs. The repo owner decided on 2026-12-03 that credits are the authoritative unit for Kiro.
- **Families that touch a credit-billed driver left out of cost.** This drops exactly the families whose driver mix differs between arms. `revision_gate_bar` left 15% of its treatment arm's merged families out of cost this way (What the data shows).

Budget share gives every driver the same unit, the fraction of what its plan buys. It is measured directly for Kiro and estimated for percentage windows, and one recorded price per plan turns it into dollars.

## Chosen approach

### 1. One decision function, called at two points

The router is a pure function in the now-landed policy crate:

```
route(request, fleet, policy) -> route | wait
```

- `request` describes the launch: work class, band, tier, effort level, reasoning mode, pins, product, pull request family and its history counts, and any trial or experiment arm that declares a route effect.
- `fleet` is a snapshot: per driver its switch, health state, allowances and their windows, holds, launches running by band, and burn estimate; plus queued demand by class.
- `policy` is the fit table and the parameters, identified by a version digest.

The result is either a route (driver, model, provider effort, and the basis for the choice) or a wait (reason and the next time the launch could become routable). It never returns an error. The same inputs always give the same result.

The crate has no storage, clock or network access. The pure router depends on effort, driver and protocol; adapter edges point inward to the router and work-db. The `router-fleet` adapter depends on both `router` and `work-db`, and builds the snapshot from engine state. Router visibility is currently limited to `router-fleet`; `work-db` does not depend on the router. Storage accepts plain decision values; policy invocation belongs above work-db, including the planned shadow and enforcement seams. The router makes no probes of its own.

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
| `review_member`     | `PrReview`, member of a multi-reviewer batch   | finish     |
| `review_solo`       | `PrReview`, routine solo repeat round          | finish     |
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
2. Remove drivers that lack a required capability, using [KindRequirements::for_kind](../../engine/driver/src/lib.rs). Design and investigation require `StructuredOutput` and `ToolUseInterception`; [Kiro's capability declaration](../../engine/driver/src/kiro.rs) lacks the former, even though its menu has Opus. The `ConflictResolution` and `CiRemediation` execution kinds require `CommandOutcomeObservation`, which [Claude](../../engine/driver/src/claude.rs) and [Bedrock's opencode harness](../../engine/driver/src/opencode.rs) declare: [Codex](../../engine/driver/src/codex.rs), [Grok](../../engine/driver/src/grok.rs), [both Antigravity groups](../../engine/driver/src/agy.rs) and Kiro omit it. These are capability exclusions. A missing tier mapping or a role awaiting qualification is recorded separately and is not called a missing capability.
3. For each remaining driver, the existing spawn resolver supplies the model and provider effort for the class's tier and the row's effort level. The resolver is reused, not rewritten, and the rule that chose the model is stored with the decision (finding 5). A driver whose menu cannot supply the tier is removed.
4. An owner pin reduces the candidates to the pinned driver or model.

**Implementation gap.** `engine/router/src/policy.rs::DRIVERS` still enumerates only the pre-Bedrock drivers. Bedrock must join candidate enumeration and same-driver parity coverage before enforcement; its command-outcome capability is present, but its missing design/investigation menu is still a tier refusal. `AutomationTriage` already uses the ordinary group in that policy.

**The fit table.** For each class the policy holds a tier and an ordered list of preference groups. Each group is a set of drivers treated as interchangeable at that tier. The router picks within the first group that has an admissible candidate (section 4) and moves to the next group only when the earlier ones have none.

- For implementation, revisions and progression, the first group includes `claude`, `codex`, `grok`, `agy`, `agy-3p`, `kiro` and `bedrock`, filtered by capabilities, tier and the owner's switch. Kiro is a normal candidate from the first router release, including investigation-reasoning revisions when their task and execution kinds pass the capability gate; it does not need a new entry trial. The reported 30% Kiro share on December 10 is a migration fixture, not a fresh reading of current settings. `agy-3p` is also a normal candidate for its qualified standard tier; a migrated off switch and the missing strong-tier mapping have the explicit graduation path below.
- For members of a multi-reviewer batch, the first group is the owner's review pair and the second is the remaining review-eligible driver. All three already have member roles.
- For a role whose driver is fixed in code today (supervisor, post-merge reviewer, review guide, and the answer agent, which runs on the default driver), the first group is the incumbent driver and there is no second group. Running such a role on another driver is a combination nobody has observed, so an alternate is added only when a trial of that role on that driver graduates (section 11). Until then the role waits for its driver, holding nothing, and section 5 says what replaces it. Automation triage is not in that set: live dispatch allocates it among ordinary drivers at the cheap tier, the same way unpinned implementation work is allocated.

A review launch's route never reads the driver that authored the change under review. That keeps the reason recorded for today's pin (finding 7).

**Coverage and qualification.** Native `agy` is eligible for implementation, all ordinary revision classes, progression, design, investigation, automation triage and pre-merge review membership. Its [capability declaration](../../engine/driver/src/agy.rs) supplies both document requirements; its [work-type menu](../../engine/driver/src/agy/model_menu.rs) explicitly maps design and investigation to `gemini-4-carbon`, with the effort suffix clamped to `high`. It cannot run the two command-outcome kinds above. Routine solo fallback already exists; new supervisor, post-merge, guide and answer placements retain the role-trial policy; this is a qualification policy, not a capability refusal. The [review-driver list](../../engine/work-db/src/review/review_drivers.rs) currently admits `claude`, `codex` and `agy`; adding Kiro or `agy-3p` there also requires role qualification, not an invented capability exclusion.

`agy-3p` shares `AgyDriver`'s capabilities. Its [menu](../../engine/driver/src/agy/model_menu_3p.rs) qualifies Sonnet and Opus with `low`, `medium` and `high` rungs; “Claude and GPT” names the provider's quota group, not a qualified GPT model. Its [descriptor](../../engine/driver/src/agy/quota_group.rs) currently has `design_investigation_model: None`, and the [acceptance ledger](antigravity-claude-gpt-acceptance-ledger.md#boundary-and-negative-checks-observed-live) records the resulting refusal. Design, investigation and investigation-reasoning work become normal candidates after an Opus strong-tier mapping is qualified through the section 11 trial; structured output and interception already exist. GPT joins only after catalogue, effort, hooks and output qualification, under that same trial contract. Grok's [descriptor](../../engine/driver/src/grok.rs) also lacks a dedicated design tier; that is a menu limitation, not a claim that it lacks the document capabilities.

**What parity proves.** For each currently eligible class/driver/effort/reasoning combination, compare the router's resolved model and effective provider effort with the existing resolver for that same driver, including work-type overrides. Include Bedrock's `global.amazon.ergo-1.0` and Kiro's Ergo with effort `None`, Kiro's Claude ladder, native Gemini's family-specific ceilings and `agy-3p`'s qualified Claude IDs. Compare unsupported combinations as refusals; do not silently omit them. A newly graduated tier has its own expected behavior and trial evidence, not a false legacy-parity assertion.

Turning `router` on changes driver assignment and therefore can change the concrete model and effort used for a row; it preserves each candidate's existing tier mapping, not the old traffic distribution. A migration fixture with Kiro at 30% must prove flag-off decisions match the current legacy split, and flag-on decisions keep Kiro in the first group with finite nonzero capacity when credit headroom exists. It must not assert exactly 30% after capacity weighting. There is one untrialled tier exception: under `router_pool_roles`, an automation-produced task stops receiving the automation pool's strong tier merely by winning an automation slot (finding 6). The class tier is what it already receives on a main slot.

**Tier movement.** Work moves laterally to another driver at the same tier, or it waits. Capacity never moves work to another tier, down or up. A lower tier is a change of fit, and fit changes only through measurement. Moving finishing work up a tier when its own tier has no room was considered and left out: a stronger model burns a scarce allowance faster, and on most drivers the tiers share one allowance.

**How fit changes.** Only by a pull request that edits the fit table after a trial or experiment readout. The policy digest changes with it. Fit never changes because quota is tight, and never from the observational per-driver outcome table.

**Heuristics and their standing.** The table lists every signal considered. "Recorded" means the value is stored in each route decision so it can be analysed later, even when it does not affect routing. A row marked **hypothesis** is a published or in-force claim that has not been measured on this repository's work; it does not become a routing rule until a trial or experiment readout.

| Signal or heuristic                                                                                                                              | Standing                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                        | Use in the first version                                          |
| ------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------- |
| Capability requirements per kind                                                                                                                 | Evidence: `KindRequirements::for_kind` in engine code. Design and investigation need structured output and tool-use interception. `ConflictResolution` and `CiRemediation` need command-outcome observation, which `claude` and opencode `bedrock` have.                                                                                                                                                                                                                                                                                                                                                                                                                                        | Hard constraint                                                   |
| Supervisor at the standard tier                                                                                                                  | Evidence: adopted experiment `supervisor_standard_tier`, 2026-12-08, [outcomes register](../token-experiments-outcomes.md#supervisor_standard_tier). Final split-window (Nov 28–Dec 3): median $0.21 against $0.30 per run, first CI pass 91.2% against 78.2%. From R9 of [the 2026-11-19 investigation](../investigations/token-consumption-reduction-2026-11-19.md).                                                                                                                                                                                                                                                                                                                          | In the fit table                                                  |
| Reviews and large investigations are where spend concentrates (about 48% and 29% in the week of 2026-11-29)                                      | Evidence: spend analysis for the week of 2026-11-29, not re-derived here. Same concentration in the 2026-11-11 to 2026-11-18 audit: review pipeline (finding revisions, pre-merge batches, post-merge, guides, follow-ups) 56.4% of tokens; Fable 12.6% ([token-consumption investigation](../investigations/token-consumption-reduction-2026-11-19.md), "By pipeline stage" and "By driver and model").                                                                                                                                                                                                                                                                                        | Directs which tiers to trial first; no routing rule               |
| Long prompts cost more on some models (`gpt-6-astra` above 272k input tokens; `grok-4.6` doubles from 200k, applied to the whole prompt)         | Evidence: engine pricing table retrieved 2026-12-06 from [OpenAI API pricing](https://developers.openai.com/api/docs/pricing.md) (`gpt-6-astra` / `gpt-6.1-sol` long-context step at 272,001 input tokens) and [Grok 4.6](https://docs.grok.com/developers/models/grok-4.6.md) (double from 200k, whole prompt). Claude list prices on the same date have no equivalent step ([Claude pricing](https://platform.claude.com/docs/en/about-claude/pricing)).                                                                                                                                                                                                                                      | Recorded; no rule, because prompt size is not known before launch |
| Model and provider effort must be chosen together (a cheaper model at maximum effort can cost more per task than a stronger one at lower effort) | **Hypothesis.** [Bigger Isn't Always Better](https://arxiv.org/abs/2606.15689) (2026): on 150 review samples a cheaper model matched a larger one (F1 0.365 against 0.343) at 3.2× lower cost. Anthropic's API guidance, cited in that investigation's [Model routing](../investigations/token-consumption-reduction-2026-11-19.md) section, is to try the strongest model at lower effort before building a cascade, because caches are per model. Unverified for this repository's work.                                                                                                                                                                                                      | Hypothesis; any effort change goes through an experiment          |
| Investigations at medium effort or below on Opus, not Fable                                                                                      | In force, never measured (finding 8). The experiment that would measure it, `investigation_routing`, was never enabled ([outcomes register](../token-experiments-outcomes.md)). The 2026-11-19 investigation's R9 recommended this split from spend, not from quality.                                                                                                                                                                                                                                                                                                                                                                                                                          | Kept in the menu; marked unmeasured                               |
| `gpt-6.1-sol` for standard implementation on `codex`                                                                                             | In force. **Price (evidence):** [OpenAI API pricing](https://developers.openai.com/api/docs/pricing.md) retrieved 2026-12-06, and the engine table: `gpt-6.1-sol` $2 / $10 per million against `gpt-6-astra` $10 / $50, one fifth. **Published quality (hypothesis for this repository):** OpenAI, [Introducing GPT-6.1 Sol](https://openai.com/index/introducing-gpt-6-1-sol/) (2026-09-29), reports DeepSWE v1.1 matching Astra at roughly one fifth of the cost. **This repository:** R9 of the 2026-11-19 investigation measured finding revisions at 6.4M tokens on Sol (864M / 135) against 2.2M on Claude (523M / 233); quality on this work is unmeasured. `boss cost sol` can compare. | Kept; marked unmeasured for this repository                       |
| Post-merge review on Sonnet                                                                                                                      | Adopted on 2026-12-15 (`post_merge_review_sonnet` retired); Claude post-merge members always use Sonnet ([outcomes register](../token-experiments-outcomes.md)).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Permanent role policy                                             |
| CI-fix revisions at the standard tier                                                                                                            | Under test (`ci_fix_standard_tier_v2`). The first `ci_fix_standard_tier` window recorded zero qualifying runs and was replaced ([outcomes register](../token-experiments-outcomes.md)). From R9 of the 2026-11-19 investigation.                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Honoured as an experiment route effect                            |
| One driver is faster or merges more often than another                                                                                           | **Hypothesis, not used.** The all-time family table in Current state is confounded by routing (finding: each driver saw a different mix). No like-for-like per-driver quality comparison exists.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                | Not used                                                          |
| Raise the tier after repeated CI-fix loops in a family                                                                                           | **Hypothesis.** No source.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      | Loop and revision counts recorded                                 |
| Keep a revision on the driver that opened the family                                                                                             | **Hypothesis.** Revisions are re-allocated by their own id today. No source that same-driver revisions finish faster or merge more often.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                       | First-launch driver recorded                                      |
| Product or repository                                                                                                                            | No evidence. Gap: the outcomes report has no breakdown by product or repository that could justify a fit rule.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | Recorded                                                          |
| Language, stack, change size                                                                                                                     | No evidence, and no value is known before the work starts. Gap: nothing at the baseline predicts the right driver from item text beyond kind, effort level and reasoning mode (alternative C).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  | Not recorded                                                      |
| Two different drivers for the two pre-merge reviewers                                                                                            | Existing practice; value unmeasured. Gap: the 2026-11-19 investigation's automated-review sources found mixed evidence on one reviewer against several, and no study comparing two different models.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            | Soft preference (section 5)                                       |

**Per-driver strengths and limits** (first version of the fit table). These are what the menus, capability rules and investigations currently support. They are not routing scores.

| Driver    | Strengths for Boss work                                                                                                                                                                                                                                                  | Limits                                                                                                                                                                                                                                                                                      |
| --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `claude`  | Command-outcome observation, also supplied by opencode Bedrock, supports `ConflictResolution` and `CiRemediation`. Design and investigation tiers (Opus, Fable). Review-eligible. Lowest sampled weekly use of the four split drivers (37.0% on 2026-12-09).             | Opus and Fable share the weekly allowance with Sonnet. 638 of 1,894 runs in the measured week recorded no tokens.                                                                                                                                                                           |
| `codex`   | Review-eligible. Fastest median time to merge in the all-time family table (5 h 45 min) on the largest sample (251 families), mix confounded. Sol at one fifth of Astra list price for standard implementation.                                                          | No command-outcome observation. Menu has no design/investigation split: both reasoning modes resolve to `gpt-6-astra`. 78.0% weekly used on 2026-12-09.                                                                                                                                     |
| `agy`     | Review-eligible; implementation, revisions, progression, design and investigation. Native Gemini work-type menu: Helium for light, standard and review work, Carbon for design and investigation; Hydrogen and Neon only when `agy_helium_default` is off.               | No command-outcome observation. Historical 95.1% weekly use is pressure, not a fit exclusion. Fixed roles need role trials.                                                                                                                                                                 |
| `grok`    | In the split for implementation and revisions.                                                                                                                                                                                                                           | No design or investigation tier. 95.0% weekly used on 2026-12-09. Token records incomplete (finding 4).                                                                                                                                                                                     |
| `agy-3p`  | Normal standard-tier candidate for implementation, revisions and progression when switched on. Qualified Claude Sonnet/Opus under the provider's Claude/GPT quota group; two merged pinned runs in the [acceptance ledger](antigravity-claude-gpt-acceptance-ledger.md). | Bound by both `3p-*` and Gemini allowances, without assuming independence. No command-outcome observation. Strong document tier and GPT require the explicit qualification path; a migrated 0% share stays off until enabled or trial graduation.                                           |
| `kiro`    | Normal first-group implementation, revision and progression candidate on a qualified local Mac. Monthly plan-credit reading supports sustainable pacing; configured share was reported as 30% on 2026-12-10.                                                             | No structured output or command-outcome observation in [capabilities](../../engine/driver/src/kiro.rs). Remote hosts are refused by [refuse_remote_host](../../engine/driver/src/kiro/environment.rs). Per-run credits are recorded; their reconciliation with the plan pool is unmeasured. |
| `bedrock` | opencode ACP with structured output, interception and command-outcome observation; ordinary work and the two command-outcome kinds are capability-eligible.                                                                                                              | `global.amazon.ergo-1.0`, no effort levels or dedicated design/investigation tier. Adaptive concurrency cap and throttle holds apply. Missing from router policy enumeration today.                                                                                                         |

**Per-model strengths and limits.** List prices are the engine table retrieved 2026-12-06 from the vendor pages named above. Quality claims about this repository's work are hypotheses except where an adopted experiment is cited.

| Model                                    | Role today                                           | Strengths                                                                                                                                  | Limits                                                                                                    |
| ---------------------------------------- | ---------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------- |
| Claude Sonnet 5.5                        | Standard work; supervisor (adopted); review Balanced | Adopted supervisor readout above. $2 / $10 per million.                                                                                    | Not measured as a pre-merge leaf against Opus on this repository.                                         |
| Claude Opus 5.5                          | Investigation (medium and below); review Strong      | In-force investigation menu. $4 / $20 per million.                                                                                         | Medium-and-below investigation routing is unmeasured (finding 8).                                         |
| Claude Fable 5.2                         | Large designs and investigations                     | Strongest Claude tier in the menu. $8 / $40 per million.                                                                                   | Shares the Claude weekly allowance. No trial against Opus on this repository.                             |
| `gpt-6-astra`                            | Codex investigation and strong review                | OpenAI flagship for this driver. $10 / $50 per million; long-context step at 272k.                                                         | Five times Sol list price. Prompt size is unknown before launch, so the step is recorded only.            |
| `gpt-6.1-sol`                            | Codex standard implementation                        | One fifth of Astra list price. OpenAI reports DeepSWE v1.1 matching Astra (2026-09-29).                                                    | Quality on this repository unmeasured. R9 found finding revisions used more tokens on Sol than on Claude. |
| `grok-4.6`                               | Every Grok launch                                    | $2 / $6 per million.                                                                                                                       | Doubles from 200k on the whole prompt. No design/investigation split.                                     |
| Gemini Helium / Carbon                   | `agy` light, standard and review / strong            | Native Antigravity families. Helium $1.50 / $7.50, Carbon $4 / $20 per million. Hydrogen and Neon remain when `agy_helium_default` is off. | `agy` weekly pressure is the binding limit, not the list price.                                           |
| Amazon Ergo                              | Kiro standard                                        | Qualified Kiro default; effective effort is `None`.                                                                                        | Shares the monthly Kiro plan-credit pool; budget share from recorded credits.                             |
| Claude Sonnet / Opus through Kiro        | Qualified alternative / investigation-reasoning work | Five effort rungs, observed in-session by the driver.                                                                                      | Same credit pool; Opus does not supply Kiro's missing structured-output capability.                       |
| Claude Sonnet / Opus through `agy-3p`    | Standard / candidate strong document tier            | Captured Claude catalogue and three effort rungs.                                                                                          | Both Antigravity allowances bind; GPT is not yet a qualified catalogue entry.                             |
| `global.amazon.ergo-1.0` through Bedrock | Standard work through opencode ACP                   | Effective provider effort is `None`; command outcomes are observable.                                                                      | No design/investigation tier; Bedrock capacity is separate from Kiro's credit pool.                       |

**Evidence gaps.** No like-for-like per-driver quality comparison exists, because today's split and pool pins send different mixes to each driver. `investigation_routing` was never enabled. Sol quality on this repository's work is unmeasured. Published DeepSWE, review-F1 and cost-per-task figures are not evidence about this repository (see Risks). `agy-3p` quota independence is unestablished, so both allowances bind; independence is not a prerequisite to routing. Kiro has account credit readings and per-run credits, but no reconciliation between them and no calibrated burn at its increased share. Percentage-window attribution now has calibrated token-class estimates where the fit passes; those are not measured absolute window sizes or pooled dollar valuations (section 4). Grok token records are incomplete. Nothing at the baseline predicts the right driver from language, stack or change size.

### 4. Capacity and cost: allowances, burn, bands, metered use, resets and budget share

**What the router reads.** Reuse the production probes registered in [production_probes](../../engine/core/src/grok_quota_refresh.rs), the quota cache and [15-minute history sampler](../../engine/work-db/src/driver/driver_quota_history.rs). Each window carries used percentage, reset information, kind, model group and source; the adapter adds typed Kiro credit amounts, freshness and whether the window is a pacing budget or a hard dispatch limit. Those are different properties: Kiro's current display-only window becomes a router pacing budget without changing the legacy hold semantics. Holds still come from [driver_exhaustion](../../engine/work-db/src/driver/driver_exhaustion.rs). The router reads stored samples and never runs a probe in the dispatch path.

**The unit of spend is worker time.** For each allowance the router estimates _burn_: the share of a window that one running worker consumes per hour, from the change in used percentage over an interval divided by the worker-hours running on that allowance. Tokens are not used, because token records are incomplete (finding 4). Because most readings move in whole-percent steps and one can step down, the estimator updates only over intervals long enough to span several steps. Budget share, at the end of this section, uses token heaviness instead: it assigns cost to families, and it is withheld where coverage is short. Pacing keeps worker time because it must also govern runs that record no tokens.

**Sustainable workers.** For a window:

```
spendable   = 100 − used − reserve
sustainable = spendable / (burn × active hours until reset)
```

An allowance's figure is the smallest across its applicable pacing windows, including Kiro's monthly credit budget. "Active hours" weights the remaining time by a measured hour-of-week activity profile, so capacity is not held back for hours in which nothing runs. The figure is recomputed on every pass. Capacity left unused overnight raises it the next day, and it grows as a reset approaches, so an allowance is used up before it resets and not stranded. Missing burn, reset or usage is an explicit unknown, never a zero denominator, zero usage or unlimited capacity.

An illustration from the one hour of readings above, not a parameter: `agy` rose 2.0 points in 62 minutes with seven workers running, about 0.28% of the weekly window per worker-hour. With 3.6% left and about 66 hours to reset, that sustains about 0.2 workers before any reserve. Seven were running.

**Reserve.** The part of the window kept for finish work that has no other driver: the recorded worker-hours of that work, at a high percentile, expected between now and the reset, times burn, plus a stated margin. It shrinks to zero at reset.

**Bands.** Each allowance is in one band, set by its worst window:

| Band       | Condition                                                                                                                                  | Admits                                                                                                                                                                                         |
| ---------- | ------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `open`     | One more worker keeps the running count within the sustainable figure                                                                      | Everything. Background work only when free capacity exceeds the finish and start work queued for this allowance, or when that capacity would otherwise go unused at the reset (Resets, below). |
| `paced`    | One more worker would exceed the sustainable figure; some of the window is still spendable                                                 | Finish work only                                                                                                                                                                               |
| `reserved` | Nothing is spendable: what remains is the reserve                                                                                          | Finish work with no other admissible candidate                                                                                                                                                 |
| `metered`  | The included budget is used up and the owner has turned on metered use for this driver                                                     | Finish work with no included-budget candidate anywhere, unless the included budget resets within the finish hold (Resets, below)                                                               |
| `held`     | The provider refused, a dispatch-governing window is exhausted (the existing hold), or the included budget is used up with metered use off | Nothing                                                                                                                                                                                        |

A sustainable figure below one makes the allowance paced, not open: its remainder is kept for finishing work until the reset is near enough for one worker to fit. In the illustration above, `agy` would have been paced.

A quota _notice_ is a reading. It can move an allowance between bands and it never creates a hold. A used-up included budget with metered use off is a _budget stop_: the route record says so, and the engine writes no provider hold and does not claim the account is exhausted.

**Choosing among admissible candidates.** Within a preference group, each admissible candidate's weight is its free sustainable workers, clamped at zero. The pick is deterministic: a hash of the work item id, distinct from the experiment hash, selects a point on the cumulative weights. The weights and the selected point are stored.

This pick is used for start, background and finish work, including when `router_pacing` is off and every known non-held allowance admits all bands; unknown-reading admission bounds still apply. When the clamped weights sum to zero — every admissible candidate is at or above its sustainable figure, the normal quota-pressure case — the same pick runs over remaining spendable, also clamped at zero. Normalize credit headroom to a percentage of its own pool before this fallback; never compare raw credits with percentage points. When that total is also zero, every admissible candidate takes weight 1 (uniform). A zero-total pick is a defined distribution: it is never a router fault and never records basis `fallback`. It cannot re-admit a candidate whose bounded admission is consumed. For finish work with no open candidate, the same pick runs over paced candidates, then reserved ones, using remaining spendable first and the uniform fallback if that total is zero.

**Why this paces a burst.** Start work is admitted only up to the sustainable figure, so spend runs roughly level to the reset whatever the shape of arrivals. A burst beyond that queues, with a named wait reason. Finish work is exempt until the reserve, and it is spread toward whichever driver has room. If finish work alone exceeds every candidate's capacity, the fleet is oversubscribed and no routing fixes that. The router raises a condition that says so before it happens (section 8).

**Concurrency holds already exist.** `router-fleet::load_fleet_snapshot` projects Kiro's adaptive cap and Bedrock's enabled adaptive cap into `DriverState.concurrency`, including occupancy and cooldown. A cap blocks admission independently of quota bands and releases when capacity is available; it must survive router flag transitions.

**Rate limits and concurrency slots.** A provider rate-limit response already requeues the launch without charging its retry budget. Under the router, the allowance is treated as held until the provider's stated retry time and the requeued launch may go to another candidate. Slot pools are unchanged. The router decides before a slot is claimed and does not move work between pools.

**Funded-credit compatibility.** Current admission already treats fresh usable Claude usage credits (`claude_credit_aware`), Codex ChatGPT credits (`codex_credit_aware`) and Antigravity AI credits (`agy_credit_aware`) as capacity past plan exhaustion. Project the effective credit-aware hold state, preserving raw plan readings, freshness, refusals and each existing kill switch. These balances are not inferred unlimited overage. Enabling the router must preserve that capacity for ordinary work as well as finish work; default-off `route_metered_claude` / `route_metered_kiro` govern additional unbacked metered admission, not already-funded credit coverage. Throughout the budget-stop, band and reset rules below, “used up” for admission means no usable included **or funded-credit** capacity remains. Per-run funding attribution is still separate from dispatch availability.

**Included budget and metered use.** Each allowance has an included budget and, on some accounts, metered use past it.

| Driver          | Included budget                       | Metered use past it                                                                                                                                                                                                                                                                                                                                                | Which part a run drew from                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| --------------- | ------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `claude`        | The plan's session and weekly windows | Extra usage, when the account enables it. The owner reports it is billed at about API rates (2026-12-10).                                                                                                                                                                                                                                                          | Credit availability is recorded for admission; per-run funding attribution remains unrecorded (finding 18). Until it is, the router infers metered use, labelled as inferred, when a dispatch-governing window reads 100% and runs keep producing output. Instrumentation: store the rate-limit record's `isUsingOverage`, `overageStatus` and `rateLimitType` per run, with the time a run first drew metered use, wherever a worker's output carries the record; record the labels of `/usage` lines the parser skips, so an extra-usage line becomes visible if the report prints one. |
| `kiro`          | The monthly plan pool                 | Overage credits, opt-in on the account. Retail figures for the Pro plan are $0.02 per included credit and $0.04 per credit beyond the plan ([Kiro accounting investigation](../investigations/kiro-hook-and-accounting-followup.md), checked 2026-12-03); the owner's direction cites the same figures from third-party sources. They are not this account's bill. | Per-run credits ordered against the plan's used/total: credits used while the pool read below its total were included, later ones metered, at the resolution of the 15-minute sample. Instrumentation: typed overage amount and overage setting, if the report gives them.                                                                                                                                                                                                                                                                                                                |
| `grok`          | The weekly billing period             | On-demand spend up to `onDemandCap`, sampled at 0                                                                                                                                                                                                                                                                                                                  | Type the cap. With a cap of 0 there is nothing to detect.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `codex`         | The plan's rate-limit windows         | Fresh ChatGPT credits can cover plan exhaustion with `codex_credit_aware` on.                                                                                                                                                                                                                                                                                      | None                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `agy`, `agy-3p` | The Gemini and third-party windows    | Fresh AI credits can cover plan exhaustion with `agy_credit_aware` on                                                                                                                                                                                                                                                                                              | None                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                      |

The included budget is used up when a fresh Kiro reading or its stale projection reaches the plan total, or when a percentage driver's cost window or any dispatch-governing window reads 100%. Whether Claude's report reads 100%, or prints a separate line, while extra usage is active is the first thing the instrumentation records.

A used-up included budget without usable funded-credit coverage stops new automatic launches in routed scopes on that driver unless its metered switch (`route_metered_<driver>`, section 8, default off) is on. This holds whenever `router` is on, not only under `router_pacing`. This applies to split-allocated work under `router`, review members only under `router_reviews`, and fixed roles only under `router_pool_roles`. Legacy pool roles with their flags off, the background coordinator and utility-model calls remain outside this admission rule and can still draw metered use. With the switch on, the allowance moves to the `metered` band. It admits only finish work that has no included-budget candidate on any driver, and only when the included budget does not reset within the finish hold. Deferrable work never draws metered use. An owner pin may, as the Kiro rule below already allows, and the record says so. Real provider, credential and CLI holds still win. A worker already running when the budget runs out keeps running and may draw metered use until it finishes; Boss does not stop running work to save money, and pacing and the reserve keep such workers few. Switches exist only for drivers whose metered signal is qualified, `claude` and `kiro` first.

**Resets: what capacity is worth depends on the time to reset.** Included budget left at a reset is lost, so near a reset with budget left, using it costs nothing. When the budget is gone and its reset is near, waiting costs only time. The router reads remaining quota and time to reset, both already in the probe readings and quota history, in three places.

- **Projected unused share.** For each pacing window, `unused_at_reset = spendable − burn × projected worker-hours until reset`, where projected worker-hours are the running workers' expected remaining hours plus the recorded hours of queued work. Router state and the Capacity tab show it per allowance, so the owner can see capacity that will go unused and decide whether to file more work.
- **Pull forward.** When every pacing window of an allowance projects more unused share at its reset than one more worker would use before that reset, plus a stated margin, background work is admitted on it even when free capacity does not exceed the queued finish and start work. Start work needs no new rule: it is admitted up to the sustainable figure, which already rises as a reset approaches. Requiring every window prevents a five-hour window about to reset from pulling work forward while the weekly window is short. The router admits only work already queued. It does not move an owner-set automation schedule or create work.
- **Hold for a near reset.** When finish work has no admissible included-budget candidate, and all binding windows of one of its candidates permit admission at a reset within the finish hold, the launch waits with that reset as its next eligible time (`route_wait`, "waiting for `claude` to reset at 19:00"). Only after the hold may finish work take the `metered` band.

| Work                                                           | May wait for a near reset                 | Pulled forward when capacity would go unused | Near reset, instead of metered use               |
| -------------------------------------------------------------- | ----------------------------------------- | -------------------------------------------- | ------------------------------------------------ |
| Background (post-merge review, automation triage, progression) | Yes, until included capacity is available | Yes                                          | Always waits; never draws metered use            |
| Start (implementation, investigation, design)                  | Yes, until included capacity is available | Through the sustainable figure               | Waits; never draws metered use                   |
| Finish                                                         | Yes, within the finish hold               | Admitted first already                       | Waits within the finish hold, then metered if on |
| Rows marked critical                                           | No                                        | Admitted first already                       | No hold; metered if on                           |

Only finish work has a calibrated hold: a starting hypothesis of 30 minutes, in shadow only, chosen by calibration (section 9). Background and start work always wait for included capacity; there is no start-hold parameter. Their next eligible time is the earliest conservative reset at which all binding windows of any capable candidate could admit the launch; if unknown, wait for a fresh sampler reading. An earlier capacity change triggers reconsideration. Pulling work forward is part of pacing and needs `router_pacing`. Holds for a near reset apply whenever routing is on, because they decide whether finish work pays for metered use. Kiro's date-only reset uses the conservative bound described below for pacing, projected unused share and holds alike, so the router never pulls work forward on a guessed early reset. A fresh report that shows the new period ends a hold early.

**Credit-billed drivers: Kiro.** The monthly plan pool is the normal allowance. Reuse the V3 interactive terminal `/usage` probe through [KiroQuotaProbe](../../engine/driver/src/kiro/quota.rs); V3 headless `/usage` is a model prompt and must not be used. Extend the existing [parser](../../engine/driver-quota/src/kiro.rs), wire type and history to retain numeric `credits_used` and `credits_total` alongside the provider percentage and reset-date text; never parse the UI label back into data. Compute `spendable_credits = max(0, total − used − reserve_credits)` and `sustainable = spendable_credits / (credit_burn_per_worker_hour × active_hours_until_reset)`. This is the same calculation as the percentage allowances, with credit deltas giving better precision. Separate billing periods; a reset or top-up is not negative burn. Calibrate from the post-ramp traffic, not the seven historical Kiro runs.

The report gives a date without a timezone, not a reset instant. Preserve that uncertainty. For pacing, use the latest possible end of that calendar date across UTC offsets (end of date at UTC−12) as a conservative horizon, labelled as a bound, not a provider timestamp. Never refill on that clock alone: a fresh report must show the new period or replenished pool. Until then use the fallback below. This avoids exhausting credits before an assumed midnight reset.

Trial credits and purchased add-ons may extend usage beyond plan credits. Count them only when a fresh report supplies separately measured remaining amounts and expiry; combine spendable credits without double-counting and spend the earliest-expiring pool first. An offer to purchase credits is not a balance, and the router never purchases credits. Until those fields are qualified, the plan pool alone is the pacing budget. Reaching its reserve stops new start and background work under `router_pacing`. Reaching zero is a budget stop whenever routing is on, unless `route_metered_kiro` is on, in which case overage follows the `metered` band rule above. Neither manufactures a provider hold or asserts that the whole account is exhausted. An owner pin can use additional credits outside that budget, subject to real provider, credential and CLI holds, and the exception is recorded. Pins do not invent a measured balance.

**Missing, stale or uncalibrated readings.** A completed sample is fresh through the cache TTL; pending, unavailable and older samples are not fresh. For Kiro, use the last usable reading in the same billing period and project spent credits forward from all subsequent Kiro worker-hours at the calibrated upper burn estimate. While stale, cap admissions at one concurrent worker and never increase the last computed sustainable capacity; compute the bands from the decreasing projected balance. A known depleted balance cannot become an unknown-reading allowance merely because its sample ages or its reset date passes. Once the projected balance reaches the reserve or zero, record `credit budget reserved` or `credit budget depleted` and apply the budget rule above. A stale sample cannot clear a hold or prove a reset.

If there is no usable current-period balance, no defensible reset horizon, or no positive calibrated burn, Kiro remains in the first candidate group with status `capacity unknown`. Use a bounded admission allowance: at most one new run between usable readings and at most one run in flight, with a finite weight of 1 while that admission remains. A fresh unchanged sample does not renew this allowance unless it accounts for the admitted run's consumption; calibration defines that observation interval from probe lag. Failures, retries, restarts and a guessed reset date cannot replenish it. Persist the consumed admission, show the fallback and sample age in the route record, and request a refresh through the existing sampler. When consumed, wait for a usable reading with reason `quota reading unavailable; bounded admission used`; do not turn the driver's switch off or silently assign zero capacity. Existing runs finish. Real holds always win. This fallback bounds unmeasured launches, not their unknowable credit cost, and is never described as unlimited. Its admission rule is active whenever routing is on, including with pacing off; calibration must replay it before enforcement. Use the same unknown-window rule for either missing Antigravity allowance, sharing its admission ledger across all consumers of that allowance.

**Antigravity's two allowances.** The [shared probe](../../engine/core/src/agy_quota_probe.rs) and [quota parser](../../engine/driver-quota/src/agy.rs) expose `gemini-weekly`/`gemini-5h` for `agy`, and `3p-weekly`/`3p-5h` for `agy-3p`. Each window keeps its own reset. `agy-3p` is bound by both sets until a separate decision removes the coupling, extending the conservative [inherited hold](../../engine/work-db/src/driver/driver_exhaustion.rs) to pacing. Compute each allowance's sustainable workers separately; count `agy-3p` workers against both, and count each once per allowance. Until auxiliary Gemini burn is measured, conservatively charge third-party worker-hours at the native Gemini upper burn estimate on the Gemini allowance as well as the measured third-party burn on its own allowance. Its free-capacity weight is `max(0, min(S_3p − N_3p, S_gemini − N_agy − N_3p))`. Admission must satisfy both bands; either hold refuses it, while a third-party-only hold does not refuse native Gemini. For the remaining-spendable fallback use the smaller normalized headroom of the two pools, never add their percentages. Unknown reset sentinels remain unknown and use bounded admission; they do not become fresh windows or unlimited capacity.

Quota independence is a possible optimization, not an entry gate. To justify removing the Gemini constraint, bracket isolated Sonnet and Opus runs with fresh reads of all four buckets on an otherwise quiet account, record worker-hours and provider lag, include matched idle intervals and repeat across a five-hour reset. Exclude reset-crossing deltas from burn estimates. Graduation from this measurement requires zero attributable Gemini burn within measured resolution across the repeated brackets; if the evidence is noisy or positive, keep both constraints and route normally under them. The [acceptance ledger](antigravity-claude-gpt-acceptance-ledger.md#open-boundaries-and-remaining-caveats) documents why the existing active-account captures cannot establish independence.

**Landed accounting to reuse.** Quota calibration already stores fits, schedules refits and exposes `boss cost quota-weights`; experiment quota-share CLI/app readouts use actual run drivers, separate allowance lines and Kiro credit shares. The estimates, coverage gates and uncertainty in [quota-weight calibration](quota-weight-calibration.md) overlap the proposed budget-share work. Extend them for durable attribution and valuation rather than implementing a second estimator. The formulas below describe the remaining proposal, not the current fitted token-class model.

**Pay-per-token drivers: Bedrock.** `bedrock` is part of the router's driver roster (`DRIVERS`) with an explicit `AllowanceId::BedrockPayPerToken` allowance. It has no quota window and never falls through to `capacity unknown` / bounded admission. Instead, it is admitted as `Open` up to the adaptive concurrency cap projected by `engine/router-fleet` into `DriverState::concurrency` (weight equals free slots in milli-workers when capped) and held with `Rejection::Held` when `occupancy >= limit` or when throttle signals (429 escalation) deliver a driver hold in `DriverState::holds`.

**Overflow-only mode.** The owner can set Bedrock to [overflow only](../driver-traffic-and-api-key-settings.md#overflow-only-mode) (kill switch `bedrock_subscription_overflow`). While that mode is on, Bedrock must be overflow-only in the router too: it must not be admitted as `Open` capacity equal to a subscription, as `engine/router/src/capacity.rs` does today. It may be a candidate only for routine work (standard reasoning, effort trivial to medium, implementation and revision kinds) that no funded, eligible subscription can take because of quota, after credits, and its concurrency cap and monthly dollar limit still apply. The router is not wired to dispatch, so this must be built before it is.

**Credit-funded plan windows.** Drivers whose plan windows can be covered by funded usage credits (`claude_credit_aware`, `codex_credit_aware`) or Antigravity AI credits (`agy_credit_aware`) carry `DriverState::credit_coverage`, mirroring `work-db`'s `available()` projection (switch enabled, observation fresh, credits usable). When `covers_plan_window()` is true, a depleted plan window does not produce a `Held` / `BudgetStop` refusal; real provider holds in `DriverState::holds` remain authoritative.

**Relationship to `engine/driver-pacing` and `engine/quota-calibration`.** The router's worker-hour burn math (`tools/boss/engine/router/src/burn.rs`) uses the same basis-points-per-worker-hour unit, `815` bps/wh five-hour cold-start prior, and `360` worker-second minimum interval as `engine/driver-pacing`. Live dispatch must not run two independent burn estimators for the same window: once the router has live callers, either pass `driver-pacing`'s calibrated rate into `QuotaWindow::burn_bps_per_worker_hour` (which `capacity::percentage_burn` prefers over `estimate_burn`), or retire `driver-pacing`'s EWMA estimator once router pacing is enforced. `engine/quota-calibration` solves a separate problem—per-token-class NNLS regression over `DriverQuotaHistory` for budget-share cost accounting—and is neither replaced nor duplicated by the router's worker-hour capacity model. The landed accounting reuse above is the same quota-calibration surface: extend it rather than adding a second estimator.

**Budget share: a per-driver yardstick.** A run's budget share is what it consumed of its driver's cost window, as a fraction of that window's included budget. Experiments, trials and fit readouts compare cost in it (sections 9 to 11). It is not a routing input. The pick above already favours the allowance with the most capacity per remaining hour, and pricing candidates by budget share would move work by plan price, which is a change of fit without measurement.

| Driver                           | Cost window                                       | A run's consumption                                    | The window's size                                                     |
| -------------------------------- | ------------------------------------------------- | ------------------------------------------------------ | --------------------------------------------------------------------- |
| `kiro`                           | The monthly plan pool                             | Recorded main-portion credits (`run_provider_credits`) | `credits_total` from the probe, for the billing period in force       |
| `claude`                         | `Current week (all models)`                       | Heaviness of its captured tokens                       | Estimated, below                                                      |
| `codex`, `agy`, `agy-3p`, `grok` | The allowance's longest dispatch-governing window | Heaviness of its captured tokens                       | Estimated, below; `grok` waits for complete token capture (finding 4) |

**Estimating a percentage window's size.** The probes report how far a reading moved and when its window resets. They never report the size (finding 17). The size is expressed as `per_point`, the heaviness that moves the reading by one point:

```
per_point = Σ heaviness of Boss runs on the allowance over qualifying intervals
            / Σ rise in used percentage over the same intervals
```

- An interval runs between consecutive quota samples. It qualifies when no reset falls inside it, the reading did not step down, and every run active on the allowance during it recorded complete token classes. The summed rise must span the calibrated number of whole-percent steps.
- A run's heaviness inside an interval comes from a usage checkpoint: at each quota sample the sampler records each running run's cumulative token classes. Today only a run's latest cumulative total is stored (`set_run_cost_snapshot` in `engine/work-db/src/run_rows.rs`). Until checkpoints exist, a run is apportioned across intervals by its active time, and the calibration replay reports the error that adds.
- Use that Boss does not capture, such as the owner's own sessions, raises the reading with no heaviness and makes `per_point` too small. Intervals with no Boss run on the allowance measure it directly. The fit subtracts their median rate per hour, reports what remains as unattributed beside `per_point`, and never charges it to a family.
- Both arms of a concurrent experiment are charged with the same `per_point`. A common scale error scales both alike within a driver; different model mixes or driver mixes can still bias the direction, so fit uncertainty accompanies the comparison. A dollar figure carries the error, and the readout shows `per_point` with its interval count and fit error.
- The fit covers a trailing period (starting hypothesis: seven days), recomputed daily, per allowance. Claude also reports weekly windows per model group (`windows.rs`), but those are separate pacing constraints, not cost denominators. Model-specific coefficients must estimate movement of the same `Current week (all models)` window: fit nonnegative coefficients in Δall-model percentage = Σ coefficient_model × model heaviness, after the outside-use correction, using intervals with an identifiable, full-rank model mix. Single-model intervals also identify that model's coefficient. Report fit uncertainty; if coefficients cannot be identified, retain the pooled fit and disclose its model-mix limitation. Never substitute points of a model-group cap for all-model points without a measured conversion. Both arms use the same time-effective coefficients; a shared pooled-fit error can still bias comparisons that shift model mix.
- Claude's five-hour session window, which restarts at first use after it ends, is fitted the same way for pacing. It is not a cost window.

A run's budget share is its heaviness divided by the `per_point` in force when it ran, in percent of the cost window. When identifiable model coefficients are in force, use Σ coefficient_model × run heaviness_model instead, still in all-model cost-window percentage points. Split consumption across effective fit intervals; divide percentage points by 100 before multiplying by a window price. A run that records no tokens has no budget share. Worker-hours times burn is a pacing estimate and is never used as a run's cost. Consumption a run drew as metered use is not a share of the included budget: it is reported on its own line, in credits for Kiro and in heaviness for Claude, and enters dollars at the metered rate.

**Kiro's share** is the run's main-portion credits divided by the plan total. Auxiliary and delegated credits are shown beside it and not added until their billing is reconciled. Each billing period, the sum of Boss runs' main credits is compared with the pool's movement; the difference is reported as unattributed and charged to no family. The 30-day readout on 2026-12-10 totals 169.1 main credits across 11 treatment-arm Kiro runs: 1.8% relative to the 9,326-credit pool total, not measured current-period usage. Their billing-period allocation was not captured. This already conflicts with the app reading of 20.28 credits used for the period resetting 2027-01-01 (finding 10), if those runs belong to that period. This mismatch is the first reconciliation datum; do not infer period usage or a reconciled share from it. Retain run timestamps and period boundaries and reconcile before treating these historical amounts as measured plan consumption.

**Per accepted outcome.** For an experiment arm, a trial arm or a route, sum spend of settled families and divide by merged families. Settled means merged or closed without merging. Every pre-settlement run counts, including failed, retried and cancelled runs. A zero merged denominator produces no ratio, never zero cost.

An orphaned run is a launched execution without a reachable family root, or detached from its original family by deletion or loss of linkage. Persist its family/arm assignment at launch independently of the task row; retries inherit that assignment even when their driver changes. Charge linked orphans to that original arm and actual run driver. Family-less roles such as answer agents carry their launch route and, if invoked for an enrolled family, its arm; otherwise they appear as unassigned spend by route and driver, never silently disappear or get assigned an invented experiment arm.

Every readout shows pending spend to date by arm and driver for all open families, including stalled or abandoned ones, plus pending family count, oldest age, and orphan/unassigned spend. Keep pending spend outside the settled ratio but withhold the cost verdict if pending spend exceeds 5% of total measured spend in either arm or differs between arms by more than 5 percentage points (pending / settled-plus-pending spend). Apply this per driver and to pooled dollars when available. Unknown pending amounts or unassigned spend in an experiment's launch scope also withhold the verdict until attribution and coverage are resolved. Thus never-settling families cannot make an arm appear cheaper. Post-merge runs are read separately. Shares in different drivers' units are shown per driver and added only as dollars.

**Dollars.** `dollars = budget share × price of the cost window`. The price comes from the driver's valuation basis: the plan's monthly price, prorated for a weekly window by 7 / 30.44. Metered use is priced at the basis's metered rate: Kiro overage at its recorded rate per credit, and Claude extra usage at API list price, recorded as the owner's report and labelled as such until a bill confirms it. That is the one place where heaviness is itself a valuation. Without a valuation basis there are no dollars, and API-equivalent dollars never stand in for one. As the [Kiro design](add-kiro-kiro-cli-as-a-worker-driver.md) already requires, dollars are never derived from credits without a recorded rate and valuation basis. The Kiro retail figures above describe the Pro plan's 1,000 credits. This account's 9,326-credit pool does not match that plan, so they are not its basis.

Before raw samples or checkpoints are pruned at 30 days, persist append-only per-run accounting revisions: included share by driver/cost window, metered quantities and units, coverage/unknown reason, effective interval, fit version and coefficients with uncertainty, source sample/checkpoint references and valuation-basis id. Retain these records and referenced fit/basis versions for as long as executions and experiment reports are retained, with no 30-day expiry. Finalize on completion and before pruning for still-open runs; later data creates a new revision rather than overwriting the old one. A readout records its accounting cutoff and revision ids so an old readout can be replayed after pruning without refitting or repricing. Unknown historical data stays unknown.

A valuation basis is an owner record: dated, append-only, written with `bossctl` and read by the engine. A readout names the basis that priced it, so an old readout stays reproducible after a price change.

### 5. Degradation: what moves, what waits, what never moves

| Work                                        | First group                                                                         | When that driver is paced                                      | When it is reserved, held or draining                                                                                                 |
| ------------------------------------------- | ----------------------------------------------------------------------------------- | -------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- |
| Implementation                              | all seven capable switched-on drivers, including Kiro and qualified `agy-3p` models | goes to an open driver; waits if none                          | same                                                                                                                                  |
| Design, investigation                       | `claude`, `codex`, `agy` Carbon; `agy-3p` Opus after strong-tier qualification      | same                                                           | same; Kiro lacks structured output, Grok lacks the dedicated tier (section 3)                                                         |
| Revisions                                   | as implementation, with the same capability and reasoning-tier filters              | keeps running                                                  | moves to another driver; a reserved driver takes it only when no other can; Kiro's plan budget and unknown-reading bounds still apply |
| Pre-merge review members                    | the owner's review pair                                                             | keeps running                                                  | the unavailable member moves to the third review driver                                                                               |
| Routine solo repeat round                   | `claude`, existing Light tier                                                       | keeps running                                                  | keeps running while reserved; if Claude cannot launch, recorded degraded single-reviewer shape or wait                                |
| Supervisor                                  | `claude`                                                                            | keeps running                                                  | keeps running while reserved (the reserve is sized for it); when held or draining, the review runs in the single-reviewer shape       |
| Review guide                                | `codex`                                                                             | keeps running                                                  | keeps running while reserved; waits when held or draining. A guide never blocks a merge or a revision.                                |
| Answer agent                                | the default driver                                                                  | keeps running                                                  | keeps running while reserved; waits when held or draining                                                                             |
| Post-merge review                           | `claude`                                                                            | waits                                                          | waits                                                                                                                                 |
| Automation triage                           | ordinary drivers at the cheap tier (small effort, standard reasoning)               | waits                                                          | waits; reroutes on quota like other unpinned work                                                                                     |
| Progression                                 | all seven capable switched-on drivers, including Kiro and `agy-3p`                  | runs only on an open driver with spare capacity; waits if none | same; `agy-3p` needs room in both allowances                                                                                          |
| `ConflictResolution`, `CiRemediation` kinds | `claude`, opencode `bedrock` (capability; router enumeration gap above)             | keeps running                                                  | keeps running while reserved; waits when held or draining                                                                             |
| Owner-pinned rows                           | the pinned driver                                                                   | follows the row's band                                         | waits, holding no slot, workspace or reservation                                                                                      |

**What never moves.** A tier; an owner pin; work only one driver has the capability for; a role whose driver is fixed in code, until a trial graduates an alternate for it. The recorded degraded review shape below is the explicit exception for review availability, not an alternate normal fit group.

**When an included budget runs out.** The table's last column covers a used-up included budget with metered use off, which is a held state only without fresh usable funded-credit coverage. Work that can move goes to another driver's included budget. Work that cannot, such as the supervisor on `claude`, waits for the reset. With `route_metered_claude` on, that finish work instead keeps running on metered use once the finish hold has passed. Deferrable work waits either way (section 4).

**Essential and discretionary.** Finish work is essential: it is the last to be refused and the reserve exists for the part of it that has one supplier. Background work is discretionary: it runs only on spare capacity. Start work is between the two: it is paced, never dropped.

**Reviews.** Routine solo repeat rounds are `review_solo`, normally on `claude` at the existing Light tier. `router_reviews` does not spread them across the review pair. Preserve the landed `light_review_agy_fallback` and `review_current_pair_fallback` behavior when Claude cannot launch, with parity tests before replacing those paths. `router_single_reviewer` controls the additional reduced batch shape, not whether existing solo fallback remains available. New normal solo placement policy still requires a graduated role trial. Multi-reviewer rounds have three shapes, tried in order:

1. Two members on two different drivers, with a supervisor. When one driver of the owner's pair cannot launch, that member moves to the third review-eligible driver.
2. One reviewer with no supervisor, on any review driver that can launch. This is used when the supervisor's driver cannot launch, or when only one review driver can. It generalises the single-reviewer batch that repeat review rounds already run on `claude` to the other two review drivers: a new combination of two existing parts, with its own tests. Each member's route decision records the reduced shape.
3. Wait, holding nothing.

A flag, `router_single_reviewer`, removes the second shape. Whether it should be on by default is an owner decision (Risks). A review batch reserves review-pool capacity only after its launches have routes. A batch that cannot be routed parks and releases its reservation, as mono#4282 introduced for hard refusals.

**Answering the Antigravity design.** That design rejected automatic overflow to `agy-3p` for three reasons. Each is met:

- _A 0% share would stop meaning off._ Initialize each routing switch once from the current stored split: a positive share is on, zero is off, and an explicit routing-switch setting wins. Kiro's current 30% therefore becomes on. Do not infer switches from the old seven-run sample or reset them on restart. A zero-share `agy-3p` account keeps its owner's off choice until enabled or qualified through the declared trial; section 11 defines graduation, not an indefinite evidence hold.
- _Load would move to the least-observed harness exactly when Claude Code is unavailable._ `agy-3p` uses both allowances even when Claude Code is held. The existing two merged Claude-family runs support standard-tier candidature; the entry trial measures broader allocated work in normal conditions. New tiers and roles graduate separately. Kiro's already funded ordinary work does not repeat an entry trial.
- _Enrolment would correlate with Claude's quota state._ Trial and experiment assignment is a pure hash of the family id and never reads quota. A move to a later preference group is recorded as its own basis (`next_group`), so a readout can separate it.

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

This is the case Kiro presented on 2026-12-09: two launches failed before the brief, for launcher reasons, and its share was set to 0% by hand. That incident is historical; the reported share rose to 30% on 2026-12-10. Whether the CLI admission check would have named those failures was not determined (finding 15). The drain covers them either way.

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
      "budget": "included",
      "sustainable": 14.2,
      "running": 10,
      "unused_at_reset_pct": 18.5,
      "weight": 4.2,
      "verdict": "admissible"
    },
    {
      "driver": "codex",
      "model": "gpt-6.1-sol",
      "effort": "medium",
      "model_source": "driver_default",
      "band": "open",
      "budget": "included",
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
    {
      "driver": "kiro",
      "model": "amazon-ergo",
      "effort": null,
      "band": "open",
      "budget": "included",
      "sustainable": 3.0,
      "running": 2,
      "weight": 1.0,
      "verdict": "admissible",
      "allowance": "plan-credits",
      "reading_status": "fresh"
    },
    {
      "driver": "agy-3p",
      "verdict": "rejected",
      "reason": "Gemini allowance reserved: an open candidate exists",
      "allowances": ["agy-3p", "agy"]
    }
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
- `next_group`: the first group had no admissible candidate, so a later group supplied it.
- `metered`: the chosen candidate draws on its driver's metered use (section 4). Only finish work and owner pins reach it.
- `trial`: the family is in a trial's treatment arm.
- `fallback`: the legacy decision was used, because the scope's flag is off or the router faulted.
- `wait`: nothing was admissible; the record carries the reason and the next eligible time. A hold for a near reset is a wait whose next eligible time is that reset.

Summary columns are kept as long as the execution. Besides the choice and its basis they hold the launch outcome (started, or failed before the brief), which the health calibration reads, and the trial key and arm of an enrolled family, which the trial readout reads. Which budget a run actually drew from (included, metered or unknown) is recorded on the run itself, not on the decision, because a running worker can cross from one to the other. The input snapshot and candidate list are cleared after 30 days, matching quota history retention.

**Where it is visible.**

- **App, Token Usage window, Routing tab.** Decisions with filters for driver, class, basis and mode; a row expands to its inputs, candidates and verdicts in plain language.
- **App, Token Usage window, Capacity tab.** Per driver: each window's used percentage and reset time, burn, sustainable and running workers, band, health state and switch. Show Kiro plan credits used/total, reset-date uncertainty and bounded fallback status; show both allowances and the binding window for `agy-3p`. Show whether the included budget is used up, whether metered use is on, and the projected unused share at each reset. Estimated burn is distinct from attributed family cost.
- **App, work item.** A route section beside the cost section, one line per execution.
- **App, Settings.** A Routing section (section 12).
- **CLI.** `boss route decisions`, `boss route explain <execution>`, `boss route state`. These are `boss` commands, not `bossctl`, so a worker can read them. Nothing outside the engine reads its database.

### 8. Safety: invariants, flags and fallback

**Invariants.** Each is stated as the property that must hold, and each is tested where it is enforced.

- **I1. Nothing is held without a route.** No slot, workspace lease or review reservation is claimed for a launch until the router has returned a route for it.
- **I2. One driver's failure does not stop a kind of finishing work, unless a capability requires that driver.** For each finish class either another driver can run it or a recorded reduced shape replaces it (the single-reviewer review). The classes that still depend on one driver are listed in the fit table and shown in the Capacity tab: the supervisor, post-merge reviewer, review guide and answer agent roles until a trial graduates an alternate; and, outside the router, the utility-model calls and the background coordinator. The `ConflictResolution` and `CiRemediation` kinds are no longer Claude-only capabilities: opencode Bedrock also supplies command-outcome observation, but the router's missing Bedrock candidate must be fixed before claiming this redundancy. Automation triage is allocated among ordinary drivers, so one driver's failure reroutes it like other unpinned work.
- **I3. Owner settings and machine state are separate layers.** After the one-time switch migration from the owner's split (section 12), the engine never writes an owner flag, switch or pin. Machine state (bands, drain state, trial pauses and consumed unknown-reading admissions) lives in its own engine record, under a key of the existing `metadata` table that nothing else writes. An owner setting is read at every decision and wins. Every automatic stop has its own boolean kill switch, read live.
- **I4. A refusal is a wait, never an error.** The router's only negative result is a wait with a reason and a next eligible time. If the router itself faults, that launch uses the legacy decision, the record says `fallback`, and a condition is raised.
- **I5. Admission beyond available included and funded-credit capacity is opt-in within routed scopes.** No new automatic launch in a scope enabled by `router`, `router_reviews` or `router_pool_roles` is admitted onto a driver whose included budget is used up and has no fresh usable funded-credit coverage unless that driver's `route_metered_<driver>` switch is on, and then only finish work with no included-budget candidate, after its hold. Deferrable work never draws metered use. A router fault cannot bypass this: the legacy fallback for a routed scope keeps the budget stop. An owner pin is an exception, which the record marks. Already-running workers, legacy pool roles whose routing flags are off, the background coordinator and utility-model calls can still draw metered use; I5 is not an account-wide billing guarantee.

**The 2026-12-04 failure, part by part.**

| What happened                                          | What prevents it                                                                                                         |
| ------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------ |
| Review members pinned to `claude` could not dispatch   | I2: a member moves to another review driver; if the supervisor's driver cannot launch, the review runs with one reviewer |
| They held review-pool capacity while unable to run     | I1: a batch reserves capacity only after its launches have routes                                                        |
| A quota notice was enforced as a stop                  | A notice is a reading, never a hold (section 4)                                                                          |
| The poller re-wrote the manual override within seconds | I3: the engine never writes an owner setting                                                                             |
| The only remedy was a code fix                         | Every scope is behind a live flag; off restores the legacy path at the next decision                                     |

**Flags.** All are booleans in `engine/feature-flags`, read live, set with `bossctl flags set` or the app's flag viewer. None needs a code change or database edit.

| Flag                                                                             | Default                                                              | Effect when on                                                                                                                                                                                                                                                                                                                                                                                                        |
| -------------------------------------------------------------------------------- | -------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `router_shadow`                                                                  | on (kill switch)                                                     | Records a shadow decision beside every legacy decision. Changes no launch.                                                                                                                                                                                                                                                                                                                                            |
| `router`                                                                         | off                                                                  | Work the traffic split allocates today (implementation, revisions, designs, investigations, progression) takes driver, model and effort from the router.                                                                                                                                                                                                                                                              |
| `router_pacing`                                                                  | off                                                                  | The `paced` and `reserved` bands, including the Kiro plan budget's reserve, are enforced, and so is pulling deferrable work forward before a reset (section 4). Off: known non-held allowances admit all bands, with capacity weighting and the defined zero-total fallback. Unknown-reading admission bounds, the budget stop for a used-up included budget and holds for a near reset remain active under `router`. |
| `router_drain`                                                                   | off                                                                  | A draining driver is not a candidate; canary probing runs.                                                                                                                                                                                                                                                                                                                                                            |
| `router_reviews`                                                                 | off                                                                  | Pre-merge review members are routed. A batch reserves capacity only after its launches have routes, and takes the single-reviewer shape when the supervisor's driver is held or draining.                                                                                                                                                                                                                             |
| `router_single_reviewer`                                                         | on, subject to the owner decision                                    | A pre-merge review may run in the single-reviewer shape. Off: it waits. Effective only with `router_reviews`.                                                                                                                                                                                                                                                                                                         |
| `router_pool_roles`                                                              | off                                                                  | Roles whose driver is fixed in code (supervisor, post-merge reviewer, review guide, answer agent) are routed, so they obey bands and can be trialled. Automation triage is already allocated among ordinary drivers in live dispatch; this flag still covers the remaining pinned roles and routes automation-produced tasks by class, not by slot.                                                                   |
| `route_driver_<driver>` (seven flags; `route_driver_agy_3p` for `agy-3p`)        | initialized once from current positive shares; explicit settings win | The driver is a routed candidate for qualified classes. Kiro's 30% migrates to on. Off: never automatically routed; a pin or an enabled trial still reaches it within capability and allowance constraints.                                                                                                                                                                                                           |
| one per trial                                                                    | off                                                                  | The trial assigns its share (section 11).                                                                                                                                                                                                                                                                                                                                                                             |
| `route_metered_<driver>` (`route_metered_claude` and `route_metered_kiro` first) | off                                                                  | Once the driver's included budget is used up, finish work with no included-budget candidate may draw on its metered use after the finish hold (section 4). Off: a used-up included budget without usable funded-credit coverage stops new automatic launches in enabled routed scopes on that driver. A switch exists only for a driver whose metered signal is qualified.                                            |

The scope flags have effect only while `router` is on. Nothing this project ships changes a launch until the owner turns `router` on.

**Fallback.** With `router` off, or a scope flag off for that scope, the legacy path decides from the current stored traffic split, pool pins and resolver, including Kiro's configured share. Do not freeze the 2026-12-09 split. The legacy code is kept, not replaced. Missing quota data is a modeled state with bounded admission (section 4), not a router fault that escapes those bounds through legacy fallback. The same holds for a budget stop: when a launch in a routed scope falls back after a router fault, the adapter checks the legacy choice against the budget stop, and the launch waits rather than start on a driver whose included budget is used up with metered use off (invariant I5). With `router` off, the legacy path has no notion of metered use, and an account with extra usage keeps drawing on it as it does today.

**How each caller handles a wait.**

| Caller                                                                      | On a wait                                                                                                               |
| --------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------- |
| Insert of an execution (`insert_execution`, automations, review guide jobs) | The row is stored ready with dispatch wait reason `route_wait`.                                                         |
| Launch admission                                                            | The row is skipped this pass and re-decided on the next, or at its next eligible time. No slot or workspace is claimed. |
| Review batch admission                                                      | The batch does not reserve capacity. A batch that already started re-routes the member, or parks and releases.          |
| Resume of an interrupted execution                                          | The execution keeps its driver, because its session lives there, and waits as a pinned row does.                        |
| Remote-host selection                                                       | A host is chosen after the route, for the routed driver.                                                                |

`route_wait` joins the existing wait reasons, shown on the work card as "waiting for a driver with capacity" with the next eligible time. It raises no attention item and charges no retry budget. It covers what is new: a paced or reserved allowance, a draining driver, a used-up included budget with metered use off, and a hold for a near reset, whose detail names the driver and the reset time. A wait whose whole cause is an existing mechanism keeps that mechanism's reason (`driver_quota` for a hold, `driver_cli_admission` for a refused CLI), so the code that releases those waits is not rewritten (mono#4500). When a class has waited longer than a calibrated age, or is projected to have no admissible candidate before the next reset, one aggregate condition is raised.

**Parameters.** No limit, threshold or pacing parameter is enforced until calibration has set it from recorded traffic with a stated margin (section 9). Shadow mode runs on starting hypotheses, which change no launch.

### 9. Feedback and calibration

**Regime boundaries.** Bedrock's opencode ACP launch on 2026-12-16 (mono#5047) and Helium becoming Antigravity's default on 2026-12-21 (mono#5304) change the harness/model mix. Keep pre-launch and post-launch samples separate in calibration/replay and name the harness, model and flag state; the December 9–10 measurements do not calibrate either regime. Existing quota-weight fits are not automatically calibrated router pacing or health parameters.

Outcomes reach routing through three loops with different speeds and different authority.

- **Fast, automatic: capacity and health.** Quota readings, holds and launch failures change bands and drain state within minutes. This loop can move work between drivers. It cannot change a tier.
- **Medium, by pull request: calibration.** Parameters are recomputed from recorded traffic: burn priors and estimator constants, the reserve percentile and margin, the activity profile, the drain threshold and cool-down, the wait-age alert, the trial hard-stop run length, the window-size fit, the reset holds and the pull-forward margin. The method follows [auto-merge policy calibration](../auto-merge-policy-calibration.md): frozen fixtures beside the crate, a replay test, a policy digest, observe before enforce.
- **Slow, by pull request: fit.** Merge rate, first CI pass, revisions and review findings per family, time to ready, and budget share per accepted outcome (section 4) are read through the existing outcomes report for a trial or an experiment. A readout that passes its guardrails leads to a fit-table change.

Observational per-driver outcomes are displayed and never used as a routing input.

**The first calibration chooses; it does not validate.** It needs at least seven days of shadow decisions, covering one full weekly window, because per-window quota history began on 2026-12-09. It produces the parameter values, each with the measurement behind it and the margin applied. The replay then asserts the invariants on the frozen traffic. The replay is model-based: it shows how the mechanism behaves against recorded arrivals and recorded burn, and it cannot show how a provider behaves under a different load. Calibration is a dependency of every enforcing entry in the breakdown, so the gate sits before the phase it governs.

| Parameter                                                       | Starting hypothesis (shadow only)                                                       | Chosen from                                                                                                                                                                           |
| --------------------------------------------------------------- | --------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Burn per worker-hour, per allowance                             | The prior in mono#4214 for percentage windows; unknown for Kiro until measured          | Percentage or typed plan-credit deltas over worker-hours; separate periods and include both consumers of Gemini quota                                                                 |
| Reading lag and upper burn estimate                             | One bounded admission while unknown (section 4)                                         | Post-ramp Kiro samples and both Antigravity groups; replay stale, failed and unchanged readings without renewing an unmeasured admission                                              |
| Minimum interval and smoothing for the estimator                | Enough to span several whole-percent steps                                              | Replay error against later readings                                                                                                                                                   |
| Activity profile                                                | Every hour equally active                                                               | Recorded launches by hour of week                                                                                                                                                     |
| Reserve percentile and margin                                   | 95th percentile of demand, plus 25%                                                     | Recorded demand of single-driver and no-alternative finish work                                                                                                                       |
| Drain threshold K                                               | 2                                                                                       | Recorded pre-start failure streaks: the smallest K with no false drain                                                                                                                |
| Cool-down and its cap                                           | 15 minutes, doubling                                                                    | Recorded recovery times                                                                                                                                                               |
| Wait-age alert, per class                                       | None                                                                                    | Recorded ready-wait at a high percentile                                                                                                                                              |
| Trial hard-stop run length                                      | None                                                                                    | The smallest n for which the recorded baseline failure rate to the power n is below 0.01                                                                                              |
| Window size `per_point`, per cost window and identifiable model | None: budget share is reported as unmeasured until the first fit                        | Ratio fit of heaviness to reading movement over qualifying intervals; trailing length and minimum steps chosen by replay error against later readings, with unattributed use reported |
| Hold for a near reset, per band                                 | Finish 30 minutes; start/background wait for included capacity without a hold parameter | Recorded ready-wait by class and recorded reset times; the longest hold whose replay keeps every finish class within its wait-age alert                                               |
| Pull-forward margin                                             | One worker's expected use before the reset                                              | Replay of projected against actual unused share at each recorded reset                                                                                                                |

### 10. Experiments stay comparable

The `ci_as_build` readout showed a time-to-merge difference that came from driver mix, and an arm imbalance by first driver whose cause was never found. `revision_gate_bar` shows the same problem one stage later: a driver mix that differs between arms after assignment, which the readout hides and which skews its token verdict (finding 19). Routing makes driver mix move with capacity, so the framework needs these rules.

1. **Arm assignment never depends on routing.** It stays a pure hash of the experiment key and the family root id.
2. **Routing never depends on an arm, except a declared route effect.** The router reads an arm only when the experiment declares that its treatment changes a tier or model. The existing `investigation_routing` and `ci_fix_standard_tier_v2` are honoured this way, with their keys unchanged, and appear in the decision's `overlays`. Compute these declared arms from the family root id and key before routing at admission, reuse stored assignments on retries, and pass their route effects in the request. Preserve flag/lane gating, first-driver eligibility and owner overrides. Spawn consumes the recorded arms and resolved values rather than drawing or applying them again. The router crate owns the pure overlay contract; Declared experiment route effects owns admission wiring; Launch from the stored route owns launch parity. For every other experiment both arms meet the same routing policy and the same capacity states.
3. **The router's pick uses a different hash input from the experiment bucket**, so the two are independent by construction.
4. **The readout checks balance as a standing matter.** For each experiment: arm by first-launch driver, and arm by product, with a warning below 0.01, the threshold the sample-ratio check already uses. This would have flagged `ci_as_build` without a hand analysis.
5. **The readout shows per-driver figures two ways beside the pooled delta.** By first-launch driver, as today, which describes the population. And by the driver that ran each run: each arm's runs, budget share and credits by run driver and stage, and the share of each arm's families with any run on each driver. A difference in driver mix that arises after assignment, such as 11 Kiro runs in treatment against none in control, is then visible without a hand query. The share of families touching each driver is also a balance check with the 0.01 warning. It flags and never withholds: driver mix after assignment can be an effect of the treatment, and the budget-share comparison already counts every driver.
6. **Turning the router on is a basis change for driver-scoped experiments.** Experiments that enrol by first-launch driver will see that population shift with capacity. Both arms cross the change together, so the comparison inside the experiment stays valid. The pooled figure may mix two populations, which the strata expose. The date each routing flag is turned on is recorded in the outcomes doc.
7. **Cost is compared in budget share per accepted outcome, over every driver that ran** (section 4). Kiro runs count through their recorded credits and percentage-window runs through the window-size estimate, so no family is left out because its runs span drivers. With a valuation basis for every driver present in an arm, the per-driver shares sum to dollars per merged family. Otherwise the readout shows per-driver share deltas and names missing bases, with no pooled cost delta or verdict. It never adds percentages across drivers. Withhold the cost comparison when more than 5% of either arm's settled families contain a run with unmeasured budget share; print observed partial totals and missing-family/run shares by cause, never coverage-scale them into a verdict. The recorded week has 738/4,959 runs unmeasured (14.9%), including 638/1,894 Claude runs (33.7%) and all sampled Grok runs; family incompleteness is likely higher, so this gate is expected to withhold initially. Complete Claude transcript/hook token-class capture and Grok completion/retry token capture (finding 4), plus usage checkpoints, are prerequisites for usable fits and cost verdicts on those drivers. The pending-spend guard in section 4 applies independently. API-equivalent dollars remain a labelled heaviness column for token-billed runs, under their existing 5% gate.
8. **Token figures stay token-only, and unequal exclusion withholds them.** A credit-billed run has no tokens, and a run with no token record has no value. Counting either as zero, or converting credits to tokens, is not allowed, so a family that contains one stays out of token means. What changes is that the exclusion is never silent and never skews a verdict. For each token figure (tokens per merged family with its median, trimmed mean and classes, per-stage tokens, the per-driver strata, and the affected-stage per-run figures), the readout computes each arm's excluded share: merged families for family figures, runs for per-run figures. It splits that share by cause (credit-billed, unmeasured, class not reported). The treatment-minus-control token delta is withheld when the two arms' excluded shares differ by more than 5 percentage points, the same number as the existing cost cap. Within that bound the delta is printed with both arms' shares beside it. The reason names the counts, for example "token delta withheld: treatment leaves out 11 of 62 merged families (18%), control 4 of 63 (6%); at most 5 points apart". At the 15-family comparability gate one family is about 7 points, so a single unequal exclusion withholds the delta. That is intended: at that size one family moves the mean. The bound is a readout threshold, changed by pull request like the cost cap, and not a routing parameter.
9. **For new keys, enrolment no longer depends on the first driver being token-billed.** The unconditional Kiro exclusion at launch (`ApplicableDrivers::includes`) and at readout (`experiment_enrolment`) existed because a Kiro family had no comparable cost unit (finding 19). Budget share gives it one. Under the router the exclusion would also make enrolment depend on routing, against rule 1, because the first-launch driver then follows capacity. Each registry entry therefore declares its accounting basis. Every key registered before this change is `token_only` and keeps today's rule, because changing who is enrolled mid-run changes the population, and that needs a new key. New declarations must explicitly select `budget_share` (legacy keys are grandfathered by an explicit list, not a time-dependent default): a Kiro-first family draws a bucket like any other, and its outcomes and budget share count. A driver-scoped experiment still enrols only its declared drivers' first-launch families; that is the treatment's scope, not a measurement exclusion. Families already recorded `not_applicable` have no arm and are not given one afterwards.
10. **What decides an experiment.** The cost verdict is the pooled dollar delta derived from per-driver budget share per accepted outcome, read with outcome guardrails, only when all contributing drivers have valuation bases and both coverage and pending-spend gates pass. Otherwise show per-driver measured deltas and the explicit withholding reason; do not declare a pooled winner. Token deltas are evidence of mechanism: they show where a change saves tokens on token-billed drivers, and rule 8 shows them only when the arms are measured alike. Rules 5, 7 and 8 apply to every key, old or new, because they change only how a readout is computed.

Applied to the `revision_gate_bar` readout in finding 19, rule 8 withholds the token delta (18% against 6%, 11 points apart), rule 5 shows the 11 Kiro runs, and rule 7 counts their 169.1 credits in the treatment arm's budget share.

One interaction remains and is listed under Risks: a treatment that changes consumption changes quota state, which changes the routing of later families in both arms.

### 11. Trials: bringing up a new driver or model

**Landed baseline.** Legacy allocation already uses `trial_assignment` and `stamp_trial` in `engine/work-db/src/driver/driver_allocation.rs` for `bedrock_opencode_trial_5pct` (mono#5283, mono#5325). The default-off trial requires the opencode ACP harness, records family arms and falls back to ordinary allocation when treatment cannot launch. `engine/feature-flags/src/route_trials.rs` permits one active trial in the Routing lane. Bedrock occupies that lane while enabled; sequence or retire it before enabling an Antigravity trial. General router assignment must preserve this existing enrollment and attribution.

A trial gives a new driver, model, tier or role a fixed share of eligible work and measures it against comparable work routed normally. It is declared and switched like an experiment flag. Kiro's already funded implementation, revisions and progression are normal routing; a trial is not a new entry gate for them. The first entry trial covers `agy-3p` on an account whose migrated switch is off, while dual allowance accounting remains mandatory.

**Declaration.** One file per trial in `engine/feature-flags/src/flags/`, beside the experiment flags. It exports a `TRIAL` constant that the build collects the way it collects `EXPERIMENT` today. A sketch, with field names for the implementer to settle:

```rust
pub const TRIAL: RouteTrialSpec = RouteTrialSpec {
    key: "route_trial_agy_3p_v1",
    candidate: TrialCandidate::Driver("agy-3p"),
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
- Cost is compared in budget share per accepted outcome over every driver that ran, and token figures follow rule 8 of section 10. A treatment launch that fails on the candidate and is retried elsewhere counts against the treatment arm.

**The share is compiled into the key.** Flags are booleans, and the experiments design already rejected a configurable share: changing a share changes the population, which calls for a new key. The owner's control is on or off. The cost is stated: at a 10% share, the existing 15-family comparability gate needs about 150 eligible families, and the 40-family guardrail read needs about 400, against a planning figure of 324 families a week across all work.

**Reusing the experiment framework.** A trial reuses keys (never reused; a new suffix when the basis changes), the bucketing function, the enrolment record, the readout in `boss cost experiment` and the Experiments tab, the guardrail and sample-ratio machinery, and lanes. It adds a `Routing` lane, a per-key share, a route effect, and automatic pause. One trial splits in the `Routing` lane at a time, by the existing lane rule. A unit test fails when a fit-table change touches a class with an active trial without a new trial key.

Assignment by a running counter, to force exact balance, was rejected: it depends on arrival order, cannot be recomputed from ids, and would not correct an imbalance that arises after assignment.

**Automatic pause.** A paused trial routes its treatment families normally. Families keep their arm. The pause is machine state (invariant I3): the trial's flag stays on and the app shows "on, paused" with the reason.

| Signal                                                                                                                                                     | Pause       | Resume                                                                    |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------- | ------------------------------------------------------------------------- |
| The candidate driver is draining or unavailable (section 6)                                                                                                | Immediate   | When the canary succeeds, or the mechanism that stopped the driver clears |
| The candidate's allowance is held                                                                                                                          | Immediate   | When the hold ends                                                        |
| A run of treatment launches end without usable output, longer than the calibrated run length                                                               | Immediate   | When the owner turns the flag off and on                                  |
| A guardrail is breached at the declared read (40 families for implementation; document completion, output validity and review revisions for document work) | At the read | When the owner turns the flag off and on                                  |

The first two would have covered Kiro's launcher failures without a person.

**Graduation.** A trial that passes its comparability gate with guardrails intact graduates by one pull request that adds its qualified classes to the fit table under a new policy digest, makes the driver's default on if appropriate, retires the key, and records the readout. Explicit owner-off settings are preserved; the owner can enable the graduated driver through its switch. A candidate needs a measured pacing allowance and the bounded unknown-reading behavior, not a legacy `applies_to_dispatch` bit. Kiro's plan budget meets this contract without asserting total-account exhaustion. A failed trial has its key retired and its readout recorded with the corrective qualification needed before another key can run.

**Antigravity graduation plan.** For a zero-share account, declare `route_trial_agy_3p_v1` at 10% of standard-reasoning implementation families at trivial, small and medium effort. Observe the already qualified Sonnet/Opus IDs, startup authorization, completion and both quota groups; never start it merely because native Claude is held. At the existing 15-family-per-arm comparability gate and 40-family guardrail read, require no unexplained model substitution, usable completion output, and merge-rate, first-CI and revision guardrails intact. Graduation enables normal standard-tier implementation, revisions and progression with both allowances still binding; progress-only completion is also verified in an isolated-engine run before that class is enabled. An account that already funds `agy-3p` retains normal standard-tier eligibility through migration without repeating entry qualification.

For the missing strong tier, qualify the existing Opus family through the same resolver and an isolated design plus investigation run, each verifying structured output, permission interception, observed model/effort and both quota deltas. Then declare a separate class-specific trial with that mapping available only to its candidate. Its comparable completed artifacts, output validity and review revisions replace merge-specific metrics for document work, with sample size, observation horizon and acceptance limits fixed in the declaration before enrolment. Document outcome capture and Document trial readout build these observations and their arm-level aggregation before the trial can enrol; Trial guardrails and automatic pause consumes that same aggregation. The family unit is the root design or investigation and its revisions, even when no PR exists. Completion and validity rates use all enrolled families whose declared observation horizon has elapsed; missing or invalid output is failure, while younger families remain pending. Report review revisions per enrolled mature family, separated by document class. A valid output meets the existing structured-output and artifact acceptance contract, not a model-judged quality score. Graduation publishes `design_investigation_model` and adds `agy-3p` to the first group for design, investigation and other investigation-tier work. GPT models require their own captured catalogue and harness qualification before a trial can name them. None of these gates waits for quota independence: the quiet-account study in section 4 can remove the extra constraint later, but a negative or inconclusive result keeps dual accounting and does not stop graduation.

**Trials of a fixed role.** The same mechanism is how a role whose driver is fixed in code gains an alternate driver. A trial whose eligibility is, say, the supervisor role and whose candidate is `codex` routes its share of supervisor launches there in normal conditions, so the combination is observed and measured before anything depends on it.

**Limits.** Launches on remote hosts run without a flags store at the baseline and are not enrolled. Kiro readouts include plan-credit movement, worker-hours and budget share from recorded credits; dollars appear only from a recorded valuation basis (section 4). A family whose first launch ran on a trial candidate counts in another experiment only if that experiment's accounting basis and driver scope admit the candidate's driver (section 10, rule 9). For a `token_only` experiment the loss is at most the trial's share and falls on both arms of the other experiment alike.

### 12. What the router replaces, and the migration

| Mechanism                                                                               | With the router on                                                                                                                                                                                       | Remains                                                                                              |
| --------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------- |
| Global traffic split                                                                    | Used once to seed unset driver switches from positive shares; afterwards not read for routed picks. Kiro at 30% is on, and an unfunded `agy-3p` remains off until enabled or graduated.                  | Stored unchanged as the fallback's current configuration. Settings labels it "fallback, not in use". |
| Model from effort level and reasoning (menus, resolver)                                 | Called by the router for each candidate; its source is stored.                                                                                                                                           | The menus stay the single place a tier maps to a model.                                              |
| Per-row `--driver` and `--model`, product defaults                                      | Highest precedence, as today. A pinned launch waits and holds nothing.                                                                                                                                   | Unchanged for the owner.                                                                             |
| Review pool choices                                                                     | Members move among the three review drivers under `router_reviews`. Roles whose driver is fixed in code are routed under `router_pool_roles` and keep their driver until a trial graduates an alternate. | The owner's review pair setting stays as the members' first group.                                   |
| Pool policy by slot (`pool_dispatch_policy_for_worker_id`)                              | Not applied to routed launches: the route is decided before a slot exists.                                                                                                                               | Used by the fallback path.                                                                           |
| Investigation routing (the Opus rule)                                                   | Unchanged tier rule in the menu, marked unmeasured.                                                                                                                                                      | Changes only through an experiment.                                                                  |
| `gpt-6.1-sol` selection on `codex`                                                      | The menu's choice; recorded as the model source.                                                                                                                                                         | Unchanged.                                                                                           |
| Quota holds                                                                             | The source of the `held` band.                                                                                                                                                                           | Unchanged mechanism. A notice no longer stops anything.                                              |
| Credential holds and CLI admission (mono#4359, mono#4483)                               | Read as inputs: a driver that either has stopped is not a candidate.                                                                                                                                     | Unchanged mechanisms, each with its own flag.                                                        |
| Pre-start failure alert                                                                 | Feeds the drain state machine.                                                                                                                                                                           | The alert remains.                                                                                   |
| Silent metered use (an account with extra usage keeps running past its included budget) | In enabled routed scopes, a used-up included budget without usable funded-credit coverage stops new automatic launches on that driver unless its `route_metered_<driver>` switch is on (invariant I5).   | Both paths preserve existing credit-aware admission; unbacked overage follows I5.                    |

**The owner's remaining controls.** The router flags; one on/off switch per driver; one metered-use switch per driver with a qualified metered signal; per-row and per-product pins; each trial's on/off; and the valuation basis recorded for each plan. There are no percentages, no dollar ceiling and no preference dial (see Non-goals). The provider's own spend limit bounds metered use.

**Order of migration.**

1. Shadow mode lands, on by default. Nothing changes. The Routing and Capacity tabs show what the router would do, and how often it differs from the legacy decision.
2. After at least seven days, calibration sets the parameters.
3. `router` lands, off. Before enabling, App Routing settings shows the proposed migrated switches from the current split, including Kiro at 30%, and identifies explicit overrides. The calibration replay is evidence in `router-calibration.md`, not a new interactive pre-enable replay. Commit the initialization of unset switches atomically at first enable and never re-copy the split on a later toggle or restart. Until first enable, shadow mode derives proposed unset switches from the current split without persisting them. On a fresh installation use the shipped split as the initial configuration. The owner turns routing on: work the split allocates is routed by capacity, and percentage shares stop controlling its distribution.
4. `router_pacing`, `router_drain`, `router_reviews` and `router_pool_roles` land, each off, and are turned on one at a time. The metered-use switches land with reset-aware admission, off.
5. Trials land beside step 4, since they need only step 3. The Antigravity entry and strong-tier qualification work follows the concrete graduation plan in section 11. Kiro's ordinary eligibility does not depend on trials.

Independently of these steps, the readout changes land as soon as they are built, because they change no launch: the token-verdict guard first, since it fixes a defect in readouts the owner uses today, then usage checkpoints, valuation bases and budget share, then the enrolment change for new experiment keys.

Turning a flag on is the owner's action, through `bossctl flags set` or the app. No breakdown entry performs it.

## Risks / open questions

Owner decisions:

- **Reuse landed pacing.** Short-window pacing now lives in `engine/driver-pacing`; Kiro and Bedrock also have adaptive caps. The old close-versus-merge decision for mono#4214 is no longer the baseline. Reuse these mechanisms and preserve their admission guarantees while calibrating the router's broader bands; avoid parallel estimators and duplicate enforcement.
- **Tiers under pressure.** When every candidate for a piece of new work is paced, the work waits at its tier. The alternative, running it a tier lower, is a fit change without measurement. The recommendation is to wait.
- **One reviewer when only one review driver can launch.** The recommendation is to proceed with one reviewer, because a full stop of reviews blocks all finishing work, and the reduced review is recorded and visible. The alternative is to wait for a second driver.
- **Which work is background.** Post-merge review, automation triage and progression are the proposal. The queue treats them like new work today.
- **Automatic metered use.** Each `route_metered_<driver>` switch ships off, so in enabled routed scopes once a driver's included budget is used up its finish work with no admissible alternative or funded-credit coverage waits for the reset. The recommendation is to keep the switches off until metered use is measured per run, and then to turn on `route_metered_claude` if those waits prove longer than the owner will accept. The alternative is to turn it on from the start, which keeps finishing work moving at metered prices with only the provider's own spend limit as a bound.

Risks:

- **Lateral equivalence is assumed.** Treating drivers as interchangeable at a tier is what the split already does for the work it allocates, and the router keeps that assumption without having measured it. It is not extended to roles whose driver is fixed in code, which gain an alternate only through a trial.
- **Roles whose driver is fixed in code stay on one driver for now.** The supervisor, post-merge reviewer, review guide and answer agent wait when their driver is held or draining. Reviews are covered by the single-reviewer shape. Post-merge review and answers simply stop until the driver returns or a trial graduates an alternate, and the Routing lane runs one trial at a time. Automation triage is allocated among ordinary drivers at the cheap tier, so it reroutes when one driver is held.
- **One tier changes without a trial.** Under `router_pool_roles`, an automation-produced task no longer gets the strong tier by winning an automation slot. How much work that is was not measured here; `boss execution list --created-via` can count it. The alternative is to keep the slot rule, which the router cannot honour because it decides before a slot is claimed.
- **The single-reviewer shape on `codex` or `agy` is a new combination.** Both parts run daily (member roles on those drivers; single-reviewer batches on `claude`). Their combination has not.
- **Three mechanisms can stop a driver.** Credential holds, CLI admission and the drain state overlap in purpose. The router reads the first two and owns the third, and a failure is attributed to one of them in that order, so a streak is never counted twice. If a later change makes the CLI admission check name more failures, the drain sees fewer, and K must be recalibrated.
- **Burn estimates are coarse.** Most readings are whole percents, sampled every 15 minutes, and one is not monotonic. Use outside Boss burns the same allowance and can inflate its estimate. Kiro's typed credit deltas improve precision but still require post-ramp calibration; its date-only reset uses the conservative bound in section 4. Unmeasured trial/add-on credits are not free capacity. The Antigravity dual constraint may underuse quota if the groups are independent; the quiet-account study measures that without blocking normal routing.
- **Enforcement waits on data.** At least seven days of shadow traffic must exist before calibration, and nothing is enforced before calibration. The owner keeps managing the split by hand until then.
- **One trial at a time.** The single `Routing` lane makes trials sequential. With about 324 families a week, two concurrent trials would also share one control population.
- **Arms interfere through shared quota.** A treatment that saves or spends more quota shifts routing for later families in both arms. The per-driver strata make the effect visible and do not remove it.
- **An oversubscribed fleet still stalls.** If finishing work alone exceeds every candidate's capacity before reset, routing cannot help. The router says so in advance; the remedies are a measured tier change or more capacity.
- **Record volume.** About 5,000 executions a week produce at least that many decisions. Change-only recording for repeated waits and the 30-day clearing of snapshots bound it.
- **Unrouted model use.** The background coordinator session and utility-model calls stay outside the router and depend on one provider each. That exclusion is intentional (Non-goals): this design does not give those calls a capacity-aware resolution seam.
- **Published capability figures are not evidence about this repository's work.** The DeepSWE v1.1 near-parity claim for `gpt-6.1-sol` (OpenAI, 2026-09-29) and the review cost-per-task figures from Bigger Isn't Always Better (2026) cited in section 3 are hypotheses to test through trials.
- **Window sizes are estimates, and model weighting is a hypothesis.** `per_point` rests on whole-percent readings, apportioned heaviness until checkpoints exist, and a median correction for use outside Boss. Whether a plan counts models in proportion to their list prices is untested. Both arms share effective fits, but a model-mix or driver-mix change can still bias the comparison; report uncertainty.
- **Valuation bases go stale.** A plan price is an owner record. A plan change that is not recorded misprices every dollar figure after it, though budget shares stay right. Readouts name the basis they used.
- **Metered use on Claude is not yet observable per run.** Until the instrumentation lands, metered use is inferred from a 100% reading. A worker running when the budget runs out can draw metered use before the router sees it, bounded by the running count.
- **Turning routing on changes spend behaviour.** With metered switches off and no usable funded-credit coverage, new automatic launches in enabled routed scopes cannot enter exhausted included budgets, so single-driver finish work waits for resets that it does not wait for today. That is intended (invariant I5) and visible as `route_wait`.
- **The token verdict will often be withheld while Kiro's share is high.** Under rule 8 of section 10, an experiment whose arms' token exclusions differ by more than 5 points loses its token delta. Budget-share cost verdicts can also be withheld: historical token incompleteness exceeds the 5% coverage gate, pending/unassigned spend can block a comparison, and missing valuation bases prevent a pooled verdict. Complete Claude and Grok token capture and record every contributing driver's basis before expecting a usable pooled decision.
- **Running experiments keep the old enrolment.** All-driver keys registered before the change still leave Kiro-first families out; enrolling them requires a new key.

## Proposed implementation task breakdown

Breakdown size: 42 entries (42 in-scope, 0 deferred) — one entry per seam: the pure policy crate in two steps, decision storage, the engine adapter, shadow recording, the protocol verbs and each consumer of them, calibration in two steps, one enforcing flag per scope, reset-aware admission with the metered-use switches, the experiment readout with its token-verdict guard, budget share from instrumentation through enrolment, and trials from declaration to the first declared trial.

**Implementation-row inventory (2026-12-22).** The 42 design entries below are not 42 implementation rows: the project has 24 directly matching rows plus one combined Antigravity row (25 total). “Materialised” means a project row exists, not that it has landed. The mappings come from the project row names and descriptions; additional Kiro operational fixes and review/CI revisions are not counted as breakdown rows. Budget-share overlaps are reuse notes, not claims that the whole proposed capability shipped.

| Breakdown entry                                                  | Row status                                                                  | Landed overlap or remaining distinction                                          |
| ---------------------------------------------------------------- | --------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| Router crate with work classes and candidates                    | materialised                                                                | Landed mono#4869; Bedrock enumeration gap remains.                               |
| Router capacity model and bands                                  | materialised                                                                | Open mono#4908; not current-main behavior.                                       |
| Route decision storage                                           | materialised                                                                | Landed mono#4868.                                                                |
| Typed Kiro credit retention                                      | folded into Fleet snapshot from engine state                                | Typed wire amounts/latest plan report exist; history retention remains.          |
| Fleet snapshot from engine state                                 | materialised                                                                | Concurrency projection exists; full snapshot remains planned.                    |
| Declared experiment route effects                                | not yet materialised                                                        | —                                                                                |
| Shadow routing for every launch                                  | materialised                                                                | —                                                                                |
| Protocol and engine verbs for routing                            | materialised                                                                | —                                                                                |
| CLI route commands                                               | materialised                                                                | —                                                                                |
| App Routing tab and work-item route section                      | materialised                                                                | —                                                                                |
| App Capacity tab                                                 | materialised                                                                | —                                                                                |
| Per-driver routing switches                                      | materialised                                                                | —                                                                                |
| Calibration fixtures and replay harness                          | materialised                                                                | —                                                                                |
| Calibrated pacing and health parameters                          | materialised                                                                | —                                                                                |
| Router flag with fallback and route wait                         | materialised                                                                | —                                                                                |
| Launch from the stored route                                     | materialised                                                                | —                                                                                |
| Pacing bands                                                     | materialised                                                                | —                                                                                |
| Reset-aware admission and metered-use switches                   | not yet materialised                                                        | —                                                                                |
| Automatic drain and canary recovery                              | materialised                                                                | —                                                                                |
| Routed pre-merge review members                                  | materialised                                                                | —                                                                                |
| Routed fixed roles                                               | materialised                                                                | —                                                                                |
| App Routing settings                                             | materialised                                                                | —                                                                                |
| Token verdict guard and run-driver strata in experiment outcomes | not yet materialised                                                        | —                                                                                |
| Balance checks in the experiment readout                         | materialised                                                                | Landed mono#4879.                                                                |
| Complete Claude and Grok token capture                           | not yet materialised                                                        | —                                                                                |
| Usage checkpoint storage and sampler                             | not yet materialised                                                        | Overlaps landed quota token captures; reconcile before adding storage.           |
| Run budget signals and skipped quota labels                      | not yet materialised                                                        | Credit-aware dispatch exists; per-run funding attribution is distinct.           |
| Budget-share crate                                               | not yet materialised                                                        | Overlaps quota-calibration; extend its estimator rather than duplicate it.       |
| Valuation bases                                                  | not yet materialised                                                        | —                                                                                |
| Durable per-run budget accounting and adapter                    | not yet materialised                                                        | Existing quota-share is read-time attribution, not this durable ledger.          |
| Budget-share outcome aggregation and verdict gates               | not yet materialised                                                        | Overlaps cost-report/outcomes/quota_share.rs; pooled valuation remains distinct. |
| Budget-share CLI and app rendering                               | not yet materialised                                                        | Quota-share CLI/app surfaces already exist; reuse them.                          |
| Experiment enrolment by accounting basis                         | not yet materialised                                                        | —                                                                                |
| Trial declarations                                               | materialised                                                                | Landed mono#4867.                                                                |
| Trial assignment and routing                                     | materialised                                                                | Reuse legacy Bedrock assignment and stamping.                                    |
| Trial readout                                                    | materialised                                                                | —                                                                                |
| Document outcome capture                                         | not yet materialised                                                        | —                                                                                |
| Document trial readout                                           | not yet materialised                                                        | —                                                                                |
| Trial guardrails and automatic pause                             | materialised                                                                | —                                                                                |
| Antigravity implementation entry trial                           | folded into Antigravity Claude (agy-3p) entry and strong-tier qualification | —                                                                                |
| Antigravity strong-tier qualification                            | folded into Antigravity Claude (agy-3p) entry and strong-tier qualification | —                                                                                |
| Antigravity strong-tier trial declaration                        | folded into Antigravity Claude (agy-3p) entry and strong-tier qualification | —                                                                                |

Estimates include tests and build plumbing and stay within 25 files and 1,500 changed lines per entry, under the repository's current 45-file limit. These remain planning estimates, not measured implementation footprints.

Order and parallelism:

- Independent starting entries: the router crate, route decision storage, typed Kiro credit retention, document outcome capture, balance checks in the experiment readout, and trial declarations.
- Storage adapter chain (the `router-fleet` snapshot, `route_enforce.rs` and `worker_spawn.rs`): typed Kiro credit retention, fleet snapshot, declared experiment route effects, shadow routing, per-driver switches, the router flag, launch from the stored route, pacing bands, drain, review members, fixed roles. These land in that order.
- The token-verdict guard, complete token capture, run budget signals, budget-share crate and valuation bases can also start independently; usable checkpoints follow complete token capture. Reset-aware admission follows pacing bands and the Capacity tab and shares `route_enforce.rs` with drain.
- Trial assignment needs only the stored route and the trial declarations, so it runs beside pacing and drain and the Antigravity trial does not wait for review routing. It shares `route_enforce.rs` with that chain, where it adds a branch ahead of the weighted pick and leaves admission alone.
- App chain (shared `TokenUsageWindow.swift` and `TokenUsageWindowStore.swift`): the Routing tab, then the Capacity tab.
- Readout chain (shared `outcomes.rs` and the experiment views): token-verdict guard, balance checks, durable per-run accounting, outcome gates, CLI/app rendering, enrolment by accounting basis, trial readout, document trial readout, trial guardrails. Document outcome capture also precedes document trial readout. Antigravity strong-tier qualification and its trial declaration are separate entries; the declaration requires successful qualification evidence.
- The two calibration entries precede every enforcing entry. They need at least seven days of shadow decisions, so shadow routing should land early, and usage checkpoints before fixtures are frozen.
- Turning a flag on and recording a valuation basis are the owner's actions and are not entries.

### Router crate with work classes and candidates

The pure policy crate `tools/boss/engine/router/` has landed (mono#4869); retain its contract and add the missing Bedrock coverage described above. It holds the request, fleet and policy types, the derivation of work class and band (section 2), candidate enumeration over the existing resolver and capability rules (section 3), the first fit table, and the route decision type with a verdict for every candidate (section 7). In this entry every candidate that is not held is admissible and all weights are equal. The concurrency projection adapter already consumes its types; general dispatch enforcement remains planned.

Major deliverables:

1. The crate builds with minimal visibility and one-way edges to the `effort`, `driver` and `protocol` crates, and has no storage, clock or network access.
2. `route()` returns a route or a wait and never an error; the same inputs always give the same decision, and the decision serialises to the stored shape.
3. A typed declared-overlay input and pure application before model/effort resolution preserve treatment and control semantics and record key, arm and effective route effect in `overlays`; non-route experiments never affect candidates. Same-driver parity and refusal tests follow section 3 across all seven drivers, including Kiro Ergo's absent effort, native Gemini work-type overrides and `agy-3p` Claude effort ceilings. Kiro, `agy` and `agy-3p` are enumerated for every capable, qualified class; tests distinguish missing capability from pending tier or role qualification. Later graduated mappings carry their own behavioral assertions.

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

Add the capacity half of the policy (section 4): allowances and their windows, including Kiro's monthly plan credits and the two binding Antigravity allowances; burn, sustainable workers, reserves, bands, bounded unknown-reading admission and capacity weights with the defined zero-total fallback. Separate pacing budgets from hard provider holds, and an included budget from metered use: a used-up included budget is a budget stop unless the policy input says metered use is on for that driver, in which case the `metered` band admits only finish work with no included-budget candidate. The switches that set that input land later; until then it reads as off. Existing funded-credit capacity remains admissible under its current flags; the metered input cannot revoke that coverage. All parameters sit in one policy struct with a version digest; starting hypotheses remain uncalibrated.

Major deliverables:

1. Behavioral tests cover Kiro credit headroom, plan exhaustion without a fabricated hold, date-only reset bounds, unmeasured extra credits, stale projection and bounded missing-reading admission; `agy-3p` requires both pools and never double-counts a worker within one pool. A third-party hold leaves native Gemini available. A sustainable figure below one and zero-total weights retain the defined admission and pick behavior. A used-up included budget without usable funded-credit coverage and with metered use off admits nothing, with or without pacing; with it on, only finish work without an included-budget candidate is admitted, and deferrable work never is.
2. A burn estimator that tolerates whole-percent steps and downward readings, uses typed Kiro credit deltas without crossing billing periods, and conservatively charges auxiliary Gemini usage until measured. Missing/reset-sentinel windows never imply unlimited capacity. Pure ledger transitions consume a supplied prior state and return the next state; unchanged or failed probes cannot renew admission. Persistence and restart coverage belong to Router flag with fallback and route wait, not this storage-free crate.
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

### Typed Kiro credit retention

The Kiro parser and quota wire already retain numeric `used_amount` / `limit_amount`, and quota calibration keeps the latest plan report. Extend per-reading quota history to retain those amounts and the date-only reset; do not duplicate parser or wire work. Reuse the existing probe/cache/sampler. This entry supplies data to the fleet adapter without changing dispatch policy.

Major deliverables:

1. Optional typed amounts and reset date in the parser and quota wire, with parser and wire compatibility tests for missing values and old payloads. Never invent bonus balances.
2. An independent UTC-id history migration, schema bootstrap and upgrade coverage, and history round-trip tests preserving numeric amounts, missing values and billing-period boundaries.
3. Existing sampler/cache consumers retain the fields end to end; old history remains explicitly unknown rather than being parsed back from labels.

Likely changed files:

- `tools/boss/engine/driver-quota/src/kiro.rs`
- `tools/boss/protocol/src/types/driver_quota.rs`
- `tools/boss/engine/work-db/src/driver/driver_quota_history.rs`
- `tools/boss/engine/work-db/src/driver/driver_quota_history_tests.rs` (new)
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_baseline.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- Quota wire consumers, sampler and migration upgrade tests (~8 files)

Estimated size: ~17 files / ~1,200 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Fleet snapshot from engine state

Extend the existing `router-fleet` adapter to build the router's fleet snapshot from existing probes and stored state (section 4): quota windows, retained typed Kiro credit amounts and date-only reset, freshness, effective credit-aware quota/credential/CLI holds, Kiro and Bedrock concurrency caps, running launches, demand and burn history. The adapter itself makes no provider probe. Map `agy-3p` to both its own and native Gemini allowances. Preserve funded-credit coverage separately from plan exhaustion. Mark each allowance’s included budget used up when its cost window or a dispatch-governing window reads 100% or Kiro’s plan reaches its total, labelling Claude’s state inferred until the run budget signal exists. Nothing outside tests calls the adapter until shadow routing lands.

Major deliverables:

1. A snapshot builder reads inside one transaction, retains Kiro plan amounts/date and distinguishes a display-only legacy reading used for router pacing from a hard hold. Both Antigravity pools and their shared consumers are explicit.
2. Seeded snapshot tests cover stale/missing/unchanged samples, unknown reset sentinels, shared worker-hours, inherited Gemini holds and third-party-only holds. Preserve credential and CLI refusals.
3. Extend the existing `router-fleet` adapter, which depends on `work-db` and `router`. Keep router visibility limited to that adapter; do not make work-db depend on router.

Likely changed files:

- `tools/boss/engine/router-fleet/src/lib.rs` and snapshot modules
- `tools/boss/engine/router-fleet/tests/projection.rs` and snapshot tests
- `tools/boss/engine/work-db/src/driver/driver_exhaustion.rs`
- `tools/boss/engine/work-db/src/driver/driver_credentials.rs`
- `tools/boss/engine/work-db/src/driver/driver_cli_admission.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/router-fleet/BUILD.bazel`
- `tools/boss/engine/router-fleet/Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/router/BUILD.bazel` (visibility)

Estimated size: ~11 files / ~1,100 changed lines

Effort hint: medium

Dependencies: Router capacity model and bands; Typed Kiro credit retention

Scope: in-scope

### Declared experiment route effects

Move route-effect preparation ahead of admission for `investigation_routing` and `ci_fix_standard_tier_v2`, retaining their keys and existing eligibility. Reuse the existing experiment bucketing and resolver; extract shared preparation from the runner into a lower-level helper callable by admission and legacy spawn, with no work-db dependency on execution-runner.

Major deliverables:

1. Declare each experiment's route effect beside its experiment spec. Compute buckets before routing from family root id and key. For existing families preserve first-launch-driver eligibility; for a new family compute buckets independently, then apply driver applicability per candidate using the existing eligibility rules. Persist the final eligible assignments with admission and reuse them across retries and spawn.
2. Pass declared effects into the router request and store both control and treatment in `overlays`, including the effective model/tier rule. Preserve flags, lanes, owner overrides and retired-key behavior; unrelated arms are not routing inputs.
3. Tests cover each declared experiment in both arms, flag-off behavior, first-driver eligibility, retries and admission-to-spawn consistency. Shadow preparation must not enrol families or change the legacy launch.

Likely changed files:

- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/feature-flags/src/flags/investigation_routing.rs`
- `tools/boss/engine/feature-flags/src/flags/ci_fix_standard_tier.rs`
- `tools/boss/engine/work-db/src/route_overlays.rs` (new)
- `tools/boss/engine/work-db/src/route_overlays_tests.rs` (new)
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/router/src/lib.rs`
- `tools/boss/engine/router/tests/overlays.rs` (new)
- Shared experiment preparation helper and build wiring (~4 files)

Estimated size: ~15 files / ~1,200 changed lines

Effort hint: large

Dependencies: Router crate with work classes and candidates; Route decision storage

Scope: in-scope

### Shadow routing for every launch

Add the `router_shadow` flag, on by default as a kill switch. While it is on, each of the two decision points (insert and launch admission) also calls the router and stores the result with mode `shadow` beside the legacy decision, including the legacy driver and reasons for comparison (trial, Kiro/Bedrock concurrency overflow, zero-share capability fallback and host-capability skips). When the worker starts or fails before its brief, that outcome is written to the decision. No launch changes. This entry also adds the single router-flags snapshot that the engine app pushes into storage, matched by name prefix so later router flags need no new plumbing, and calls snapshot clearing from the existing quota-history pruning pass.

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
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/dispatch.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/pre_start_streak.rs`
- `tools/boss/docs/router.md` (new)
- `tools/boss/docs/operational-docs.md`

Estimated size: ~14 files / ~1,300 changed lines

Effort hint: medium

Dependencies: Route decision storage; Fleet snapshot from engine state; Declared experiment route effects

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
- `tools/boss/engine/rpc-session-queue/src/frontend_event_kind.rs`
- `tools/boss/engine/app/src/app/background_confinement.rs`
- `tools/boss/engine/work-db/src/route_decisions.rs`
- `tools/boss/engine/router-fleet/src/snapshot.rs`

Estimated size: ~21 files / ~1,450 changed lines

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

Add seven boolean flags named `route_driver_<driver>` (section 8), initialized once from the current traffic split for unset switches, preserving explicit settings. A positive Kiro share becomes on; zero-share `agy-3p` stays off until enabled or graduated through section 11. A switched-off driver is never automatically routed; a pin or trial still reaches it subject to capabilities and allowances. The switches reach the adapter through the router-flags snapshot and appear in router state. Until enforcement lands they affect shadow decisions only; unset switches are derived without persistence until first enable, so later traffic-split edits during calibration remain visible.

Major deliverables:

1. Six flags and a pure proposed-switch derivation, with tests for Kiro at 30%, zero-share `agy-3p`, an explicitly off switch despite a positive share, fresh installations and restarts. First-enable persistence belongs to Router flag with fallback and route wait. No periodic health or quota update writes a switch.
2. Candidate enumeration honours the switch, and a switched-off candidate is recorded as rejected with that reason.
3. The router doc describes the switch as the owner's off control for a driver.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/route_driver_*.rs` (~7 new files)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/router-fleet/src/snapshot.rs`
- `tools/boss/engine/router-fleet/tests/snapshot.rs`
- `tools/boss/engine/work-db/src/route_flags.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/docs/router.md`

Estimated size: ~14 files / ~650 changed lines

Effort hint: small

Dependencies: Shadow routing for every launch

Scope: in-scope

### Calibration fixtures and replay harness

Freeze at least seven days of recorded traffic as fixtures beside the router crate and add the harness that replays them through the router (section 9). The entry begins by checking, with `boss route decisions`, that shadow decisions span at least seven days and one reset of each dispatch-governing weekly window. If they do not, it stops and reports the first date on which they will. The fixtures are compact aggregates extracted with `boss route decisions --json`, `boss cost quota --json` and `boss execution list --json`, never from the database. They hold arrivals by hour, class and band; quota readings per window with their reset times; running workers per driver per interval; per-interval run heaviness from the usage checkpoints (`boss cost rows --json`); sequences of launch outcomes per driver; and ready-wait by class.

Major deliverables:

1. Fixture files, with the commands and date range that produced them recorded in `tools/boss/docs/router-calibration.md`.
2. A replay harness, run by `bazel test`, reports burn, demand, failures and waits, with post-ramp Kiro traffic, typed credit deltas and both Antigravity allowances. Include missing/stale credits, billing-boundary uncertainty and inherited `agy` pressure. Seven days can calibrate initial monthly burn; it cannot validate a monthly reset. Keep the conservative date bound until an observed reset is recorded. It also reports, at the starting hypotheses, the window-size fit and its error, the projected against actual unused share at each recorded reset, and the waits the reset holds would have added.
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

Dependencies: CLI route commands; Usage checkpoint storage and sampler; Run budget signals and skipped quota labels

Scope: in-scope

### Calibrated pacing and health parameters

Choose every parameter in the table of section 9 from the frozen fixtures, and record each value with the measurement behind it and the margin applied. This study chooses the parameters; it does not validate an earlier choice. The replay test then asserts the invariants of section 8 on the frozen traffic at the chosen values.

Major deliverables:

1. Parameter values in the policy under a new digest, each traced in `router-calibration.md` to a measurement and a stated margin.
2. Replay assertions at the chosen values: no dispatch-governing window is exhausted before its reset, no finish class waits while a candidate has room, no deferrable launch draws metered use, and the reset holds keep every finish class within its wait-age alert.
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

The first entry that changes a launch. Add the `router` flag, off by default and read live. With it on, work the traffic split allocates today (implementation, revisions, designs, investigations, progression) takes its driver from the router at insert and at launch admission. At this stage a known allowance that is not held admits all bands, while unknown-reading admission remains bounded and the pick is weighted toward drivers with more room, with remaining-spendable then uniform fallback when every free-capacity weight is zero (section 4). With the flag off, the legacy path decides exactly as before. A router fault uses the legacy decision for that launch and records basis `fallback`. A used-up included budget is a budget stop from this entry on, because no metered switch exists yet (invariant I5), and a fault fallback is checked against it. A wait the router originates is stored as the new dispatch wait reason `route_wait`; a wait whose whole cause is a quota hold or a refused CLI keeps its existing reason. Either claims no slot or workspace, raises no attention item and charges no retry budget. A resumed execution keeps its driver.

Major deliverables:

1. The flag and fallback, with tests using a current split containing Kiro at 30%: off equals legacy decisions; on retains Kiro and qualified `agy-3p` in the first group without promising the old percentages; toggles apply without restart. With pacing off and known non-held allowances, all-zero free-capacity weights use remaining spendable then uniform, never basis `fallback`. Missing readings use the bounded admission ledger and cannot escape it through fault fallback. A driver whose included budget is used up and has no usable funded-credit coverage gets no automatic launch, including through fault fallback, while an owner pin still does and is recorded.
2. `route_wait` in the engine, the merge popover text, the work card ("waiting for a driver with capacity", with the next eligible time) and the wait-reasons doc.
3. Persist unknown-reading admissions under an engine-owned `metadata` key `router_unknown_admissions_v1`, indexed by allowance and accounting interval, atomically with launch admission. Shared consumers spend the same allowance; retries are idempotent and restart, failed probes and unchanged unaccounted samples cannot replenish it. Tests reopen the database after consuming an admission and prove no second launch escapes through retry or fault fallback.
4. First enable atomically commits unset switches derived from the current split, preserves explicit settings and records a one-time migration marker with enforcement activation. Route flag reads must not observe enforcement before this commit; failure leaves routing off. Tests cover a concurrent split edit, interrupted enable, later toggles and restart without recopying. Proposed values remain non-persistent before first enable.
5. Tests for invariants I1 and I4: nothing is claimed without a route, and no caller surfaces a wait as an error.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation/dispatch.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs` (new)
- `tools/boss/engine/work-db/src/route_enforce_tests.rs` (new)
- `tools/boss/engine/work-db/src/route_flags.rs`
- `tools/boss/engine/work-db/src/route_admissions.rs` (new)
- `tools/boss/engine/work-db/src/route_admissions_tests.rs` (new)
- `tools/boss/engine/work-db/src/route_shadow.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/work-db/src/execution/executions_runs.rs`
- `tools/boss/engine/storage-values/src/dispatch_wait.rs`
- `tools/boss/engine/work-db/src/merge/merge_popover.rs`
- `tools/boss/engine/work-db/src/merge/merge_popover_tests.rs`
- `tools/boss/engine/work-db/src/driver/cli_admission_wait_tests.rs`
- `tools/boss/app-macos/Sources/WorkCardStatus.swift`
- `tools/boss/app-macos/Tests/BossTests/WorkCardStatusTests.swift`
- `tools/boss/docs/dispatch-wait-reasons.md`
- `tools/boss/docs/router.md`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~22 files / ~1,500 changed lines

Effort hint: large

Dependencies: Per-driver routing switches; Calibrated pacing and health parameters

Scope: in-scope

### Launch from the stored route

Make the stored route the single source for what a routed launch runs on. The spawn path takes model and provider effort from the enforced route decision instead of resolving them again, and remote-host selection runs after the route, for the routed driver (finding 13). With `router` off nothing changes.

Major deliverables:

1. Spawn uses the routed model, provider effort and recorded experiment arms without redrawing or reapplying effects. For each of `investigation_routing` and `ci_fix_standard_tier_v2`, launch tests in both control and treatment compare model and effort with routing on versus off for the same driver; the launched values must also equal the stored decision. Exercise `router_pool_roles` for post-merge parity when that scope lands.
2. Remote-host selection uses the routed driver for a routed launch.
3. Flag-off tests show the spawn configuration and host choice are unchanged from the baseline.

Likely changed files:

- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/traffic_split_tests.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs`
- `tools/boss/engine/work-db/src/route_enforce_tests.rs`
- `tools/boss/engine/work-db/src/route_decisions.rs`

Estimated size: ~10 files / ~1,000 changed lines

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
- `tools/boss/engine/router-fleet/src/snapshot.rs`
- `tools/boss/engine/router-fleet/tests/snapshot.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/engine/router/tests/calibration.rs`
- `tools/boss/docs/router.md`

Estimated size: ~12 files / ~1,100 changed lines

Effort hint: medium

Dependencies: Launch from the stored route

Scope: in-scope

### Reset-aware admission and metered-use switches

Add the reset rules of section 4 and the owner's metered-use switches. In the router crate: the projected unused share at each pacing window's reset; pull-forward admission of queued background work when every window of an allowance would otherwise leave capacity unused, under `router_pacing`; and holds for a near reset per band, which apply whenever routing is on and wait with the reset as the next eligible time. Add `route_metered_claude` and `route_metered_kiro`, off by default and read through the router-flags snapshot. Preserve already-funded Claude/Codex/Antigravity credit capacity under the existing credit-aware flags; these new switches must not reintroduce a plan-only hold. With one on, the `metered` band admits finish work that has no included-budget candidate once the finish hold has passed, with basis `metered`. Router state, `boss route state` and the Capacity tab show each included budget's state, the switch and the projected unused share.

Major deliverables:

1. Pure policy tests: pull-forward needs every window, so a five-hour window about to reset pulls nothing while the weekly window is short; a hold ends at the reset or when a fresh Kiro report shows the new period; deferrable work never takes the `metered` band; rows marked critical have no hold; Kiro's date bound governs pacing, projection and holds alike.
2. Enforcement behind the flags, with flag-off tests equal to the prior behaviour, a test that a driver with a used-up budget and its switch off admits only owner pins, and the `route_wait` detail naming the driver and reset time on the work card and in the wait-reasons doc.
3. Router state and Capacity tab rendering, with formatter tests and a screenshot captured with the isolated capture recipe and registered as evidence.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/route_metered_claude.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/route_metered_kiro.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/router/src/reset.rs` (new)
- `tools/boss/engine/router/src/lib.rs`
- `tools/boss/engine/router/src/policy.rs`
- `tools/boss/engine/router/tests/reset.rs` (new)
- `tools/boss/engine/work-db/src/route_flags.rs`
- `tools/boss/engine/router-fleet/src/snapshot.rs`
- `tools/boss/engine/router-fleet/tests/snapshot.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs`
- `tools/boss/engine/work-db/src/route_enforce_tests.rs`
- `tools/boss/protocol/src/types/route.rs`
- `tools/boss/cli/src/route_format.rs`
- `tools/boss/app-macos/Sources/RouteModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageCapacityView.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageCapacityTests.swift`
- `tools/boss/docs/dispatch-wait-reasons.md`
- `tools/boss/docs/router.md`

Estimated size: ~21 files / ~1,450 changed lines

Effort hint: large

Dependencies: Pacing bands; App Capacity tab; Usage checkpoint storage and sampler; Run budget signals and skipped quota labels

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
- `tools/boss/engine/router-fleet/src/snapshot.rs`
- `tools/boss/engine/work-db/src/route_enforce.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/pre_start_streak.rs`
- `tools/boss/engine/execution-contracts/src/pre_start_streak.rs`
- `tools/boss/engine/dispatch/src/coordinator/run.rs`
- `tools/boss/protocol/src/health_wire.rs`
- `tools/boss/engine/app/src/app/conditions.rs`
- `tools/boss/app-macos/Sources/Models+Engine.swift`
- `tools/boss/docs/router.md`

Estimated size: ~21 files / ~1,450 changed lines

Effort hint: large

Dependencies: Pacing bands

Scope: in-scope

### Routed pre-merge review members

Add the `router_reviews` and `router_single_reviewer` flags (section 5). With `router_reviews` on, members of multi-reviewer batches are routed among the three review-eligible drivers, with the owner's review pair as the first group, and a batch reserves review-pool capacity only after its launches have routes. When the supervisor's driver is held or draining, or only one review driver can launch, the batch takes the existing single-reviewer shape on a review driver that can launch. With `router_single_reviewer` off the additional reduced shape waits and holds nothing; existing solo/current-pair fallback remains part of baseline parity. Routine solo rounds remain `review_solo` at Light tier; preserve landed light-review and current-pair fallback behavior, recording moves and reduced shapes. A review route never reads the driver that authored the change.

Major deliverables:

1. Member routing and reserve-after-route behind `router_reviews`, with a test that reproduces the 2026-12-04 conditions (a quota notice and then a hold on `claude`) and shows that reviews continue and no batch holds capacity it cannot use.
2. The single-reviewer shape on each of the three review drivers, with verdict-application tests, and the wait path with `router_single_reviewer` off.
3. Flag-off tests equal to the baseline review dispatch. With all drivers available, routine solo rounds remain on Claude regardless of capacity weights; held-Claude tests cover the degraded route and, with `router_single_reviewer` off, the wait with no reservation.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router_reviews.rs` (new)
- `tools/boss/engine/feature-flags/src/flags/router_single_reviewer.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/work-db/src/review/review_batches.rs`
- `tools/boss/engine/work-db/src/review/review_batch_solo.rs`
- `tools/boss/engine/work-db/src/review/review_drivers.rs`
- `tools/boss/engine/work-db/src/review/review_batch_quota.rs`
- `tools/boss/engine/work-db/src/review/review_quota_policy.rs`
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

Add the `router_pool_roles` flag, off by default. With it on, the roles whose driver is fixed in code (supervisor, post-merge reviewer, review guide, answer agent) are routed. Each keeps its driver and tier as its only candidate, obeys its band, waits as `route_wait` holding nothing, and becomes a class a trial can name. Automation triage is already allocated among ordinary drivers in live dispatch; this flag still covers the remaining pinned roles. Automation-produced tasks are routed by their class and no longer take driver and tier from the slot they win (finding 6). The pull request states that tier change and how many launches it would have affected in the previous seven days, counted with `boss execution list --created-via`.

Major deliverables:

1. The five roles routed behind the flag, with parity tests on driver, model and effort (including permanent Sonnet routing for Claude post-merge members) and band tests: background roles wait while their driver is paced, and finish roles run until it is held or draining.
2. Slot-independent routing of automation-produced tasks, with the measured count in the pull request.
3. Router state lists these roles as depending on one driver, and flag-off tests equal the baseline.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/router_pool_roles.rs` (new)
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/engine/storage-values/src/pool_policy.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/work-db/src/review/review_batches.rs`
- `tools/boss/engine/work-db/src/review_guide/review_guide_jobs.rs`
- `tools/boss/engine/work-db/src/automations.rs`
- `tools/boss/engine/work-db/src/driver/driver_allocation.rs`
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

1. The Routing section with per-driver toggles and scope flags. Before first enable, show proposed migrated switches derived from the current split and mark explicit overrides; refresh when the split changes. View-model tests cover Kiro at 30%, zero shares, explicit overrides and the transition to committed values.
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

### Token verdict guard and run-driver strata in experiment outcomes

Fix the readout defect of finding 19 without waiting for budget share (section 10, rules 5 and 8). For every token figure, the experiment readout computes each arm's excluded share, split by cause, and withholds the treatment-minus-control token delta when the two arms' shares differ by more than 5 percentage points, with a reason that names the counts. Add the second per-driver view: each arm's runs, credits and token coverage by the driver that ran each run and by stage, and the share of each arm's families with any run on each driver, flagged at 0.01 and never withheld. First-driver strata and the cost gate are unchanged. It applies to every experiment key and does not depend on the router.

Major deliverables:

1. The guard on whole-family, per-stage, per-driver-stratum and affected-stage per-run token deltas, with tests that use the recorded `revision_gate_bar` counts (11 of 62 against 4 of 63 withholds; shares within 5 points emit the delta with both shares printed) and a test that a credit-billed run never counts as zero tokens.
2. The run-driver view in the outcomes report, the protocol, `boss cost experiment` and the Experiments tab, with formatter tests.
3. The token experiments doc explains the guard, the two per-driver views, and where Kiro credits appear.

Likely changed files:

- `tools/boss/engine/cost-report/src/outcomes/token_gate.rs` (new)
- `tools/boss/engine/cost-report/src/outcomes/run_drivers.rs` (new)
- `tools/boss/engine/cost-report/src/outcomes.rs` (wiring only; the file is near the size limit)
- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/cli/src/cost_experiment_health.rs`
- `tools/boss/cli/src/cost_experiment_format.rs`
- `tools/boss/cli/src/cost_experiment_tests.rs`
- `tools/boss/app-macos/Sources/TokenUsageExperimentComparison.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageExperimentTests.swift`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~12 files / ~1,000 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Balance checks in the experiment readout

Add standing balance checks to the experiment readout (section 10): for each experiment, arm by first-launch driver and arm by product, with a warning below 0.01, and per-driver stratified deltas beside the pooled delta. They appear in `boss cost experiment` and in the Experiments tab of the Token Usage window. The view by the driver that ran each run belongs to the token-verdict guard entry. This entry does not depend on the router.

Major deliverables:

1. The balance statistics and strata in the outcomes report, with tests that include the recorded `ci_as_build` split by first driver (26 against 57).
2. CLI and app rendering, with formatter tests.
3. The token experiments doc explains the checks and what a warning means.

Likely changed files:

- `tools/boss/engine/cost-report/src/outcomes/balance.rs` (new)
- `tools/boss/engine/cost-report/src/outcomes.rs` (wiring only; the file is near the size limit)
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

### Complete Claude and Grok token capture

Resolve finding 4 before relying on percentage-window cost fits. Reuse the existing transcript/hook cost pipeline; capture complete input, output, cache-read and cache-write classes for Claude and Grok completions, failures and retries, retaining unknown rather than zero when absent. Establish the available channels with isolated-engine fixtures and report before/after coverage by driver. Missing provider data remains an explicit limitation that withholds the cost verdict.

Major deliverables:

1. Captured transcript/hook fixtures exercise successful, interrupted and retried runs through the production cost reader.
2. Coverage reports distinguish absent classes from measured zero and show whether the 5% family gate can pass.

Likely changed files:

- `tools/boss/engine/core/src/run_cost.rs` and cost-reader modules/tests (~8 files)
- Driver stream parsers and fixtures (~5 files)
- `tools/boss/docs/run-token-usage.md`

Estimated size: ~14 files / ~1,200 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Usage checkpoint storage and sampler

At each 15-minute quota sample, reuse the existing sampler to store running runs' cumulative token classes and Kiro main credits, with unknown values preserved. Checkpoints support interval attribution and do not change routing.

Major deliverables:

1. Independent UTC-id migration, bootstrap/upgrade and round-trip tests; idempotent sampling through replay and restart.
2. Wire writes through the existing quota-history sampler. Pruning after 30 days requires durable accounting materialization first; failed materialization retains raw inputs and reports the failure.

Likely changed files:

- `tools/boss/engine/work-db/src/usage_checkpoints.rs` (new)
- `tools/boss/engine/work-db/src/usage_checkpoints_tests.rs` (new)
- `tools/boss/engine/work-db/src/driver/driver_quota_history.rs`
- Schema registry, init, baseline, upgrade tests and library wiring (~5 files)
- `tools/boss/engine/app/src/app/engine_meta.rs`
- `tools/boss/engine/work-db/src/run_rows.rs`
- `tools/boss/docs/run-token-usage.md`

Estimated size: ~11 files / ~1,000 changed lines

Effort hint: large

Dependencies: Complete Claude and Grok token capture (for usable token-class checkpoints)

Scope: in-scope

### Run budget signals and skipped quota labels

Capture whether a run used included or metered budget and the evidence source. In an isolated engine establish whether Claude transcripts or hooks carry the rate-limit record; capture `isUsingOverage`, `overageStatus`, `rateLimitType` and first metered timestamp where present, otherwise retain explicitly inferred/unknown signals. Kiro uses the plan position when each credit record arrives. Record skipped `/usage` labels so extra-usage lines are visible.

Major deliverables:

1. Per-run budget/source fields and provider fixture tests, preserving inference when the stream lacks a record.
2. `boss cost quota` renders skipped labels; `boss cost rows` renders budget/source. Wire compatibility and formatter tests cover missing records.

Likely changed files:

- `tools/boss/engine/core/src/run_cost.rs`
- `tools/boss/engine/core/src/run_cost/budget_signal.rs` (new) and tests (~2 files)
- `tools/boss/engine/work-db/src/run_rows.rs`
- Schema migration/bootstrap/upgrade wiring (~5 files)
- `tools/boss/engine/driver-quota/src/windows.rs` and `window_tests.rs`
- `tools/boss/protocol/src/types/driver_quota.rs` and `usage_report.rs`
- `tools/boss/cli/src/cost_quota_cmds.rs`
- `tools/boss/cli/src/cost_reports.rs` and formatter tests (~2 files)
- `tools/boss/docs/run-token-usage.md`

Estimated size: ~18 files / ~1,300 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Budget-share crate

Create the pure crate `tools/boss/engine/budget-share/` (section 4). It fits a percentage window's size `per_point` from quota samples and per-interval heaviness, with the qualifying-interval rules, the correction for use outside Boss and identifiable model coefficients against the same all-model cost denominator; model-group windows remain separate pacing constraints. It computes a run's budget share and metered consumption, Kiro's share from credits and the billing-period reconciliation, the per-accepted-outcome aggregate, and dollars from a valuation basis passed in. It has no storage, clock or network access. It takes heaviness as an input rather than pricing tokens itself. Nothing calls it yet.

Major deliverables:

1. Fit tests over synthetic and recorded sample sequences: whole-percent steps, a step down, a reset inside an interval, an interval with an unmeasured run, quiet intervals that measure outside use, and identifiable single-model/mixed-model all-model-window fits. Independent model-group cap movements must never change the cost denominator; rank-deficient fits retain the disclosed pooled fallback. A fit with too few qualifying intervals returns unmeasured, never a default size.
2. Share and aggregate tests: failed, retried and orphaned runs count; open-family spend and unassigned orphans trigger the pending-spend guard; shares in different drivers' units are never added; a run with no tokens has no share; Kiro auxiliary credits are reported and not added.
3. Dollar conversion only with a basis, including weekly proration and a metered rate, with a test that credits never become dollars without one.

Likely changed files:

- `tools/boss/engine/budget-share/BUILD.bazel` (new)
- `tools/boss/engine/budget-share/Cargo.toml` (new)
- `tools/boss/engine/budget-share/src/*.rs` (~5 new files)
- `tools/boss/engine/budget-share/tests/*.rs` (~2 new files)
- `tools/boss/engine/budget-share/fixtures/*.json` (~2 new files)
- `Cargo.toml`
- `Cargo.lock`

Estimated size: ~14 files / ~1,300 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Valuation bases

Add the owner's valuation-basis records (section 4): an append-only table of dated rows, each naming a driver, plan, monthly price, the included budget it buys (the cost window, and for Kiro the credit total), an optional metered rate with its unit, and a source. `bossctl valuation set` and `bossctl valuation list` write and read them through a new engine verb. `boss cost valuation` reads them, so a worker can see which basis prices a readout. The engine never writes or infers a basis; with none recorded, every dollar figure stays absent.

Major deliverables:

1. Storage with an independent UTC-id migration. Setting a basis never updates a row in place, and a lookup returns the basis in force at a given time, with tests for a price change mid-period and for no basis.
2. The verb with request-contract entries and wire tests; the `bossctl` and `boss` commands with formatter tests.
3. The per-run usage doc explains what a basis is, that it is the owner's statement and not a bill, and that no dollars appear without one.

Likely changed files:

- `tools/boss/engine/work-db/src/valuation_bases.rs` (new)
- `tools/boss/engine/work-db/src/valuation_bases_tests.rs` (new)
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_baseline.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/protocol/src/types/valuation.rs` (new)
- `tools/boss/protocol/src/types.rs`
- `tools/boss/protocol/src/wire/requests.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/protocol/src/request_contract_tests.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/bossctl/src/valuation.rs` (new)
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/docs/run-token-usage.md`

Estimated size: ~16 files / ~900 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Durable per-run budget accounting and adapter

Reuse quota samples, checkpoints, run credits and valuation bases through an engine adapter to the budget-share crate. Persist the accounting records and retained effective fit versions specified in section 4; no report refits historical runs after input pruning.

Major deliverables:

1. Independent UTC-id migrations with bootstrap/upgrade tests for append-only accounting revisions and fit versions; retain as long as executions/readouts, including unknown coverage reasons, metered quantities and basis references.
2. Completion and pre-pruning materialization, including open runs; transactional pruning refuses to remove inputs not yet accounted for. Replay after 30-day input removal reproduces the original report revision and does not use a newer fit.
3. Read adapter exposes the chosen accounting cutoff and revision ids in usage rows. Persist original family/arm attribution at launch independently of task-row lifetime, including family-less role invocations; retries inherit it and unassigned runs remain explicit.

Likely changed files:

- `tools/boss/engine/work-db/src/budget_accounting.rs` and tests (new, ~3 files)
- Schema registry/init/baseline/upgrade and library wiring (~5 files)
- `tools/boss/engine/work-db/src/driver/driver_quota_history.rs`
- `tools/boss/engine/work-db/src/usage_checkpoints.rs`
- `tools/boss/engine/cost-report/src/budget_share.rs` and tests (new)
- `tools/boss/engine/core/src/run_cost.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs` and attribution tests (~2 files)
- Core/work-db BUILD and manifest wiring, lockfile (~5 files)
- `tools/boss/protocol/src/types/usage_report.rs`

Estimated size: ~21 files / ~1,450 changed lines

Effort hint: large

Dependencies: Usage checkpoint storage and sampler; Run budget signals and skipped quota labels; Budget-share crate; Valuation bases

Scope: in-scope

### Budget-share outcome aggregation and verdict gates

Aggregate retained run accounting by original family/arm and actual run driver, including failed, retried and orphaned executions. Show settled cost per accepted outcome, pending spend and unassigned spend. Apply coverage and pending-spend gates independently, with no pooled verdict until every contributing driver has a valuation basis.

Major deliverables:

1. Mixed Claude/Kiro/Codex families, closed-without-merge families, zero accepted outcomes and family-less runs exercise attribution without selective exclusion.
2. Tests cover stalled families, unknown pending spend, differential pending shares, more than 5% incomplete families, missing valuation bases and retained historical revisions; output explicit reasons rather than a cost winner when gated.
3. Typed per-arm/per-driver deltas, coverage causes, fit uncertainty and basis ids are shared by CLI and app.

Likely changed files:

- `tools/boss/engine/cost-report/src/outcomes/budget.rs` and tests (new, ~3 files)
- `tools/boss/engine/cost-report/src/outcomes.rs`
- `tools/boss/engine/cost-report/src/lib.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/protocol/src/types/cost_report.rs`
- Core BUILD wiring
- `tools/boss/docs/token-experiments.md`

Estimated size: ~9 files / ~1,200 changed lines

Effort hint: large

Dependencies: Durable per-run budget accounting and adapter; Token verdict guard and run-driver strata in experiment outcomes

Scope: in-scope

### Budget-share CLI and app rendering

Render the shared accounting aggregate in `boss cost rows`, `boss cost experiment` and the Experiments tab. Keep API-equivalent dollars labelled as heaviness. Show per-driver deltas without adding percentages, basis-priced pooled dollars only when available, coverage and pending-spend withholding reasons, and fit uncertainty. Explain in usage/experiment docs that missing bases or coverage prevents a pooled verdict.

Major deliverables:

1. CLI formatter tests cover mixed drivers, missing bases, incomplete coverage and pending-spend gates.
2. Swift model/formatter tests cover the same shared report states and old wire payloads.
3. Update token experiments, per-run usage and CLI docs with examples of withheld and usable verdicts.

Likely changed files:

- `tools/boss/cli/src/cost_reports.rs`
- `tools/boss/cli/src/cost_experiment_format.rs` and `cost_experiment_tests.rs`
- `tools/boss/app-macos/Sources/TokenUsageExperimentComparison.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageExperimentTests.swift`
- Usage, token-experiment and CLI docs (~3 files)

Estimated size: ~9 files / ~1,000 changed lines

Effort hint: medium

Dependencies: Budget-share outcome aggregation and verdict gates

Scope: in-scope

### Experiment enrolment by accounting basis

Add an accounting basis to each experiment's registry entry (section 10, rule 9). Every key registered before this entry is `token_only` and keeps today's rule, through an explicit grandfather list. New declarations must explicitly set `budget_share`; there is no default that changes with registration time. For a `budget_share` key, `ApplicableDrivers::includes` no longer excludes `kiro` at launch, and `experiment_enrolment` no longer classifies a Kiro-first family as not applicable. Driver-scoped keys still enrol only their declared drivers. This entry declares no new experiment and re-keys none.

Major deliverables:

1. The registry field, with an explicit grandfather list of legacy keys and required explicit basis on every new declaration (no registration-date-dependent default), and tests under both flag collectors that a `token_only` key still records `not_applicable` for a Kiro-first family while a `budget_share` fixture key draws a bucket.
2. Launch-time recording and readout classification follow the key's basis, with a test that a family already recorded `not_applicable` is never given an arm.
3. The token experiments doc and the feature-flags README explain the two bases and that enrolling Kiro-first families in a running experiment needs a new key.

Likely changed files:

- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/feature-flags/src/experiments/tests.rs`
- `tools/boss/engine/feature-flags/README.md`
- `tools/boss/engine/storage-values/src/experiment_enrolment.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/experiment_arm_tests.rs`
- `tools/boss/engine/cost-report/src/outcomes.rs` (wiring only)
- `tools/boss/docs/token-experiments.md`

Estimated size: ~9 files / ~500 changed lines

Effort hint: medium

Dependencies: Budget-share CLI and app rendering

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

Generalise the existing Bedrock legacy assignment/stamping path into the router's trial routing (section 11), preserving its family arms and concurrency overflow rather than adding a second assignment path. The engine app passes the declared trials and their on/off state into storage with the router-flags snapshot. At a family's first routed launch the adapter evaluates eligibility on the root row, assigns by `experiment_bucket(family_root_id, key)`, and stores the trial key and arm on the decision for both arms. Launches of an eligible class in a treatment family go to the candidate with basis `trial`. A candidate that is a model on an existing driver uses the same path. The arm is also stamped on the execution with its experiment arms, so the existing readout can see it.

Major deliverables:

1. Enrolment and assignment, with tests that assignment is a pure function of family id and key, that both arms are stored alike, and that the router's own pick is independent of the bucket.
2. General router trial routing with basis `trial`, behind the trial's flag and `router`; router-off preserves the existing Bedrock legacy trial path and recorded arms.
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
2. CLI and app rendering show each arm's budget share per accepted outcome by driver, with Kiro's share from recorded credits beside its plan-credit movement and estimated worker-hour burn, and dollars only from a recorded valuation basis. A treatment launch that failed on the candidate and was retried elsewhere counts against treatment. `agy-3p` shows both allowances and the binding one.
3. The token experiments doc covers trials: keys, the `Routing` lane, reading a trial, graduation and retirement.

Likely changed files:

- `tools/boss/engine/cost-report/src/outcomes/trials.rs` (new)
- `tools/boss/engine/cost-report/src/outcomes.rs` (wiring only)
- `tools/boss/engine/cost-report/src/outcomes/balance.rs`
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

Dependencies: Balance checks in the experiment readout; Trial assignment and routing; Budget-share CLI and app rendering

Scope: in-scope

### Document outcome capture

Persist document completion and structured-output validation outcomes at the existing acceptance boundary so trial reads survive worker teardown and do not depend on a PR or a temporary artifact. Key observations by root design/investigation family and execution, with class, artifact reference, validation result and terminal time. Reuse the structured-output validator and document detector; do not introduce a second definition of valid output.

Major deliverables:

1. An independent UTC-id migration and append/upsert accessors for document observations, with bootstrap, upgrade and round-trip tests. Retried completion is idempotent; missing output and failed validation have explicit outcomes.
2. Completion/detection hooks record accepted artifacts and rejected output before cleanup. Tests cover a successful design, successful investigation, malformed output, absent artifact, retry and restart; PR presence is irrelevant.
3. Query observations by enrolled family, including review-derived revisions and terminal failures, preserving pending versus failed state. Existing families without observations remain unknown and cannot be counted as successful.

Likely changed files:

- `tools/boss/engine/work-db/src/document_outcomes.rs` (new)
- `tools/boss/engine/work-db/src/document_outcomes_tests.rs` (new)
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/schema_init.rs`
- `tools/boss/engine/work-db/src/schema_baseline.rs`
- `tools/boss/engine/work-db/src/lib.rs`
- `tools/boss/engine/core/src/design_detector.rs`
- `tools/boss/engine/core/src/completion_adapters.rs`
- `tools/boss/engine/core/src/completion_integration_tests.rs`
- `tools/boss/engine/core/src/completion_integration_tests/document_outcomes.rs` (new)
- Structured-output acceptance hooks, migration tests and build wiring (~6 files)

Estimated size: ~17 files / ~1,300 changed lines

Effort hint: large

Dependencies: none

Scope: in-scope

### Document trial readout

Extend Trial readout with the document outcome profile defined in section 11. Join persisted document observations to enrolment by root family and retain intention-to-treat arms when a candidate pauses or spills. The trial declaration selects the metric profile, observation horizon, minimum mature sample per arm and acceptance limits before enrolment.

Major deliverables:

1. Aggregate artifact completion rate, valid-output rate and review revisions per mature enrolled family, stratified by design/investigation and effort. Report pending, missing and invalid output explicitly; do not filter the denominator to successful artifacts or to families with PRs. Tests include retries, paused trials, partial candidate exposure and no-PR families.
2. CLI and app show both arms, denominators, class strata and guardrail deltas; merge and CI fields are not applicable for document trials, never fabricated successes. A fixture with malformed treatment artifacts must fail the validity guardrail even when all available PRs merged.
3. Expose this same typed aggregate to automatic pause and graduation evaluation. Insufficient samples or unknown historical observations block graduation, and declared document thresholds replace merge thresholds rather than silently skipping quality checks.

Likely changed files:

- `tools/boss/engine/cost-report/src/outcomes/document_trials.rs` (new)
- `tools/boss/engine/cost-report/src/outcomes/trials.rs`
- `tools/boss/engine/cost-report/src/outcomes.rs` (wiring only)
- `tools/boss/engine/work-db/src/document_outcomes.rs`
- `tools/boss/engine/feature-flags/src/route_trials.rs`
- `tools/boss/protocol/src/types/cost_report.rs`
- `tools/boss/cli/src/cost_experiment_health.rs`
- `tools/boss/cli/src/cost_experiment_format.rs`
- `tools/boss/cli/src/cost_experiment_tests.rs`
- `tools/boss/app-macos/Sources/TokenUsageExperimentHealth.swift`
- `tools/boss/app-macos/Sources/TokenUsageCostModels.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageExperimentTests.swift`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~14 files / ~1,300 changed lines

Effort hint: large

Dependencies: Trial readout; Document outcome capture

Scope: in-scope

### Trial guardrails and automatic pause

Add automatic pause (section 11). A trial pauses at once when its candidate driver is draining or unavailable or its allowance is held, and when a run of treatment launches longer than the calibrated length ends without usable output. It pauses at the declared read when the selected implementation or document metric profile breaches a guardrail; the engine evaluates that read in its periodic maintenance pass. A paused trial routes its treatment families normally and families keep their arm. Pause is machine state beside the health state, and the flag stays on. Resume is automatic for the first two signals and by the owner turning the flag off and on for the others.

Major deliverables:

1. Pause and resume logic in the router crate with a test for each signal, and its stored state in the engine. Consume the shared readout aggregate: merge/CI/revision guardrails at the 40-family implementation read, or artifact completion/validity/review-revision guardrails at the declared mature-sample document read. Tests breach each document threshold independently, keep insufficient samples pending and prove restart retains pause state.
2. Pause state in router state, `boss route state`, the Experiments tab ("on, paused", with the reason) and a condition.
3. A test replaying two launches that fail before the brief on a trial driver, showing that the trial pauses and its families route normally with no owner action.

Likely changed files:

- `tools/boss/engine/router/src/trial_guard.rs` (new)
- `tools/boss/engine/router/src/lib.rs`
- `tools/boss/engine/router/tests/trial_guard.rs` (new)
- `tools/boss/engine/work-db/src/route_health.rs`
- `tools/boss/engine/work-db/src/route_health_tests.rs`
- `tools/boss/engine/work-db/src/route_trials.rs`
- `tools/boss/engine/router-fleet/src/snapshot.rs`
- `tools/boss/engine/cost-report/src/outcomes/trials.rs`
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

Estimated size: ~21 files / ~1,450 changed lines

Effort hint: large

Dependencies: Automatic drain and canary recovery; Trial readout; Document trial readout

Scope: in-scope

### Antigravity implementation entry trial

Declare `route_trial_agy_3p_v1`, off by default, taking 10% of standard implementation families at trivial, small and medium effort on an unfunded account. This entry uses already qualified models and the implementation outcome profile. Kiro's normal routing does not depend on this entry.

Major deliverables:

1. The entry trial declaration with fixed eligibility, share, sample requirements and merge/CI/revision guardrails. Tests retain refusal for missing command-outcome observation and both allowance constraints.
2. Record an isolated progression-completion run and observed Sonnet/Opus IDs, startup authorization and both quota groups in the acceptance ledger, as required before progression graduation. The trial remains off; no live family trial or graduation is performed by this PR.
3. Add the entry key, readout requirements and graduation procedure to the experiments doc, preserving explicit owner-off settings.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/route_trial_agy_3p_v1.rs` (new)
- `tools/boss/engine/driver/src/agy/third_party_tests.rs`
- `tools/boss/engine/router/tests/trial.rs`
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/docs/designs/antigravity-claude-gpt-acceptance-ledger.md`
- `tools/boss/docs/token-experiments.md`
- `tools/boss/docs/router.md`

Estimated size: ~8 files / ~700 changed lines

Effort hint: medium

Dependencies: Trial guardrails and automatic pause

Scope: in-scope

### Antigravity strong-tier qualification

Qualify the existing Opus family for document work in an isolated engine on a real `agy-3p` account. This is harness qualification before a trial declaration, not a live routing change. Keep ordinary strong-tier eligibility refused until measured graduation.

Major deliverables:

1. A trial-only resolver mapping with tests proving it is unavailable to normal routing and preserves capability refusals, model IDs and effort ceilings.
2. An isolated design run and investigation run each produce an accepted artifact. Record observed model/effort, structured-output validation, permission-interception denials and fresh before/after readings of both allowance groups in the acceptance ledger.
3. Publish a qualification verdict and reproducible commands. A failed observation is a qualification failure to resolve, not a conditional success; the subsequent trial declaration depends on positive evidence from both runs. Quota-independence measurement remains the optional study in section 4, not a deliverable here.

Likely changed files:

- `tools/boss/engine/driver/src/agy/quota_group.rs`
- `tools/boss/engine/driver/src/agy/model_menu_3p.rs`
- `tools/boss/engine/driver/src/agy/third_party_tests.rs`
- `tools/boss/engine/router/src/trial.rs`
- `tools/boss/engine/router/tests/trial.rs`
- `tools/boss/docs/designs/antigravity-claude-gpt-acceptance-ledger.md`

Estimated size: ~7 files / ~900 changed lines

Effort hint: large

Dependencies: Trial assignment and routing; Document outcome capture

Scope: in-scope

### Antigravity strong-tier trial declaration

After positive strong-tier qualification evidence, declare a separate default-off class-specific trial for design and investigation using the qualified mapping. Run it only after the implementation entry trial retires, respecting the single Routing lane. This PR declares the trial; the owner enables it and graduation requires its measured readout.

Major deliverables:

1. One strong-tier key with fixed classes, effort levels, treatment share, document observation horizon, sample requirements and completion/validity/review-revision acceptance limits. Reference the two successful qualification artifacts; do not infer document quality from implementation merges.
2. Tests prove only enrolled eligible treatment launches can use the mapping, both arms enter the document readout, pause returns treatment to normal routing, and the lane prevents overlap with the entry trial.
3. Document the readout and graduation procedure: publish the normal strong-tier mapping and fit-table change only after document guardrails and comparability pass. GPT remains subject to separate catalogue and harness evidence under section 11.

Likely changed files:

- `tools/boss/engine/feature-flags/src/flags/route_trial_agy_3p_strong_v1.rs` (new)
- `tools/boss/engine/router/tests/trial.rs`
- `tools/boss/engine/app/src/app/tests/feature_flags.rs`
- `tools/boss/docs/designs/antigravity-claude-gpt-acceptance-ledger.md`
- `tools/boss/docs/token-experiments.md`
- `tools/boss/docs/router.md`

Estimated size: ~7 files / ~650 changed lines

Effort hint: medium

Dependencies: Antigravity strong-tier qualification; Antigravity implementation entry trial; Trial guardrails and automatic pause; Document trial readout

Scope: in-scope
