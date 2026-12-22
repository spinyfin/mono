//! Counts SQLite VM work independently of host load.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Progress-handler counter for scale tests of production [`boss_work_db::WorkDb`]
/// connections.
///
/// Install after seeding; this replaces the fixture connection's progress
/// callback until it closes.
pub struct SqliteVmSteps(Arc<AtomicUsize>);

impl SqliteVmSteps {
    /// Count VM instructions on `conn` in 1,000-instruction callbacks.
    pub fn install(conn: &rusqlite::Connection) -> Self {
        let steps = Arc::new(AtomicUsize::new(0));
        let counter = steps.clone();
        conn.progress_handler(
            1_000,
            Some(move || {
                counter.fetch_add(1_000, Ordering::Relaxed);
                false
            }),
        );
        Self(steps)
    }

    /// Work since installation or the last read, rounded to progress callbacks
    /// every 1,000 instructions. Shared across threads using this connection.
    pub fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_db;

    #[test]
    fn progress_callbacks_count_in_thousands_and_take_resets() {
        let (_dir, db) = open_db();
        let conn = db.connect().unwrap();
        let steps = SqliteVmSteps::install(&conn);
        conn.execute_batch(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 20000)
             SELECT SUM(x) FROM c;",
        )
        .unwrap();
        let first = steps.take();
        assert!(
            first >= 1_000,
            "expected at least one 1,000-instruction callback, got {first}"
        );
        assert_eq!(first % 1_000, 0, "callbacks add 1,000 per invocation, got {first}");
        assert_eq!(steps.take(), 0, "take must reset the counter");
    }
}
