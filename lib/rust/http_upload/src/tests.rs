use super::*;

fn config() -> UploadConfig {
    UploadConfig {
        progress_interval: Duration::from_secs(1),
        low_speed_window: Duration::from_secs(3),
        response_timeout: Duration::from_secs(10),
        overall_timeout: Some(Duration::from_secs(20)),
        min_bytes_per_second: 1000,
        ..Default::default()
    }
}
#[tokio::test(start_paused = true)]
async fn reports_idle_body_and_response_stalls_as_distinct_phases() {
    for sent in [0, 100] {
        let error = observe::<()>(
            "test",
            &config(),
            &AtomicU64::new(sent),
            100,
            Instant::now(),
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(
            error.contains(if sent == 0 {
                "sending body"
            } else {
                "awaiting server response"
            }),
            "{error}"
        );
    }
}
#[tokio::test(start_paused = true)]
async fn completed_body_can_await_response_longer_than_low_speed_window() {
    let config = config();
    let result = observe("test", &config, &AtomicU64::new(100), 100, Instant::now(), async {
        tokio::time::sleep(config.low_speed_window * 2).await;
        Ok(42)
    })
    .await
    .unwrap();
    assert_eq!(result, 42);
}
#[tokio::test(start_paused = true)]
async fn overall_deadline_cancels_even_when_body_keeps_progressing() {
    let config = UploadConfig {
        overall_timeout: Some(Duration::from_secs(2)),
        ..config()
    };
    let sent = AtomicU64::new(0);
    let send = async {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            sent.fetch_add(1000, Ordering::Relaxed);
        }
    };
    let error = observe::<()>("test", &config, &sent, 1_000_000, Instant::now(), send)
        .await
        .unwrap_err();
    assert!(error.contains("overall upload deadline"));
}
