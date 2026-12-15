//! Event traffic must not starve the periodic recovery backstop.

use tokio::time::{Duration, Instant};

pub(super) async fn wait(deadline: Instant, interval: Duration, enabled: bool) {
    tokio::time::sleep_until(if enabled { deadline } else { Instant::now() + interval }).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn continuous_events_do_not_postpone_the_full_sweep() {
        let interval = Duration::from_secs(60);
        let deadline = Instant::now() + interval;
        let mut events = 0;
        loop {
            tokio::select! {
                biased;
                _ = wait(deadline, interval, true) => break,
                _ = std::future::ready(()) => events += 1,
            }
            assert!(Instant::now() < deadline + interval, "events starved recovery");
            tokio::time::advance(Duration::from_secs(5)).await;
        }
        assert!(events > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_switch_retains_the_event_relative_delay() {
        let interval = Duration::from_millis(30);
        let past_deadline = Instant::now() - interval;
        assert!(
            tokio::time::timeout(Duration::from_millis(5), wait(past_deadline, interval, false))
                .await
                .is_err()
        );
        wait(past_deadline, interval, true).await;
    }
}
