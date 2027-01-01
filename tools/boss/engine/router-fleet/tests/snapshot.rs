//! Seeded histories for the stored-state fleet snapshot adapter.

use boss_engine_driver::DriverCredentialsUnavailable;
use boss_engine_router::{AllowanceId, SampleStatus, WindowRole};
use boss_engine_router_fleet::load_fleet_snapshot;
use boss_protocol::{
    CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, ClaudeUsageCredits, CreateChoreInput, CreateExecutionInput,
    CreateProductInput, DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE,
    DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK, DRIVER_SLUG_KIRO, DriverCreditState, DriverQuotaEntry, DriverQuotaFailureKind,
    DriverQuotaLimit, DriverQuotaOutcome, DriverQuotaReading, DriverQuotaSnapshot, DriverQuotaWindow,
    DriverTrafficSplit, ExecutionKind, ExecutionStatus,
};
use boss_work_db::{CLI_ADMISSION_RETRY_SECS, WorkDb};
use boss_work_db_fixtures::WorkDbFixtures;

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn all_on_split() -> DriverTrafficSplit {
    DriverTrafficSplit {
        claude: 15,
        codex: 20,
        grok: 15,
        agy: 15,
        agy_3p: 10,
        kiro: 10,
        bedrock: 10,
        openrouter: 5,
    }
}

fn open_db() -> WorkDb {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(all_on_split()).unwrap();
    db
}

fn sql(db: &WorkDb, query: &str) {
    db.connect().unwrap().execute_batch(query).unwrap();
}

fn insert(db: &WorkDb, entry: DriverQuotaEntry) {
    db.driver_quota_insert(&entry).unwrap();
}

fn snapshot_now(db: &WorkDb, now: i64, entries: Vec<DriverQuotaEntry>) {
    db.record_quota_snapshot(
        &DriverQuotaSnapshot {
            entries,
            generated_at_epoch_s: Some(now),
            ..Default::default()
        },
        now,
    )
    .unwrap();
}

fn reading(driver: &str, at: i64, windows: Vec<DriverQuotaLimit>) -> DriverQuotaEntry {
    DriverQuotaEntry {
        driver: driver.to_owned(),
        observed_at_epoch_s: at,
        outcome: DriverQuotaOutcome::Reading(DriverQuotaReading::from_windows(windows, 0)),
    }
}

fn unavailable(driver: &str, at: i64) -> DriverQuotaEntry {
    DriverQuotaEntry {
        driver: driver.to_owned(),
        observed_at_epoch_s: at,
        outcome: DriverQuotaOutcome::Unavailable {
            kind: DriverQuotaFailureKind::Timeout,
            reason: "probe timed out".into(),
        },
    }
}

fn percent_window(id: &str, used: f64, reset: Option<i64>, applies: bool) -> DriverQuotaLimit {
    DriverQuotaLimit::builder()
        .id(id)
        .label(id)
        .applies_to_dispatch(applies)
        .used_percent(used)
        .window(DriverQuotaWindow::Other { minutes: 300 })
        .maybe_resets_at_epoch_s(reset)
        .source("test")
        .build()
}

fn kiro_plan(at: i64, used: f64, total: f64, percent: f64, reset: &str) -> DriverQuotaEntry {
    let mut entry = reading(
        DRIVER_SLUG_KIRO,
        at,
        vec![
            DriverQuotaLimit::builder()
                .id("plan-credits")
                .label(format!("Plan credits ({used} of {total})"))
                .applies_to_dispatch(false)
                .used_percent(percent)
                .window(DriverQuotaWindow::Other { minutes: 0 })
                .resets_at_text(reset)
                .source("test")
                .used_amount(used)
                .limit_amount(total)
                .build(),
        ],
    );
    if let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome {
        reading.display_only_reason = Some("Plan credits only; trial and add-on credits may extend usage.".into());
    }
    entry
}

