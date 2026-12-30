//! Metric and host-load conversions shared by `bossctl` and the engine's
//! operator handlers, so both sides agree on one mapping.

use boss_engine_host_load::HostSample;
use boss_protocol::MetricLiveEntry;
use boss_protocol_client_operator::v1 as proto;

use crate::ConvertError;

pub fn metric_entry_to_proto(entry: &MetricLiveEntry) -> proto::MetricEntry {
    proto::MetricEntry {
        name: entry.name.clone(),
        description: entry.description.clone(),
        kind: entry.kind.clone(),
        value: entry.value,
        timestamp_ms: entry.timestamp_ms,
        stale: entry.stale,
    }
}

pub fn metric_entry_from_proto(entry: proto::MetricEntry) -> MetricLiveEntry {
    MetricLiveEntry {
        name: entry.name,
        description: entry.description,
        kind: entry.kind,
        value: entry.value,
        timestamp_ms: entry.timestamp_ms,
        stale: entry.stale,
    }
}

pub fn host_sample_to_proto(sample: &HostSample) -> proto::HostLoadSample {
    proto::HostLoadSample {
        ts_ms: sample.ts_ms,
        logical_cpus: sample.logical_cpus,
        load_avg_1m: sample.load_avg_1m,
        load_avg_5m: sample.load_avg_5m,
        load_avg_15m: sample.load_avg_15m,
        cpu_busy_pct: sample.cpu_busy_pct,
        cpu_user_pct: sample.cpu_user_pct,
        cpu_system_pct: sample.cpu_system_pct,
        cpu_idle_pct: sample.cpu_idle_pct,
        mem_total_bytes: sample.mem_total_bytes,
        mem_used_bytes: sample.mem_used_bytes,
        mem_compressor_bytes: sample.mem_compressor_bytes,
        mem_free_bytes: sample.mem_free_bytes,
        mem_available_bytes: sample.mem_available_bytes,
        mem_pressure_level_pct: sample.mem_pressure_level_pct,
        swap_total_bytes: sample.swap_total_bytes,
        swap_used_bytes: sample.swap_used_bytes,
    }
}

pub fn host_sample_from_proto(sample: proto::HostLoadSample) -> Result<HostSample, ConvertError> {
    Ok(HostSample {
        ts_ms: sample.ts_ms,
        logical_cpus: sample.logical_cpus,
        load_avg_1m: sample.load_avg_1m,
        load_avg_5m: sample.load_avg_5m,
        load_avg_15m: sample.load_avg_15m,
        cpu_busy_pct: sample.cpu_busy_pct,
        cpu_user_pct: sample.cpu_user_pct,
        cpu_system_pct: sample.cpu_system_pct,
        cpu_idle_pct: sample.cpu_idle_pct,
        mem_total_bytes: sample.mem_total_bytes,
        mem_used_bytes: sample.mem_used_bytes,
        mem_compressor_bytes: sample.mem_compressor_bytes,
        mem_free_bytes: sample.mem_free_bytes,
        mem_available_bytes: sample.mem_available_bytes,
        mem_pressure_level_pct: sample.mem_pressure_level_pct,
        swap_total_bytes: sample.swap_total_bytes,
        swap_used_bytes: sample.swap_used_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_entries_round_trip_all_fields() {
        for entry in [
            MetricLiveEntry {
                name: "counter".into(),
                description: "a counter".into(),
                kind: "counter".into(),
                value: -7,
                timestamp_ms: 1234,
                stale: false,
            },
            MetricLiveEntry {
                name: "stale".into(),
                description: String::new(),
                kind: "gauge".into(),
                value: 0,
                timestamp_ms: 0,
                stale: true,
            },
        ] {
            assert_eq!(metric_entry_from_proto(metric_entry_to_proto(&entry)), entry);
        }
    }

    #[test]
    fn host_samples_round_trip_measured_and_unmeasured_fields() {
        let full = HostSample {
            ts_ms: 90_000,
            logical_cpus: Some(12),
            load_avg_1m: Some(1.5),
            load_avg_5m: Some(2.5),
            load_avg_15m: Some(3.5),
            cpu_busy_pct: Some(40.0),
            cpu_user_pct: Some(30.0),
            cpu_system_pct: Some(10.0),
            cpu_idle_pct: Some(60.0),
            mem_total_bytes: Some(64),
            mem_used_bytes: Some(32),
            mem_compressor_bytes: Some(4),
            mem_free_bytes: Some(16),
            mem_available_bytes: Some(20),
            mem_pressure_level_pct: Some(25),
            swap_total_bytes: Some(8),
            swap_used_bytes: Some(2),
        };
        assert_eq!(host_sample_from_proto(host_sample_to_proto(&full)).unwrap(), full);

        let empty = HostSample::default();
        assert_eq!(host_sample_from_proto(host_sample_to_proto(&empty)).unwrap(), empty);
    }
}
