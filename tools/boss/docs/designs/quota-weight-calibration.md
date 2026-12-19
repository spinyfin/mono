# Quota weight calibration: estimating how much provider quota the engine's tokens consume

- Date: 2026-12-09
- Status: calibration, stored fit, scheduled refit, the `boss cost quota-weights` read, the Kiro credit pool, and the experiment readouts (`boss cost experiment` and the Token Usage experiment view) are implemented with this note. [What the readouts need](#what-the-readouts-need) is the spec those surfaces follow.
- Evidence baseline: source inspection at `116acd743976` on `main`, which includes the quota history from mono#3943, the per-allowance history from mono#4538 and the Kiro quota probe from mono#4491. No production data was read. Statements about recorded data come from the code that records it, and every assumption is listed under [Assumptions and limits](#assumptions-and-limits).

The figure that matters when judging a token experiment is the share of each provider's subscription quota a merged PR family costs. Providers publish a percentage used, not a price per token class, so the engine fits its own weights: percentage points of one provider allowance per million tokens of each class, per driver. Every weight is an estimate from recorded data. Nothing is hard-coded, and a series the data does not pin down is reported as not calibrated with the reasons.

## What the engine records

| Input                          | Source                                                                                                                                                                                                                                                                                     | Granularity                                                                                                                                                                                                                                                                                                                                                               |
| ------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Quota readings                 | `driver_quota_snapshots`, with one `driver_quota_snapshot_windows` row for each allowance in a reading. Written by the background sampler every 15 minutes when `driver_quota_background_sample` is on, and by every other probe, such as a Driver Quota refresh in the app. Kept 30 days. | Per driver and allowance: the provider's id and label for the allowance, its model group if it has one, percent used, the window it describes (weekly or a length in minutes), and the reset instant or reset text. Failed probes are stored with their failure kind. Only percentages are stored: a provider's absolute figures are not kept per reading.                |
| Token counters at each reading | `driver_quota_token_captures` and its per-run rows, captured with each stored reading.                                                                                                                                                                                                     | Per run: cumulative input, output, cache creation and cache read tokens, by driver and model. Counters are written on every worker hook, so a live run's counter can lag by up to about a minute. A counter that changes after its run finished is picked up by the next capture.                                                                                         |
| Intervals                      | `build_quota_history` pairs consecutive successful readings of the same allowance (driver, allowance id and window length), and differences the counters.                                                                                                                                  | Each interval carries the allowance it belongs to, the quota movement, whether a reset was crossed, whether tokens are unknown (a boundary predates capture), and a token measurement that says how many runs were measured, unmeasured or credit-billed. The token measurement is the driver's whole usage in the interval, the same for every allowance of that driver. |

A provider usually reports several allowances for one driver, and they overlap. Claude reports a five-hour session, a weekly allowance for all models and a weekly allowance for each model family. Codex reports a primary and a secondary window for the plan, and the same pair for each model-specific limit group. Antigravity reports a weekly and a five-hour bucket for each of its two model groups, which the engine dispatches as the separate drivers `agy` and `agy-3p`. Grok reports one billing period. Readings stored before mono#4538 kept only one summary figure per driver; they are paired only with each other.

Three properties of the readings shape the method. Allowances are separate pools: two allowances of the same length on one driver move by different amounts for the same tokens, so they are never fitted together. Readings differ in resolution: Claude reports whole percentages, so most 15-minute intervals read as no movement and a few read as one point; Antigravity reports a fraction and is effectively continuous. And drivers do not record the same classes: Claude records all four, Codex and Grok record a cache-creation figure only when the provider reports one, Antigravity never reports cache writes, and Kiro records no tokens at all.

One defect in the recorded inputs was found and fixed here: Codex stores gross input tokens, which include cache reads, and the quota history did not net them out the way every other cost report does. Its intervals counted cache reads twice. The history now applies the same read-time normalisation.

## Model

A series is one provider allowance on one driver: the driver, the provider's id for the allowance, and the window length. The older summary-only readings of a driver form a series of their own, with no allowance id. Each series is fitted on its own:

```text
quota movement = Σ over token classes (weight × tokens) + background rate × hours
```

The tokens are every token the driver's runs spent in the interval, whatever the model. Every coefficient is constrained to be non-negative. The background rate stands for use of the same account outside the engine. It is what lets an interval where quota moved with no engine tokens stay in the fit as evidence, instead of being dropped.

## Method

1. **Classify every interval.** In order: crossed a reset; tokens unknown; token counts incomplete (a run with no token record, a credit-billed run, or a measured run missing a class the driver otherwise records); quota fell with no reset; active (engine tokens recorded); outside usage only (no engine tokens, quota rose); idle. The first four are excluded and the last three are fitted. All seven are counted in the report and the counts sum to the total, so nothing leaves the sample unrecorded.
2. **Decide which classes the driver records.** A class counts as recorded when at least half the intervals with measured runs carry a figure for it. Cache writes of a driver that does not reliably report them (Codex, Grok and Antigravity) count as recorded only when every interval with measured runs carries the figure, so a driver that reports them now and then does not turn its other intervals into gaps. A class the driver does not record is never fitted and reads "not recorded by this driver". It does not block the other weights, and whatever the provider charges for it lands in the other weights, the background rate or the residual.
3. **Estimate the provider's reporting step** as the largest step that divides every movement between consecutive readings. It is zero for readings finer than a thousandth of a point.
4. **Merge intervals into time blocks.** Runs of contiguous fitted intervals are cut into blocks of one length, tried from 1 hour up to 2 days. The shortest length is chosen at which rounding noise (step² ∕ 6) is at most 10% of the variance of block movement. No block spans a reset or an excluded interval. One hour is the floor so the counter lag is small against a block.
5. **Fit once, robustly.** Non-negative least squares over at most five terms, solved exactly by enumerating which terms are zero. Blocks whose movement is far above what the model explains are down-weighted (one-sided Huber weights at 2.5 robust standard deviations, iterated to convergence). Only positive surprises are down-weighted because outside usage can only add to the quota; a block below the fit is ordinary noise and keeps full weight.
6. **Check identification** and refuse where a check fails (next section).

Fit quality is measured over the blocks with engine tokens, since those are what the weights rest on: R² and residual RMS over the ones kept at full weight, with the down-weighted ones reported separately as a count and as unexplained points.

## When weights are refused

A series is calibrated only if every check passes. Otherwise it reports no weight, no background rate and no covariance, and lists each failed check with the measured value and the limit.

| Refusal                | Condition                                                                                                                           | Why                                                                      |
| ---------------------- | ----------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| Quota not cumulative   | Quota fell with no reset in more than 10% of intervals                                                                              | The readings are not a running total, so a difference is not consumption |
| No usable intervals    | Every interval was excluded                                                                                                         | Says what excluded each                                                  |
| No engine tokens       | Nothing to fit a weight to                                                                                                          |                                                                          |
| Too few samples        | Fewer than 12 active blocks, or fewer than 3 per fitted term                                                                        | A handful of blocks fits any weights                                     |
| Too little movement    | Under 3 points, or under 30 reporting steps, across active blocks                                                                   | A slope needs a rise to measure                                          |
| Readings too coarse    | Rounding is over 10% of block variance at every block length                                                                        | Common for whole-percent readings over a short or steady history         |
| Poor fit               | R² below 0.80                                                                                                                       | Includes outside usage too widespread to set aside                       |
| Too much outside usage | Over a third of active blocks down-weighted                                                                                         | The fit would rest on a minority of the data                             |
| Classes not separable  | One standard error of a class weight moves the explained quota by more than 10% of recorded movement, or two terms are proportional | Reports which term each class trades off against                         |

Calibration is all-or-nothing per series: one unidentified class withholds every weight, because the classes are fitted jointly and the identified ones are only correct given the others. The total attributed to engine tokens, with its standard error, is still reported for a refused series; it is often well pinned down when the split between classes is not. A class with no tokens in the sample reads "no tokens", never zero.

The thresholds are constants in `tools/boss/engine/quota-calibration/src/lib.rs`. They are judgement calls about how much evidence is enough, chosen so that the synthetic cases in that crate's tests (known weights under exact and whole-percent readings, resets, bursts of outside usage, proportional classes, short histories) are accepted or refused as they should be. They are not provider figures and should be revisited once real output is in hand.

## Storage, schedule and read

- The fit is stored as JSON under the `quota_calibration` key of the engine's metadata table, with its fit time, the span of history it read, and per series the weights, standard errors, covariance, fit quality, interval counts and model mix. No migration is needed.
- The 15-minute sampler loop refits when the stored fit is missing, unreadable, dated in the future, or 6 hours old. The first tick is 15 minutes after the engine starts. The refit does not depend on the sampler flag, so readings stored by app refreshes are fitted too. It always reads the full 30 days retained; older weights are replaced, not blended.
- `boss cost quota-weights` reads the stored fit. Before the first scheduled fit, and with `--recompute`, it fits for that read and stores nothing; the output says which it is. `--json` returns the whole report.
- Token-metered drivers with a probe but nothing to fit are listed with what their stored probes show (none stored, all failed and the latest failure kind, or too few readings). The provider's own failure text is never repeated there.

## Kiro

Kiro bills credits against a plan allowance, and the engine records credits per run as their own unit. Its share is direct: main credits ÷ allowance. No weight is fitted and credits are never converted to tokens. The fit skips the Kiro driver, so Kiro appears neither as a series nor among the drivers with nothing to fit; it has its own section in the read.

**What `kiro-cli` reports.** The Kiro quota probe from mono#4491 runs `kiro-cli chat --v2 --no-interactive /usage` and parses the plan's reset date, the plan credits used, the plan total and the percentage used (`Credits (20.07 of 9326 covered in plan), 0.2%`). Its readings are sampled and stored like every other driver's. For this note the installed `kiro-cli` 3.8.2 was checked through its help only, which lists `--no-interactive` and the `v2` engine. The usage command was not run against the account, so the report's shape rests on the 3.8.1 capture in that probe's tests.

**Allowance.** The snapshot table stores a percentage, so the reading's plan-credits limit now also carries the credits used and the plan total as amounts, and the engine keeps the latest such report under the `kiro_plan_report` metadata key whenever a probe outcome is stored. A failed probe leaves the kept report in place, and the read shows when it was read. The allowance is, in order:

1. the `kiro.credit_allowance` setting when it is set. It is an override, for an account whose usable credits differ from the plan total, and the read then shows both figures;
2. otherwise the plan total Kiro last reported;
3. otherwise not known: the read shows "allowance not set" and no share.

```toml
"kiro.credit_allowance" = 2000      # optional override of the plan total Kiro reports; 0 or absent means not set
"kiro.billing_period_days" = 30     # length of the trailing window below; default 30
```

Both settings live in the engine's `settings.toml` and are read at engine start.

**Period.** Kiro reports the date the plan resets, without a time zone, and not when the period began. The engine-recorded credits are therefore summed over a trailing window `kiro.billing_period_days` long, over runs created in that window, and the read labels it a trailing window and not Kiro's billing period.

**Two figures, not one.** The read shows Kiro's own used and total credits beside the engine-recorded share. Kiro's figure counts everything on the account, including interactive use, and covers plan credits only: trial and add-on credits are separate pools, which is why mono#4491 marks the reading display-only. The engine's share counts only the main portion of its own runs; auxiliary and delegated credits are shown beside it, since whether Kiro draws them from the plan allowance has not been verified. Kiro is its own pool and is never added to another provider's.

## Assumptions and limits

- **Linear and stable.** A provider's quota is assumed to rise linearly with tokens per class, with the same weights across the 30 days. A provider that changes its weights, or charges differently at peak hours, yields an average and a lower R².
- **Weights describe a model mix.** Weights are per class across every model the driver ran, so they describe that mix. The mix is reported. An experiment that moves work between models changes the true cost in a way class weights cannot show.
- **Outside usage is unrelated to engine activity.** The background rate and the down-weighting handle outside usage that is steady or comes in bursts. If the account is used interactively mostly while the engine is busy, that usage is attributed to engine tokens and the weights are biased upward. The data cannot detect this.
- **Resets are reported.** Reset detection relies on the reset instant or text in each reading. A window whose reported reset instant moves with every probe would mark every interval as crossing a reset; the series then refuses with "no usable intervals" and the count. An unreported reset shows as quota falling and is counted as such.
- **Allowances scoped to a model group.** Some allowances count only part of what a driver ran (Claude's weekly allowance for one model family, a Codex model-specific limit group). The fit still counts every token the driver spent, because the engine has no rule that says which models a provider's group covers: the group is a display name, and matching it against model names would be a guess. The weights of such an allowance are therefore averages over the model mix, and the series shows the group beside the mix. When the group's share of the driver's tokens moves around, those tokens do not explain the allowance and the series is refused on fit quality. Fitting such an allowance against only its own models needs a provider-stated mapping from group to models.
- **Short windows.** A five-hour allowance resets many times a day. Every interval that crosses a reset is excluded and no block spans one, so such a series has short runs of usable intervals and may be refused for too few samples or readings too coarse. That is a statement about the data, shown with the counts.
- **Readings from before each allowance was stored.** They stay a separate series and are never merged with a named allowance, since which allowance the old summary figure described is not recorded. The series ages out with the 30-day retention.
- **Counter lag and late baselines.** A run whose first counter write lands after a reading has no baseline at that reading, and its interval is counted as incomplete. This is strict and costs some intervals on busy days. A run counts as finished once its execution has ended, even when its own row was never stamped, and a run that never launched an agent is left out: either would otherwise make every later interval incomplete.
- **Sparse history.** With the sampler flag off, readings exist only when someone opens Driver Quota. The fit runs on whatever exists and will usually refuse.
- **Kiro's report text.** The plan total comes from the text of `kiro-cli`'s usage report. If a later `kiro-cli` changes that text the probe fails as unparseable, the kept plan report goes stale (its read time is shown), and the setting can supply the allowance.

## Rejected alternatives

- **One regressor: quota per list-price dollar.** Would always be identified, but assumes providers weigh classes in list-price ratios. That is a guessed weight presented as measured.
- **Merging classes at fixed ratios** when they cannot be separated. Same objection.
- **Dropping intervals with no engine tokens.** They are the only direct evidence of outside usage; dropping them silently is what the background term exists to avoid.
- **Subtracting an idle-hours rate before fitting.** Fitting the rate jointly gives it a standard error and keeps its uncertainty in the weights.
- **Reporting the identified classes of a refused series.** Jointly fitted weights are not individually trustworthy when a neighbour is not pinned down.

## What the readouts need

The experiment readouts (`boss cost experiment` and the app's Token Usage experiment view) consume the stored fit. They need:

1. **Per-driver tokens per merged family.** In the experiment outcomes builder, sum each token class over every run of each merged family, grouped by the driver of the run (not the family's first-launch driver, since a quota pool is charged by whoever ran), and divide by the arm's merged families.
2. **The estimate.** For each calibrated weekly allowance of a driver: `Σ weight × tokens ÷ 10⁶` per merged family, read from the stored fit. A driver can have several weekly allowances (Claude: all models, and one per model family). They are overlapping measures of the same usage, so each gets its own line under the provider's label and they are never added. The line for the allowance that covers every model leads; the stored series carries `covers_all_models`, a provider-derived mark set by each quota parser and preserved through snapshot history and calibration independently of the compatibility summary window. Its standard error from the stored covariance is `√(tᵀ Σ t)`, and the treatment-minus-control delta uses the difference of the two token vectors with the same covariance. This is uncertainty in the weights only; variation between families is separate. The background rate is not part of the estimate.
3. **Honest gaps.** Show "not calibrated" when the driver has no calibrated weekly allowance, or when the arm has tokens in a class that reads "no tokens" in the fit. Where a class is not recorded by the driver, say the estimate excludes it.
4. **Labels.** "Estimated % of `<driver>` weekly quota per merged family", with the provider's label for the allowance, marked as an estimate with the fit date, R² and active block count. An allowance scoped to a model group says so, since its weights are an average over the driver's model mix.
5. **No totals across pools.** Nothing is added across providers, across drivers (`agy` and `agy-3p` are separate allowances), or across the allowances of one driver.
6. **Kiro.** "% of Kiro credit allowance per merged family" as mean main credits per merged family ÷ allowance, in its own line. The allowance is the one the read shows (Kiro's reported plan total, or the setting that overrides it), and the line reads "allowance not set" while neither supplies one.
7. **Surfaces.** Optional fields on `ArmOutcomes` and `ExperimentOutcomes` in the protocol, grouping tokens by the run’s driver rather than the family’s first-launch driver; the CLI experiment formatter; and the app's outcome metrics view with its fixture.
