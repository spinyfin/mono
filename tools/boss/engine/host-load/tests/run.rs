use std::sync::Mutex;

use anyhow::Result;
use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};
use boss_engine_host_load::*;
use std::sync::Arc;
use std::time::Duration;

#[derive(Default)]
struct FakeProbe(u32);

impl HostProbe for FakeProbe {
    fn logical_cpus(&mut self) -> Result<u32, ProbeError> {
        Ok(4)
    }
    fn load_avg(&mut self) -> Result<[f64; 3], ProbeError> {
        Ok([1.0, 2.0, 3.0])
    }
    fn cpu_ticks(&mut self) -> Result<CpuTicks, ProbeError> {
        self.0 += 10;
        Ok(CpuTicks {
            user: self.0,
            system: 0,
            idle: self.0,
            nice: 0,
        })
    }
    fn vm(&mut self) -> Result<VmReading, ProbeError> {
        Err(ProbeError::kern("host_statistics64(HOST_VM_INFO64)", 4))
    }
    fn mem_total_bytes(&mut self) -> Result<u64, ProbeError> {
        Ok(1 << 30)
    }
    fn mem_pressure_level_pct(&mut self) -> Result<i64, ProbeError> {
        Ok(50)
    }
    fn swap(&mut self) -> Result<SwapReading, ProbeError> {
        Ok(SwapReading {
            total_bytes: 0,
            used_bytes: 0,
        })
    }
}

#[derive(Default)]
struct MemStore {
    samples: Mutex<Vec<HostSample>>,
    prunes: Mutex<Vec<i64>>,
}

impl SampleStore for MemStore {
    fn insert_host_load_sample(&self, sample: &HostSample) -> Result<()> {
        self.samples.lock().unwrap().push(sample.clone());
        Ok(())
    }
    fn prune_host_load_samples(&self, older_than_ms: i64) -> Result<usize> {
        self.prunes.lock().unwrap().push(older_than_ms);
        Ok(0)
    }
}

#[test]
fn config_clamps_interval_and_retention_to_sane_floors() {
    let c = LoopConfig::new(1, 0);
    assert_eq!(c.interval, Duration::from_secs(MIN_INTERVAL_SECONDS));
    assert_eq!(c.retention, Duration::from_secs(24 * 60 * 60));
    let c = LoopConfig::new(60, 7);
    assert_eq!(c.interval, Duration::from_secs(60));
    assert_eq!(c.retention, Duration::from_secs(7 * 24 * 60 * 60));
}

#[tokio::test]
async fn each_tick_observes_and_persists_a_sample_and_prunes_at_startup() {
    let store = Arc::new(MemStore::default());
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_in = observed.clone();
    let observer: SampleObserver = Arc::new(move |s: &HostSample| observed_in.lock().unwrap().push(s.ts_ms));

    let registry = CallbackRegistry::for_fixtures();
    let handle =
        registry.sync_scope(|| spawn_sampler(FakeProbe::default(), store.clone(), observer, LoopConfig::new(60, 7)));
    tokio::task::yield_now().await;
    assert!(store.samples.lock().unwrap().is_empty(), "fixture timers stay parked");
    let driver = FixtureDriver::new(registry, Arc::new(StatementCoverage::new()));
    driver.invoke_all().await;
    driver.invoke_all().await;
    driver.invoke_all().await;
    handle.abort();

    let samples = store.samples.lock().unwrap();
    assert_eq!(
        observed.lock().unwrap().as_slice(),
        samples.iter().map(|s| s.ts_ms).collect::<Vec<_>>()
    );
    assert_eq!(samples[0].cpu_busy_pct, None);
    assert_eq!(
        samples[1].cpu_busy_pct,
        Some(50.0),
        "probe history survives between fixture passes"
    );
    // A failed probe call doesn't stop the series.
    assert!(
        samples
            .iter()
            .all(|s| s.load_avg_1m == Some(1.0) && s.mem_used_bytes.is_none())
    );
    // Timestamps advance monotonically.
    assert!(samples.windows(2).all(|w| w[0].ts_ms <= w[1].ts_ms));
    // Retention was enforced on the first tick, and only then (hourly cadence).
    let prunes = store.prunes.lock().unwrap();
    assert_eq!(prunes.len(), 1);
    assert_eq!(prunes[0], samples[0].ts_ms - 7 * 24 * 60 * 60 * 1000);
}

#[derive(Default)]
struct FailingInsertStore {
    inserts: Mutex<usize>,
    prunes: Mutex<Vec<i64>>,
}

impl SampleStore for FailingInsertStore {
    fn insert_host_load_sample(&self, _sample: &HostSample) -> Result<()> {
        *self.inserts.lock().unwrap() += 1;
        anyhow::bail!("disk full");
    }
    fn prune_host_load_samples(&self, older_than_ms: i64) -> Result<usize> {
        self.prunes.lock().unwrap().push(older_than_ms);
        Ok(0)
    }
}

#[tokio::test]
async fn prune_runs_on_the_first_tick_even_when_insert_fails() {
    let store = Arc::new(FailingInsertStore::default());
    let observer: SampleObserver = Arc::new(|_: &HostSample| {});
    let registry = CallbackRegistry::for_fixtures();
    let handle =
        registry.sync_scope(|| spawn_sampler(FakeProbe::default(), store.clone(), observer, LoopConfig::new(60, 7)));
    let driver = FixtureDriver::new(registry, Arc::new(StatementCoverage::new()));
    driver.invoke_all().await;
    handle.abort();

    assert!(*store.inserts.lock().unwrap() >= 1, "insert was still attempted");
    assert_eq!(store.prunes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fixture_sampler_attributes_real_persistence_and_pruning() {
    let directory = tempfile::tempdir().unwrap();
    let db = Arc::new(boss_work_db::WorkDb::open(directory.path().join("host.db")).unwrap());
    let expired = HostSample {
        ts_ms: 1,
        ..HostSample::default()
    };
    db.host_load_insert(&expired).unwrap();
    let observed = Arc::new(Mutex::new(None));
    let capture = observed.clone();
    let registry = CallbackRegistry::for_fixtures();
    let handle = registry.sync_scope(|| {
        spawn_sampler(
            FakeProbe::default(),
            db.clone(),
            Arc::new(move |sample| *capture.lock().unwrap() = Some(sample.clone())),
            LoopConfig::new(60, 7),
        )
    });
    tokio::task::yield_now().await;
    assert_eq!(db.host_load_latest().unwrap(), Some(expired));
    assert!(observed.lock().unwrap().is_none());
    let coverage = Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry.clone(), coverage.clone());
    driver.invoke_all().await;
    coverage.ensure_all_contributed(&registry).unwrap();
    let sample = observed.lock().unwrap().clone().expect("observer called");
    assert_eq!(sample.load_avg_1m, Some(1.0));
    assert_eq!(db.host_load_samples_since(0).unwrap(), vec![sample]);
    handle.abort();
}