fn product_chore(db: &WorkDb, name: &str) -> (String, String) {
    let product = db
        .create_product(
            CreateProductInput::builder()
                .name(name)
                .repo_remote_url("https://github.com/test/repo")
                .build(),
        )
        .unwrap();
    let chore = db
        .fixture_chore(
            CreateChoreInput::builder()
                .product_id(product.id.clone())
                .name(name)
                .build(),
        )
        .unwrap();
    (product.id, chore.id)
}

fn ready_execution(db: &WorkDb, name: &str, driver: &str) -> String {
    let (_, chore_id) = product_chore(db, name);
    let execution = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(chore_id)
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    db.record_execution_launch_config(&execution.id, driver, "model", None)
        .unwrap();
    execution.id
}

fn live_execution(db: &WorkDb, name: &str, driver: &str, started_at: i64) -> String {
    let id = ready_execution(db, name, driver);
    db.start_execution_run(&id, "agent", "repo", "lease", "workspace", "/tmp/workspace")
        .unwrap();
    sql(
        db,
        &format!("UPDATE work_executions SET driver='{driver}', started_at='{started_at}' WHERE id='{id}'"),
    );
    id
}

fn finished_execution(db: &WorkDb, name: &str, driver: &str, started_at: i64, finished_at: i64) -> String {
    let id = live_execution(db, name, driver, started_at);
    sql(
        db,
        &format!(
            "UPDATE work_executions SET status='completed', started_at='{started_at}', finished_at='{finished_at}' WHERE id='{id}'"
        ),
    );
    id
}

#[test]
fn empty_store_lists_every_fleet_driver_without_windows_or_holds() {
    let db = open_db();
    let now = now();
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    for slug in &DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
        let state = &fleet.drivers[*slug];
        assert!(state.enabled, "{slug}");
        assert!(state.windows.is_empty(), "{slug}");
        assert!(state.holds.is_empty(), "{slug}");
        assert_eq!(state.running, 0, "{slug}");
    }
    assert!(fleet.burn_intervals.is_empty());
    assert!(fleet.admission.entries.is_empty());
    let bedrock = fleet.drivers[DRIVER_SLUG_BEDROCK].concurrency.as_ref().unwrap();
    assert_eq!((bedrock.limit, bedrock.occupancy), (1, 0));
    assert_eq!(fleet.drivers[DRIVER_SLUG_KIRO].concurrency, None);
}

#[test]
fn kiro_plan_retains_milli_amounts_and_date_reset_as_pacing_without_a_hold() {
    let db = open_db();
    let now = now();
    let entry = kiro_plan(now - 30, 20.07, 9326.0, 100.0, "2027-01-01");
    insert(&db, entry.clone());
    snapshot_now(&db, now, vec![entry]);

    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let kiro = &fleet.drivers[DRIVER_SLUG_KIRO];
    assert!(kiro.holds.is_empty(), "{:?}", kiro.holds);
    assert_eq!(kiro.windows.len(), 1);
    let window = &kiro.windows[0];
    assert_eq!(window.id, "plan-credits");
    assert_eq!(window.allowance, AllowanceId::KiroPlan);
    assert_eq!(window.role, WindowRole::Pacing);
    assert_eq!(window.used_bps, 10_000);
    assert_eq!(window.credits_used_milli, Some(20_070));
    assert_eq!(window.credits_total_milli, Some(9_326_000));
    assert_eq!(window.extra_credits_milli, 0);
    assert!(!window.extra_credits_measured);
    assert_eq!(window.resets_at_date.as_deref(), Some("2027-01-01"));
    assert!(window.reset_is_bound);
    assert_eq!(window.resets_at_epoch_s, None);
    assert_eq!(window.status, SampleStatus::Fresh);
}

#[test]
fn kiro_keeps_the_last_usable_plan_reading_after_a_later_failure() {
    let db = open_db();
    let now = now();
    insert(&db, kiro_plan(now - 120, 20.07, 9326.0, 0.2, "2027-01-01"));
    insert(&db, unavailable(DRIVER_SLUG_KIRO, now - 10));
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let window = &fleet.drivers[DRIVER_SLUG_KIRO].windows[0];
    assert_eq!(window.credits_used_milli, Some(20_070));
    assert_eq!(window.status, SampleStatus::Fresh);
}

