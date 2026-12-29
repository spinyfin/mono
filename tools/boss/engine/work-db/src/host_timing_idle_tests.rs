use super::*;
use boss_host_suspension::FakeHostClock;
use std::time::Duration;

const START: i64 = 1_800_000_000_000;

struct Fixture {
    db: WorkDb,
    clock: FakeHostClock,
    session: String,
    last_id: String,
    last: HostClockSample,
}

impl Fixture {
    fn new() -> Self {
        let db = WorkDb::open_in_memory().unwrap();
        let clock = FakeHostClock::new(LOCAL_HOST_ID, "boot", START);
        let last = clock.sample().unwrap();
        let opened = db
            .begin_engine_host_session(OpenEngineHostSession::builder().sample(last.clone()).build())
            .unwrap();
        Self {
            db,
            clock,
            session: opened.session.id,
            last_id: opened.startup_sample_id,
            last,
        }
    }

    fn persist(&mut self, gap: bool) {
        let sample = self.clock.sample().unwrap();
        let outcome = (!gap).then(|| evaluate_bracket(&self.last, &sample, &BracketConfig::default()));
        let stored = self
            .db
            .persist_host_timing_step(
                PersistHostTimingStep::builder()
                    .session_id(&self.session)
                    .sample(sample.clone())
                    .trigger(HostClockSampleTrigger::Periodic)
                    .maybe_start_sample_id((!gap).then(|| self.last_id.clone()))
                    .maybe_outcome(outcome)
                    .build(),
            )
            .unwrap();
        self.last_id = stored.sample_id;
        self.last = sample;
    }

    fn idle(&self) -> ObservedHostIdle {
        self.db.observed_host_idle_since(START, &self.clock).unwrap()
    }
}

#[test]
fn hour_with_three_awake_minutes_does_not_clear_idle_limit() {
    let f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(180));
    f.clock.advance_asleep(Duration::from_secs(3420));
    let idle = f.idle();
    assert_eq!(idle.wall_idle_secs, 3600);
    assert_eq!(idle.awake_idle_secs, 180);
}

#[test]
fn thirty_one_observed_awake_minutes_clear_idle_limit() {
    let f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(1860));
    let idle = f.idle();
    assert_eq!(idle.awake_idle_secs, 1860);
    assert!(!idle.wake_grace);
    assert_eq!(idle.unknown_ms, 0);
}

#[test]
fn fresh_read_detects_sleep_after_classification_without_periodic_sample() {
    let f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(1860));
    assert!(!f.idle().wake_grace);
    f.clock.advance_asleep(Duration::from_secs(3600));
    assert!(f.idle().wake_grace);
    assert_eq!(f.idle().awake_idle_secs, 1860);
}

#[test]
fn first_sweep_after_persisted_wake_has_grace_then_expires() {
    let mut f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(1860));
    f.clock.advance_asleep(Duration::from_secs(3600));
    f.persist(false);
    assert!(f.idle().wake_grace);
    f.clock
        .advance_awake(Duration::from_secs(STALE_WORKER_WAKE_GRACE_SECS as u64));
    assert!(!f.idle().wake_grace);
    assert_eq!(f.idle().awake_idle_secs, 1920);
}

#[test]
fn repeated_short_wakes_accumulate_without_counting_sleep() {
    let mut f = Fixture::new();
    for _ in 0..10 {
        f.clock.advance_asleep(Duration::from_secs(600));
        f.persist(false);
        f.clock.advance_awake(Duration::from_secs(180));
        f.persist(false);
    }
    let idle = f.idle();
    assert_eq!(idle.awake_idle_secs, 1800);
    assert_eq!(idle.wall_idle_secs, 7800);
    assert!(!idle.wake_grace);
    f.clock.advance_awake(Duration::from_secs(1));
    assert_eq!(f.idle().awake_idle_secs, 1801);
}

#[test]
fn missing_history_is_excluded_but_later_awake_time_still_accumulates() {
    let mut f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(3600));
    f.persist(true);
    assert_eq!(f.idle().awake_idle_secs, 0);
    assert_eq!(f.idle().unknown_ms, 3_600_000);
    f.clock.advance_awake(Duration::from_secs(1860));
    f.persist(false);
    assert_eq!(f.idle().awake_idle_secs, 1860);
    assert_eq!(f.idle().unknown_ms, 3_600_000);
}

#[test]
fn activity_inside_sleep_bracket_uses_lower_bound_not_proration() {
    let f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(1860));
    f.clock.advance_asleep(Duration::from_secs(3600));
    let idle = f.db.observed_host_idle_since(START + 1_800_000, &f.clock).unwrap();
    assert_eq!(idle.awake_idle_secs, 60);
}

#[test]
fn discontinuity_does_not_permanently_exempt_worker() {
    let mut f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(100));
    f.clock.step_wall_clock_ms(3_600_000);
    f.persist(false);
    assert_eq!(f.idle().awake_idle_secs, 0);
    f.clock.advance_awake(Duration::from_secs(1860));
    f.persist(false);
    assert_eq!(f.idle().awake_idle_secs, 1860);
}

#[test]
fn backward_wall_step_does_not_block_later_awake_accounting() {
    let mut f = Fixture::new();
    for _ in 0..7 {
        f.clock.advance_awake(Duration::from_secs(15));
        f.persist(false);
    }
    f.clock.step_wall_clock_ms(-3_600_000);
    f.persist(false);
    f.clock.advance_awake(Duration::from_secs(1860));
    f.persist(false);
    let idle = f.idle();
    assert!(
        idle.awake_idle_secs >= 1800,
        "current continuity segment must accumulate post-step awake time before wall time catches up; got {idle:?}"
    );
}

#[test]
fn small_wall_drift_does_not_count_as_awake_time() {
    let f = Fixture::new();
    f.clock.advance_awake(Duration::from_secs(1800));
    f.clock.step_wall_clock_ms(1000);
    assert_eq!(f.idle().wall_idle_secs, 1801);
    assert_eq!(f.idle().awake_idle_secs, 1800);
}
