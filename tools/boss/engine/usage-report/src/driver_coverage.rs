//! Per-driver priced share and measured-class coverage: one fold for the
//! Token Usage rows report and `boss cost window`.

use std::collections::BTreeMap;

use boss_protocol::{DriverUsageCoverage, TokenClassCoverage, UnpricedCauseCount};

use crate::fold::{RunTokens, UsdOutcome};
use crate::measurement::{ClassState, class_state};

const NO_DRIVER_LABEL: &str = "(none)";

/// One run as the coverage fold sees it.
#[derive(Debug, Clone, Copy, bon::Builder)]
pub struct DriverRun<'a> {
    pub driver: Option<&'a str>,
    /// Net token classes, as every other total uses.
    pub tokens: RunTokens,
    pub credit_billed: bool,
    pub never_launched: bool,
    /// The run's price. Must have been requested for a measured run: coverage
    /// counts a run with no pricing attempt as unpriced.
    pub usd: UsdOutcome,
}

#[derive(Default)]
struct ClassFold {
    measured: u32,
    not_provided: u32,
    missing: u32,
}

#[derive(Default)]
struct RunStates {
    priced: u32,
    unpriced: u32,
    credit_billed: u32,
    unmeasured: u32,
    never_launched: u32,
}

#[derive(Default)]
struct DriverFold {
    runs: RunStates,
    classes: [ClassFold; 4],
    causes: BTreeMap<&'static str, u32>,
}

/// Accumulates runs into per-driver coverage rows.
#[derive(Default)]
pub struct DriverCoverageFold {
    drivers: BTreeMap<String, DriverFold>,
}

impl DriverCoverageFold {
    pub fn add(&mut self, run: &DriverRun<'_>) {
        let label = run.driver.filter(|slug| !slug.is_empty()).unwrap_or(NO_DRIVER_LABEL);
        let row = self.drivers.entry(label.to_owned()).or_default();
        if run.credit_billed {
            row.runs.credit_billed += 1;
            return;
        }
        if run.never_launched {
            row.runs.never_launched += 1;
            return;
        }
        for (slot, (class, value)) in row.classes.iter_mut().zip(run.tokens.classes()) {
            match class_state(run.driver, class, value) {
                ClassState::Measured => slot.measured += 1,
                ClassState::NotProvided => slot.not_provided += 1,
                ClassState::Missing => slot.missing += 1,
            }
        }
        if !run.tokens.is_measured() {
            row.runs.unmeasured += 1;
            return;
        }
        match run.usd {
            UsdOutcome::Estimate { .. } => row.runs.priced += 1,
            UsdOutcome::Unpriceable(why) => {
                row.runs.unpriced += 1;
                *row.causes.entry(why).or_default() += 1;
            }
            UsdOutcome::NotRequested => row.runs.unpriced += 1,
        }
    }