#[test]
fn a_failed_latest_sample_keeps_unreset_windows_as_stale_for_non_kiro_drivers() {
    let db = open_db();
    let now = now();
    insert(
        &db,
        reading(
            DRIVER_SLUG_CLAUDE,
            now - 120,
            vec![
                percent_window("weekly", 97.0, Some(now + 3_600), true),
                percent_window("elapsed", 40.0, Some(now - 60), true),
            ],
        ),
    );
    insert(&db, unavailable(DRIVER_SLUG_CLAUDE, now - 10));
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let windows = &fleet.drivers[DRIVER_SLUG_CLAUDE].windows;
    assert_eq!(windows.len(), 1, "{windows:?}");
    assert_eq!(windows[0].id, "weekly");
    assert_eq!(windows[0].used_bps, 9_700);
    assert_eq!(windows[0].status, SampleStatus::Stale);

    let later = load_fleet_snapshot(&db, now + 3_600).unwrap();
    assert!(later.drivers[DRIVER_SLUG_CLAUDE].windows.is_empty());
}

#[test]
fn a_carried_over_window_without_a_reset_expires_after_its_length() {
    let db = open_db();
    let now = now();
    insert(
        &db,
        reading(
            DRIVER_SLUG_CODEX,
            now - 120,
            vec![percent_window("five-hour", 100.0, None, true)],
        ),
    );
    insert(&db, unavailable(DRIVER_SLUG_CODEX, now - 10));
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    assert_eq!(fleet.drivers[DRIVER_SLUG_CODEX].windows.len(), 1);
    let later = load_fleet_snapshot(&db, now + 300 * 60).unwrap();
    assert!(later.drivers[DRIVER_SLUG_CODEX].windows.is_empty());
}

#[test]
fn burn_intervals_flag_an_elapsed_reset_and_an_unexplained_drop() {
    let db = open_db();
    let now = now();
    for (driver, reset) in [(DRIVER_SLUG_CLAUDE, Some(now - 600)), (DRIVER_SLUG_GROK, None)] {
        for (at, used) in [(now - 120, 92.0), (now - 30, 3.0)] {
            insert(
                &db,
                reading(driver, at, vec![percent_window("weekly", used, reset, true)]),
            );
        }
    }
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    assert_eq!(fleet.burn_intervals.len(), 2);
    assert!(fleet.burn_intervals.iter().all(|interval| interval.crossed_reset));
}

#[test]
fn waiting_human_launches_count_as_running_and_accrue_worker_seconds() {
    let db = open_db();
    let now = now();
    insert(
        &db,
        reading(
            DRIVER_SLUG_CLAUDE,
            now - 300,
            vec![percent_window("weekly", 10.0, Some(now + 3_600), true)],
        ),
    );
    let id = live_execution(&db, "waiting", DRIVER_SLUG_CLAUDE, now - 600);
    sql(
        &db,
        &format!("UPDATE work_executions SET status='waiting_human' WHERE id='{id}'"),
    );
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let claude = &fleet.drivers[DRIVER_SLUG_CLAUDE];
    assert_eq!(claude.running, 1);
    assert_eq!(claude.worker_seconds_since_reading, 300);
}

#[test]
fn missing_and_stale_samples_are_empty_or_marked_stale() {
    let db = open_db();
    let now = now();
    insert(
        &db,
        reading(
            DRIVER_SLUG_CODEX,
            now - 16 * 60,
            vec![percent_window("weekly", 8.0, Some(now + 3_600), true)],
        ),
    );
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    assert!(fleet.drivers[DRIVER_SLUG_GROK].windows.is_empty());
    assert_eq!(fleet.drivers[DRIVER_SLUG_CODEX].windows[0].status, SampleStatus::Stale);
}

