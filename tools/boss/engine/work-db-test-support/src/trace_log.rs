//! Collects log records made on the installing thread.

/// Collects the log records made on the installing thread, for tests that
/// assert the engine logged what it did and why. Each record is one line
/// holding the message and every field as `name=value`.
#[derive(Clone, Default)]
pub struct TraceLog(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl TraceLog {
    /// Capture this thread's records until the returned guard is dropped.
    pub fn install(&self) -> tracing::subscriber::DefaultGuard {
        // `tracing` caches, per callsite, whether any subscriber wants it.
        // While exactly one dispatcher is registered it answers that from
        // the calling thread's default. A callsite first reached on another
        // test's thread, which has no subscriber, is then cached as wanted
        // by nobody, and this thread's records of it are dropped. A second
        // dispatcher that lives as long as the process keeps the answer
        // computed across every live dispatcher instead.
        static SECOND_DISPATCHER: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        SECOND_DISPATCHER.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
        tracing::subscriber::set_default(self.clone())
    }

    /// How many records contain every one of `parts`.
    pub fn count(&self, parts: &[&str]) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| parts.iter().all(|part| line.contains(part)))
            .count()
    }

    /// Whether a record was made that contains every one of `parts`.
    pub fn has(&self, parts: &[&str]) -> bool {
        self.count(parts) > 0
    }
}

impl tracing::Subscriber for TraceLog {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Line(String);
        impl tracing::field::Visit for Line {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = write!(self.0, "{}={:?} ", field.name(), value);
            }
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}
