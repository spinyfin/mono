use super::*;
use boss_engine_host_load::HostSample;
use boss_protocol::MetricLiveEntry;
use boss_protocol_client_operator::v1::*;
use boss_work_db::GithubApiCallRow;

fn insert_counter(db: &WorkDb, name: &str, value: u64, updated_at_ms: i64, description: &str) {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO metrics_counter (name, value, updated_at_ms, description) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![name, value as i64, updated_at_ms, description],
        )
        .unwrap();
}

fn insert_gauge(db: &WorkDb, name: &str, value: i64, observed_at_ms: i64, description: &str) {
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO metrics_gauge (name, value, observed_at_ms, description) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![name, value, observed_at_ms, description],
        )
        .unwrap();
}

#[tokio::test]
async fn list_metrics_reads_stored_rows_and_filters_by_prefix() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    insert_counter(&fixture.db, "pr_url.hit", 7, 100, "counter");
    insert_gauge(&fixture.db, "pr_url.queue", -3, 200, "gauge");
    insert_counter(&fixture.db, "other.counter", 9, 300, "other");

    let all = clients
        .hosts
        .list_metrics(req(
            ListMetricsRequest {
                prefix: None,
                live: false,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        all.entries.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>(),
        ["other.counter", "pr_url.hit", "pr_url.queue"]
    );
    assert_eq!(all.entries[1].kind, "counter");
    assert_eq!(all.entries[1].value, 7);
    assert_eq!(all.entries[2].kind, "gauge");
    assert_eq!(all.entries[2].value, -3);
    assert!(!all.entries[1].stale);

    let filtered = clients
        .hosts
        .list_metrics(req(
            ListMetricsRequest {
                prefix: Some("pr_url.".into()),
                live: false,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(filtered.entries.len(), 2);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn list_metrics_live_reads_runtime_entries_including_stale() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    *fixture.live_metrics.lock().unwrap() = vec![
        MetricLiveEntry {
            name: "live.counter".into(),
            description: "live".into(),
            kind: "counter".into(),
            value: 11,
            timestamp_ms: 123,
            stale: false,
        },
        MetricLiveEntry {
            name: "live.stale".into(),
            description: "stale".into(),
            kind: "gauge".into(),
            value: -2,
            timestamp_ms: 456,
            stale: true,
        },
    ];
    let response = clients
        .hosts
        .list_metrics(req(
            ListMetricsRequest {
                prefix: None,
                live: true,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.entries.len(), 2);
    assert_eq!(response.entries[0].name, "live.counter");
    assert_eq!(response.entries[0].value, 11);
    assert!(response.entries[1].stale);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn reset_metrics_clears_live_and_stored_values() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    insert_counter(&fixture.db, "reset.counter", 5, 1, "counter");
    insert_gauge(&fixture.db, "reset.gauge", 6, 1, "gauge");
    *fixture.live_metrics.lock().unwrap() = vec![
        MetricLiveEntry {
            name: "reset.counter".into(),
            description: "counter".into(),
            kind: "counter".into(),
            value: 5,
            timestamp_ms: 1,
            stale: false,
        },
        MetricLiveEntry {
            name: "reset.gauge".into(),
            description: "gauge".into(),
            kind: "gauge".into(),
            value: 6,
            timestamp_ms: 1,
            stale: false,
        },
    ];

    let one = clients
        .hosts
        .reset_metrics(req(
            ResetMetricsRequest {
                name: Some("reset.counter".into()),
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(one.name.as_deref(), Some("reset.counter"));
    assert_eq!((one.counters_reset, one.gauges_reset), (1, 0));
    assert_eq!(fixture.live_metrics.lock().unwrap()[0].value, 0);
    let (counters, _) = fixture.db.metrics_load_all().unwrap();
    assert_eq!(
        counters.iter().find(|row| row.name == "reset.counter").unwrap().value,
        0
    );

    let all = clients
        .hosts
        .reset_metrics(req(ResetMetricsRequest { name: None }, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(all.name, None);
    assert_eq!((all.counters_reset, all.gauges_reset), (1, 1));
    assert!(
        fixture
            .live_metrics
            .lock()
            .unwrap()
            .iter()
            .all(|entry| entry.value == 0)
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn github_usage_returns_buckets_and_observed_span() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    let row = |started_at_ms, caller: &str, api: &str, points: i64| GithubApiCallRow {
        started_at_ms,
        caller: caller.into(),
        api: api.into(),
        verb: "api graphql".into(),
        endpoint: "graphql".into(),
        outcome: "ok".into(),
        duration_ms: 5,
        points_cost: Some(points),
        points_remaining: Some(4_000),
        points_limit: Some(5_000),
        reset_at_ms: None,
    };
    fixture
        .db
        .insert_github_api_calls(&[
            row(1_000, "merge_poller", "graphql", 10),
            row(3_000, "merge_poller", "graphql", 15),
            row(2_000, "dispatch", "rest", 7),
        ])
        .unwrap();

    let response = clients
        .hosts
        .get_github_api_usage(req(GetGithubApiUsageRequest { since_epoch_ms: 0 }, None))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.since_epoch_ms, 0);
    assert_eq!(response.observed_span_ms, 2_000);
    assert_eq!(response.usage.len(), 2);
    let graphql = response.usage.iter().find(|bucket| bucket.api == "graphql").unwrap();
    assert_eq!(graphql.caller, "merge_poller");
    assert_eq!((graphql.calls, graphql.points), (2, 25));
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn host_load_returns_latest_sample_and_series() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    let sample = |ts_ms, load: f64| HostSample {
        ts_ms,
        load_avg_1m: Some(load),
        ..HostSample::default()
    };
    fixture.db.host_load_insert(&sample(100, 1.0)).unwrap();
    fixture.db.host_load_insert(&sample(300, 3.0)).unwrap();
    fixture.db.host_load_insert(&sample(200, 2.0)).unwrap();
    fixture.db.host_load_insert(&sample(1_500, 4.0)).unwrap();

    let response = clients
        .hosts
        .get_host_load(req(
            GetHostLoadRequest {
                since_epoch_ms: 0,
                until_epoch_ms: 1_000,
            },
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.current.unwrap().ts_ms, 1_500);
    assert_eq!(
        response.samples.iter().map(|sample| sample.ts_ms).collect::<Vec<_>>(),
        [100, 200, 300]
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn metrics_operations_obey_the_client_operator_switch() {
    let (fixture, mut clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    fixture.flags.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
    for call in [
        clients
            .hosts
            .list_metrics(req(
                ListMetricsRequest {
                    prefix: None,
                    live: false,
                },
                None,
            ))
            .await
            .err(),
        clients
            .hosts
            .get_github_api_usage(req(GetGithubApiUsageRequest { since_epoch_ms: 0 }, None))
            .await
            .err(),
        clients
            .hosts
            .get_host_load(req(
                GetHostLoadRequest {
                    since_epoch_ms: 0,
                    until_epoch_ms: 1,
                },
                None,
            ))
            .await
            .err(),
    ] {
        let status = call.expect("disabled operation must fail");
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert_eq!(
            status.metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
            CLIENT_OPERATOR_API_FLAG
        );
    }
    fixture.server.shutdown().await;
}