#[test]
fn unused_gemini_bucket_without_a_reset_is_a_sentinel() {
    let db = open_db();
    let now = now();
    insert(
        &db,
        reading(
            DRIVER_SLUG_AGY,
            now - 30,
            vec![percent_window("gemini-5h", 0.0, None, true)],
        ),
    );
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let window = &fleet.drivers[DRIVER_SLUG_AGY].windows[0];
    assert_eq!(window.status, SampleStatus::ResetSentinel);
    assert_eq!(window.allowance, AllowanceId::Gemini);
}

#[test]
fn gemini_hold_is_inherited_by_agy_3p_and_windows_are_not_copied() {
    let db = open_db();
    let now = now();
    let reset = now + 3_600;
    let gemini = reading(
        DRIVER_SLUG_AGY,
        now - 30,
        vec![percent_window("gemini-weekly", 100.0, Some(reset), true)],
    );
    let third = reading(
        DRIVER_SLUG_AGY_3P,
        now - 30,
        vec![percent_window("3p-weekly", 40.0, Some(reset), true)],
    );
    insert(&db, gemini.clone());
    insert(&db, third.clone());
    snapshot_now(&db, now, vec![gemini, third]);

    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let agy = &fleet.drivers[DRIVER_SLUG_AGY];
    let agy_3p = &fleet.drivers[DRIVER_SLUG_AGY_3P];
    assert_eq!(agy.windows.len(), 1);
    assert_eq!(agy.windows[0].allowance, AllowanceId::Gemini);
    assert_eq!(agy_3p.windows.len(), 1);
    assert_eq!(agy_3p.windows[0].allowance, AllowanceId::ThirdParty);
    assert!(agy.holds.iter().any(|hold| hold.reason.contains("quota exhausted")));
    assert_eq!(agy.holds.len(), agy_3p.holds.len());
    assert_eq!(agy.holds[0].reason, agy_3p.holds[0].reason);
    assert_eq!(agy.holds[0].next_eligible_at, Some(reset));
}

#[test]
fn third_party_hold_leaves_native_gemini_open() {
    let db = open_db();
    let now = now();
    let reset = now + 3_600;
    let gemini = reading(
        DRIVER_SLUG_AGY,
        now - 30,
        vec![percent_window("gemini-weekly", 40.0, Some(reset), true)],
    );
    let third = reading(
        DRIVER_SLUG_AGY_3P,
        now - 30,
        vec![percent_window("3p-weekly", 100.0, Some(reset), true)],
    );
    insert(&db, gemini.clone());
    insert(&db, third.clone());
    snapshot_now(&db, now, vec![gemini, third]);

    let fleet = load_fleet_snapshot(&db, now).unwrap();
    assert!(fleet.drivers[DRIVER_SLUG_AGY].holds.is_empty());
    assert!(
        fleet.drivers[DRIVER_SLUG_AGY_3P]
            .holds
            .iter()
            .any(|hold| hold.reason.contains("quota exhausted"))
    );
}

#[test]
fn credential_and_cli_refusals_are_preserved() {
    let db = open_db();
    let now = now();
    let execution = ready_execution(&db, "credential", DRIVER_SLUG_AGY);
    db.record_credential_launch_failure(
        &execution,
        &anyhow::Error::new(DriverCredentialsUnavailable::new(DRIVER_SLUG_AGY, "missing login")),
    )
    .unwrap();
    db.record_driver_cli_admission(DRIVER_SLUG_KIRO, Some("signed out"))
        .unwrap();

    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let agy_hold = fleet.drivers[DRIVER_SLUG_AGY]
        .holds
        .iter()
        .find(|hold| hold.reason.contains("missing login"))
        .unwrap();
    assert_eq!(agy_hold.next_eligible_at, None);
    assert!(
        fleet.drivers[DRIVER_SLUG_AGY_3P]
            .holds
            .iter()
            .any(|hold| hold.reason.contains("missing login"))
    );
    assert!(fleet.drivers[DRIVER_SLUG_CLAUDE].holds.is_empty());
    let cli = fleet.drivers[DRIVER_SLUG_KIRO]
        .holds
        .iter()
        .find(|hold| hold.reason.contains("signed out"))
        .unwrap();
    assert_eq!(cli.next_eligible_at, Some(now + CLI_ADMISSION_RETRY_SECS));
}

