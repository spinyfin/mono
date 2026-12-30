//! `FrontendRequest` handlers — live metrics inspection and reset.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

use super::*;

pub(super) fn live_metric_entry(
    metrics: &boss_metrics::Registry,
    name: &str,
) -> Option<boss_protocol::MetricLiveEntry> {
    if let Some(snap) = metrics.counter_snapshot_one(name) {
        return Some(boss_protocol::MetricLiveEntry {
            name: snap.name,
            description: snap.description,
            kind: "counter".into(),
            value: snap.value as i64,
            timestamp_ms: snap.updated_at_ms,
            stale: snap.stale,
        });
    }
    metrics
        .gauge_snapshot_one(name)
        .map(|snap| boss_protocol::MetricLiveEntry {
            name: snap.name,
            description: snap.description,
            kind: "gauge".into(),
            value: snap.value,
            timestamp_ms: snap.observed_at_ms,
            stale: snap.stale,
        })
}

pub(super) fn live_metric_entries(metrics: &boss_metrics::Registry) -> Vec<boss_protocol::MetricLiveEntry> {
    let mut entries: Vec<boss_protocol::MetricLiveEntry> = Vec::new();
    for snap in metrics.counter_snapshots() {
        entries.push(boss_protocol::MetricLiveEntry {
            name: snap.name,
            description: snap.description,
            kind: "counter".into(),
            value: snap.value as i64,
            timestamp_ms: snap.updated_at_ms,
            stale: snap.stale,
        });
    }
    for snap in metrics.gauge_snapshots() {
        entries.push(boss_protocol::MetricLiveEntry {
            name: snap.name,
            description: snap.description,
            kind: "gauge".into(),
            value: snap.value,
            timestamp_ms: snap.observed_at_ms,
            stale: snap.stale,
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

pub(super) fn reset_live_metrics(metrics: &boss_metrics::Registry, name: Option<&str>) -> (u64, u64) {
    match name {
        Some(name) => {
            let (counters, gauges) = metrics.reset_one(name);
            (counters as u64, gauges as u64)
        }
        None => metrics.reset_all(),
    }
}

pub(super) async fn handle_metrics_show_live(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::MetricsShowLive { name } = req else {
        unreachable!()
    };
    {
        let entry = live_metric_entry(&server_state.metrics, &name);
        send_response(&sink, &request_id, FrontendEvent::MetricsShowLiveResult { entry });
    }
}

pub(super) async fn handle_metrics_list_live(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::MetricsListLive = req else {
        unreachable!()
    };
    {
        let entries = live_metric_entries(&server_state.metrics);
        send_response(&sink, &request_id, FrontendEvent::MetricsListLiveResult { entries });
    }
}

pub(super) async fn handle_metrics_reset(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::MetricsReset { name } = req else {
        unreachable!()
    };
    {
        let now = boss_metrics::now_ms();
        let (counters_reset, gauges_reset) = reset_live_metrics(&server_state.metrics, name.as_deref());
        match &name {
            Some(n) => {
                if let Err(err) = work_db.metrics_reset_one(n, now) {
                    tracing::warn!(?err, metric = %n, "metrics reset: db update failed");
                }
            }
            None => {
                if let Err(err) = work_db.metrics_reset_all(now) {
                    tracing::warn!(?err, "metrics reset --all: db update failed");
                }
            }
        }
        send_response(
            &sink,
            &request_id,
            FrontendEvent::MetricsResetDone {
                name,
                counters_reset,
                gauges_reset,
            },
        );
    }
}
