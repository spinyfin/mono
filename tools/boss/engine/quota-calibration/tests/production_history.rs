//! Fits a history recorded the way the engine records one: run rows in the
//! work database, counters captured at each quota reading, and the stored
//! captures folded into intervals.
//!
//! The run mix carries the flaws a real fleet leaves behind: executions that
//! were cancelled without closing their run row, launches that failed before
//! an agent started, runs whose first capture has no counters yet, and
//! drivers that do not report cache writes. Every weight is invented.

use boss_cost_report::build_quota_history;
use boss_engine_quota_calibration::calibrate;
use boss_protocol::{
    DriverQuotaEntry, DriverQuotaHistory, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaWindow,
    QuotaCalibrationStatus, QuotaClassWeightStatus, QuotaSeriesCalibration, QuotaTokenClass,
};
use boss_work_db::WorkDb;

/// A whole number of hours after token capture began.
const START: i64 = 1_800_000_000;
/// The engine samples quota every fifteen minutes.
const TICK_SECONDS: i64 = 900;
const TICKS: i64 = 12 * 96;
/// Points per million tokens: net input, output, cache writes, cache reads.
const WEIGHTS: [f64; 4] = [2.0, 10.0, 2.5, 0.2];
/// Typical tokens one worker spends between readings.
const BASE_TOKENS: [f64; 4] = [20_000.0, 4_000.0, 12_000.0, 200_000.0];
const WORKERS: usize = 2;

/// A small deterministic generator, so every run sees the same history.
struct Sequence(u64);

impl Sequence {
    /// Uniform in `[0, 1)`.
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as f64 / (1_u64 << 31) as f64
    }

    fn pick<T: Copy>(&mut self, options: &[T]) -> T {
        options[(self.next() * options.len() as f64) as usize]
    }
}

