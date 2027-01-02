//! Event traffic must not starve the periodic recovery backstop.

use tokio::time::Instant;

pub(super) async fn wait(deadline: Instant) {
    tokio::time::sleep_until(deadline).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn continuous_events_do_not_postpone_the_full_sweep() {
        let interval = Duration::from_secs(60);
        let deadline = Instant::now() + interval;
        let mut events = 0;
        loop {
            tokio::select! {
                biased;
                _ = wait(deadline) => break,
                _ = std::future::ready(()) => events += 1,
            }
            assert!(Instant::now() < deadline + interval, "events starved recovery");
            tokio::time::advance(Duration::from_secs(5)).await;
        }
        assert!(events > 0);
    }
}