    /// Rows with the most runs first.
    pub fn finish(self) -> Vec<DriverUsageCoverage> {
        let class_names = RunTokens::default().classes().map(|(class, _)| class);
        let mut rows: Vec<DriverUsageCoverage> = self
            .drivers
            .into_iter()
            .map(|(driver, row)| {
                let mut unpriced_causes: Vec<UnpricedCauseCount> = row
                    .causes
                    .into_iter()
                    .map(|(cause, runs)| UnpricedCauseCount {
                        cause: cause.to_owned(),
                        runs,
                    })
                    .collect();
                unpriced_causes.sort_by(|a, b| b.runs.cmp(&a.runs).then_with(|| a.cause.cmp(&b.cause)));
                let runs = row.runs;
                let measured = runs.priced + runs.unpriced;
                DriverUsageCoverage::builder()
                    .driver(driver)
                    .runs_total(measured + runs.credit_billed + runs.unmeasured + runs.never_launched)
                    .runs_measured(measured)
                    .runs_priced(runs.priced)
                    .runs_unpriced(runs.unpriced)
                    .runs_credit_billed(runs.credit_billed)
                    .runs_unmeasured(runs.unmeasured)
                    .runs_never_launched(runs.never_launched)
                    .classes(
                        class_names
                            .iter()
                            .zip(row.classes)
                            .map(|(class, counts)| TokenClassCoverage {
                                class: (*class).to_owned(),
                                measured: counts.measured,
                                not_provided: counts.not_provided,
                                missing: counts.missing,
                            })
                            .collect(),
                    )
                    .unpriced_causes(unpriced_causes)
                    .build()
            })
            .collect();
        rows.sort_by(|a, b| b.runs_total.cmp(&a.runs_total).then_with(|| a.driver.cmp(&b.driver)));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::cause;

    fn tokens(cache_creation: Option<i64>) -> RunTokens {
        RunTokens {
            input: Some(10),
            output: Some(5),
            cache_creation,
            cache_read: Some(100),
        }
    }

    fn run(driver: &str, tokens: RunTokens, usd: UsdOutcome) -> DriverRun<'_> {
        DriverRun::builder()
            .driver(driver)
            .tokens(tokens)
            .credit_billed(false)
            .never_launched(false)
            .usd(usd)
            .build()
    }

    fn priced() -> UsdOutcome {
        UsdOutcome::Estimate {
            usd: 1.0,
            unsplit_cache_write: false,
            notes: Default::default(),
        }
    }

    fn class<'a>(row: &'a DriverUsageCoverage, name: &str) -> &'a TokenClassCoverage {
        row.classes.iter().find(|c| c.class == name).unwrap()
    }

    #[test]
    fn every_run_lands_in_one_state_and_no_gap_is_hidden() {
        let mut fold = DriverCoverageFold::default();
        fold.add(&run("grok", tokens(None), priced()));
        fold.add(&run(
            "grok",
            RunTokens::default(),
            UsdOutcome::Unpriceable(cause::UNMEASURED),
        ));
        fold.add(&DriverRun {
            never_launched: true,
            ..run("grok", RunTokens::default(), UsdOutcome::Unpriceable(cause::UNMEASURED))
        });
        fold.add(&run(
            "claude",
            tokens(Some(1)),
            UsdOutcome::Unpriceable(cause::MODEL_MIXED),
        ));
        fold.add(&DriverRun {
            credit_billed: true,
            ..run(
                "kiro",
                RunTokens::default(),
                UsdOutcome::Unpriceable(cause::CREDIT_BILLED_UNPRICED),
            )
        });
        let rows = fold.finish();
        for row in &rows {
            assert_eq!(
                row.runs_total,
                row.runs_measured + row.runs_unmeasured + row.runs_credit_billed + row.runs_never_launched,
                "{row:?}"
            );
            assert_eq!(row.runs_measured, row.runs_priced + row.runs_unpriced, "{row:?}");
        }
        let by = |driver: &str| rows.iter().find(|row| row.driver == driver).unwrap();

        let grok = by("grok");
        assert_eq!(grok.priced_share(), Some(1.0));
        assert_eq!((grok.runs_unmeasured, grok.runs_never_launched), (1, 1));
        let writes = class(grok, "cache_creation");
        assert_eq!((writes.measured, writes.not_provided, writes.missing), (0, 2, 0));
        assert_eq!(writes.measured_share(), None);
        let input = class(grok, "input");
        assert_eq!((input.measured, input.missing), (1, 1));
        assert_eq!(input.measured_share(), Some(0.5));

        let claude = by("claude");
        assert_eq!(claude.priced_share(), Some(0.0));
        assert_eq!(claude.unpriced_causes[0].cause, cause::MODEL_MIXED);

        // Credits are counted and shown, and sit outside the priced share.
        let kiro = by("kiro");
        assert_eq!((kiro.runs_credit_billed, kiro.runs_unpriced), (1, 0));
        assert_eq!(kiro.priced_share(), None);
    }
}