#[test]
fn shared_gemini_worker_hours_count_agy_3p_as_auxiliary() {
    let db = open_db();
    let now = now();
    let start = now - 600;
    let end = now - 300;
    insert(
        &db,
        reading(
            DRIVER_SLUG_AGY,
            start,
            vec![percent_window("gemini-weekly", 10.0, Some(now + 3_600), true)],
        ),
    );
    insert(
        &db,
        reading(
            DRIVER_SLUG_AGY,
            end,
            vec![percent_window("gemini-weekly", 10.0, Some(now + 3_600), true)],
        ),
    );
    live_execution(&db, "agy-3p live", DRIVER_SLUG_AGY_3P, start + 100);
    finished_execution(&db, "agy native", DRIVER_SLUG_AGY, start + 50, start + 200);

    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let interval = fleet
        .burn_intervals
        .iter()
        .find(|interval| interval.allowance == AllowanceId::Gemini && interval.window_id == "gemini-weekly")
        .unwrap();
    assert_eq!(interval.start_epoch_s, start);
    assert_eq!(interval.end_epoch_s, end);
    assert_eq!(interval.start_used_bps, interval.end_used_bps);
    assert!(!interval.crossed_reset);
    assert!(!interval.crossed_billing_period);
    assert_eq!(interval.native_worker_seconds, 150);
    assert_eq!(interval.auxiliary_worker_seconds, 200);
    assert_eq!(fleet.drivers[DRIVER_SLUG_AGY_3P].running, 1);
    assert_eq!(fleet.drivers[DRIVER_SLUG_AGY].running, 0);
}

#[test]
fn kiro_billing_period_change_marks_the_burn_interval() {
    let db = open_db();
    let now = now();
    insert(&db, kiro_plan(now - 120, 20.07, 9326.0, 0.2, "2027-01-01"));
    insert(&db, kiro_plan(now - 30, 2597.52, 9326.0, 27.9, "2027-02-01"));
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let interval = fleet
        .burn_intervals
        .iter()
        .find(|interval| interval.allowance == AllowanceId::KiroPlan)
        .unwrap();
    assert!(interval.crossed_billing_period);
    assert_eq!(interval.start_credits_milli, Some(20_070));
    assert_eq!(interval.end_credits_milli, Some(2_597_520));
}