/// How a driver reports its runs.
#[derive(Clone, Copy)]
struct DriverShape {
    slug: &'static str,
    /// Share of runs that carry a cache-write figure.
    cache_write_share: f64,
    /// Whether the cache writes a run makes are ever non-zero.
    writes_cache: bool,
    /// Stored input counts include cache reads.
    gross_input: bool,
    /// The provider reports whole percents.
    whole_percent: bool,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LiveRun {
    id: String,
    ends_at_tick: i64,
    levels: [f64; 4],
    totals: [i64; 4],
    reports_cache_writes: bool,
    /// The execution is cancelled and nothing closes the run row.
    leaks: bool,
}

/// Flaws the recorded fleet contains.
#[derive(Debug, Default)]
struct Flaws {
    leaked: u32,
    never_launched: u32,
}

fn sql(db: &WorkDb, statement: &str) {
    db.connect().unwrap().execute_batch(statement).unwrap();
}

fn insert_run(db: &WorkDb, driver: &str, id: &str, at: i64, execution_model: &str) {
    sql(
        db,
        &format!(
            "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at, driver, model)
             VALUES ('exec_{id}', 'item_{id}', 'chore_implementation', 'running',
                     'https://example.invalid/repo.git', '{at}', '{driver}', {execution_model});
             INSERT INTO work_runs (id, execution_id, agent_id, status, created_at)
             VALUES ('run_{id}', 'exec_{id}', 'agent', 'active', '{at}');"
        ),
    );
}

fn end_run(db: &WorkDb, id: &str, at: i64, status: &str, closes_row: bool) {
    sql(
        db,
        &format!("UPDATE work_executions SET status = '{status}', finished_at = '{at}' WHERE id = 'exec_{id}';"),
    );
    if closes_row {
        sql(
            db,
            &format!("UPDATE work_runs SET status = 'completed', finished_at = '{at}' WHERE id = 'run_{id}';"),
        );
    }
}

fn record_counters(db: &WorkDb, shape: DriverShape, run: &LiveRun, at: i64) {
    let [input, output, writes, reads] = run.totals;
    let input = if shape.gross_input { input + reads } else { input };
    let writes = if run.reports_cache_writes {
        writes.to_string()
    } else {
        "NULL".to_owned()
    };
    sql(
        db,
        &format!(
            "UPDATE work_runs SET model = 'model-a', input_tokens = {input}, output_tokens = {output},
                    cache_creation_tokens = {writes}, cache_read_tokens = {reads}, usage_updated_at = {at}
             WHERE id = 'run_{}';",
            run.id
        ),
    );
}

/// Run a fleet on one driver, reading its quota at every tick.
fn recorded_history(shape: DriverShape) -> (DriverQuotaHistory, Flaws) {
    let dir = tempfile::TempDir::new().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let mut sequence = Sequence(11);
    let mut workers: [Option<LiveRun>; WORKERS] = [const { None }; WORKERS];
    let mut flaws = Flaws::default();
    let mut launched = 0_u32;
    let mut used = 0.0_f64;
    for tick in 0..TICKS {
        let at = START + tick * TICK_SECONDS;
        for worker in &mut workers {
            if let Some(run) = worker {
                for index in 0..4 {
                    if index == 2 && !shape.writes_cache {
                        continue;
                    }
                    let spent = (BASE_TOKENS[index] * run.levels[index] * (0.5 + sequence.next())) as i64;
                    run.totals[index] += spent;
                    used += spent as f64 / 1.0e6 * WEIGHTS[index];
                }
                record_counters(&db, shape, run, at);
                if tick >= run.ends_at_tick {
                    let status = if run.leaks { "cancelled" } else { "completed" };
                    end_run(&db, &run.id, at, status, !run.leaks);
                    flaws.leaked += u32::from(run.leaks);
                    *worker = None;
                }
            } else if sequence.next() < 0.15 {
                launched += 1;
                let id = format!("{}_{launched}", shape.slug);
                let created = at - TICK_SECONDS / 2;
                if launched % 10 == 4 {
                    insert_run(&db, shape.slug, &id, created, "NULL");
                    end_run(&db, &id, at - 60, "failed", false);
                    flaws.never_launched += 1;
                    continue;
                }
                insert_run(&db, shape.slug, &id, created, "'model-a'");
                let run = LiveRun::builder()
                    .id(id)
                    .ends_at_tick(tick + sequence.pick(&[12, 24, 48]))
                    .levels(std::array::from_fn(|_| sequence.pick(&[0.0, 0.5, 1.0, 3.0])))
                    .totals([0; 4])
                    .reports_cache_writes(sequence.next() < shape.cache_write_share)
                    .leaks(launched % 6 == 1)
                    .build();
                // Most runs have counters by the first reading; some are still
                // starting and have none.
                if !launched.is_multiple_of(5) {
                    record_counters(&db, shape, &run, at);
                }
                *worker = Some(run);
            }
        }
        // The allowance never resets here, so the reading may pass 100%.
        let reading = if shape.whole_percent { used.floor() } else { used };
        db.driver_quota_insert(&DriverQuotaEntry {
            driver: shape.slug.to_owned(),
            observed_at_epoch_s: at,
            outcome: DriverQuotaOutcome::Reading(
                DriverQuotaReading::builder()
                    .used_percent(reading)
                    .window(DriverQuotaWindow::Weekly)
                    .resets_at_epoch_s(START + 30 * 86_400)
                    .source("test")
                    .build(),
            ),
        })
        .unwrap();
    }
    let until = START + TICKS * TICK_SECONDS;
    let samples = db.driver_quota_samples_with_ids_in_range(START, until).unwrap();
    let captures = db.quota_token_captures(START, until).unwrap();
    (build_quota_history(&samples, &captures), flaws)
}

fn fit(shape: DriverShape) -> QuotaSeriesCalibration {
    let (history, flaws) = recorded_history(shape);
    assert!(flaws.leaked >= 3 && flaws.never_launched >= 3, "{flaws:?}");
    let mut series = calibrate(&history).series;
    assert_eq!(series.len(), 1, "one allowance was read");
    series.remove(0)
}

fn assert_calibrated(series: &QuotaSeriesCalibration, expected: [Option<f64>; 4], tolerance: f64) {
    assert_eq!(series.status, QuotaCalibrationStatus::Calibrated, "{series:#?}");
    let incomplete = f64::from(series.intervals.tokens_incomplete) / f64::from(series.intervals.total);
    assert!(
        incomplete > 0.0 && incomplete < 0.15,
        "only intervals with a starting run are incomplete: {:#?}",
        series.intervals
    );
    for (weight, expected) in series.weights.iter().zip(expected) {
        let Some(expected) = expected else {
            assert_eq!(weight.status, QuotaClassWeightStatus::NotReported, "{series:#?}");
            assert_eq!(weight.points_per_million_tokens, None);
            continue;
        };
        let fitted = weight.points_per_million_tokens.expect("calibrated weight");
        assert!(
            (fitted - expected).abs() <= tolerance * expected,
            "{}: fitted {fitted}, expected {expected}",
            weight.class.as_str()
        );
    }
}

#[test]
fn a_driver_that_reports_every_class_calibrates_from_recorded_runs() {
    let series = fit(DriverShape {
        slug: "claude",
        cache_write_share: 1.0,
        writes_cache: true,
        gross_input: false,
        whole_percent: true,
    });
    assert_calibrated(&series, WEIGHTS.map(Some), 0.25);
}

#[test]
fn a_driver_that_reports_cache_writes_on_some_runs_calibrates_without_them() {
    let series = fit(DriverShape {
        slug: "codex",
        // Enough intervals carry the figure to pass for a recorded class.
        cache_write_share: 0.8,
        writes_cache: false,
        gross_input: true,
        whole_percent: true,
    });
    assert_eq!(series.weights[2].class, QuotaTokenClass::CacheCreation);
    let [input, output, _, reads] = WEIGHTS.map(Some);
    assert_calibrated(&series, [input, output, None, reads], 0.25);
}

#[test]
fn a_driver_that_never_reports_cache_writes_calibrates_without_them() {
    let series = fit(DriverShape {
        slug: "agy",
        cache_write_share: 0.0,
        writes_cache: false,
        gross_input: false,
        whole_percent: false,
    });
    let [input, output, _, reads] = WEIGHTS.map(Some);
    assert_calibrated(&series, [input, output, None, reads], 1.0e-3);
}
