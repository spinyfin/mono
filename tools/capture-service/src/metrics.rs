//! A few counters and gauges, published as a Prometheus textfile.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use capture_runner::ownership::durable_write;

#[derive(Default)]
pub struct Metrics {
    path: Option<PathBuf>,
    /// Series name, including labels, to value.
    series: Mutex<BTreeMap<String, f64>>,
    dirty: AtomicBool,
}

impl Metrics {
    /// With no directory, values are kept but never written.
    pub fn new(directory: Option<PathBuf>) -> Self {
        Self {
            path: directory.map(|d| d.join("capture_service.prom")),
            series: Mutex::default(),
            dirty: AtomicBool::new(false),
        }
    }

    pub fn add(&self, series: &str, amount: f64) {
        *self.lock().entry(series.to_owned()).or_default() += amount;
        self.dirty.store(true, Ordering::Release);
    }

    pub fn set(&self, series: &str, value: f64) {
        if self.lock().insert(series.to_owned(), value) != Some(value) {
            self.dirty.store(true, Ordering::Release);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, f64>> {
        self.series.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn render(&self) -> String {
        let mut text = String::new();
        for (series, value) in self.lock().iter() {
            let _ = writeln!(text, "{series} {value}");
        }
        text
    }

    /// Failing to publish metrics never affects a job.
    pub fn flush(&self) {
        if let Some(path) = &self.path
            && self.dirty.swap(false, Ordering::AcqRel)
            && let Err(error) = durable_write(path, self.render().as_bytes())
        {
            tracing::warn!(%error, "cannot write metrics textfile");
        }
    }
}