#[test]
fn demand_bands_follow_work_class_and_critical_priority() {
    let db = open_db();
    let now = now();
    let start_id = ready_execution(&db, "start band", DRIVER_SLUG_CLAUDE);
    sql(
        &db,
        &format!("UPDATE work_executions SET driver='claude', status='ready' WHERE id='{start_id}'"),
    );

    let finish_id = ready_execution(&db, "review finish", DRIVER_SLUG_CLAUDE);
    sql(
        &db,
        &format!("UPDATE work_executions SET driver='claude', kind='pr_review', status='ready' WHERE id='{finish_id}'"),
    );

    let background_id = ready_execution(&db, "post merge", DRIVER_SLUG_CLAUDE);
    sql(
        &db,
        &format!(
            "UPDATE work_executions SET driver='claude', kind='pr_review', created_via='{CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX}x', status='ready' WHERE id='{background_id}'"
        ),
    );

    let (_, critical_chore) = product_chore(&db, "critical");
    let critical = db
        .create_execution(
            CreateExecutionInput::builder()
                .work_item_id(critical_chore.clone())
                .kind(ExecutionKind::ChoreImplementation)
                .status(ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    sql(
        &db,
        &format!(
            "UPDATE tasks SET priority='critical' WHERE id='{critical_chore}';
             UPDATE work_executions SET driver='claude', status='queued' WHERE id='{}'",
            critical.id
        ),
    );

    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let claude = &fleet.drivers[DRIVER_SLUG_CLAUDE];
    assert_eq!(claude.queued_start, 1, "{claude:?}");
    assert_eq!(claude.queued_finish, 2, "{claude:?}");
    assert_eq!(claude.queued_background, 1, "{claude:?}");
}

#[test]
fn claude_usage_credits_cover_a_plan_hold() {
    let db = open_db();
    let now = now();
    let reset = now + 3_600;
    let mut entry = reading(
        DRIVER_SLUG_CLAUDE,
        now - 30,
        vec![percent_window("weekly", 100.0, Some(reset), true)],
    );
    if let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome {
        reading.credits = Some(DriverCreditState {
            claude: Some(ClaudeUsageCredits {
                remaining_usd_cents: Some(250),
                payable: Some(true),
            }),
            codex: None,
            enabled: Some(true),
            remaining_credits: None,
        });
    }
    insert(&db, entry.clone());
    snapshot_now(&db, now, vec![entry]);
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    assert!(
        fleet.drivers[DRIVER_SLUG_CLAUDE].holds.is_empty(),
        "{:?}",
        fleet.drivers[DRIVER_SLUG_CLAUDE].holds
    );
    assert_eq!(fleet.drivers[DRIVER_SLUG_CLAUDE].windows[0].used_bps, 10_000);
}

#[test]
fn agy_credits_cover_a_gemini_plan_hold() {
    let db = open_db();
    let now = now();
    let reset = now + 3_600;
    let mut entry = reading(
        DRIVER_SLUG_AGY,
        now - 30,
        vec![percent_window("gemini-weekly", 100.0, Some(reset), true)],
    );
    if let DriverQuotaOutcome::Reading(reading) = &mut entry.outcome {
        reading.credits = Some(DriverCreditState {
            claude: None,
            codex: None,
            enabled: Some(true),
            remaining_credits: Some(20_000),
        });
    }
    insert(&db, entry.clone());
    snapshot_now(&db, now, vec![entry]);
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    assert!(
        fleet.drivers[DRIVER_SLUG_AGY].holds.is_empty(),
        "{:?}",
        fleet.drivers[DRIVER_SLUG_AGY].holds
    );
    assert!(fleet.drivers[DRIVER_SLUG_AGY_3P].holds.is_empty());
}

#[test]
fn bedrock_occupancy_and_kill_switch() {
    let db = open_db();
    let now = now();
    live_execution(&db, "bedrock live", DRIVER_SLUG_BEDROCK, now - 10);
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let cap = fleet.drivers[DRIVER_SLUG_BEDROCK].concurrency.as_ref().unwrap();
    assert_eq!((cap.limit, cap.occupancy), (1, 1));
    assert!(cap.at_limit());
    assert!(fleet.drivers[DRIVER_SLUG_BEDROCK].enabled);

    db.set_metadata("bedrock_traffic_allocation", "false").unwrap();
    let off = load_fleet_snapshot(&db, now).unwrap();
    assert!(!off.drivers[DRIVER_SLUG_BEDROCK].enabled);
}

#[test]
fn skipped_failed_samples_are_not_burn_endpoints() {
    let db = open_db();
    let now = now();
    insert(
        &db,
        reading(
            DRIVER_SLUG_GROK,
            now - 180,
            vec![percent_window("weekly", 4.0, Some(now + 3_600), true)],
        ),
    );
    insert(&db, unavailable(DRIVER_SLUG_GROK, now - 90));
    insert(
        &db,
        reading(
            DRIVER_SLUG_GROK,
            now - 20,
            vec![percent_window("weekly", 6.0, Some(now + 3_600), true)],
        ),
    );
    let fleet = load_fleet_snapshot(&db, now).unwrap();
    let grok_intervals: Vec<_> = fleet
        .burn_intervals
        .iter()
        .filter(|interval| interval.allowance == AllowanceId::Grok)
        .collect();
    assert_eq!(grok_intervals.len(), 1);
    assert_eq!(grok_intervals[0].start_epoch_s, now - 180);
    assert_eq!(grok_intervals[0].end_epoch_s, now - 20);
}

mod regressions;

#[test]
fn route_driver_switches_control_the_fleet_state() {
    let db = open_db();
    db.set_router_flags([("route_driver_kiro", false)]).unwrap();
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    assert!(!fleet.drivers[DRIVER_SLUG_KIRO].enabled);
    assert!(fleet.drivers[DRIVER_SLUG_CLAUDE].enabled);

    // An unset switch is derived from the split on every read.
    db.set_router_flags([]).unwrap();
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    assert!(fleet.drivers[DRIVER_SLUG_KIRO].enabled);

    sql(
        &db,
        "INSERT INTO metadata(key,value) VALUES ('bedrock_traffic_allocation','false') \
         ON CONFLICT(key) DO UPDATE SET value='false'",
    );
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    assert!(!fleet.drivers[DRIVER_SLUG_BEDROCK].enabled);
}

#[test]
fn bedrock_allocation_off_disables_an_explicitly_on_switch() {
    let db = open_db();
    db.set_router_flags([("route_driver_bedrock", true)]).unwrap();
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    assert!(fleet.drivers[DRIVER_SLUG_BEDROCK].enabled);

    sql(
        &db,
        "INSERT INTO metadata(key,value) VALUES ('bedrock_traffic_allocation','false') \
         ON CONFLICT(key) DO UPDATE SET value='false'",
    );
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    assert!(!fleet.drivers[DRIVER_SLUG_BEDROCK].enabled);
}

#[test]
fn unset_switches_track_split_edits_in_the_adapter() {
    let db = WorkDb::open_in_memory().unwrap();
    db.set_driver_traffic_split(DriverTrafficSplit {
        claude: 60,
        codex: 10,
        grok: 0,
        agy: 0,
        agy_3p: 0,
        kiro: 20,
        bedrock: 10,
        openrouter: 0,
    })
    .unwrap();
    db.set_router_flags([]).unwrap();
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    assert!(fleet.drivers[DRIVER_SLUG_KIRO].enabled);
    assert!(fleet.drivers[DRIVER_SLUG_BEDROCK].enabled);
    assert!(!fleet.drivers[DRIVER_SLUG_AGY_3P].enabled);

    db.set_driver_traffic_split(DriverTrafficSplit {
        claude: 100,
        codex: 0,
        grok: 0,
        agy: 0,
        agy_3p: 0,
        kiro: 0,
        bedrock: 0,
        openrouter: 0,
    })
    .unwrap();
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    assert!(!fleet.drivers[DRIVER_SLUG_KIRO].enabled);
}

#[test]
fn a_switched_off_candidate_is_rejected_with_the_switch_reason() {
    let db = open_db();
    db.set_router_flags([("route_driver_kiro", false)]).unwrap();
    let fleet = load_fleet_snapshot(&db, now()).unwrap();
    let request = boss_engine_router::RouteRequest::builder()
        .work_item_id("switch-off")
        .decided_at("2026-12-30T00:00:00Z")
        .mode(boss_engine_router::DecisionMode::Shadow)
        .work(
            boss_engine_router::WorkContext::builder()
                .execution_kind(ExecutionKind::TaskImplementation)
                .task_kind(boss_protocol::TaskKind::Task)
                .build(),
        )
        .build();
    let decision = boss_engine_router::route(&request, &fleet, &boss_engine_router::Policy::default());
    let candidate = decision
        .candidates
        .iter()
        .find(|candidate| candidate.driver == DRIVER_SLUG_KIRO)
        .unwrap();
    assert_eq!(candidate.verdict, boss_engine_router::Verdict::Rejected);
    assert_eq!(candidate.rejection, Some(boss_engine_router::Rejection::SwitchedOff));
    assert_eq!(candidate.reason.as_deref(), Some("routing switch is off"));
}
